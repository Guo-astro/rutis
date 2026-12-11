# Observability

A Rust host and `rutis-host` can collect in-process observations: which Rutis boundary is slow and how often it fails. Plugin authors do not change their code.

## Enabling it

### Rust hosts

```toml
rutis = { version = "0.25", features = ["observability"] }
```

Choose the mode when creating the root:

```rust
use rutis::host::observability::InstrumentMode;
use rutis::host::CtxHost;

let root = Ctx::root_with_instrument_mode(handle, InstrumentMode::Metrics);
```

To resolve dynamic sites back to source locations, opt into the source map explicitly:

```rust
root.enable_source_map();
```

### rutis-host

`rutis-host` compiles the observability code by default, but the default `mode` is `off`. Add this to `rutis.json`:

```json
{
  "observability": {
    "mode": "metrics",
    "source_map": false
  }
}
```

| mode | Meaning |
| --- | --- |
| `off` | nothing collected; the default |
| `metrics` | fixed counters, active listeners, fixed-bucket latency |
| `sampled` | `metrics` plus at most 64 internal timing samples |

`source_map` belongs in a controlled environment: only then does a listener registration keep its file, line, and column; otherwise a dynamic site is `unknown`.

Changing `mode` needs a `rutis-host` restart; a running root does not switch modes.

## What is recorded

Only fixed boundaries and fixed enums. No payloads, arguments, results, user identifiers, dynamic event names, raw errors, or source paths.

| operation | phase | Meaning |
| --- | --- | --- |
| `EventDispatch` | `Admission` | a non-empty `emit` was admitted (count only) |
| `EventDispatch` | `Selection` | a non-empty dispatch selected at least one `live()` listener (count only) |
| `EventDispatch` | `Listener` | listener execution, errors and latency |
| `ServiceCall` | `Lookup` | service lookup |
| `FiberLifecycle` | `Apply` | plugin apply |
| `FiberLifecycle` | `Cleanup` | plugin cleanup |

The first version has no `QueueWait`, `ServiceCall/Invoke`, or `BridgeRoundtrip`.

## Fields

`observability_snapshot()` returns:

| Field | Meaning |
| --- | --- |
| `mode` | the root's fixed mode |
| `active_listeners` | listener calls running now |
| `rows` | one aggregate row per `(operation, phase, code_site)` |
| `samples` | internal timing samples under `sampled`, at most 64 |

`MetricRow`:

| Field | Meaning |
| --- | --- |
| `operation` / `phase` | fixed enums |
| `code_site` | opaque site id |
| `ok` / `error` / `cancelled` / `timeout` / `unknown` | outcome counts for this row |
| `buckets` | fixed latency buckets, same length as `LATENCY_BUCKETS_NS` |

Latency bucket upper bounds (nanoseconds):

```text
100µs, 500µs, 1ms, 5ms, 10ms, 50ms, 100ms, 500ms, +∞
```

`SiteRecord`:

| Field | Meaning |
| --- | --- |
| `code_site` | site id |
| `name` | a core site's symbolic name, or `event.dispatch.listener` for a dynamic site |
| `file` | source file for a dynamic site; `None` for a core site |
| `line` / `column` | source position for a dynamic site; 0 for a core site |

Core site names: `event.dispatch.admission`, `event.dispatch.selection`, `service.call.lookup`, `fiber.lifecycle.apply`, `fiber.lifecycle.cleanup`, `event.dispatch.remote_listener`.

## Reading it

Rust hosts:

```rust
let snapshot = root.observability_snapshot();
let sites = root.observability_sites();
```

`rutis-host` library users: `Host::observability_snapshot()` and `Host::observability_sites()`. A running `rutis-host status` adds an `observability:` section when the mode is not `off`.

### Error rate

For one row:

```text
total = ok + error + cancelled + timeout + unknown
error_rate = (error + cancelled + timeout + unknown) / total
```

`Admission` and `Selection` have counts but no latency buckets.

### Latency

`buckets` are counts at fixed upper bounds, not exact percentiles. Approximate p95:

```text
find the first bucket where the cumulative buckets[0..=i] >= total * 0.95
p95 ≈ LATENCY_BUCKETS_NS[i]
```

`slow>=100ms` is the sum of buckets from the seventh one onward (100ms, 500ms, +∞).

### Investigation order

1. Check `EventDispatch/Listener` `error` and `slow>=100ms`.
2. Check `ServiceCall/Lookup` `error` for missing services or type mismatches.
3. Check `FiberLifecycle/Apply` and `Cleanup` for plugin start/unload failures.
4. A non-falling `active_listeners` means a listener is stuck.
5. To locate a listener, enable `source_map` and map its dynamic site with `observability_sites()`.

## Limits

- A snapshot is best-effort, not an atomic transaction; concurrent changes may come from different moments.
- Counts start at root creation/restart and do not accumulate across restarts.
- No cross-process observation; a plugin process has no observability API.
- No payloads, arguments, results, user identifiers, dynamic names, or raw errors.
- No Prometheus, OpenTelemetry, tracing, tokio-console, or metrics endpoint.
- `metrics` allocates a fixed aggregate table per root; `off` allocates none.
