//! Per-key FIFO emit queue and per-key backlog tracking.
//!
//! Each active event name runs at most one drain worker task that drains
//! queued emits in strict FIFO order without spawning one task per emit.
//! Per-key backlog push, FIFO completion, and single-key summary reads are
//! O(1), out-of-order completion of spawned async listeners is O(log N) in
//! the key's live backlog length, and `EventBus::backlogs()` scans active
//! keys in O(active names) (returning immediately in O(1) when empty).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::inline_future::{ReusableSlot, SlotPoll};
use super::run::{self, filter_any, first_poll, FilterSpec, OwnedInv, Started};
use super::snapshot::EventName;
use super::table::{Body, CallFlight, DispatchFlight, Selected};
use super::{report_filter, EventBus};
#[cfg(feature = "observability")]
use crate::observability::{outcome_of, CodeSiteId, OwnedCallSample};
use crate::BoxFuture;

pub(crate) struct QueuedEmit {
    pub seq: u64,
    pub entries: Selected,
    pub batch: Option<FilterSpec>,
    pub observed: bool,
    pub owned: OwnedInv,
    pub started: Option<tokio::sync::oneshot::Sender<()>>,
}

struct BacklogItem {
    seq: u64,
    accepted: Instant,
    done: bool,
}

#[derive(Default)]
pub(crate) struct KeyQueueInner {
    pending: VecDeque<QueuedEmit>,
    backlog: VecDeque<BacklogItem>,
    backlog_live: usize,
    running: bool,
}

impl KeyQueueInner {
    /// Push a newly accepted emit. Returns `true` if the caller must spawn
    /// the key's drain worker.
    pub(crate) fn push(&mut self, item: QueuedEmit, accepted: Instant) -> bool {
        let seq = item.seq;
        self.pending.push_back(item);
        self.backlog.push_back(BacklogItem {
            seq,
            accepted,
            done: false,
        });
        self.backlog_live += 1;
        if !self.running {
            self.running = true;
            true
        } else {
            false
        }
    }

    /// Mark `seq` finished in O(1) for FIFO completion, O(log N) out of order.
    /// Returns `true` if `seq` was live and transitioned to done.
    pub(crate) fn complete_seq(&mut self, seq: u64) -> bool {
        if let Some(front) = self.backlog.front() {
            if front.seq == seq && !front.done {
                self.backlog.pop_front();
                self.backlog_live -= 1;
                while self.backlog.front().is_some_and(|item| item.done) {
                    self.backlog.pop_front();
                }
                shrink_deque_if_sparse(&mut self.backlog);
                return true;
            }
        }
        if let Ok(idx) = self.backlog.binary_search_by_key(&seq, |item| item.seq) {
            if !self.backlog[idx].done {
                self.backlog[idx].done = true;
                self.backlog_live -= 1;
                while self.backlog.front().is_some_and(|item| item.done) {
                    self.backlog.pop_front();
                }
                shrink_deque_if_sparse(&mut self.backlog);
                return true;
            }
        }
        false
    }

    /// O(1) oldest live emit timestamp and live pending count.
    pub(crate) fn backlog_summary(&self) -> Option<(usize, Instant)> {
        if self.backlog_live == 0 {
            return None;
        }
        let front = self.backlog.front()?;
        debug_assert!(!front.done);
        Some((self.backlog_live, front.accepted))
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.backlog_live == 0 && !self.running
    }
}

fn shrink_deque_if_sparse<T>(deque: &mut VecDeque<T>) {
    if deque.capacity() > 64 && deque.len() * 4 < deque.capacity() {
        deque.shrink_to_fit();
    }
}

pub(crate) struct KeyQueue {
    pub(crate) inner: Mutex<KeyQueueInner>,
}

impl KeyQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(KeyQueueInner::default()),
        })
    }
}

/// Holds an emit in its name's backlog until every spawned async call finishes.
pub(crate) struct EmitTicket {
    bus: EventBus,
    name: EventName,
    queue: Arc<KeyQueue>,
    seq: u64,
}

impl Drop for EmitTicket {
    fn drop(&mut self) {
        let maybe_retire = {
            let mut inner = self.queue.inner.lock().unwrap();
            if inner.complete_seq(self.seq) {
                self.bus
                    .core
                    .active_backlogs
                    .fetch_sub(1, Ordering::Release);
            }
            inner.is_idle()
        };
        if maybe_retire {
            retire_if_idle(&self.bus, &self.name, &self.queue);
        }
    }
}

fn retire_locked(
    state: &mut super::BusState,
    name: &EventName,
    queue: &Arc<KeyQueue>,
    inner: &KeyQueueInner,
) {
    if inner.is_idle()
        && state
            .queues
            .get(name.as_str())
            .is_some_and(|existing| Arc::ptr_eq(existing, queue))
    {
        state.queues.remove(name.as_str());
        if state.queues.capacity() > 64 && state.queues.len() * 4 < state.queues.capacity() {
            state.queues.shrink_to_fit();
        }
    }
}

