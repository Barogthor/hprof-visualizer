//! Measures how fast a dump can be walked header-only: parse each record
//! header, skip the payload, optionally descend into the heap segments.
//!
//! Unlike `benches/scan_speed.rs`, this runs **one** pass over an mmapped file,
//! so it works on dumps larger than RAM — where criterion's replay would not.
//!
//! ```text
//! cargo run --release --example scan_speed -- [--advise] <dump>...
//! ```
//!
//! `--advise` applies `madvise(MADV_SEQUENTIAL)` to the mapping. On a dump
//! larger than RAM this matters enormously: skipping payloads defeats the
//! kernel's sequential-access detection, readahead switches off, and every
//! header turns into a near-random page fault.

use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use memmap2::Advice;

use hprof_parser::{open_readonly, parse_header};

#[path = "../benches/common/mod.rs"]
mod common;

use common::{count_sub_records, scan_top_level};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let advise = args.iter().any(|a| a == "--advise");
    let paths: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    if paths.is_empty() {
        eprintln!("usage: scan_speed [--advise] <dump.hprof>...");
        std::process::exit(2);
    }
    for path in paths {
        scan(Path::new(path), advise);
    }
}

/// Scans one dump and prints its record counts and per-pass timings.
fn scan(path: &Path, advise: bool) {
    let map = match open_readonly(path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return;
        }
    };
    if advise {
        map.advise(Advice::Sequential).expect("madvise failed");
    }
    let header = parse_header(&map).expect("invalid hprof header");
    let records = &map[header.records_start..];
    let total = map.len() as u64;

    println!(
        "\n{}\n  {} MB, id_size={}{}",
        path.display(),
        total / 1_000_000,
        header.id_size.as_usize(),
        if advise { ", madvise=SEQUENTIAL" } else { "" }
    );

    let start = Instant::now();
    let top = scan_top_level(records, header.id_size);
    let top_elapsed = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let subs = black_box(count_sub_records(records, &top.heap_ranges, header.id_size));
    let sub_elapsed = start.elapsed().as_secs_f64();

    println!(
        "  {} top-level records, {} heap segments ({} MB), {subs} sub-records",
        top.records,
        top.heap_ranges.len(),
        top.heap_bytes / 1_000_000,
    );
    report("toplevel", top_elapsed, total, top.records);
    report("subrecords", sub_elapsed, total, subs);
}

/// Prints one pass: wall time, throughput against the whole file, and the
/// per-record rate.
fn report(label: &str, seconds: f64, bytes: u64, records: u64) {
    let gbs = bytes as f64 / seconds / 1e9;
    let rate = records as f64 / seconds / 1e6;
    println!("  {label:<12} {seconds:>8.3} s  {gbs:>7.2} GB/s  {rate:>7.1} M records/s");
}
