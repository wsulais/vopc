// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Deterministic CPU cost, via gungraun/callgrind.
//!
//! This exists to answer one honesty constraint that wall-clock benchmarking cannot:
//!
//! > Report decode cost separately from IO. A win that is really "LAZ is slow to
//! > decompress" is a true result but a different claim than "the layout is better".
//!
//! Callgrind counts instructions and cache events under emulation. It sees no IO at all,
//! which here is a feature — whatever it reports is decode and query work, with the ZFS
//! ARC and the page cache entirely out of the picture. It is also deterministic, so a
//! regression is a number that changed rather than a distribution that shifted, and it
//! stays comparable across machines and CI.
//!
//! Emulation is roughly fifty times slower than native, so every benchmark here builds its
//! artifact in a setup function that callgrind does not count. Only the query is measured.
//!
//! Run with `cargo bench --features callgrind --bench decode_cost`. Requires valgrind.
//!
//! ## The environment is cleared, and that will silently mislead you
//!
//! gungraun runs each benchmark in a sanitised environment so that a run is reproducible.
//! That is right, and it means the variables this harness is steered by — `VOPC_BENCH_TILE`
//! above all — do not reach the benchmark unless they are named. Without the passthrough
//! below, a run pointed at a 17.6 M-point tile silently measures the 5.6 M-point default
//! and reports plausible numbers for the wrong input. This was caught only because two
//! tiles produced instruction counts sixteen apart.

use std::hint::black_box;

use gungraun::LibraryBenchmarkConfig;
use gungraun::library_benchmark;
use gungraun::library_benchmark_group;
use gungraun::main;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arm::Artifact;
use vopc_bench::arm::QueryCase;
use vopc_bench::arm::Window;
use vopc_bench::arms::laz::LazArm;
use vopc_bench::arms::parquet::ParquetArm;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::arms::vortex::VortexArm;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;

