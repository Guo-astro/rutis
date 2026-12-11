//! Direct unit tests for per-key emit queues, out-of-order async completion,
//! backlog summaries, runtime-shutdown worker drop cleanup, and idle-retire
//! races.

use super::emit_queue::{KeyQueueInner, QueuedEmit};
use super::run::{FilterSpec, OwnedInv};
use super::snapshot::EventName;
use super::table::Selected;
use super::*;
use crate::ctx::Ctx;
use crate::events::{Event, FilterAnswer, Mode, Payload};
use crate::host::CtxHost;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(serde::Serialize, serde::Deserialize)]
struct Ping(usize);

impl Event for Ping {
    const NAME: &'static str = "test::EmitQueuePing";
    type Value = ();
}

fn make_queued(bus: &EventBus, ctx: &Ctx, name: &EventName, seq: u64) -> QueuedEmit {
    QueuedEmit {
        seq,
        entries: Selected::from_vec(Vec::new()),
        batch: None,
        observed: false,
        owned: Arc::new(OwnedInv {
            bus: bus.clone(),
            emitter: ctx.clone(),
            name: name.clone(),
            mode: Mode::Emit,
            payload: Payload::new(Arc::new(Ping(seq as usize))),
            dispatch: seq,
            origin: None,
        }),
        started: None,
    }
}

#[tokio::test]
async fn key_queue_inner_tracks_out_of_order_completion_and_head_sweep() {
    let ctx = Ctx::root().unwrap();
    let bus = ctx.events().clone();
    let name = EventName::Static("unit/ooo");
    let mut inner = KeyQueueInner::default();
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_millis(10);
    let t2 = t0 + Duration::from_millis(20);

    assert!(inner.is_idle());
    assert_eq!(inner.backlog_summary(), None);

    assert!(inner.push(make_queued(&bus, &ctx, &name, 1), t0));
    assert!(!inner.push(make_queued(&bus, &ctx, &name, 2), t1));
    assert!(!inner.push(make_queued(&bus, &ctx, &name, 3), t2));
    assert!(!inner.is_idle());
    assert_eq!(inner.backlog_summary(), Some((3, t0)));

    // Complete middle item out of order: oldest remains t0, count drops to 2.
    assert!(inner.complete_seq(2));
    assert!(!inner.complete_seq(2));
    assert_eq!(inner.backlog_summary(), Some((2, t0)));

    // Complete oldest item: sweeps done item 2 as well, advancing front to 3.
    assert!(inner.complete_seq(1));
    assert_eq!(inner.backlog_summary(), Some((1, t2)));

    // Complete final item: summary clears, but queue stays non-idle while
    // pending items remain or running is true.
    assert!(inner.complete_seq(3));
    assert_eq!(inner.backlog_summary(), None);
    assert!(!inner.is_idle());

    ctx.shutdown().await.unwrap();
}

#[tokio::test]
async fn out_of_order_async_completions_report_accurate_backlog_and_retire() {
    let ctx = Ctx::root().unwrap();
    let bus = ctx.events().clone();
    let gates: Arc<Mutex<Vec<Option<tokio::sync::oneshot::Receiver<()>>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let mut senders = Vec::new();
    for _ in 0..3 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        senders.push(tx);
        gates.lock().unwrap().push(Some(rx));
    }

    let entered = Arc::new(AtomicUsize::new(0));
    let gates_l = gates.clone();
    let entered_l = entered.clone();
    let _listener = ctx
        .listen::<Ping>()
        .name("ooo/1")
        .on(move |ev: Arc<Ping>, _| {
            let rx = gates_l.lock().unwrap()[ev.0].take().unwrap();
            entered_l.fetch_add(1, Ordering::SeqCst);
            async move {
                let _ = rx.await;
                Ok(None)
            }
        })
        .unwrap();

    let name = EventName::Static("ooo/1");
    let s0 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(0))),
            Opts::default(),
        )
        .unwrap();
    s0.await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let s1 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(1))),
            Opts::default(),
        )
        .unwrap();
    s1.await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let before_third = Instant::now();
    let s2 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(2))),
            Opts::default(),
        )
        .unwrap();
    s2.await.unwrap();

    assert_eq!(entered.load(Ordering::SeqCst), 3);
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 3);
    let b3 = bus.backlogs();
    assert_eq!(b3.len(), 1);
    assert_eq!(b3[0].name, "ooo/1");
    assert_eq!(b3[0].pending, 3);
    assert!(b3[0].oldest >= Duration::from_millis(40));

    // Finish the second emit first (out of order).
    let mut senders = senders.into_iter();
    let tx0 = senders.next().unwrap();
    let tx1 = senders.next().unwrap();
    let tx2 = senders.next().unwrap();

    tx1.send(()).unwrap();
    rutis_test_support::until(
        || bus.backlogs().first().is_some_and(|b| b.pending == 2),
        "second emit completed out of order",
    )
    .await;
    let b2 = bus.backlogs();
    assert_eq!(b2[0].pending, 2);
    assert!(b2[0].oldest >= b3[0].oldest);

    // Finish the first emit next: head sweep removes emit 0 and done emit 1,
    // so oldest drops to emit 2's age.
    tx0.send(()).unwrap();
    rutis_test_support::until(
        || bus.backlogs().first().is_some_and(|b| b.pending == 1),
        "first emit completed and swept second",
    )
    .await;
    let b1 = bus.backlogs();
    assert_eq!(b1[0].pending, 1);
    let max_third_age = before_third.elapsed() + Duration::from_millis(15);
    assert!(
        b1[0].oldest <= max_third_age,
        "oldest {:?} should reflect emit 2 (<= {:?}), not emit 0",
        b1[0].oldest,
        max_third_age
    );

    // Finish the third emit: backlog and queue map both become empty.
    tx2.send(()).unwrap();
    rutis_test_support::until(
        || bus.table_counts().2 == 0 && bus.backlogs().is_empty(),
        "final async emit retired queue",
    )
    .await;
    assert_eq!(bus.table_counts().2, 0);
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 0);
    assert!(bus.backlogs().is_empty());

    ctx.shutdown().await.unwrap();
}

