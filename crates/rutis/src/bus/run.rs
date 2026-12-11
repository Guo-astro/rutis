//! The dispatch algorithm (protocol spec §5.1, §5.4): snapshot, filter,
//! then the mode, the same for every entry wherever it lives.

use crate::host::CtxHost;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use super::inline_future::{InlineSlot, ReusableSlot, SlabHandle, SlabPoll, SlotPoll, SlotSlab};
use super::snapshot::{EventName, FastEntries};
use super::table::{Admit, Body, CallFlight, DispatchFlight, Entry};
use super::EventBus;
use crate::ctx::Ctx;
use crate::error::{panic_error, Error, ErrorKind};
use crate::events::{
    Candidate, CatchUnwind, FilterAnswer, ListenerInfo, ListenerKind, Mode, Payload, PayloadRef,
    RawTerminal, RemoteCall, RemoteNext, RemoteSyncCall, Value,
};
#[cfg(feature = "observability")]
use crate::observability::{outcome_of, CallSample, CodeSiteId, OwnedCallSample};
use crate::BoxFuture;

/// One call's view of its dispatch.
pub(crate) struct Inv<'a> {
    pub bus: &'a EventBus,
    pub emitter: &'a Ctx,
    pub name: &'a EventName,
    pub mode: Mode,
    pub event: PayloadRef<'a>,
    pub dispatch: u64,
    pub origin: Option<u64>,
}

/// An [`Inv`] that owns what it refers to, for calls that outlive the
/// emitting call (`emit`, `parallel`).
pub(crate) struct OwnedInv {
    pub bus: EventBus,
    pub emitter: Ctx,
    pub name: EventName,
    pub mode: Mode,
    pub payload: Payload,
    pub dispatch: u64,
    pub origin: Option<u64>,
}

impl OwnedInv {
    pub fn inv(&self) -> Inv<'_> {
        Inv {
            bus: &self.bus,
            emitter: &self.emitter,
            name: &self.name,
            mode: self.mode,
            event: self.payload.as_ref(),
            dispatch: self.dispatch,
            origin: self.origin,
        }
    }
}

// ── filters ───────────────────────────────────────────────────────

pub(crate) enum FilterSpec {
    /// A predicate in this process, called once per non-global candidate;
    /// its error is the dispatch's.
    Each(Arc<Keep>),
    Batch(crate::events::BatchFilter),
}

/// A filter predicate of this process.
pub(crate) type Keep = dyn Fn(&ListenerInfo) -> Result<bool, Error> + Send + Sync;

pub(crate) fn filter_each(entries: Vec<Arc<Entry>>, keep: &Keep) -> Result<Vec<Arc<Entry>>, Error> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.info.global {
            out.push(entry);
            continue;
        }
        match catch_unwind(AssertUnwindSafe(|| keep(&entry.info))) {
            Ok(Ok(true)) => out.push(entry),
            Ok(Ok(false)) => {}
            Ok(Err(error)) => return Err(error),
            Err(panic) => return Err(panic_error(panic)),
        }
    }
    Ok(out)
}

fn candidates(entries: &[Arc<Entry>]) -> Vec<Candidate> {
    entries
        .iter()
        .filter(|e| !e.info.global)
        .map(|e| Candidate {
            info: (*e.info).clone(),
            origin: e.origin,
            id: match &e.body {
                Body::Remote(remote) => remote.id().map(str::to_owned),
                _ => None,
            },
        })
        .collect()
}

fn apply_answers(
    name: &str,
    entries: Vec<Arc<Entry>>,
    answers: Vec<bool>,
) -> Result<Vec<Arc<Entry>>, Error> {
    let asked = entries.iter().filter(|e| !e.info.global).count();
    if answers.len() != asked {
        return Err(ErrorKind::Validation {
            issues: vec![format!(
                "filter of {name} returned {} answers for {asked} listeners",
                answers.len()
            )],
        }
        .into());
    }
    let mut answers = answers.into_iter();
    Ok(entries
        .into_iter()
        .filter(|e| e.info.global || answers.next().unwrap_or(false))
        .collect())
}

pub(crate) async fn filter_any(
    name: &str,
    entries: Vec<Arc<Entry>>,
    filter: Option<FilterSpec>,
) -> Result<Vec<Arc<Entry>>, Error> {
    match filter {
        None => Ok(entries),
        Some(FilterSpec::Each(keep)) => filter_each(entries, &*keep),
        Some(FilterSpec::Batch(batch)) => {
            let asked = candidates(&entries);
            let answers = match catch_unwind(AssertUnwindSafe(|| batch(asked))) {
                Ok(FilterAnswer::Ready(answers)) => answers?,
                Ok(FilterAnswer::Pending(answers)) => answers.await?,
                Err(panic) => return Err(panic_error(panic)),
            };
            apply_answers(name, entries, answers)
        }
    }
}

pub(crate) fn filter_sync(
    name: &str,
    entries: Vec<Arc<Entry>>,
    filter: Option<FilterSpec>,
) -> Result<Vec<Arc<Entry>>, Error> {
    match filter {
        None => Ok(entries),
        Some(FilterSpec::Each(keep)) => filter_each(entries, &*keep),
        Some(FilterSpec::Batch(batch)) => {
            let asked = candidates(&entries);
            let answers = match catch_unwind(AssertUnwindSafe(|| batch(asked))) {
                Ok(FilterAnswer::Ready(answers)) => answers?,
                Ok(FilterAnswer::Pending(_)) => {
                    return Err(ErrorKind::Validation {
                        issues: vec![format!(
                            "the filter of the synchronous dispatch of {name} must answer synchronously"
                        )],
                    }.into())
                }
                Err(panic) => return Err(panic_error(panic)),
            };
            apply_answers(name, entries, answers)
        }
    }
}

// ── starting a call ──────────────────────────────────────────────

pub(crate) enum Started<F: Future> {
    Done(F::Output),
    Pending(Pin<Box<F>>),
}

