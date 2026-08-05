// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Wall-clock benchmarks, via Criterion, across three dimensions: encode, decode and
//! pushdown.
//!
//! This half of the harness measures what a user experiences, including IO. It is
//! therefore the only half that can distinguish a cold cache from a warm one — and the
//! only half sensitive to what the ZFS ARC happened to be holding. Deterministic CPU
//! cost lives in `decode_cost.rs` instead.
//!
//! Three rules this file enforces structurally, because they are the honesty constraints
//! most easily lost when someone adds an arm in a hurry:
//!
//! 1. **Arms are checked for agreement before they are timed.** A layout that prunes too
//!    aggressively returns wrong answers fast; timing it without checking would report
//!    that as a win.
//! 2. **Cache state is part of the benchmark id**, so a cold and a warm number can never
//!    be silently averaged together.
//! 3. **Encode is timed separately from query.** Folding conversion cost into query time
//!    would flatter whichever format is slowest to write; keeping it out entirely would
//!    hide that VOPC's ingest needs a counting pass and an external sort.

use std::hint::black_box;

use criterion::Criterion;
use criterion::criterion_group;
use criterion::criterion_main;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::arm::assert_agreement;
use vopc_bench::arms;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::centred_window;
use vopc_bench::measure::CacheState;
use vopc_bench::measure::Inputs;

/// Locate inputs, reporting rather than panicking when they are absent.
fn prepare() -> Option<(Inputs, tempfile::TempDir)> {
    match Inputs::discover() {
        Ok(inputs) => Some((inputs, tempfile::TempDir::new().ok()?)),
        Err(err) => {
            eprintln!("skipping benchmarks: {err:#}");
            None
        }
    }
}

/// Encode: source tile to each arm's format.
///
/// Arm 0 is the identity and reports as such. For the VOPC arms this is where the cost
/// of global level assignment shows up — a counting pass plus an external sort, which is
/// the accepted cost recorded in ADR-0003 and the number that says how large it really
/// is.
fn bench_encode(c: &mut Criterion) {
    let Some((inputs, out_dir)) = prepare() else {
        return;
    };
    let mut group = c.benchmark_group("encode");
    group.sample_size(10); // conversion is slow; the default 100 samples is impractical
    for arm in arms::registry() {
        if arm.build(&inputs.tile, out_dir.path()).is_err() {
            continue;
        }
        group.bench_function(arm.name(), |b| {
            b.iter(|| {
                let artifact = arm
                    .build(black_box(&inputs.tile), black_box(out_dir.path()))
                    .expect("build");
                black_box(artifact.points)
            });
        });
    }
    group.finish();
}

/// Decode and pushdown, over artifacts built once outside the timing loop.
fn bench_queries(c: &mut Criterion) {
    let Some((inputs, out_dir)) = prepare() else {
        return;
    };
    let window = centred_window(
        inputs.source_bounds().expect("source bounds"),
        DEFAULT_WINDOW_FRACTION,
    );

    let mut built = Vec::new();
    for arm in arms::registry() {
        match arm.build(&inputs.tile, out_dir.path()) {
            Ok(artifact) => built.push((arm, artifact)),
            Err(err) => eprintln!("arm unavailable: {err:#}"),
        }
    }
    if built.is_empty() {
        eprintln!("no arms could be built; nothing to measure");
        return;
    }

    // Correctness gate. Every arm must agree with the first before any timing is
    // reported. A disagreement aborts rather than warns: a benchmark that times
    // incorrect results is worse than no benchmark.
    let reference = {
        let (arm, artifact) = &built[0];
        let results = arm
            .query(artifact, window, DEFAULT_LEVEL)
            .expect("reference arm must answer the query set");
        (arm.name(), results)
    };
    for (arm, artifact) in built.iter().skip(1) {
        let results = arm
            .query(artifact, window, DEFAULT_LEVEL)
            .expect("built arm must answer the query set");
        assert_agreement((reference.0, &reference.1), (arm.name(), &results))
            .expect("arms must agree before timing is meaningful");
    }

    // Only warm-cache numbers are produced here. Cold-cache measurement needs eviction
    // this process cannot perform against a ZFS ARC, so rather than mislabel a warm run
    // as cold, the harness measures what it can and says which. See `measure::try_evict`.
    let state = CacheState::Warm;

    // Decode: the whole file, every field. The upper bound, and the number every
    // pushdown case below should beat by more than noise if pruning is working.
    let mut group = c.benchmark_group(format!("decode/full_scan/{}", state.label()));
    group.sample_size(10);
    for (arm, artifact) in &built {
        group.bench_function(arm.name(), |b| {
            b.iter(|| {
                let r = arm
                    .query(black_box(artifact), black_box(window), black_box(u8::MAX))
                    .expect("query");
                black_box(r.full_scan)
            });
        });
    }
    group.finish();

    // Pushdown cases, each isolating a different predicate shape. They share a decode
    // path in arm 0 by construction — that identity *is* the baseline result.
    let cases: [(&str, fn(&vopc_bench::QueryResults) -> u64); 5] = [
        ("window_lod", |r| r.window_lod),
        ("height_band_z", |r| r.height_band),
        ("height_above_ground", |r| r.height_above_ground),
        ("classification_ground", |r| r.classification_ground),
        ("verticality", |r| r.verticality_hits),
    ];
    for (case, extract) in cases {
        let mut group = c.benchmark_group(format!("pushdown/{case}/{}", state.label()));
        group.sample_size(10);
        for (arm, artifact) in &built {
            group.bench_function(arm.name(), |b| {
                b.iter(|| {
                    let r = arm
                        .query(black_box(artifact), black_box(window), black_box(DEFAULT_LEVEL))
                        .expect("query");
                    black_box(extract(&r))
                });
            });
        }
        group.finish();
    }

    // Projection-only aggregate: touches one 4-byte attribute per point where LAZ must
    // decode all 56. Expected to be the largest margin, and the reason the Extra Bytes
    // vocabulary is worth specifying.
    let mut group = c.benchmark_group(format!("projection/tree_id_histogram/{}", state.label()));
    group.sample_size(10);
    for (arm, artifact) in &built {
        group.bench_function(arm.name(), |b| {
            b.iter(|| {
                let r = arm
                    .query(black_box(artifact), black_box(window), black_box(u8::MAX))
                    .expect("query");
                black_box(r.tree_id_distinct)
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_encode, bench_queries);
criterion_main!(benches);
