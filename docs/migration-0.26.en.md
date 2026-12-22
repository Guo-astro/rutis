# Migrating to 0.26

[中文](migration-0.26.md)

0.26 was released on 2026-12-23; this guide records only the differences from 0.25.2. 0.26 removes and renames no plugin-visible API; session protocol 5 and `rutis.json` `format` 1 are unchanged; the only required change is Rust 1.98 as the minimum version. Everything added is additive or opt-in.

## What to change

### Minimum Rust 1.98 (#1500)

- Writing plugins in Rust, embedding in Rust, or building this repository from source: raise `rustc` to 1.98 or later (the repository's `Cargo.toml` sets `rust-version = "1.98"`); development and CI pin 1.100.1 (#1498).
- Other languages' runtimes, SDKs and `rutis-host` users need no code change.

### Everything else needs no code change

- Opt-in observability (#1479, #1492, #1497): off by default. `rutis.json` gains an optional `observability` field (`{"mode": "off|metrics|sampled", "source_map": false}`); absent, behavior matches 0.25.2. Rust hosts enable it explicitly with `rutis`'s `observability` feature and `Ctx::root_with_instrument_mode` and the rest. See [Observability](guide/observability.en.md).
- `rutis-ops` / `rutis-ffi` and the embedded Host SDKs (#1507–#1510): new workspace crates and in-process `Host` / `NativeChannel` for Python / Node / Bun / Go / Swift 6 / Kotlin. They use `librutis_ffi` built from this repository (`cargo build --release -p rutis-ffi`); `rutis-ffi` and `rutis-ops` are not published to crates.io in this release. See [C ABI and shared-memory channel](guide/c-abi-and-shm.en.md), [Embedding a rutis Host in Python, Bun, and Node](guide/embedded-host-js-py.en.md), and [Embedding a rutis Host in Go, Swift 6, and Kotlin](guide/embedded-host-native.en.md).
- Performance work (#1501–#1506): internal optimizations in event dispatch, the registry, fibers and the bridge wire path; public API, session protocol and configuration are unchanged.

## What developers see

| Role | What they see |
| --- | --- |
| Rust plugin authors / Rust embedders | The only required change is `rustc` 1.98; write the dependency range `rutis = "0.26"` (`>=0.26.0, <0.27.0`). The optional `observability` feature is off by default |
| Other-language plugin authors | No change; plugin API 3 and session protocol 5 are unchanged |
| `rutis-host` users | Without `observability`, `rutis.json`, commands and output match 0.25.2; with it, `status` gains an `observability:` section, and an unknown `mode` fails before start with `observability.mode: expected "off", "metrics" or "sampled", got "<value>"` |
| App developers (Python / Node / Bun / Go / Swift / Kotlin) | A new in-process Host and `NativeChannel` API; build `librutis_ffi` first; existing runtime code is unchanged |
| Host maintainers | `rutis-host` commands and `rutis.json` stay compatible; `format` remains 1 |
