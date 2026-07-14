//! Criterion benchmarks for the header-only scan passes.
//!
//! These measure how fast a dump can be *walked* — headers parsed, payloads
//! skipped — as opposed to indexed. The gap between these numbers and
//! `first_pass` is the cost of decoding, not of traversal.
//!
//! - `scan_toplevel` — record header + `skip_record`, `O(record count)`.
//! - `scan_subrecords` — descends into every heap segment via
//!   [`HeapSubRecordIter`](hprof_parser::HeapSubRecordIter).
//!
//! Requires `HPROF_BENCH_FILE`. All benchmarks are skipped when unset.
//!
//! Criterion replays each pass many times over an in-RAM copy, so this target
//! is only meaningful for dumps that fit in RAM. For larger ones use
//! `cargo run --release --example scan_speed`, which mmaps and runs one pass.

mod common;

use criterion::{Criterion, criterion_group, criterion_main};

use common::{count_sub_records, load_bench_file, scan_top_level};

fn bench_scan_toplevel(c: &mut Criterion) {
    let Some(dump) = load_bench_file() else {
        return;
    };
    let records = dump.records();
    c.bench_function("scan_toplevel", |b| {
        b.iter(|| scan_top_level(records, dump.id_size));
    });
}

fn bench_scan_subrecords(c: &mut Criterion) {
    let Some(dump) = load_bench_file() else {
        return;
    };
    let records = dump.records();
    let ranges = scan_top_level(records, dump.id_size).heap_ranges;
    c.bench_function("scan_subrecords", |b| {
        b.iter(|| count_sub_records(records, &ranges, dump.id_size));
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(std::time::Duration::from_secs(10));
    targets = bench_scan_toplevel, bench_scan_subrecords
}
criterion_main!(benches);