fn retire_if_idle(bus: &EventBus, name: &EventName, queue: &Arc<KeyQueue>) {
    let mut state = bus.core.state.lock().unwrap();
    let inner = queue.inner.lock().unwrap();
    retire_locked(&mut state, name, queue, &inner);
}

struct WorkerGuard {
    bus: EventBus,
    name: EventName,
    queue: Arc<KeyQueue>,
    local_batch: VecDeque<QueuedEmit>,
    current_seq: Option<u64>,
    completed_seqs: Vec<u64>,
    active: bool,
}

impl WorkerGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Dropped without normal completion (e.g. runtime shut down before or
        // during polling): clear every unstarted emit and its backlog entry.
        // Lock order everywhere is `state -> queue`.
        let mut dropped = Vec::new();
        {
            let mut state = self.bus.core.state.lock().unwrap();
            let mut inner = self.queue.inner.lock().unwrap();
            let mut cleared = 0usize;
            for seq in self.completed_seqs.drain(..) {
                if inner.complete_seq(seq) {
                    cleared += 1;
                }
            }
            if let Some(seq) = self.current_seq.take() {
                if inner.complete_seq(seq) {
                    cleared += 1;
                }
            }
            while let Some(item) = self.local_batch.pop_front() {
                if inner.complete_seq(item.seq) {
                    cleared += 1;
                }
                dropped.push(item);
            }
            while let Some(item) = inner.pending.pop_front() {
                if inner.complete_seq(item.seq) {
                    cleared += 1;
                }
                dropped.push(item);
            }
            inner.running = false;
            if cleared > 0 {
                self.bus
                    .core
                    .active_backlogs
                    .fetch_sub(cleared, Ordering::Release);
            }
            retire_locked(&mut state, &self.name, &self.queue, &inner);
        }
        drop(dropped);
    }
}

fn flush_completed(bus: &EventBus, queue: &KeyQueue, completed: &mut Vec<u64>) {
    if completed.is_empty() {
        return;
    }
    let mut inner = queue.inner.lock().unwrap();
    let mut count = 0usize;
    for seq in completed.drain(..) {
        if inner.complete_seq(seq) {
            count += 1;
        }
    }
    drop(inner);
    if count > 0 {
        bus.core.active_backlogs.fetch_sub(count, Ordering::Release);
    }
}