/// Poll `fut` once in the caller's task: a call "starts" in this order
/// (§5.5), then the rest of it may run elsewhere.
pub(crate) async fn first_poll<F: Future>(fut: F) -> Started<F> {
    let mut fut = Some(Box::pin(fut));
    std::future::poll_fn(move |cx| {
        let mut f = fut.take().expect("polled once");
        Poll::Ready(match f.as_mut().poll(cx) {
            Poll::Ready(out) => Started::Done(out),
            Poll::Pending => Started::Pending(f),
        })
    })
    .await
}

fn caught<T>(out: Result<Result<T, Error>, Box<dyn std::any::Any + Send>>) -> Result<T, Error> {
    out.unwrap_or_else(|panic| Err(panic_error(panic)))
}

// ── async calls ──────────────────────────────────────────────────

pub(crate) trait ErasedTerminal: Sync {
    fn start_in_slot<'a>(
        &'a self,
        inv: &'a Inv<'a>,
        cx: &mut Context<'_>,
        slot: Pin<&mut InlineSlot<'a, Result<Option<Value>, Error>>>,
    ) -> Poll<Result<Option<Value>, Error>>;

    /// SAFETY: caller guarantees `index` is exclusively accessed at most once
    /// on `slab` and any returned `SlabHandle` is dropped before `slab`.
    unsafe fn start_in_slab(
        &self,
        inv: &Inv<'_>,
        cx: &mut Context<'_>,
        slab: &SlotSlab,
        index: usize,
    ) -> SlabPoll<Result<Option<Value>, Error>>;
}

pub(crate) async fn call_terminal(
    terminal: &dyn ErasedTerminal,
    inv: &Inv<'_>,
) -> Result<Option<Value>, Error> {
    let slot = InlineSlot::new();
    tokio::pin!(slot);
    let mut started = false;
    std::future::poll_fn(|cx| {
        if !started {
            started = true;
            terminal.start_in_slot(inv, cx, slot.as_mut())
        } else {
            slot.as_mut().poll_existing(cx)
        }
    })
    .await
}

pub(crate) struct NoTerminal;

impl ErasedTerminal for NoTerminal {
    fn start_in_slot<'a>(
        &'a self,
        _: &'a Inv<'a>,
        _: &mut Context<'_>,
        _: Pin<&mut InlineSlot<'a, Result<Option<Value>, Error>>>,
    ) -> Poll<Result<Option<Value>, Error>> {
        Poll::Ready(Ok(None))
    }

    unsafe fn start_in_slab(
        &self,
        _: &Inv<'_>,
        _: &mut Context<'_>,
        _: &SlotSlab,
        _: usize,
    ) -> SlabPoll<Result<Option<Value>, Error>> {
        SlabPoll::Done(Ok(None))
    }
}

/// A raw terminal (or a far end's `next`), called at most once.
pub(crate) struct RawTerm(pub Mutex<Option<RawTerminal>>);

impl ErasedTerminal for RawTerm {
    fn start_in_slot<'a>(
        &'a self,
        inv: &'a Inv<'a>,
        cx: &mut Context<'_>,
        slot: Pin<&mut InlineSlot<'a, Result<Option<Value>, Error>>>,
    ) -> Poll<Result<Option<Value>, Error>> {
        match self.0.lock().unwrap().take() {
            Some(RawTerminal::Async(f)) => {
                let fut = match catch_unwind(AssertUnwindSafe(|| f(inv.event))) {
                    Ok(fut) => fut,
                    Err(panic) => return Poll::Ready(Err(panic_error(panic))),
                };
                slot.start(cx, async move { caught(CatchUnwind::new(fut).await) })
            }
            Some(RawTerminal::Sync(f)) => Poll::Ready(
                catch_unwind(AssertUnwindSafe(|| f(inv.event)))
                    .unwrap_or_else(|panic| Err(panic_error(panic))),
            ),
            None => Poll::Ready(Ok(None)),
        }
    }

    unsafe fn start_in_slab(
        &self,
        inv: &Inv<'_>,
        cx: &mut Context<'_>,
        slab: &SlotSlab,
        index: usize,
    ) -> SlabPoll<Result<Option<Value>, Error>> {
        match self.0.lock().unwrap().take() {
            Some(RawTerminal::Async(f)) => {
                let fut = match catch_unwind(AssertUnwindSafe(|| f(inv.event))) {
                    Ok(fut) => fut,
                    Err(panic) => return SlabPoll::Done(Err(panic_error(panic))),
                };
                // SAFETY: forwarded from caller's contract on `(slab, index)`.
                unsafe {
                    slab.start_at(
                        index,
                        cx,
                        async move { caught(CatchUnwind::new(fut).await) },
                    )
                }
            }
            Some(RawTerminal::Sync(f)) => SlabPoll::Done(
                catch_unwind(AssertUnwindSafe(|| f(inv.event)))
                    .unwrap_or_else(|panic| Err(panic_error(panic))),
            ),
            None => SlabPoll::Done(Ok(None)),
        }
    }
}

/// An async waterfall, owned: what the rest of it needs after any entry,
/// shared by every entry's `next`, so a listener's owned `Call` holds its
/// `next` itself and runs the rest of the chain from there.
pub(crate) struct Chain {
    inv: OwnedInv,
    entries: FastEntries,
    terminal: Box<dyn ErasedTerminal + Send>,
    /// Slot `i`: the call that holds the `next` starting at entry `i` has
    /// ended, so that `next` is `Ended` (as when its waterfall was over).
    ended: Ended,
    /// Per-entry fixed-address slot slab (`entries.len() + 1`, last slot for terminal).
    slots: SlotSlab,
    #[cfg(feature = "observability")]
    observed: bool,
}

/// The ended slots of a [`Chain`]: bits of one word up to 64 slots (no
/// allocation), a table beyond.
enum Ended {
    Few(AtomicU64),
    Many(Box<[AtomicBool]>),
}

impl Ended {
    fn new(slots: usize) -> Self {
        if slots <= 64 {
            Ended::Few(AtomicU64::new(0))
        } else {
            Ended::Many((0..slots).map(|_| AtomicBool::new(false)).collect())
        }
    }

    #[inline]
    fn set(&self, slot: usize) {
        match self {
            Ended::Few(bits) => {
                bits.fetch_or(1 << slot, Ordering::Release);
            }
            Ended::Many(slots) => slots[slot].store(true, Ordering::Release),
        }
    }

