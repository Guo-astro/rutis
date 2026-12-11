//! Optional, host-only runtime observability.
//!
//! Compiled only with the `observability` feature. It contains fixed
//! identifiers, a bounded aggregate store, and the host-only snapshot. It does
//! not start a task, open a socket, or write a file.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use crate::instrument::InstrumentMode;

/// What Rutis is doing at an instrumented boundary.
///
/// Values are part of the snapshot vocabulary. Existing values must never be
/// reused for a different operation; add a new value when semantics change.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OperationId {
    EventDispatch = 0x0100,
    ServiceCall = 0x0200,
    FiberLifecycle = 0x0300,
    BridgeRoundtrip = 0x0400,
}

impl OperationId {
    pub(crate) const fn code(self) -> u16 {
        self as u16
    }

    fn from_code(code: u16) -> Option<Self> {
        match code {
            0x0100 => Some(Self::EventDispatch),
            0x0200 => Some(Self::ServiceCall),
            0x0300 => Some(Self::FiberLifecycle),
            0x0400 => Some(Self::BridgeRoundtrip),
            _ => None,
        }
    }
}

/// The phase of an [`OperationId`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Phase {
    Admission = 1,
    Selection = 2,
    QueueWait = 3,
    Listener = 4,
    Lookup = 5,
    Invoke = 6,
    Apply = 7,
    Cleanup = 8,
    Encode = 9,
    Decode = 10,
    Roundtrip = 11,
}

impl Phase {
    pub(crate) const fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Admission),
            2 => Some(Self::Selection),
            3 => Some(Self::QueueWait),
            4 => Some(Self::Listener),
            5 => Some(Self::Lookup),
            6 => Some(Self::Invoke),
            7 => Some(Self::Apply),
            8 => Some(Self::Cleanup),
            9 => Some(Self::Encode),
            10 => Some(Self::Decode),
            11 => Some(Self::Roundtrip),
            _ => None,
        }
    }
}

/// A bounded outcome category. Raw error text is never an outcome.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutcomeCode {
    Ok = 1,
    Error = 2,
    Cancelled = 3,
    Timeout = 4,
    Unknown = 255,
}

impl OutcomeCode {
    const fn index(self) -> usize {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::Cancelled => 2,
            Self::Timeout => 3,
            Self::Unknown => 4,
        }
    }
}

/// An opaque code location used by an internal metric key.
///
/// `0` is reserved for [`CodeSiteId::UNKNOWN`]. The mapping to a package,
/// symbol, file, and line belongs to a controlled build source map and is not
/// carried by a runtime snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct CodeSiteId(u32);

impl CodeSiteId {
    /// The fallback site used when no bounded registration site is available.
    pub const UNKNOWN: Self = Self(0);

    /// Returns the opaque numeric value for host-side source-map lookup.
    pub const fn value(self) -> u32 {
        self.0
    }

    pub(crate) const fn from_raw(value: u32) -> Self {
        Self(value)
    }
}

/// Fixed upper bounds, in nanoseconds, of the latency histogram buckets.
///
/// The last value covers every longer call. A snapshot's `buckets` field has
/// one count per bound, in this order.
pub const LATENCY_BUCKETS_NS: [u64; 9] = [
    100_000,
    500_000,
    1_000_000,
    5_000_000,
    10_000_000,
    50_000_000,
    100_000_000,
    500_000_000,
    u64::MAX,
];

/// Core code sites. They stay stable across builds of this crate; dynamic
/// listener sites are derived from their source location and stay above these.
pub(crate) const SITE_EVENT_ADMISSION: CodeSiteId = CodeSiteId::from_raw(1);
pub(crate) const SITE_EVENT_SELECTION: CodeSiteId = CodeSiteId::from_raw(2);
pub(crate) const SITE_SERVICE_LOOKUP: CodeSiteId = CodeSiteId::from_raw(3);
pub(crate) const SITE_FIBER_APPLY: CodeSiteId = CodeSiteId::from_raw(4);
pub(crate) const SITE_FIBER_CLEANUP: CodeSiteId = CodeSiteId::from_raw(5);
pub(crate) const SITE_REMOTE_LISTENER: u32 = 6;

/// The symbolic name of every core site, in id order. Core sites resolve
/// without a source map: they name framework boundaries, not plugin files.
pub(crate) const CORE_SITES: [(&str, CodeSiteId); 6] = [
    ("event.dispatch.admission", SITE_EVENT_ADMISSION),
    ("event.dispatch.selection", SITE_EVENT_SELECTION),
    ("service.call.lookup", SITE_SERVICE_LOOKUP),
    ("fiber.lifecycle.apply", SITE_FIBER_APPLY),
    ("fiber.lifecycle.cleanup", SITE_FIBER_CLEANUP),
    (
        "event.dispatch.remote_listener",
        CodeSiteId::from_raw(SITE_REMOTE_LISTENER),
    ),
];

