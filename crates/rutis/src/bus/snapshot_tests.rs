//! Tests for `TableSnapshot`, `PrefixTrie`, and the `entry_count` zero-listener
//! fast-path invariant across register, dispose, `once`, and re-register cycles.

use super::*;
use crate::ctx::Ctx;
use crate::events::Event;
use crate::host::CtxHost;
use std::sync::atomic::AtomicUsize;

#[derive(serde::Serialize, serde::Deserialize)]
struct Ping(usize);

impl Event for Ping {
    const NAME: &'static str = "test::SnapshotPing";
    type Value = usize;
}

#[tokio::test]
async fn entry_count_fast_path_tracks_register_dispose_and_reregister() {
    let ctx = Ctx::root().unwrap();
    let bus = ctx.events().clone();
    let calls = Arc::new(AtomicUsize::new(0));

    // Initial state: empty bus takes the `entry_count == 0` fast path.
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 0);
    assert_eq!(ctx.bail(Ping(0)).unwrap(), None);
    assert_eq!(ctx.serial(Ping(0)).await.unwrap(), None);
    ctx.parallel(Ping(0)).await.unwrap();
    ctx.emit(Ping(0)).unwrap();

    // Register -> dispatch across sync and async modes.
    let c1 = calls.clone();
    let disp1 = ctx
        .listen::<Ping>()
        .on_sync(move |ev: Arc<Ping>, _| {
            c1.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ev.0 + 1))
        })
        .unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 1);
    assert_eq!(ctx.bail(Ping(10)).unwrap(), Some(11));
    assert_eq!(ctx.serial(Ping(20)).await.unwrap(), Some(21));
    ctx.parallel(Ping(30)).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Dispose -> `entry_count` returns to 0 and dispatches skip listener cleanly.
    disp1.dispose().await.unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 0);
    assert_eq!(ctx.bail(Ping(40)).unwrap(), None);
    assert_eq!(ctx.serial(Ping(40)).await.unwrap(), None);
    ctx.parallel(Ping(40)).await.unwrap();
    ctx.emit(Ping(40)).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Re-register (exact + prefix) -> `entry_count` increases and dispatches run again.
    let c2 = calls.clone();
    let disp_exact = ctx
        .listen::<Ping>()
        .on_sync(move |ev: Arc<Ping>, _| {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ev.0 + 100))
        })
        .unwrap();
    let c3 = calls.clone();
    let disp_prefix = ctx
        .listen::<Ping>()
        .prefix("test::")
        .on_sync(move |_, _| {
            c3.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        })
        .unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 2);
    assert_eq!(ctx.bail(Ping(5)).unwrap(), Some(105));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    ctx.parallel(Ping(6)).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    disp_exact.dispose().await.unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 1);
    disp_prefix.dispose().await.unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 0);

    // `once` listener claim decrements `entry_count` back to 0 automatically.
    let c4 = calls.clone();
    let _disp_once = ctx
        .listen::<Ping>()
        .once()
        .on_sync(move |ev: Arc<Ping>, _| {
            c4.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ev.0))
        })
        .unwrap();
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 1);
    assert_eq!(ctx.bail(Ping(7)).unwrap(), Some(7));
    assert_eq!(bus.core.entry_count.load(Ordering::Acquire), 0);
    assert_eq!(ctx.bail(Ping(8)).unwrap(), None);

    ctx.shutdown().await.unwrap();
}
