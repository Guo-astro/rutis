//! Direct unit tests for PR #1503 unsafe primitives:
//! `EventName::Inline`, `Value` inline/heap storage, `InlineSlot`,
//! `ReusableSlot` / `SlotFuture`, `SlotSlab` / `SlabHandle`, `FnTerminal`,
//! and `CatchUnwind`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use serde::{Deserialize, Serialize};

use super::inline_future::{InlineSlot, ReusableSlot, SlabPoll, SlotPoll, SlotSlab};
use super::snapshot::EventName;
use crate::ctx::Ctx;
use crate::events::{CatchUnwind, Event, JsonTranscoder, Value};
use crate::host::CtxHost;

fn noop_cx() -> Context<'static> {
    Context::from_waker(Waker::noop())
}

// ── EventName::Inline boundary tests ─────────────────────────────────────────

#[test]
fn event_name_inline_and_dynamic_boundaries_preserve_utf8_eq_and_hash() {
    let cases = [
        ("", true),
        ("a", true),
        ("0123456789012345678901", true),   // exact 22 B inline cap
        ("01234567890123456789012", false), // 23 B -> heap Dynamic
        ("一二三四五六七", true),           // 21 B multi-byte UTF-8 -> inline
        ("一二三四五六七!", true),          // 22 B multi-byte UTF-8 -> inline
        ("一二三四五六七八", false),        // 24 B multi-byte UTF-8 -> heap Dynamic
    ];

    let mut map: HashMap<EventName, usize> = HashMap::new();
    for (idx, (s, expect_inline)) in cases.iter().enumerate() {
        let from_arc = EventName::from(Arc::<str>::from(*s));
        assert_eq!(
            matches!(from_arc, EventName::Inline { .. }),
            *expect_inline,
            "unexpected storage variant for {s:?} ({} bytes)",
            s.len()
        );
        assert_eq!(from_arc.as_str(), *s);
        assert_eq!(&*from_arc.to_arc(), *s);

        let from_static = EventName::Static(s);
        assert_eq!(from_arc, from_static);
        map.insert(from_arc.clone(), idx);
        assert_eq!(map.get(*s), Some(&idx));
        assert_eq!(map.get(&from_static), Some(&idx));
    }
}

// ── Value inline / heap / alignment / drop / transcode tests ─────────────────

#[derive(Serialize, Deserialize)]
struct DropTrackInline {
    val: u64,
    #[serde(skip)]
    drops: Option<Arc<AtomicUsize>>,
}