/// Dynamic sites set the high bit pattern; the low 28 bits are the source
/// location hash. This keeps them apart from the core sites above and makes
/// the same `Location` produce the same id in every run and every process
/// built from the same source path.
const DYNAMIC_SITE_BASE: u32 = 0x1000_0000;
const DYNAMIC_SITE_MASK: u32 = 0x0fff_ffff;

/// A bounded number of distinct registration sites. After this, new sites use
/// [`CodeSiteId::UNKNOWN`] so a dynamic plugin cannot grow the registry.
const MAX_DYNAMIC_SITES: usize = 256;

type LocationKey = (&'static str, u32, u32);

#[derive(Default)]
struct SiteMap {
    seen: HashMap<LocationKey, u32>,
    ids: HashMap<u32, LocationKey>,
}

impl SiteMap {
    fn intern(&mut self, key: LocationKey, id: u32) -> CodeSiteId {
        if let Some(&id) = self.seen.get(&key) {
            return CodeSiteId::from_raw(id);
        }
        if self.seen.len() >= MAX_DYNAMIC_SITES {
            return CodeSiteId::UNKNOWN;
        }
        if self.ids.contains_key(&id) {
            // Two source locations hash to the same 28 bits: keep the first
            // and report the second as unknown rather than merging counts.
            return CodeSiteId::UNKNOWN;
        }
        self.seen.insert(key, id);
        self.ids.insert(id, key);
        CodeSiteId::from_raw(id)
    }
}

/// The registration sites of this process: cold-path only.
static SITES: OnceLock<Mutex<SiteMap>> = OnceLock::new();

/// The opaque site of a listener registration.
pub(crate) fn site_for(location: &'static std::panic::Location<'static>) -> CodeSiteId {
    let map = SITES.get_or_init(|| Mutex::new(SiteMap::default()));
    let key = (location.file(), location.line(), location.column());
    map.lock().unwrap().intern(key, location_id(location))
}

/// A deterministic 28-bit hash of a source location. FNV-1a over the file
/// path, line, and column; no per-run registration order is involved.
fn location_id(location: &std::panic::Location<'_>) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u32::from(*byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
    };
    feed(location.file().as_bytes());
    feed(&location.line().to_le_bytes());
    feed(&location.column().to_le_bytes());
    DYNAMIC_SITE_BASE | (hash & DYNAMIC_SITE_MASK)
}

// ── aggregate store ─────────────────────────────────────────────

/// A power of two, so probing uses a mask. 512 slots bound one root's distinct
/// `(operation, phase, site)` keys when metrics are enabled.
const SLOT_COUNT: usize = 512;
/// A bounded linear probe. If a key cannot find an empty slot within this
/// distance, the observation is dropped; the table never grows or blocks.
const PROBE_LIMIT: usize = 64;
const MAX_SAMPLES: usize = 64;

struct Slot {
    /// `0` when empty; [`key`] never returns zero.
    key: AtomicU64,
    counts: [AtomicU64; 5],
    latency: [AtomicU64; 9],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            key: AtomicU64::new(0),
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

pub(crate) struct Metrics {
    slots: Box<[Slot]>,
    active_listeners: AtomicU64,
    sampled: bool,
    samples: Mutex<VecDeque<TimingSample>>,
}

impl Metrics {
    fn new(sampled: bool) -> Self {
        Self {
            slots: (0..SLOT_COUNT)
                .map(|_| Slot::default())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            active_listeners: AtomicU64::new(0),
            sampled,
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
        }
    }

    fn slot(&self, operation: OperationId, phase: Phase, site: CodeSiteId) -> Option<&Slot> {
        let key = metric_key(operation, phase, site);
        let mask = self.slots.len() - 1;
        let mut index = (mix(key) as usize) & mask;
        for _ in 0..PROBE_LIMIT {
            let slot = &self.slots[index];
            let current = slot.key.load(Ordering::Acquire);
            if current == key {
                return Some(slot);
            }
            if current == 0 {
                match slot
                    .key
                    .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => return Some(slot),
                    Err(seen) if seen == key => return Some(slot),
                    Err(_) => {}
                }
            }
            index = (index + 1) & mask;
        }
        None
    }

    pub(crate) fn count(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
        outcome: OutcomeCode,
    ) {
        if let Some(slot) = self.slot(operation, phase, site) {
            slot.counts[outcome.index()].fetch_add(1, Ordering::Relaxed);
        }
    }