    #[inline]
    fn get(&self, slot: usize) -> bool {
        match self {
            Ended::Few(bits) => bits.load(Ordering::Acquire) & (1 << slot) != 0,
            Ended::Many(slots) => slots[slot].load(Ordering::Acquire),
        }
    }
}

/// The rest of an async waterfall from entry `from` on.
pub(crate) struct AsyncNext {
    chain: Arc<Chain>,
    from: usize,
}

impl AsyncNext {
    /// The whole chain: `entries`, then `terminal`.
    pub fn start(
        inv: OwnedInv,
        entries: FastEntries,
        terminal: Box<dyn ErasedTerminal + Send>,
    ) -> Self {
        let count = entries.len();
        let ended = Ended::new(count + 1);
        let slots = SlotSlab::new(count + 1);
        #[cfg(feature = "observability")]
        let observed = inv.emitter.shared().metrics().is_some();
        AsyncNext {
            chain: Arc::new(Chain {
                inv,
                entries,
                terminal,
                ended,
                slots,
                #[cfg(feature = "observability")]
                observed,
            }),
            from: 0,
        }
    }

    /// The call holding it has ended.
    #[inline]
    pub fn ended(&self) -> bool {
        self.chain.ended.get(self.from)
    }

    /// Run the rest of the waterfall without per-hop `Box::pin`.
    #[inline]
    pub fn run(self) -> WaterfallRunFut {
        WaterfallRunFut {
            state: WaterfallState::Init(self),
        }
    }

    /// Run the rest of the waterfall and decode its value as `V`, without per-hop `Box::pin`.
    #[inline]
    pub fn run_typed<V>(self) -> WaterfallTypedFut<V>
    where
        V: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        WaterfallTypedFut {
            inner: self.run(),
            _v: PhantomData,
        }
    }

    pub fn invoke(self) -> BoxFuture<'static, Result<Option<Value>, Error>> {
        Box::pin(self.run())
    }
}

/// RAII guard for synchronous waterfall listener completion / unwind:
/// marks `end_slot` ended and releases `counted_entry`'s owner flight.
struct WaterfallCallGuard<'a> {
    chain: &'a Chain,
    counted_entry: Option<usize>,
    end_slot: Option<usize>,
}

impl WaterfallCallGuard<'_> {
    #[inline]
    fn take(mut self) -> (Option<usize>, Option<usize>) {
        let counted = self.counted_entry.take();
        let end = self.end_slot.take();
        (counted, end)
    }
}

impl Drop for WaterfallCallGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(slot) = self.end_slot.take() {
            self.chain.ended.set(slot);
        }
        if let Some(idx) = self.counted_entry.take() {
            self.chain.entries[idx].owner.finish_event();
        }
    }
}

enum WaterfallState {
    Init(AsyncNext),
    Active {
        /// Declared BEFORE `chain` so `handle` always drops while `chain.slots` is live.
        handle: SlabHandle<Result<Option<Value>, Error>>,
        chain: Arc<Chain>,
        counted_entry: Option<usize>,
        end_slot: Option<usize>,
        #[cfg(feature = "observability")]
        sample: Option<OwnedCallSample>,
    },
    Remote {
        fut: BoxFuture<'static, Result<Option<Value>, Error>>,
        chain: Arc<Chain>,
        counted_entry: Option<usize>,
        end_slot: usize,
        #[cfg(feature = "observability")]
        sample: Option<OwnedCallSample>,
    },
    Done,
}

/// Compact `Unpin + Send` future driving one hop of an async waterfall through
/// `Chain.slots` with zero per-hop `Box::pin` allocations.
pub(crate) struct WaterfallRunFut {
    state: WaterfallState,
}