/// Where artifacts live for the duration of a callgrind run.
///
/// A `TempDir` would be dropped between setup and benchmark, taking the file with it, so
/// the directory is deliberately left behind and named for what put it there.
fn out_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("vopc-bench-callgrind");
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// Build one arm's artifact and the window to query it with.
///
/// Called from `#[library_benchmark(setup = ...)]`, so none of this is counted: the
/// instruction counts below are the query and nothing else.
fn artifact_for(arm: &dyn Arm) -> (Artifact, Window) {
    let inputs = Inputs::discover().expect("benchmark tile must be present");
    // `VOPC_BENCH_TILE` takes a list for the Criterion matrix, but a gungraun benchmark id
    // is fixed at compile time and cannot carry the tile. Rather than measure the first of
    // several and file it under a name that does not say which, refuse.
    assert!(
        inputs.tiles.len() == 1,
        "decode_cost measures one tile at a time — VOPC_BENCH_TILE named {}: {}. \
         Run it once per tile; the benchmark id cannot record which was used.",
        inputs.tiles.len(),
        inputs
            .tiles
            .iter()
            .map(|t| t.label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let window = centred_window(
        inputs.source_bounds().expect("source bounds"),
        DEFAULT_WINDOW_FRACTION,
    );
    let artifact = arm
        .build(&inputs.tile, &out_dir())
        .expect("arm must build before it can be measured");
    (artifact, window)
}

fn setup_laz() -> (Artifact, Window) {
    artifact_for(&LazArm)
}
fn setup_parquet() -> (Artifact, Window) {
    artifact_for(&ParquetArm)
}
fn setup_vortex() -> (Artifact, Window) {
    artifact_for(&VortexArm::chunked())
}
fn setup_vopc() -> (Artifact, Window) {
    artifact_for(&VopcArm::default())
}
fn setup_vopc_int() -> (Artifact, Window) {
    artifact_for(&VopcArm::with_scaled_coords())
}
fn setup_vopc_hilbert() -> (Artifact, Window) {
    artifact_for(&VopcArm::with_hilbert())
}

// Full decode of every point record, all fields.
//
// The upper bound on what a record-oriented format must do for any query, and the number
// that says how much of a column-projection win is really decode avoidance.
#[library_benchmark]
#[bench::laz(setup = setup_laz)]
fn full_scan_laz((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        LazArm
            .query_case(&artifact, QueryCase::FullScan, window, u8::MAX)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::parquet(setup = setup_parquet)]
fn full_scan_parquet((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        ParquetArm
            .query_case(&artifact, QueryCase::FullScan, window, u8::MAX)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::vortex(setup = setup_vortex)]
fn full_scan_vortex((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VortexArm::chunked()
            .query_case(&artifact, QueryCase::FullScan, window, u8::MAX)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::vopc(setup = setup_vopc)]
fn full_scan_vopc((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VopcArm::default()
            .query_case(&artifact, QueryCase::FullScan, window, u8::MAX)
            .expect("query"),
    )
}

// A single axis out of the geometry column.
//
// The case the extension-struct shredding patch exists for. Against `full_scan` it says
// how much of the projection win is avoided decode rather than avoided IO — callgrind
// sees no IO at all, so whatever margin survives here is real work not done.
#[library_benchmark]
#[bench::laz(setup = setup_laz)]
fn height_band_laz((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        LazArm
            .query_case(&artifact, QueryCase::HeightBandZ, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::parquet(setup = setup_parquet)]
fn height_band_parquet((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        ParquetArm
            .query_case(&artifact, QueryCase::HeightBandZ, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::vopc(setup = setup_vopc)]
fn height_band_vopc((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VopcArm::default()
            .query_case(&artifact, QueryCase::HeightBandZ, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

// The integer-coordinate arm on the same case.
//
// Its decode multiplies and adds per value where the `f64` arm compares stored values
// directly, so this is where that cost becomes a number rather than a suspicion —
// `EVIDENCE.txt` run 21 flagged it and could only guess at its size from wall clock.
#[library_benchmark]
#[bench::vopc_int(setup = setup_vopc_int)]
fn height_band_vopc_int((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VopcArm::with_scaled_coords()
            .query_case(&artifact, QueryCase::HeightBandZ, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

// The level-bounded spatial window: the case the whole ordering exists to serve.
#[library_benchmark]
#[bench::laz(setup = setup_laz)]
fn window_lod_laz((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        LazArm
            .query_case(&artifact, QueryCase::WindowLod, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::vopc(setup = setup_vopc)]
fn window_lod_vopc((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VopcArm::default()
            .query_case(&artifact, QueryCase::WindowLod, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

#[library_benchmark]
#[bench::vopc_hilbert(setup = setup_vopc_hilbert)]
fn window_lod_vopc_hilbert((artifact, window): (Artifact, Window)) -> u64 {
    black_box(
        VopcArm::with_hilbert()
            .query_case(&artifact, QueryCase::WindowLod, window, DEFAULT_LEVEL)
            .expect("query"),
    )
}

library_benchmark_group!(
    name = full_scan;
    benchmarks = full_scan_laz, full_scan_parquet, full_scan_vortex, full_scan_vopc
);

library_benchmark_group!(
    name = projection;
    benchmarks =
        height_band_laz,
        height_band_parquet,
        height_band_vopc,
        height_band_vopc_int
);

library_benchmark_group!(
    name = ordering;
    benchmarks = window_lod_laz, window_lod_vopc, window_lod_vopc_hilbert
);

main!(
    config = LibraryBenchmarkConfig::default()
        .pass_through_envs([
            "VOPC_BENCH_TILE",
            "VOPC_BENCH_SCALE",
            "VOPC_BLOCK_ROWS",
            "VOPC_BLOCK_TARGET",
            "VORTEX_ALP_AFFINE",
            "VORTEX_SHRED_EXTENSIONS",
            "VOPC_BENCH_COPC_ALLOW_LOSS",
            "TMPDIR",
        ]);
    library_benchmark_groups = full_scan, projection, ordering
);