    fn observe(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
        outcome: OutcomeCode,
        elapsed: Duration,
    ) {
        let Some(slot) = self.slot(operation, phase, site) else {
            return;
        };
        slot.counts[outcome.index()].fetch_add(1, Ordering::Relaxed);
        let ns = elapsed_ns(elapsed);
        slot.latency[bucket(ns)].fetch_add(1, Ordering::Relaxed);
        if self.sampled {
            let sample = TimingSample {
                operation,
                phase,
                code_site: site,
                outcome,
                elapsed_ns: ns,
            };
            // Best-effort: never wait for the sample ring while the call we
            // are timing is still on its way out. A contended write drops the
            // sample instead of distorting the latency it would record.
            if let Ok(mut samples) = self.samples.try_lock() {
                if samples.len() == MAX_SAMPLES {
                    samples.pop_front();
                }
                samples.push_back(sample);
            }
        }
    }

    pub(crate) fn start_listener(&self, site: CodeSiteId) -> CallSample<'_> {
        self.active_listeners.fetch_add(1, Ordering::Relaxed);
        self.start_tracked(OperationId::EventDispatch, Phase::Listener, site, true)
    }

    pub(crate) fn start(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
    ) -> CallSample<'_> {
        self.start_tracked(operation, phase, site, false)
    }

    fn start_tracked(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
        active_listener: bool,
    ) -> CallSample<'_> {
        CallSample {
            metrics: self,
            operation,
            phase,
            site,
            started: Instant::now(),
            active_listener,
        }
    }

    fn snapshot(&self, mode: InstrumentMode) -> ObservabilitySnapshot {
        let mut rows = Vec::new();
        for slot in self.slots.iter() {
            let key = slot.key.load(Ordering::Acquire);
            if key == 0 {
                continue;
            }
            let Some(operation) = OperationId::from_code(((key >> 8) & 0xffff) as u16) else {
                continue;
            };
            let Some(phase) = Phase::from_code((key & 0xff) as u8) else {
                continue;
            };
            let counts: [u64; 5] =
                std::array::from_fn(|index| slot.counts[index].load(Ordering::Relaxed));
            rows.push(MetricRow {
                operation,
                phase,
                code_site: CodeSiteId::from_raw((key >> 24) as u32),
                ok: counts[0],
                error: counts[1],
                cancelled: counts[2],
                timeout: counts[3],
                unknown: counts[4],
                buckets: slot
                    .latency
                    .iter()
                    .map(|count| count.load(Ordering::Relaxed))
                    .collect(),
            });
        }
        rows.sort_by_key(|row| {
            (
                row.operation.code(),
                row.phase.code(),
                row.code_site.value(),
            )
        });
        let samples = if self.sampled {
            self.samples
                .lock()
                .map(|samples| samples.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        ObservabilitySnapshot {
            mode,
            active_listeners: self.active_listeners.load(Ordering::Relaxed),
            rows,
            samples,
        }
    }
}

/// A call being timed. Dropping it without [`finish`](Self::finish) still
/// releases the active-listener gauge, so a cancelled future cannot leak it.
pub(crate) struct CallSample<'a> {
    metrics: &'a Metrics,
    operation: OperationId,
    phase: Phase,
    site: CodeSiteId,
    started: Instant,
    active_listener: bool,
}

impl CallSample<'_> {
    pub(crate) fn finish(self, outcome: OutcomeCode) {
        self.metrics.observe(
            self.operation,
            self.phase,
            self.site,
            outcome,
            self.started.elapsed(),
        );
    }
}