impl WaterfallRunFut {
    fn poll_inner(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<(Result<Option<Value>, Error>, Option<Arc<Chain>>)> {
        let state = std::mem::replace(&mut self.state, WaterfallState::Done);
        match state {
            WaterfallState::Init(next) => {
                let chain = next.chain;
                let inv = chain.inv.inv();
                let entries = chain.entries.as_slice();
                for (offset, entry) in entries[next.from..].iter().enumerate() {
                    let index = next.from + offset;
                    let admit = entry.admit_for_dispatch(inv.dispatch);
                    if matches!(admit, Admit::Skipped) {
                        continue;
                    }
                    let newly_counted = matches!(admit, Admit::NewlyCounted);
                    if !inv.bus.claimed(entry) {
                        if newly_counted {
                            entry.owner.counted_by.store(0, Ordering::Relaxed);
                            entry.owner.finish_event();
                        }
                        continue;
                    }
                    let end_slot = index + 1;
                    let finish_guard = WaterfallCallGuard {
                        chain: &chain,
                        counted_entry: newly_counted.then_some(index),
                        end_slot: Some(end_slot),
                    };
                    #[cfg(feature = "observability")]
                    let sample = if chain.observed {
                        chain
                            .inv
                            .emitter
                            .shared()
                            .instrument
                            .metrics_arc()
                            .map(|m| {
                                OwnedCallSample::start_listener(
                                    m,
                                    CodeSiteId::from_raw(entry.code_site),
                                )
                            })
                    } else {
                        None
                    };
                    match &entry.body {
                        Body::Async(listener) => {
                            let child_next = AsyncNext {
                                chain: chain.clone(),
                                from: end_slot,
                            };
                            // SAFETY: `index < entries.len() < chain.slots.len()`, each index
                            // is entered at most once per `Chain`, and any `SlabHandle` is
                            // dropped before `chain` in `WaterfallRunFut::drop` / `poll_inner`.
                            match unsafe {
                                listener.start_in_slab(
                                    &entry.ctx,
                                    &inv,
                                    Some(child_next),
                                    cx,
                                    &chain.slots,
                                    index,
                                )
                            } {
                                SlabPoll::Done(out) => {
                                    #[cfg(feature = "observability")]
                                    if let Some(sample) = sample {
                                        sample.finish(outcome_of(out.is_ok()));
                                    }
                                    drop(finish_guard);
                                    return Poll::Ready((out, Some(chain)));
                                }
                                SlabPoll::Pending(handle) => {
                                    let (counted_entry, end_slot) = finish_guard.take();
                                    self.state = WaterfallState::Active {
                                        handle,
                                        chain,
                                        counted_entry,
                                        end_slot,
                                        #[cfg(feature = "observability")]
                                        sample,
                                    };
                                    return Poll::Pending;
                                }
                            }
                        }
                        Body::Sync(listener) => {
                            let out = catch_unwind(AssertUnwindSafe(|| {
                                listener.call(&entry.ctx, &inv, None)
                            }))
                            .unwrap_or_else(|panic| Err(panic_error(panic)));
                            #[cfg(feature = "observability")]
                            if let Some(sample) = sample {
                                sample.finish(outcome_of(out.is_ok()));
                            }
                            drop(finish_guard);
                            return Poll::Ready((out, Some(chain)));
                        }
                        Body::Remote(_) => {
                            let child_next = AsyncNext {
                                chain: chain.clone(),
                                from: end_slot,
                            };
                            let mut fut = remote_waterfall_owned(chain.clone(), index, child_next);
                            match fut.as_mut().poll(cx) {
                                Poll::Ready(out) => {
                                    #[cfg(feature = "observability")]
                                    if let Some(sample) = sample {
                                        sample.finish(outcome_of(out.is_ok()));
                                    }
                                    drop(finish_guard);
                                    return Poll::Ready((out, Some(chain)));
                                }
                                Poll::Pending => {
                                    let (counted_entry, _) = finish_guard.take();
                                    self.state = WaterfallState::Remote {
                                        fut,
                                        chain,
                                        counted_entry,
                                        end_slot,
                                        #[cfg(feature = "observability")]
                                        sample,
                                    };
                                    return Poll::Pending;
                                }
                            }
                        }
                    }
                }
                // No live entry remaining: run terminal in the final slab slot.
                let term_idx = entries.len();
                // SAFETY: terminal slot `entries.len()` is entered at most once per `Chain`.
                match unsafe {
                    chain
                        .terminal
                        .start_in_slab(&inv, cx, &chain.slots, term_idx)
                } {
                    SlabPoll::Done(out) => Poll::Ready((out, Some(chain))),
                    SlabPoll::Pending(handle) => {
                        self.state = WaterfallState::Active {
                            handle,
                            chain,
                            counted_entry: None,
                            end_slot: None,
                            #[cfg(feature = "observability")]
                            sample: None,
                        };
                        Poll::Pending
                    }
                }
            }
            WaterfallState::Active {
                mut handle,
                chain,
                counted_entry,
                end_slot,
                #[cfg(feature = "observability")]
                sample,
            } => match handle.poll_in_place(cx) {
                Poll::Ready(out) => {
                    drop(handle);
                    #[cfg(feature = "observability")]
                    if let Some(sample) = sample {
                        sample.finish(outcome_of(out.is_ok()));
                    }
                    if let Some(slot) = end_slot {
                        chain.ended.set(slot);
                    }
                    if let Some(idx) = counted_entry {
                        chain.entries[idx].owner.finish_event();
                    }
                    Poll::Ready((out, Some(chain)))
                }
                Poll::Pending => {
                    self.state = WaterfallState::Active {
                        handle,
                        chain,
                        counted_entry,
                        end_slot,
                        #[cfg(feature = "observability")]
                        sample,
                    };
                    Poll::Pending
                }
            },
            WaterfallState::Remote {
                mut fut,
                chain,
                counted_entry,
                end_slot,
                #[cfg(feature = "observability")]
                sample,
            } => match fut.as_mut().poll(cx) {
                Poll::Ready(out) => {
                    drop(fut);
                    #[cfg(feature = "observability")]
                    if let Some(sample) = sample {
                        sample.finish(outcome_of(out.is_ok()));
                    }
                    chain.ended.set(end_slot);
                    if let Some(idx) = counted_entry {
                        chain.entries[idx].owner.finish_event();
                    }
                    Poll::Ready((out, Some(chain)))
                }
                Poll::Pending => {
                    self.state = WaterfallState::Remote {
                        fut,
                        chain,
                        counted_entry,
                        end_slot,
                        #[cfg(feature = "observability")]
                        sample,
                    };
                    Poll::Pending
                }
            },
            WaterfallState::Done => panic!("WaterfallRunFut polled after completion"),
        }
    }
}

impl Future for WaterfallRunFut {
    type Output = Result<Option<Value>, Error>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.poll_inner(cx) {
            Poll::Ready((out, _chain)) => Poll::Ready(out),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for WaterfallRunFut {
    #[inline]
    fn drop(&mut self) {
        let state = std::mem::replace(&mut self.state, WaterfallState::Done);
        match state {
            WaterfallState::Active {
                handle,
                chain,
                counted_entry,
                end_slot,
                #[cfg(feature = "observability")]
                sample,
            } => {
                // Drop `handle` FIRST so the future inside `chain.slots` drops before `chain`.
                drop(handle);
                #[cfg(feature = "observability")]
                drop(sample);
                if let Some(slot) = end_slot {
                    chain.ended.set(slot);
                }
                if let Some(idx) = counted_entry {
                    chain.entries[idx].owner.finish_event();
                }
            }
            WaterfallState::Remote {
                fut,
                chain,
                counted_entry,
                end_slot,
                #[cfg(feature = "observability")]
                sample,
            } => {
                drop(fut);
                #[cfg(feature = "observability")]
                drop(sample);
                chain.ended.set(end_slot);
                if let Some(idx) = counted_entry {
                    chain.entries[idx].owner.finish_event();
                }
            }
            WaterfallState::Init(_) | WaterfallState::Done => {}
        }
    }
}

pub(crate) struct WaterfallTypedFut<V> {
    inner: WaterfallRunFut,
    _v: PhantomData<fn() -> V>,
}

impl<V> Future for WaterfallTypedFut<V>
where
    V: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
{
    type Output = Result<Option<V>, Error>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.inner.poll_inner(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready((Ok(None), _)) => Poll::Ready(Ok(None)),
            Poll::Ready((Ok(Some(value)), chain)) => match value.try_into_same::<V>() {
                Ok(typed) => Poll::Ready(Ok(Some(typed))),
                Err(value) => {
                    let chain = chain.expect("chain available");
                    Poll::Ready(
                        value
                            .into_typed::<V>(&*chain.inv.bus.transcoder())
                            .map(Some),
                    )
                }
            },
            Poll::Ready((Err(err), _)) => Poll::Ready(Err(err)),
        }
    }
}

fn remote_waterfall_owned(
    chain: Arc<Chain>,
    index: usize,
    next: AsyncNext,
) -> BoxFuture<'static, Result<Option<Value>, Error>> {
    Box::pin(async move {
        let inv = chain.inv.inv();
        let Body::Remote(remote) = &chain.entries[index].body else {
            unreachable!("remote_waterfall_owned called for non-remote entry");
        };
        remote_waterfall(&**remote, &inv, next).await
    })
}

/// Call one entry in an async mode using a caller-owned pinned `InlineSlot`.
pub(crate) async fn call_async_in_slot<'a, const METRICS: bool>(
    entry: &'a Entry,
    inv: &'a Inv<'a>,
    mut next: Option<AsyncNext>,
    mut slot: Pin<&mut InlineSlot<'a, Result<Option<Value>, Error>>>,
) -> Result<Option<Value>, Error> {
    #[cfg(feature = "observability")]
    let sample = if METRICS {
        listener_sample(inv, entry)
    } else {
        None
    };
    let out = match &entry.body {
        Body::Async(listener) => {
            let mut started = false;
            std::future::poll_fn(|cx| {
                if !started {
                    started = true;
                    listener.start_in_slot(&entry.ctx, inv, next.take(), cx, slot.as_mut())
                } else {
                    slot.as_mut().poll_existing(cx)
                }
            })
            .await
        }
        Body::Sync(listener) => {
            catch_unwind(AssertUnwindSafe(|| listener.call(&entry.ctx, inv, None)))
                .unwrap_or_else(|panic| Err(panic_error(panic)))
        }
        Body::Remote(remote) => match next {
            None => caught(
                CatchUnwind::new(async move { remote.call(RemoteCall { inv, next: None }).await })
                    .await,
            ),
            Some(next) => remote_waterfall(&**remote, inv, next).await,
        },
    };
    #[cfg(feature = "observability")]
    if let Some(sample) = sample {
        sample.finish(outcome_of(out.is_ok()));
    }
    out
}

