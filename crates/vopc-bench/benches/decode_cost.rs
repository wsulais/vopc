// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Deterministic CPU cost, via gungraun/callgrind.
//!
//! This exists to answer one honesty constraint that wall-clock benchmarking cannot:
//!
//! > Report LAZ decode cost separately from IO. A win that is really "LAZ is slow to
//! > decompress" is a true result but a different claim than "the layout is better".
//!
//! Callgrind counts instructions and cache events under emulation. It sees no IO at all,
//! which here is a feature — whatever it reports is decode and query work, with the ZFS
//! ARC and the page cache entirely out of the picture. It is also deterministic, so a
//! regression is a number that changed rather than a distribution that shifted, and it
//! stays comparable across machines and CI.
//!
//! Run with `cargo bench --features callgrind --bench decode_cost`. Requires valgrind.

use std::hint::black_box;

use gungraun::prelude::*;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::arm::Arm as _;
use vopc_bench::arms::laz::LazArm;
use vopc_bench::default_window;
use vopc_bench::measure::Inputs;

/// Full decode of every point record, all fields.
///
/// The upper bound on what a record-oriented format must do for any query, and the
/// number that tells us how much of a column-projection win is really decode avoidance.
#[library_benchmark]
fn laz_full_scan() -> u64 {
    let inputs = Inputs::discover().expect("benchmark tile must be present");
    let arm = LazArm;
    let artifact = arm
        .build(&inputs.tile, std::path::Path::new("."))
        .expect("arm 0 builds from the source directly");
    let results = arm
        .query(black_box(&artifact), black_box(default_window()), u8::MAX)
        .expect("query");
    black_box(results.full_scan)
}

/// A window query, which a columnar arm can prune and LAZ cannot.
///
/// Against `laz_full_scan` this shows how little a record-oriented format saves by being
/// asked for less: it must still decode every record to find out which ones qualify.
#[library_benchmark]
fn laz_window_query() -> u64 {
    let inputs = Inputs::discover().expect("benchmark tile must be present");
    let arm = LazArm;
    let artifact = arm
        .build(&inputs.tile, std::path::Path::new("."))
        .expect("arm 0 builds from the source directly");
    let results = arm
        .query(black_box(&artifact), black_box(default_window()), DEFAULT_LEVEL)
        .expect("query");
    black_box(results.window_lod)
}

library_benchmark_group!(
    name = decode;
    benchmarks = laz_full_scan, laz_window_query
);

main!(library_benchmark_groups = decode);
