//! `serial` dispatch at the observability modes, for the nightly stress job.
//!
//! Run with `cargo bench -p rutis --features observability --bench observability`.
//! This is a reference measurement, not a cross-machine gate.
use std::hint::black_box;
use std::time::Instant;

use rutis::host::observability::InstrumentMode;
use rutis::host::CtxHost;
use rutis::{Ctx, Event};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Ping;

impl Event for Ping {
    const NAME: &'static str = "bench/observability";
    type Value = ();
}

fn iterations() -> usize {
    std::env::var("RUTIS_BENCH_ITERATIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200_000)
}

fn sample(
    runtime: &tokio::runtime::Runtime,
    root: &Ctx,
    listeners: usize,
    iterations: usize,
) -> f64 {
    let mut disposers = Vec::new();
    for _ in 0..listeners {
        disposers.push(
            root.on::<Ping>(|_, _| async { Ok(None) })
                .expect("register a listener"),
        );
    }
    let elapsed = runtime.block_on(async {
        for _ in 0..10_000 {
            root.serial(Ping).await.expect("warmup dispatch");
        }
        let begin = Instant::now();
        for _ in 0..iterations {
            black_box(root.serial(Ping).await.expect("dispatch"));
        }
        begin.elapsed().as_nanos() as f64 / iterations as f64
    });
    drop(disposers);
    elapsed
}

fn main() {
    let iterations = iterations();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build a runtime");
    for mode in [InstrumentMode::Off, InstrumentMode::Metrics] {
        for listeners in [0, 1, 8, 64] {
            let root = Ctx::root_with_instrument_mode(runtime.handle().clone(), mode);
            let ns = sample(&runtime, &root, listeners, iterations);
            runtime.block_on(root.shutdown()).expect("shutdown");
            println!("mode={mode:?} listeners={listeners}: {ns:.1} ns/op");
        }
    }
}