/// Call one entry in an async mode (used for detached remote `emit` tasks).
pub(crate) async fn call_async<const METRICS: bool>(
    entry: &Entry,
    inv: &Inv<'_>,
    next: Option<AsyncNext>,
) -> Result<Option<Value>, Error> {
    let slot = InlineSlot::new();
    tokio::pin!(slot);
    call_async_in_slot::<METRICS>(entry, inv, next, slot).await
}

type NextReply = tokio::sync::oneshot::Sender<Result<Option<Value>, Error>>;

/// A remote entry in an async waterfall: its `next` is a `'static` handle;
/// a request from it runs the rest of the chain here, beside the entry's
/// call. Once the call ends, the handle answers "ended".
fn remote_waterfall<'a>(
    remote: &'a dyn crate::events::RemoteListener,
    inv: &'a Inv<'a>,
    next: AsyncNext,
) -> BoxFuture<'a, Result<Option<Value>, Error>> {
    Box::pin(async move {
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<NextReply>();
        let handle = RemoteNext {
            name: inv.name.clone(),
            called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            requests,
        };
        let call = CatchUnwind::new(async move {
            remote
                .call(RemoteCall {
                    inv,
                    next: Some(handle),
                })
                .await
        });
        tokio::pin!(call);
        let mut next = Some(next);
        let mut rest: Option<BoxFuture<'a, Result<Option<Value>, Error>>> = None;
        let mut reply: Option<NextReply> = None;
        let out = std::future::poll_fn(|cx| loop {
            if let Poll::Ready(out) = call.as_mut().poll(cx) {
                return Poll::Ready(out);
            }
            if let Some(running) = rest.as_mut() {
                if let Poll::Ready(value) = running.as_mut().poll(cx) {
                    rest = None;
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(value);
                    }
                    continue;
                }
            }
            if next.is_some() {
                if let Poll::Ready(Some(request)) = rx.poll_recv(cx) {
                    rest = Some(next.take().expect("checked").invoke());
                    reply = Some(request);
                    continue;
                }
            }
            return Poll::Pending;
        })
        .await;
        caught(out)
    })
}

// ── sync calls ───────────────────────────────────────────────────

pub(crate) fn user_call<T>(ctx: &Ctx, call: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(result) => result,
        Err(panic) => {
            let error = panic_error(panic).shared();
            let _ = catch_unwind(AssertUnwindSafe(|| ctx.error_sink()(error.clone())));
            Err(ErrorKind::SyncEventPanicked(error).into())
        }
    }
}

fn async_listener(entry: &Entry, inv: &Inv<'_>) -> Error {
    ErrorKind::AsyncListener {
        name: inv.name.to_string(),
        listener: entry.info.describe(),
        mode: inv.mode,
    }
    .into()
}

/// The end of a synchronous waterfall: what the last listener's `next`
/// returns. `Sync`, so that a listener's `SyncCall`, which borrows it, is
/// `Send` and `Sync`.
pub(crate) trait ErasedSyncTerminal: Sync {
    fn call(&self, inv: &Inv<'_>) -> Result<Option<Value>, Error>;
}

/// The rest of a synchronous waterfall (`waterfall(event).sync(terminal)`),
/// run inline on the dispatching thread: the entries left, then the
/// terminal.
pub(crate) struct SyncNext<'a> {
    pub inv: &'a Inv<'a>,
    pub chain: &'a [Arc<Entry>],
    pub terminal: &'a (dyn ErasedSyncTerminal + 'a),
}