impl Drop for DropTrackInline {
    fn drop(&mut self) {
        if let Some(drops) = &self.drops {
            drops.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[derive(Serialize, Deserialize)]
struct DropTrackHeap {
    buf: [u64; 4], // 32 bytes > 24 B inline cap
    #[serde(skip)]
    drops: Option<Arc<AtomicUsize>>,
}

impl Drop for DropTrackHeap {
    fn drop(&mut self) {
        if let Some(drops) = &self.drops {
            drops.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[repr(align(16))]
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OverAligned16(u128);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SrcStruct {
    x: u32,
    tag: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DstStruct {
    x: u32,
    tag: String,
}

#[test]
fn value_inline_heap_alignment_drop_and_transcode_paths() {
    // 0-byte, 8-byte, and exact 24-byte values stay inline and round-trip.
    assert_eq!(Value::new(()).try_into_same::<()>().unwrap(), ());
    assert_eq!(Value::new(42u64).try_into_same::<u64>().unwrap(), 42u64);
    let exact24 = [7u8; 24];
    assert_eq!(
        Value::new(exact24).try_into_same::<[u8; 24]>().unwrap(),
        exact24
    );

    // 25-byte value spills to heap fallback cleanly.
    let heap25 = [9u8; 25];
    let v25 = Value::new(heap25);
    assert_eq!(v25.downcast_ref::<[u8; 25]>(), Some(&heap25));
    assert_eq!(v25.try_into_same::<[u8; 25]>().unwrap(), heap25);

    // 16-byte align(16) value exceeds VALUE_INLINE_ALIGN (8) and must take heap path.
    assert!(std::mem::align_of::<OverAligned16>() == 16);
    let aligned = Value::new(OverAligned16(0xDEAD_BEEF_CAFE_BABE_1234_5678));
    assert_eq!(
        aligned.downcast_ref::<OverAligned16>(),
        Some(&OverAligned16(0xDEAD_BEEF_CAFE_BABE_1234_5678))
    );
    assert_eq!(
        aligned.try_into_same::<OverAligned16>().unwrap(),
        OverAligned16(0xDEAD_BEEF_CAFE_BABE_1234_5678)
    );

    // Inline Drop verification: drop without extraction & after try_into_same.
    let inline_drops = Arc::new(AtomicUsize::new(0));
    {
        let _v = Value::new(DropTrackInline {
            val: 1,
            drops: Some(inline_drops.clone()),
        });
    }
    assert_eq!(inline_drops.load(Ordering::SeqCst), 1);
    {
        let v = Value::new(DropTrackInline {
            val: 2,
            drops: Some(inline_drops.clone()),
        });
        // Mismatched try_into_same returns Value intact without dropping early.
        let v = v.try_into_same::<u64>().unwrap_err();
        assert_eq!(inline_drops.load(Ordering::SeqCst), 1);
        let extracted = v.try_into_same::<DropTrackInline>().unwrap();
        assert_eq!(extracted.val, 2);
        assert_eq!(inline_drops.load(Ordering::SeqCst), 1);
    }
    assert_eq!(inline_drops.load(Ordering::SeqCst), 2);

    // Heap Drop verification: drop without extraction & after try_into_same.
    let heap_drops = Arc::new(AtomicUsize::new(0));
    {
        let _v = Value::new(DropTrackHeap {
            buf: [1, 2, 3, 4],
            drops: Some(heap_drops.clone()),
        });
    }
    assert_eq!(heap_drops.load(Ordering::SeqCst), 1);
    {
        let v = Value::new(DropTrackHeap {
            buf: [5, 6, 7, 8],
            drops: Some(heap_drops.clone()),
        });
        let extracted = v.try_into_same::<DropTrackHeap>().unwrap();
        assert_eq!(extracted.buf, [5, 6, 7, 8]);
        assert_eq!(heap_drops.load(Ordering::SeqCst), 1);
    }
    assert_eq!(heap_drops.load(Ordering::SeqCst), 2);

    // Slow-path into_typed transcode between distinct serde-compatible structs.
    let src = Value::new(SrcStruct {
        x: 99,
        tag: "hello".into(),
    });
    let dst: DstStruct = src.into_typed(&JsonTranscoder).unwrap();
    assert_eq!(
        dst,
        DstStruct {
            x: 99,
            tag: "hello".into(),
        }
    );
}

// ── Test futures for InlineSlot / ReusableSlot / SlotSlab / CatchUnwind ──────

struct StepFuture {
    remaining_pending: usize,
    value: usize,
    panic_on_poll: Option<usize>,
    polls: usize,
    drops: Arc<AtomicUsize>,
}

impl Future for StepFuture {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        this.polls += 1;
        if this.panic_on_poll == Some(this.polls) {
            panic!("boom on poll {}", this.polls);
        }
        if this.remaining_pending > 0 {
            this.remaining_pending -= 1;
            Poll::Pending
        } else {
            Poll::Ready(this.value)
        }
    }
}

impl Drop for StepFuture {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

struct BigFuture {
    _pad: [u8; 320], // > 256 B INLINE_BYTES -> boxed fallback
    inner: StepFuture,
}

impl Future for BigFuture {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll(cx)
    }
}

#[repr(align(32))]
struct Align32Future {
    inner: StepFuture,
}

impl Future for Align32Future {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll(cx)
    }
}

struct CatchWrap<F>(F);

impl<F> CatchWrap<F> {
    fn wrap(fut: F) -> Self {
        Self(fut)
    }
    fn project(&mut self) -> &mut F {
        &mut self.0
    }
}

impl<F: Future<Output = usize>> Future for CatchWrap<F> {
    type Output = Result<usize, &'static str>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let fut = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(Poll::Ready(v)) => Poll::Ready(Ok(v)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(Err("panicked")),
        }
    }
}

// ── InlineSlot tests ─────────────────────────────────────────────────────────

#[test]
fn inline_slot_handles_ready_pending_drop_oversized_overaligned_and_panics() {
    let mut cx = noop_cx();
    let drops = Arc::new(AtomicUsize::new(0));

    let mut slot = pin!(InlineSlot::<usize>::new());
    // Ready inline future drops immediately and leaves slot reusable.
    assert_eq!(
        slot.as_mut().start(
            &mut cx,
            StepFuture {
                remaining_pending: 0,
                value: 11,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            }
        ),
        Poll::Ready(11)
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    // Pending inline future polled to Ready.
    assert_eq!(
        slot.as_mut().start(
            &mut cx,
            StepFuture {
                remaining_pending: 1,
                value: 22,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            }
        ),
        Poll::Pending
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(slot.as_mut().poll_existing(&mut cx), Poll::Ready(22));
    assert_eq!(drops.load(Ordering::SeqCst), 2);

    // Oversized (>256 B) and over-aligned (align 32) fallback to Boxed.
    assert_eq!(
        slot.as_mut().start(
            &mut cx,
            BigFuture {
                _pad: [0; 320],
                inner: StepFuture {
                    remaining_pending: 1,
                    value: 33,
                    panic_on_poll: None,
                    polls: 0,
                    drops: drops.clone(),
                },
            }
        ),
        Poll::Pending
    );
    assert_eq!(slot.as_mut().poll_existing(&mut cx), Poll::Ready(33));
    assert_eq!(drops.load(Ordering::SeqCst), 3);

    assert_eq!(
        slot.as_mut().start(
            &mut cx,
            Align32Future {
                inner: StepFuture {
                    remaining_pending: 1,
                    value: 44,
                    panic_on_poll: None,
                    polls: 0,
                    drops: drops.clone(),
                },
            }
        ),
        Poll::Pending
    );
    assert_eq!(slot.as_mut().poll_existing(&mut cx), Poll::Ready(44));
    assert_eq!(drops.load(Ordering::SeqCst), 4);

    // Dropping a slot while holding a Pending inline future drops the inner future once.
    {
        let mut early = pin!(InlineSlot::<usize>::new());
        assert_eq!(
            early.as_mut().start(
                &mut cx,
                StepFuture {
                    remaining_pending: 5,
                    value: 0,
                    panic_on_poll: None,
                    polls: 0,
                    drops: drops.clone(),
                }
            ),
            Poll::Pending
        );
    }
    assert_eq!(drops.load(Ordering::SeqCst), 5);

    // start_catching catches panics in make, first poll, and second poll.
    let mut catch_slot = pin!(InlineSlot::<Result<usize, &'static str>>::new());
    let r_make = catch_slot.as_mut().start_catching(
        &mut cx,
        || -> StepFuture { panic!("make panic") },
        CatchWrap::wrap,
        CatchWrap::project,
        Ok,
        |_| Err("make"),
    );
    assert_eq!(r_make, Poll::Ready(Err("make")));

    let r_first = catch_slot.as_mut().start_catching(
        &mut cx,
        || StepFuture {
            remaining_pending: 0,
            value: 0,
            panic_on_poll: Some(1),
            polls: 0,
            drops: drops.clone(),
        },
        CatchWrap::wrap,
        CatchWrap::project,
        Ok,
        |_| Err("first"),
    );
    assert_eq!(r_first, Poll::Ready(Err("first")));
    assert_eq!(drops.load(Ordering::SeqCst), 6);

    let r_second = catch_slot.as_mut().start_catching(
        &mut cx,
        || StepFuture {
            remaining_pending: 1,
            value: 0,
            panic_on_poll: Some(2),
            polls: 0,
            drops: drops.clone(),
        },
        CatchWrap::wrap,
        CatchWrap::project,
        Ok,
        |_| Err("second"),
    );
    assert_eq!(r_second, Poll::Pending);
    assert_eq!(
        catch_slot.as_mut().poll_existing(&mut cx),
        Poll::Ready(Err("panicked"))
    );
    assert_eq!(drops.load(Ordering::SeqCst), 7);
}

// ── ReusableSlot / SlotFuture tests ──────────────────────────────────────────

#[test]
fn reusable_slot_and_slot_future_drop_and_fallback() {
    let mut cx = noop_cx();
    let drops = Arc::new(AtomicUsize::new(0));
    let mut slot = ReusableSlot::new();

    // Ready inline future reuses internal buffer.
    for v in 0..3 {
        match slot.start(
            &mut cx,
            StepFuture {
                remaining_pending: 0,
                value: v,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            },
        ) {
            SlotPoll::Done(got) => assert_eq!(got, v),
            SlotPoll::Pending(_) => panic!("expected Done"),
        }
    }
    assert_eq!(drops.load(Ordering::SeqCst), 3);

    // Pending inline future completes and drops immediately on Ready.
    let mut fut = match slot.start(
        &mut cx,
        StepFuture {
            remaining_pending: 1,
            value: 77,
            panic_on_poll: None,
            polls: 0,
            drops: drops.clone(),
        },
    ) {
        SlotPoll::Pending(fut) => fut,
        SlotPoll::Done(_) => panic!("expected Pending"),
    };
    assert_eq!(Pin::new(&mut fut).poll(&mut cx), Poll::Ready(77));
    assert_eq!(drops.load(Ordering::SeqCst), 4);
    drop(fut);
    assert_eq!(drops.load(Ordering::SeqCst), 4);

    // Pending inline SlotFuture dropped early runs inner Drop once.
    {
        let _fut = match slot.start(
            &mut cx,
            StepFuture {
                remaining_pending: 5,
                value: 0,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            },
        ) {
            SlotPoll::Pending(fut) => fut,
            SlotPoll::Done(_) => panic!("expected Pending"),
        };
    }
    assert_eq!(drops.load(Ordering::SeqCst), 5);

    // Oversized future spills to Boxed fallback cleanly.
    let mut big = match slot.start(
        &mut cx,
        BigFuture {
            _pad: [0; 320],
            inner: StepFuture {
                remaining_pending: 1,
                value: 88,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            },
        },
    ) {
        SlotPoll::Pending(fut) => fut,
        SlotPoll::Done(_) => panic!("expected Pending"),
    };
    assert_eq!(Pin::new(&mut big).poll(&mut cx), Poll::Ready(88));
    drop(big);
    assert_eq!(drops.load(Ordering::SeqCst), 6);
}

// ── SlotSlab / SlabHandle tests ──────────────────────────────────────────────

#[test]
fn slot_slab_spans_chunks_preserves_drop_and_catches_panics() {
    let mut cx = noop_cx();
    let drops = Arc::new(AtomicUsize::new(0));
    let slab = SlotSlab::new(20); // slot 0 inline + chunk 0 (1..=16) + chunk 1 (17..=19)

    let mut handles = Vec::new();
    for idx in 0..18 {
        let poll = unsafe {
            slab.start_at(
                idx,
                &mut cx,
                StepFuture {
                    remaining_pending: usize::from(idx % 2 == 1),
                    value: idx,
                    panic_on_poll: None,
                    polls: 0,
                    drops: drops.clone(),
                },
            )
        };
        match poll {
            SlabPoll::Done(v) => assert_eq!(v, idx),
            SlabPoll::Pending(h) => handles.push((idx, h)),
        }
    }
    // 9 even slots completed immediately; 9 odd slots are pending.
    assert_eq!(drops.load(Ordering::SeqCst), 9);
    assert_eq!(handles.len(), 9);

    // Poll first 5 pending handles to completion; drop the remaining 4 early.
    for (idx, mut h) in handles.drain(..5) {
        assert_eq!(h.poll_in_place(&mut cx), Poll::Ready(idx));
    }
    assert_eq!(drops.load(Ordering::SeqCst), 14);
    drop(handles);
    assert_eq!(drops.load(Ordering::SeqCst), 18);

    // Slot 18: oversized fallback; Slot 19: start_at_catching panic on first poll.
    match unsafe {
        slab.start_at(
            18,
            &mut cx,
            BigFuture {
                _pad: [0; 320],
                inner: StepFuture {
                    remaining_pending: 0,
                    value: 180,
                    panic_on_poll: None,
                    polls: 0,
                    drops: drops.clone(),
                },
            },
        )
    } {
        SlabPoll::Done(v) => assert_eq!(v, 180),
        SlabPoll::Pending(_) => panic!("expected Done"),
    }
    match unsafe {
        slab.start_at_catching(
            19,
            &mut cx,
            || StepFuture {
                remaining_pending: 0,
                value: 0,
                panic_on_poll: Some(1),
                polls: 0,
                drops: drops.clone(),
            },
            CatchWrap::wrap,
            CatchWrap::project,
            Ok,
            |_| Err("caught"),
        )
    } {
        SlabPoll::Done(Err("caught")) => {}
        _ => panic!("expected caught panic"),
    }
    assert_eq!(drops.load(Ordering::SeqCst), 20);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "entered more than once")]
fn slot_slab_debug_assert_catches_double_entry() {
    let mut cx = noop_cx();
    let drops = Arc::new(AtomicUsize::new(0));
    let slab = SlotSlab::new(2);
    let _ = unsafe {
        slab.start_at(
            0,
            &mut cx,
            StepFuture {
                remaining_pending: 0,
                value: 1,
                panic_on_poll: None,
                polls: 0,
                drops: drops.clone(),
            },
        )
    };
    let _ = unsafe {
        slab.start_at(
            0,
            &mut cx,
            StepFuture {
                remaining_pending: 0,
                value: 2,
                panic_on_poll: None,
                polls: 0,
                drops,
            },
        )
    };
}

// ── CatchUnwind & FnTerminal tests ───────────────────────────────────────────

#[tokio::test]
async fn catch_unwind_handles_unpin_and_self_referential_yields_and_panics() {
    let ok = CatchUnwind::new(async {
        let data = [10usize, 20, 30];
        let r = &data[1];
        tokio::task::yield_now().await;
        *r + 12
    })
    .await;
    assert_eq!(ok.unwrap(), 32);

    let first_poll_panic = CatchUnwind::new(async {
        panic!("immediate panic");
    })
    .await;
    assert!(first_poll_panic.is_err());

    let second_poll_panic = CatchUnwind::new(async {
        let local = String::from("held across yield");
        tokio::task::yield_now().await;
        panic!("late panic: {local}");
    })
    .await;
    assert!(second_poll_panic.is_err());
}

#[derive(Serialize, Deserialize)]
struct WfEvent(usize);

impl Event for WfEvent {
    const NAME: &'static str = "test::ZeroCopyWf";
    type Value = usize;
}

#[tokio::test]
async fn fn_terminal_runs_once_through_waterfall_slab_and_inline_paths() {
    let ctx = Ctx::root().unwrap();
    let term_calls = Arc::new(AtomicUsize::new(0));

    // Empty waterfall: runs FnTerminal via InlineSlot.
    let tc = term_calls.clone();
    let res = ctx
        .waterfall(WfEvent(5))
        .terminal(move |ev: Arc<WfEvent>| {
            tc.fetch_add(1, Ordering::SeqCst);
            async move { Ok(Some(ev.0 * 2)) }
        })
        .await
        .unwrap();
    assert_eq!(res, Some(10));
    assert_eq!(term_calls.load(Ordering::SeqCst), 1);

    // Non-empty waterfall: runs listener + FnTerminal via SlotSlab across yield.
    let _disp = ctx
        .listen::<WfEvent>()
        .on(|_ev: Arc<WfEvent>, call| async move {
            tokio::task::yield_now().await;
            let downstream = call.next().await?;
            Ok(downstream.map(|v| v + 1))
        })
        .unwrap();
    let tc2 = term_calls.clone();
    let res2 = ctx
        .waterfall(WfEvent(7))
        .terminal(move |ev: Arc<WfEvent>| {
            tc2.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::task::yield_now().await;
                Ok(Some(ev.0 * 3))
            }
        })
        .await
        .unwrap();
    assert_eq!(res2, Some(22));
    assert_eq!(term_calls.load(Ordering::SeqCst), 2);

    ctx.shutdown().await.unwrap();
}