#[test]
fn worker_guard_drop_during_runtime_shutdown_clears_queued_emits_and_counts() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let ctx = Ctx::root_with(runtime.handle().clone());
    let bus = ctx.events().clone();
    let listener = runtime.block_on(async {
        ctx.listen::<Ping>()
            .name("shutdown/queued")
            .on_sync(|_, _| Ok(None))
            .unwrap()
    });
    let root = ctx.root_view().unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let parked_filter = FilterSpec::Batch(Box::new(move |_| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        FilterAnswer::Pending(Box::pin(std::future::pending()))
    }));

    let name = EventName::Static("shutdown/queued");
    let _rx0 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(0))),
            Opts {
                filter: Some(parked_filter),
                ..Opts::default()
            },
        )
        .unwrap();
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Queue two additional emits while the single drain worker is parked in
    // emit 0's batch filter.
    let _rx1 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(1))),
            Opts::default(),
        )
        .unwrap();
    let _rx2 = bus
        .emit_erased(
            &ctx,
            name.clone(),
            Payload::new(Arc::new(Ping(2))),
            Opts::default(),
        )
        .unwrap();
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 3);
    assert_eq!(bus.backlogs()[0].pending, 3);

    // Shutting down the runtime drops the parked worker future, triggering
    // WorkerGuard::drop to clear current_seq, local_batch, and inner.pending.
    runtime.shutdown_timeout(Duration::from_millis(200));

    assert!(bus.backlogs().is_empty(), "{:?}", bus.backlogs());
    assert_eq!(bus.table_counts().2, 0);
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 0);

    // Emitting again after shutdown drops the freshly spawned worker inline.
    ctx.named("shutdown/queued").emit(Ping(3)).unwrap();
    assert!(bus.backlogs().is_empty());
    assert_eq!(bus.table_counts().2, 0);
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 0);

    std::mem::forget(root);
    std::mem::forget(listener);
    std::mem::forget(ctx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_retire_races_concurrent_repush_without_drops_or_leaks() {
    let ctx = Ctx::root().unwrap();
    let bus = ctx.events().clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_l = calls.clone();
    let _listener = ctx
        .listen::<Ping>()
        .name("retire/race")
        .on_sync(move |_, _| {
            calls_l.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        })
        .unwrap();

    let producers = 4usize;
    let per_producer = 60usize;
    let mut handles = Vec::new();
    for p in 0..producers {
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            for i in 0..per_producer {
                ctx.named("retire/race")
                    .emit(Ping(p * per_producer + i))
                    .unwrap();
                if i % 3 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    let expected = producers * per_producer;
    rutis_test_support::until(
        || calls.load(Ordering::Relaxed) == expected && bus.table_counts().2 == 0,
        "all emits delivered and queue retired",
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), expected);
    assert_eq!(bus.table_counts().2, 0);
    assert_eq!(bus.core.active_backlogs.load(Ordering::Acquire), 0);
    assert!(bus.backlogs().is_empty());

    ctx.shutdown().await.unwrap();
}