impl SyncNext<'_> {
    pub fn invoke(self) -> Result<Option<Value>, Error> {
        // One owner at most: the first entry that admits this call ends the
        // walk, and its `next` starts the rest.
        let mut flight = DispatchFlight::new(self.inv.dispatch, 1);
        for (index, entry) in self.chain.iter().enumerate() {
            if !self.inv.bus.start(entry, &mut flight) {
                continue;
            }
            let next = SyncNext {
                inv: self.inv,
                chain: &self.chain[index + 1..],
                terminal: self.terminal,
            };
            #[cfg(feature = "observability")]
            if self.inv.emitter.shared().metrics().is_some() {
                return call_sync::<true>(entry, self.inv, Some(next));
            }
            return call_sync::<false>(entry, self.inv, Some(next));
        }
        user_call(self.inv.emitter, || self.terminal.call(self.inv))
    }
}

/// Call one entry synchronously: in `bail` (`next` is `None`) or in a
/// synchronous waterfall (`next` is the rest of its chain).
pub(crate) fn call_sync<const METRICS: bool>(
    entry: &Entry,
    inv: &Inv<'_>,
    next: Option<SyncNext<'_>>,
) -> Result<Option<Value>, Error> {
    #[cfg(feature = "observability")]
    let sample = if METRICS {
        listener_sample(inv, entry)
    } else {
        None
    };
    let out = match &entry.body {
        Body::Sync(listener) => user_call(&entry.ctx, || listener.call(&entry.ctx, inv, next)),
        Body::Async(_) => Err(async_listener(entry, inv)),
        Body::Remote(remote) => {
            if remote.kind() == ListenerKind::Async {
                Err(async_listener(entry, inv))
            } else if next.is_some() {
                // The protocol has no synchronous `next` to hand a listener
                // in another process (events protocol §5.4): for a
                // synchronous waterfall it can only be called asynchronously.
                Err(ErrorKind::AsyncListener {
                    name: inv.name.to_string(),
                    listener: format!("{}, in another process,", entry.info.describe()),
                    mode: inv.mode,
                }
                .into())
            } else {
                user_call(&entry.ctx, || remote.call_sync(RemoteSyncCall { inv }))
            }
        }
    };
    #[cfg(feature = "observability")]
    if let Some(sample) = sample {
        sample.finish(outcome_of(out.is_ok()));
    }
    out
}

// ── modes ────────────────────────────────────────────────────────

enum ParallelOutcome {
    None,
    One(usize, Arc<ErrorKind>),
    Many(Vec<(usize, Arc<ErrorKind>)>),
}

fn flatten_parallel_err(index: usize, err: Error) -> ParallelOutcome {
    let shared = err.shared();
    if let ErrorKind::ListenersFailed { errors: inner, .. } = &*shared {
        ParallelOutcome::Many(inner.iter().cloned().map(|e| (index, e)).collect())
    } else {
        ParallelOutcome::One(index, shared)
    }
}

fn push_parallel_outcome(errors: &mut Vec<(usize, Arc<ErrorKind>)>, outcome: ParallelOutcome) {
    match outcome {
        ParallelOutcome::None => {}
        ParallelOutcome::One(index, err) => errors.push((index, err)),
        ParallelOutcome::Many(list) => errors.extend(list),
    }
}

