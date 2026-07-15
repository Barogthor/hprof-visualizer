//! Criterion benchmarks for the first-pass indexer.
//!
//! Requires `HPROF_BENCH_FILE` env var pointing to a real
//! `.hprof` file. All benchmarks are skipped when unset.
//!
//! Per-phase granularity (string parsing, heap extraction,
//! segment filter build) is measured via tracing-chrome
//! spans in Perfetto UI — not separate criterion groups.
//! See Story 8.0 Dev Notes for rationale.
//!
//! For the cost of *walking* the same dump without decoding
//! it, see `benches/scan_speed.rs`.

mod common;

use criterion::{Criterion, criterion_group, criterion_main};
use hprof_api::{MemoryBudget, NullProgressObserver, ProgressNotifier};
use hprof_parser::ThreadFieldSpec;
use hprof_parser::indexer::first_pass::run_first_pass;

use common::load_bench_file;

fn bench_first_pass_total(c: &mut Criterion) {
    let Some(dump) = load_bench_file() else {
        return;
    };
    let records = dump.records();
    c.bench_function("first_pass_total", |b| {
        b.iter(|| {
            let mut obs = NullProgressObserver;
            let mut notifier = ProgressNotifier::new(&mut obs);
            run_first_pass(
                records,
                dump.id_size,
                0,
                &mut notifier,
                MemoryBudget::Unlimited,
                &ThreadFieldSpec::default(),
            );
        });
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(std::time::Duration::from_secs(10));
    targets = bench_first_pass_total
}
criterion_main!(benches);