impl Drop for CallSample<'_> {
    fn drop(&mut self) {
        if self.active_listener {
            self.metrics
                .active_listeners
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Owned counterpart of [`CallSample`] for listener futures spawned onto
/// detached tasks (`parallel` / `emit` pending path).
pub(crate) struct OwnedCallSample {
    metrics: Arc<Metrics>,
    operation: OperationId,
    phase: Phase,
    site: CodeSiteId,
    started: Instant,
    active_listener: bool,
}

impl OwnedCallSample {
    pub(crate) fn start_listener(metrics: Arc<Metrics>, site: CodeSiteId) -> Self {
        metrics.active_listeners.fetch_add(1, Ordering::Relaxed);
        Self {
            metrics,
            operation: OperationId::EventDispatch,
            phase: Phase::Listener,
            site,
            started: Instant::now(),
            active_listener: true,
        }
    }

    pub(crate) fn finish(self, outcome: OutcomeCode) {
        self.metrics.observe(
            self.operation,
            self.phase,
            self.site,
            outcome,
            self.started.elapsed(),
        );
    }
}

impl Drop for OwnedCallSample {
    fn drop(&mut self) {
        if self.active_listener {
            self.metrics
                .active_listeners
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn outcome_of(ok: bool) -> OutcomeCode {
    if ok {
        OutcomeCode::Ok
    } else {
        OutcomeCode::Error
    }
}

fn metric_key(operation: OperationId, phase: Phase, site: CodeSiteId) -> u64 {
    ((site.value() as u64) << 24) | ((operation.code() as u64) << 8) | phase.code() as u64
}

fn mix(key: u64) -> u64 {
    key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32
}

fn elapsed_ns(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

fn bucket(ns: u64) -> usize {
    LATENCY_BUCKETS_NS
        .iter()
        .position(|&bound| ns <= bound)
        .unwrap_or(LATENCY_BUCKETS_NS.len() - 1)
}

/// How one root collects, and the store it writes to.
pub(crate) struct Instrumentation {
    mode: InstrumentMode,
    metrics: Option<Arc<Metrics>>,
    /// Source file paths are retained only after the host explicitly asks for
    /// the source map. Metrics alone keep opaque ids.
    source_map: AtomicBool,
}

impl Instrumentation {
    pub(crate) fn new(mode: InstrumentMode) -> Self {
        let metrics = (mode != InstrumentMode::Off)
            .then(|| Arc::new(Metrics::new(mode == InstrumentMode::Sampled)));
        Self {
            mode,
            metrics,
            source_map: AtomicBool::new(false),
        }
    }

    pub(crate) fn enable_source_map(&self) {
        self.source_map.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn source_map_enabled(&self) -> bool {
        self.source_map.load(Ordering::Acquire)
    }

    pub(crate) fn mode(&self) -> InstrumentMode {
        self.mode
    }

    #[inline]
    pub(crate) fn metrics(&self) -> Option<&Metrics> {
        self.metrics.as_deref()
    }

    #[inline]
    pub(crate) fn metrics_arc(&self) -> Option<Arc<Metrics>> {
        self.metrics.clone()
    }

    pub(crate) fn snapshot(&self) -> ObservabilitySnapshot {
        match self.metrics.as_deref() {
            Some(metrics) => metrics.snapshot(self.mode),
            None => ObservabilitySnapshot {
                mode: self.mode,
                active_listeners: 0,
                rows: Vec::new(),
                samples: Vec::new(),
            },
        }
    }
}

// ── host-only snapshot ──────────────────────────────────────────

/// A bounded, best-effort snapshot of one root's observability store.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservabilitySnapshot {
    /// The mode the root was created with.
    pub mode: InstrumentMode,
    /// Listener calls running at the moment the snapshot was read.
    pub active_listeners: u64,
    /// Aggregate rows, sorted by operation, phase, and opaque site.
    pub rows: Vec<MetricRow>,
    /// The fixed-capacity sample ring, empty unless the mode is `Sampled`.
    pub samples: Vec<TimingSample>,
}

/// One aggregate key and its counters.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetricRow {
    pub operation: OperationId,
    pub phase: Phase,
    /// Opaque; interpreted only with a controlled build source map.
    pub code_site: CodeSiteId,
    pub ok: u64,
    pub error: u64,
    pub cancelled: u64,
    pub timeout: u64,
    pub unknown: u64,
    /// One count per [`LATENCY_BUCKETS_NS`] bound, in that order.
    pub buckets: Vec<u64>,
}

/// One internal timing sample, never containing business data.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimingSample {
    pub operation: OperationId,
    pub phase: Phase,
    pub code_site: CodeSiteId,
    pub outcome: OutcomeCode,
    pub elapsed_ns: u64,
}

/// The source location behind one dynamic [`CodeSiteId`].
///
/// This is the source-map side of the feature: it is host-only and belongs in
/// a controlled build or operations environment. Do not send it to product
/// users, plugin APIs, or cross-process messages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SiteRecord {
    pub code_site: CodeSiteId,
    /// The framework boundary for a core site, or `event.dispatch.listener`
    /// for a dynamic registration site.
    pub name: &'static str,
    /// The source file for a dynamic site; `None` for a core site.
    pub file: Option<&'static str>,
    pub line: u32,
    pub column: u32,
}

/// Every core site, then the dynamic registration sites this process has
/// seen, sorted by id.
pub(crate) fn sites() -> Vec<SiteRecord> {
    let mut sites: Vec<SiteRecord> = CORE_SITES
        .iter()
        .map(|(name, code_site)| SiteRecord {
            code_site: *code_site,
            name,
            file: None,
            line: 0,
            column: 0,
        })
        .collect();
    let map = SITES.get_or_init(|| Mutex::new(SiteMap::default()));
    sites.extend(
        map.lock()
            .unwrap()
            .seen
            .iter()
            .map(|(&(file, line, column), &id)| SiteRecord {
                code_site: CodeSiteId::from_raw(id),
                name: "event.dispatch.listener",
                file: Some(file),
                line,
                column,
            }),
    );
    sites.sort_by_key(|site| site.code_site.value());
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn id_here() -> u32 {
        location_id(std::panic::Location::caller())
    }

    #[test]
    fn sites_are_bounded_and_collisions_become_unknown() {
        let mut map = SiteMap::default();
        let first = map.intern(("a.rs", 1, 1), DYNAMIC_SITE_BASE | 1);
        assert_eq!(first.value(), DYNAMIC_SITE_BASE | 1);
        assert_eq!(map.intern(("a.rs", 1, 1), DYNAMIC_SITE_BASE | 1), first);
        assert_eq!(
            map.intern(("b.rs", 2, 2), DYNAMIC_SITE_BASE | 1),
            CodeSiteId::UNKNOWN
        );
        for index in 1..MAX_DYNAMIC_SITES as u32 {
            assert_ne!(
                map.intern(("cap.rs", index, 0), DYNAMIC_SITE_BASE | (index + 1)),
                CodeSiteId::UNKNOWN
            );
        }
        assert_eq!(
            map.intern(("cap.rs", 999, 0), DYNAMIC_SITE_BASE | 0xffff),
            CodeSiteId::UNKNOWN
        );
    }

    #[test]
    fn the_aggregate_table_is_bounded() {
        let metrics = Metrics::new(false);
        for site in 1..=600u32 {
            metrics.observe(
                OperationId::EventDispatch,
                Phase::Listener,
                CodeSiteId::from_raw(site),
                OutcomeCode::Ok,
                Duration::from_nanos(1),
            );
        }
        let snapshot = metrics.snapshot(InstrumentMode::Metrics);
        assert!(snapshot.rows.len() <= SLOT_COUNT);
        assert!(!snapshot.rows.is_empty());
        assert!(snapshot.rows.iter().map(|row| row.ok).sum::<u64>() <= 600);
    }

    #[test]
    fn site_ids_are_deterministic_and_location_based() {
        let mut same_line = Vec::new();
        for _ in 0..2 {
            same_line.push(id_here());
        }
        assert_eq!(same_line[0], same_line[1]);
        assert_eq!(same_line[0] & 0xf000_0000, DYNAMIC_SITE_BASE);

        let first = id_here();
        let second = id_here();
        assert_ne!(first, second, "different lines need different sites");
    }

    #[test]
    fn keys_round_trip_through_the_snapshot() {
        let metrics = Metrics::new(false);
        let site = CodeSiteId::from_raw(64);
        metrics.observe(
            OperationId::EventDispatch,
            Phase::Listener,
            site,
            OutcomeCode::Ok,
            Duration::from_micros(250),
        );
        let snapshot = metrics.snapshot(InstrumentMode::Metrics);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].operation, OperationId::EventDispatch);
        assert_eq!(snapshot.rows[0].phase, Phase::Listener);
        assert_eq!(snapshot.rows[0].code_site, site);
        assert_eq!(snapshot.rows[0].ok, 1);
        assert_eq!(snapshot.rows[0].buckets.iter().sum::<u64>(), 1);
    }

    #[test]
    fn off_keeps_no_store() {
        let instrumentation = Instrumentation::new(InstrumentMode::Off);
        assert!(instrumentation.metrics().is_none());
        let snapshot = instrumentation.snapshot();
        assert!(snapshot.rows.is_empty());
        assert!(snapshot.samples.is_empty());
    }

    #[test]
    fn sampled_keeps_a_bounded_ring() {
        let metrics = Metrics::new(true);
        for index in 0..(MAX_SAMPLES + 10) {
            metrics.observe(
                OperationId::ServiceCall,
                Phase::Lookup,
                CodeSiteId::from_raw(64),
                OutcomeCode::Error,
                Duration::from_nanos(index as u64),
            );
        }
        let snapshot = metrics.snapshot(InstrumentMode::Sampled);
        assert_eq!(snapshot.samples.len(), MAX_SAMPLES);
        assert_eq!(snapshot.rows[0].error, (MAX_SAMPLES + 10) as u64);
    }

    #[test]
    fn bucket_bounds_are_ordered_and_end_at_infinity() {
        assert!(LATENCY_BUCKETS_NS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(LATENCY_BUCKETS_NS.last(), Some(&u64::MAX));
    }
}