pub(crate) fn spawn_worker(
    bus: EventBus,
    name: EventName,
    queue: Arc<KeyQueue>,
    handle: tokio::runtime::Handle,
) {
    let mut guard = WorkerGuard {
        bus,
        name,
        queue,
        local_batch: VecDeque::new(),
        current_seq: None,
        completed_seqs: Vec::with_capacity(64),
        active: true,
    };
    let spawn_handle = handle.clone();
    crate::sync::spawn(&handle, async move {
        let mut slot = ReusableSlot::new();
        loop {
            if guard.local_batch.is_empty() {
                let has_more = {
                    let mut inner = guard.queue.inner.lock().unwrap();
                    if !guard.completed_seqs.is_empty() {
                        let mut count = 0usize;
                        for seq in guard.completed_seqs.drain(..) {
                            if inner.complete_seq(seq) {
                                count += 1;
                            }
                        }
                        if count > 0 {
                            guard
                                .bus
                                .core
                                .active_backlogs
                                .fetch_sub(count, Ordering::Release);
                        }
                    }
                    if !inner.pending.is_empty() {
                        std::mem::swap(&mut guard.local_batch, &mut inner.pending);
                        true
                    } else {
                        false
                    }
                };
                if !has_more {
                    // Check for idle retirement under strict `state -> queue` order.
                    let mut state = guard.bus.core.state.lock().unwrap();
                    let mut inner = guard.queue.inner.lock().unwrap();
                    if !inner.pending.is_empty() {
                        std::mem::swap(&mut guard.local_batch, &mut inner.pending);
                        drop(inner);
                        drop(state);
                        continue;
                    }
                    inner.running = false;
                    retire_locked(&mut state, &guard.name, &guard.queue, &inner);
                    drop(inner);
                    drop(state);
                    guard.disarm();
                    return;
                }
            }

            let item = guard.local_batch.pop_front().expect("checked non-empty");
            let seq = item.seq;
            guard.current_seq = Some(seq);
            let mut started = item.started;
            let observed = item.observed;
            let owned = item.owned;

            let entries = if item.batch.is_some() {
                match filter_any(&owned.name, item.entries.to_vec(), item.batch).await {
                    Ok(entries) => Selected::from_vec(entries),
                    Err(error) => {
                        report_filter(&owned.emitter, &owned.name, error);
                        guard.current_seq = None;
                        guard.completed_seqs.push(seq);
                        if started.is_some() || guard.completed_seqs.len() >= 64 {
                            flush_completed(&guard.bus, &guard.queue, &mut guard.completed_seqs);
                        }
                        if let Some(tx) = started.take() {
                            let _ = tx.send(());
                        }
                        continue;
                    }
                }
            } else {
                item.entries
            };

            let (before, after) = entries.chains();
            let listeners = before.len() + entries.base().len() + after.len();
            let mut flight = DispatchFlight::new(owned.dispatch, listeners);
            let mut ticket: Option<Arc<EmitTicket>> = None;
            let mut remote_owned: Option<Arc<OwnedInv>> = None;
            let inv = owned.inv();

            for entry in before.iter().chain(entries.base()).chain(after.iter()) {
                match &entry.body {
                    Body::Sync(listener) => {
                        if !owned.bus.start(entry, &mut flight) {
                            continue;
                        }
                        let result = if observed {
                            run::call_sync_listener::<true>(entry, &**listener, &inv)
                        } else {
                            run::call_sync_listener::<false>(entry, &**listener, &inv)
                        };
                        if let Err(error) = result {
                            run::report_listener(&owned.emitter, &owned.name, entry, error);
                        }
                    }
                    Body::Async(listener) => {
                        if !owned.bus.start(entry, &mut flight) {
                            continue;
                        }
                        #[cfg(feature = "observability")]
                        let sample = if observed {
                            owned.emitter.shared().instrument.metrics_arc().map(|m| {
                                OwnedCallSample::start_listener(
                                    m,
                                    CodeSiteId::from_raw(entry.code_site),
                                )
                            })
                        } else {
                            None
                        };
                        let poll_res = std::future::poll_fn(|cx| {
                            std::task::Poll::Ready(
                                listener.start_in_heap(&entry.ctx, &inv, None, cx, &mut slot),
                            )
                        })
                        .await;
                        match poll_res {
                            SlotPoll::Done(result) => {
                                #[cfg(feature = "observability")]
                                if let Some(sample) = sample {
                                    sample.finish(outcome_of(result.is_ok()));
                                }
                                if let Err(error) = result {
                                    run::report_listener(&owned.emitter, &owned.name, entry, error);
                                }
                            }
                            SlotPoll::Pending(rest) => {
                                let call_flight = CallFlight::begin(entry.owner.clone());
                                let held = ticket
                                    .get_or_insert_with(|| {
                                        guard.current_seq = None;
                                        Arc::new(EmitTicket {
                                            bus: guard.bus.clone(),
                                            name: guard.name.clone(),
                                            queue: guard.queue.clone(),
                                            seq,
                                        })
                                    })
                                    .clone();
                                let emitter = owned.emitter.clone();
                                let name = owned.name.clone();
                                let entry = entry.clone();
                                crate::sync::spawn(&spawn_handle, async move {
                                    let _flight = call_flight;
                                    let _ticket = held;
                                    let result = rest.await;
                                    #[cfg(feature = "observability")]
                                    if let Some(sample) = sample {
                                        sample.finish(outcome_of(result.is_ok()));
                                    }
                                    if let Err(error) = result {
                                        run::report_listener(&emitter, &name, &entry, error);
                                    }
                                });
                            }
                        }
                    }
                    Body::Remote(_) => {
                        let Some(call_flight) = owned.bus.start_alone(entry) else {
                            continue;
                        };
                        let shared_owned = remote_owned
                            .get_or_insert_with(|| {
                                Arc::new(OwnedInv {
                                    bus: owned.bus.clone(),
                                    emitter: owned.emitter.clone(),
                                    name: owned.name.clone(),
                                    mode: owned.mode,
                                    payload: owned.payload.clone(),
                                    dispatch: owned.dispatch,
                                    origin: owned.origin,
                                })
                            })
                            .clone();
                        let call: BoxFuture<'_, ()> = if observed {
                            Box::pin(run::emit_call::<true>(
                                shared_owned,
                                entry.clone(),
                                call_flight,
                                None,
                            ))
                        } else {
                            Box::pin(run::emit_call::<false>(
                                shared_owned,
                                entry.clone(),
                                call_flight,
                                None,
                            ))
                        };
                        if let Started::Pending(rest) = first_poll(call).await {
                            let held = ticket
                                .get_or_insert_with(|| {
                                    guard.current_seq = None;
                                    Arc::new(EmitTicket {
                                        bus: guard.bus.clone(),
                                        name: guard.name.clone(),
                                        queue: guard.queue.clone(),
                                        seq,
                                    })
                                })
                                .clone();
                            crate::sync::spawn(&spawn_handle, async move {
                                let _ticket = held;
                                rest.await;
                            });
                        }
                    }
                }
            }
            drop(flight);
            if let Some(held) = ticket {
                drop(held);
            } else {
                guard.current_seq = None;
                guard.completed_seqs.push(seq);
                if started.is_some() || guard.completed_seqs.len() >= 64 {
                    flush_completed(&guard.bus, &guard.queue, &mut guard.completed_seqs);
                }
            }
            if let Some(tx) = started.take() {
                let _ = tx.send(());
            }
        }
    });
}