/// Collect `parallel`'s results: errors in registration order.
/// Uses a single reused heap slot + per-owner `DispatchFlight` for listeners
/// completing on first poll, allocating/spawning only when a call yields `Pending`.
pub(crate) async fn run_parallel<const METRICS: bool>(
    inv: &Inv<'_>,
    payload: &Payload,
    entries: FastEntries,
    handle: &tokio::runtime::Handle,
) -> Result<(), Error> {
    let slice = entries.as_slice();
    let mut errors: Vec<(usize, Arc<ErrorKind>)> = Vec::new();
    let mut set = crate::sync::TaskSet::new();
    let mut flight = DispatchFlight::new(inv.dispatch, slice.len());
    let mut slot = ReusableSlot::new();
    let mut remote_owned: Option<Arc<OwnedInv>> = None;

    let mut pos = 0usize;
    while pos < slice.len() {
        let index = pos;
        let entry = &slice[pos];
        match &entry.body {
            Body::Sync(listener) => {
                pos += 1;
                if !inv.bus.start(entry, &mut flight) {
                    continue;
                }
                if let Err(err) = call_sync_listener::<METRICS>(entry, &**listener, inv) {
                    errors.push((index, err.shared()));
                }
            }
            Body::Async(listener) => {
                pos += 1;
                if !inv.bus.start(entry, &mut flight) {
                    continue;
                }
                #[cfg(feature = "observability")]
                let sample = if METRICS {
                    inv.emitter.shared().instrument.metrics_arc().map(|m| {
                        OwnedCallSample::start_listener(m, CodeSiteId::from_raw(entry.code_site))
                    })
                } else {
                    None
                };
                let poll_res = std::future::poll_fn(|cx| {
                    Poll::Ready(listener.start_in_heap(&entry.ctx, inv, None, cx, &mut slot))
                })
                .await;
                match poll_res {
                    SlotPoll::Done(res) => {
                        #[cfg(feature = "observability")]
                        if let Some(sample) = sample {
                            sample.finish(outcome_of(res.is_ok()));
                        }
                        if let Err(err) = res {
                            errors.push((index, err.shared()));
                        }
                    }
                    SlotPoll::Pending(rest) => {
                        let call_flight = CallFlight::begin(entry.owner.clone());
                        set.spawn_on(
                            async move {
                                let _flight = call_flight;
                                let res = rest.await;
                                #[cfg(feature = "observability")]
                                if let Some(sample) = sample {
                                    sample.finish(outcome_of(res.is_ok()));
                                }
                                match res {
                                    Ok(_) => ParallelOutcome::None,
                                    Err(err) => ParallelOutcome::One(index, err.shared()),
                                }
                            },
                            handle,
                        );
                    }
                }
            }
            Body::Remote(first) => {
                if !METRICS {
                    if let Some(key) = first.batch_key() {
                        let mut end = pos + 1;
                        while end < slice.len() {
                            match &slice[end].body {
                                Body::Remote(r)
                                    if r.batch_key() == Some(key) && r.id().is_some() =>
                                {
                                    end += 1;
                                }
                                _ => break,
                            }
                        }
                        if end - pos >= 2 && first.id().is_some() {
                            let start_idx = pos;
                            let mut batch_entries = Vec::with_capacity(end - pos);
                            let mut flights = Vec::with_capacity(end - pos);
                            for candidate in &slice[pos..end] {
                                if let Some(call_flight) = inv.bus.start_alone(candidate) {
                                    batch_entries.push(candidate.clone());
                                    flights.push(call_flight);
                                }
                            }
                            pos = end;
                            if batch_entries.is_empty() {
                                continue;
                            }
                            let owned = remote_owned
                                .get_or_insert_with(|| {
                                    Arc::new(OwnedInv {
                                        bus: inv.bus.clone(),
                                        emitter: inv.emitter.clone(),
                                        name: inv.name.clone(),
                                        mode: inv.mode,
                                        payload: payload.clone(),
                                        dispatch: inv.dispatch,
                                        origin: inv.origin,
                                    })
                                })
                                .clone();
                            if batch_entries.len() == 1 {
                                let entry = batch_entries.pop().unwrap();
                                let call_flight = flights.pop().unwrap();
                                let call = async move {
                                    let _flight = call_flight;
                                    let inv = owned.inv();
                                    match call_async::<METRICS>(&entry, &inv, None).await {
                                        Ok(_) => ParallelOutcome::None,
                                        Err(err) => ParallelOutcome::One(start_idx, err.shared()),
                                    }
                                };
                                match first_poll(call).await {
                                    Started::Done(outcome) => {
                                        push_parallel_outcome(&mut errors, outcome);
                                    }
                                    Started::Pending(rest) => {
                                        set.spawn_on(rest, handle);
                                    }
                                }
                                continue;
                            }
                            let call = async move {
                                let _flights = flights;
                                let inv = owned.inv();
                                let ids: Vec<&str> = batch_entries
                                    .iter()
                                    .filter_map(|e| match &e.body {
                                        Body::Remote(r) => r.id(),
                                        _ => None,
                                    })
                                    .collect();
                                let Body::Remote(first_remote) = &batch_entries[0].body else {
                                    unreachable!()
                                };
                                if let Some(fut) = first_remote.call_batch(
                                    &ids,
                                    RemoteCall {
                                        inv: &inv,
                                        next: None,
                                    },
                                ) {
                                    return match caught(CatchUnwind::new(fut).await) {
                                        Ok(_) => ParallelOutcome::None,
                                        Err(err) => flatten_parallel_err(start_idx, err),
                                    };
                                }
                                // A batch this side cannot make: every entry is
                                // its own outcome, as if there were no batch, so
                                // one listener's failure is not the others'.
                                let mut batch_errs = Vec::new();
                                for (offset, entry) in batch_entries.iter().enumerate() {
                                    if let Err(err) = call_async::<METRICS>(entry, &inv, None).await
                                    {
                                        batch_errs.push((start_idx + offset, err.shared()));
                                    }
                                }
                                if batch_errs.is_empty() {
                                    ParallelOutcome::None
                                } else {
                                    ParallelOutcome::Many(batch_errs)
                                }
                            };
                            match first_poll(call).await {
                                Started::Done(outcome) => {
                                    push_parallel_outcome(&mut errors, outcome);
                                }
                                Started::Pending(rest) => {
                                    set.spawn_on(rest, handle);
                                }
                            }
                            continue;
                        }
                    }
                }
                pos += 1;
                let Some(call_flight) = inv.bus.start_alone(entry) else {
                    continue;
                };
                let owned = remote_owned
                    .get_or_insert_with(|| {
                        Arc::new(OwnedInv {
                            bus: inv.bus.clone(),
                            emitter: inv.emitter.clone(),
                            name: inv.name.clone(),
                            mode: inv.mode,
                            payload: payload.clone(),
                            dispatch: inv.dispatch,
                            origin: inv.origin,
                        })
                    })
                    .clone();
                let entry = entry.clone();
                let call = async move {
                    let _flight = call_flight;
                    let inv = owned.inv();
                    match call_async::<METRICS>(&entry, &inv, None).await {
                        Ok(_) => ParallelOutcome::None,
                        Err(err) => ParallelOutcome::One(index, err.shared()),
                    }
                };
                match first_poll(call).await {
                    Started::Done(outcome) => push_parallel_outcome(&mut errors, outcome),
                    Started::Pending(rest) => {
                        set.spawn_on(rest, handle);
                    }
                }
            }
        }
    }
    drop(flight);
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(outcome) => push_parallel_outcome(&mut errors, outcome),
            Err(error) => errors.push((usize::MAX, error.shared())),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        if errors.len() > 1 {
            errors.sort_by_key(|(index, _)| *index);
        }
        let errors: Vec<Arc<ErrorKind>> = errors.into_iter().map(|(_, err)| err).collect();
        Err(ErrorKind::ListenersFailed {
            name: inv.name.to_string(),
            errors,
        }
        .into())
    }
}

/// The entries of one remote group, started once each: the listener ids a
/// batch sends, and the entries that admitted the call, in order. A batch
/// that is not taken calls these entries one by one, so a call falls back to
/// single invocations without counting any entry twice (`Entry::calls`).
fn start_group<'a>(
    bus: &EventBus,
    flight: &mut DispatchFlight<'a>,
    group: &'a [Arc<Entry>],
) -> (Vec<&'a str>, Vec<&'a Arc<Entry>>) {
    let mut ids = Vec::with_capacity(group.len());
    let mut started = Vec::with_capacity(group.len());
    for entry in group {
        if bus.start(entry, flight) {
            started.push(entry);
            if let Body::Remote(remote) = &entry.body {
                if let Some(id) = remote.id() {
                    ids.push(id);
                }
            }
        }
    }
    (ids, started)
}

pub(crate) async fn run_serial<'a, const METRICS: bool>(
    inv: &'a Inv<'a>,
    entries: &'a [Arc<Entry>],
) -> Result<Option<Value>, Error> {
    let mut flight = DispatchFlight::new(inv.dispatch, entries.len());
    let slot = InlineSlot::new();
    tokio::pin!(slot);
    let mut pos = 0usize;
    while pos < entries.len() {
        if !METRICS && !entries[pos].once {
            if let Body::Remote(first) = &entries[pos].body {
                if let Some(key) = first.batch_key() {
                    let mut end = pos + 1;
                    while end < entries.len() && !entries[end].once {
                        match &entries[end].body {
                            Body::Remote(r) if r.batch_key() == Some(key) && r.id().is_some() => {
                                end += 1;
                            }
                            _ => break,
                        }
                    }
                    if end - pos >= 2 && first.id().is_some() {
                        let (ids, started) = start_group(inv.bus, &mut flight, &entries[pos..end]);
                        pos = end;
                        let batch = if ids.len() >= 2 {
                            started.first().and_then(|entry| match &entry.body {
                                Body::Remote(first) => {
                                    first.call_batch(&ids, RemoteCall { inv, next: None })
                                }
                                _ => None,
                            })
                        } else {
                            None
                        };
                        if let Some(fut) = batch {
                            let out = caught(CatchUnwind::new(fut).await)?;
                            if let Some(value) = out {
                                if !value.is_no_result() {
                                    return Ok(Some(value));
                                }
                            }
                            continue;
                        }
                        // One listener with an id, or a batch this side cannot
                        // make: the entries it started are called one by one.
                        for entry in started {
                            match call_async::<METRICS>(entry, inv, None).await? {
                                Some(value) if !value.is_no_result() => return Ok(Some(value)),
                                _ => {}
                            }
                        }
                        continue;
                    }
                }
            }
        }
        let entry = &entries[pos];
        pos += 1;
        if !inv.bus.start(entry, &mut flight) {
            continue;
        }
        let out = call_async_in_slot::<METRICS>(entry, inv, None, slot.as_mut()).await;
        match out? {
            Some(value) if !value.is_no_result() => return Ok(Some(value)),
            _ => {}
        }
    }
    Ok(None)
}

pub(crate) fn run_bail<const METRICS: bool>(
    inv: &Inv<'_>,
    entries: &[Arc<Entry>],
) -> Result<Option<Value>, Error> {
    let mut flight = DispatchFlight::new(inv.dispatch, entries.len());
    let mut pos = 0usize;
    while pos < entries.len() {
        if !METRICS && !entries[pos].once {
            if let Body::Remote(first) = &entries[pos].body {
                if first.kind() != ListenerKind::Async {
                    if let Some(key) = first.batch_key() {
                        let mut end = pos + 1;
                        while end < entries.len() && !entries[end].once {
                            match &entries[end].body {
                                Body::Remote(r)
                                    if r.kind() != ListenerKind::Async
                                        && r.batch_key() == Some(key)
                                        && r.id().is_some() =>
                                {
                                    end += 1;
                                }
                                _ => break,
                            }
                        }
                        if end - pos >= 2 && first.id().is_some() {
                            let (ids, started) =
                                start_group(inv.bus, &mut flight, &entries[pos..end]);
                            pos = end;
                            let batch = if ids.len() >= 2 {
                                started.first().and_then(|entry| match &entry.body {
                                    Body::Remote(first) => Some((&entry.ctx, first)),
                                    _ => None,
                                })
                            } else {
                                None
                            };
                            if let Some((ctx, first_remote)) = batch {
                                if let Some(out) = user_call(ctx, || {
                                    Ok(first_remote.call_batch_sync(&ids, RemoteSyncCall { inv }))
                                })? {
                                    match out? {
                                        Some(value) if !value.is_no_result() => {
                                            return Ok(Some(value))
                                        }
                                        _ => continue,
                                    }
                                }
                            }
                            // One listener with an id, or a batch this side
                            // cannot make: the entries it started are called
                            // one by one.
                            for entry in started {
                                match call_sync::<METRICS>(entry, inv, None)? {
                                    Some(value) if !value.is_no_result() => return Ok(Some(value)),
                                    _ => {}
                                }
                            }
                            continue;
                        }
                    }
                }
            }
        }
        let entry = &entries[pos];
        pos += 1;
        if !inv.bus.start(entry, &mut flight) {
            continue;
        }
        let out = call_sync::<METRICS>(entry, inv, None);
        match out? {
            Some(value) if !value.is_no_result() => return Ok(Some(value)),
            _ => {}
        }
    }
    Ok(None)
}

/// One `emit` call, in its own task when it does not finish at once; its
/// failure is reported, never returned (§5.6).
pub(crate) async fn emit_call<const METRICS: bool>(
    owned: Arc<OwnedInv>,
    entry: Arc<Entry>,
    flight: CallFlight,
    ticket: Option<Arc<super::emit_queue::EmitTicket>>,
) {
    let _flight = flight;
    let _ticket = ticket;
    let inv = owned.inv();
    if let Err(error) = call_async::<METRICS>(&entry, &inv, None).await {
        report_listener(&owned.emitter, &owned.name, &entry, error);
    }
}

/// [`call_async`] for a synchronous listener, without the future an `emit`
/// would poll to completion at once: one boxing per call was a large part of
/// what a status change to many listeners cost (#980).
pub(crate) fn call_sync_listener<const METRICS: bool>(
    entry: &Entry,
    listener: &dyn crate::events::ErasedSync,
    inv: &Inv<'_>,
) -> Result<Option<Value>, Error> {
    #[cfg(feature = "observability")]
    let sample = if METRICS {
        listener_sample(inv, entry)
    } else {
        None
    };
    let out = catch_unwind(AssertUnwindSafe(|| listener.call(&entry.ctx, inv, None)))
        .unwrap_or_else(|panic| Err(panic_error(panic)));
    #[cfg(feature = "observability")]
    if let Some(sample) = sample {
        sample.finish(outcome_of(out.is_ok()));
    }
    out
}

#[cfg(feature = "observability")]
fn listener_sample<'a>(inv: &'a Inv<'a>, entry: &Entry) -> Option<CallSample<'a>> {
    inv.emitter
        .shared()
        .metrics()
        .map(|metrics| metrics.start_listener(CodeSiteId::from_raw(entry.code_site)))
}

pub(crate) fn report_listener(ctx: &Ctx, name: &str, entry: &Entry, error: Error) {
    let report = ErrorKind::ListenerFailed {
        name: name.to_owned(),
        listener: entry.info.describe(),
        error: error.shared(),
    };
    let sink = ctx.error_sink();
    let _ = catch_unwind(AssertUnwindSafe(|| sink(Arc::new(report))));
}
