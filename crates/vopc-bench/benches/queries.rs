// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Wall-clock benchmarks, via Criterion, across encode and each pushdown case.
//!
//! This half of the harness measures what a user experiences, including IO. Deterministic
//! CPU cost lives in `decode_cost.rs` instead.
//!
//! Three rules this file enforces structurally, because they are the honesty constraints
//! most easily lost when someone adds an arm in a hurry:
//!
//! 1. **Arms are checked for agreement before they are timed.** A layout that prunes too
//!    aggressively returns wrong answers fast; timing it without checking would report
//!    that as a win.
//! 2. **Each case is timed through `query_case`, not through `query`.** `query` answers
//!    the whole set in one pass, so timing it once per case would report the same total
//!    under six different names — which is what this file used to do.
//! 3. **Encode is timed separately from query.** Folding conversion cost into query time
//!    would flatter whichever format is slowest to write.
//!
//! ## Comparing two encodings
//!
//! The vendored patches are switched by environment variable and read once per process, so
//! an A/B is two runs and a saved baseline rather than two groups in one run:
//!
//! ```text
//! VORTEX_ALP_AFFINE=0 cargo bench --bench queries -- --save-baseline upstream
//! cargo bench --bench queries -- --baseline upstream
//! ```
//!
//! Criterion then reports the change with a confidence interval and a p-value, which is
//! the only form in which a wall-clock difference on this machine is worth believing.
//!
//! ## The tile is part of the benchmark id, and must stay that way
//!
//! `VOPC_BENCH_TILE` takes a `:`-separated list, and every measurement is filed under
//! `case/state/arm/tile`. That last component is load-bearing. Criterion keys a stored
//! baseline by the benchmark id; while the tile was absent from it, a run against a
//! 17.6 M-point tile overwrote the baseline built from a 5.6 M-point one and then reported
//! the difference in INPUT as a change in performance — "-55%, performance has improved",
//! for a run in which nothing had improved. `Throughput::Elements` is set for the same
//! reason: points/sec is the only figure in which two tiles of different size can be read
//! against one another.
//!
//! ```text
//! VOPC_BENCH_TILE=/tank/temp/geovortex/b1.laz:/tank/temp/geovortex/b2.laz cargo bench --bench queries
//! ```
//!
//! ## Artifacts are cached between runs
//!
//! A matrix over tiles would otherwise re-encode hundreds of millions of points on every
//! invocation. Artifacts live in `VOPC_BENCH_ARTIFACT_DIR` (default: a stable directory
//! under `TMPDIR`), one subdirectory per tile — arms name their output for themselves and
//! not for their input, so `ParquetArm` writes `arm2.parquet` whatever it was handed, and
//! two tiles sharing a directory would overwrite each other. Reuse requires the source's
//! path, size and mtime, the arm, and every encoding variable to match what the artifact
//! was built from; `VOPC_BENCH_NO_CACHE` disables it. `bench_encode` bypasses the cache
//! entirely, because there the build is the thing being timed.

use std::hint::black_box;

use criterion::BenchmarkId;
use criterion::Criterion;
use criterion::Throughput;
use criterion::criterion_group;
use criterion::criterion_main;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arm::Artifact;
use vopc_bench::arm::QueryCase;
use vopc_bench::arm::QueryResults;
use vopc_bench::arm::Window;
use vopc_bench::arm::assert_agreement;
use vopc_bench::arms;
use vopc_bench::centred_window;
use vopc_bench::measure::CacheState;
use vopc_bench::measure::Inputs;
use vopc_bench::measure::Tile;
use vopc_bench::measure::artifact_root;
use vopc_bench::measure::build_cached;

/// Locate inputs, reporting rather than panicking when they are absent.
fn prepare() -> Option<Inputs> {
    match Inputs::discover() {
        Ok(inputs) => Some(inputs),
        Err(err) => {
            eprintln!("skipping benchmarks: {err:#}");
            None
        }
    }
}

/// Build every arm that can be built, and refuse to go further if they disagree.
///
/// The agreement check runs before any timing rather than alongside it: a benchmark that
/// times incorrect results is worse than no benchmark, and finding that out after the
/// numbers are published is worse still.
fn build_and_agree(
    tile: &Tile,
    root: &std::path::Path,
    window: Window,
) -> Vec<(Box<dyn Arm>, Artifact)> {
    let mut built = Vec::new();
    for arm in arms::registry() {
        match build_cached(arm.as_ref(), tile, root) {
            Ok(artifact) => built.push((arm, artifact)),
            Err(err) => eprintln!("arm unavailable on {}: {err:#}", tile.label),
        }
    }
    if built.len() < 2 {
        return built;
    }

    let reference = {
        let (arm, artifact) = &built[0];
        let results = results_by_case(arm.as_ref(), artifact, window);
        (arm.name(), results)
    };
    // A COPC built under `VOPC_BENCH_COPC_ALLOW_LOSS` is knowingly short a few points —
    // copc-rs 0.5.0 drops roughly one per million, nondeterministically. Holding it to the
    // agreement gate would abort the whole run over a defect in someone else's writer, and
    // silently lowering the gate for every arm would forfeit the check that matters. So the
    // exemption is named, and it is announced every time it is used.
    let lossy_copc = std::env::var("VOPC_BENCH_COPC_ALLOW_LOSS").is_ok();
    for (arm, artifact) in built.iter().skip(1) {
        let results = results_by_case(arm.as_ref(), artifact, window);
        if lossy_copc && arm.name() == "1-copc" {
            eprintln!(
                "NOTE: {} is exempt from the agreement gate — it carries {} points against \
                 the reference's {}, a known copc-rs defect. Its timings are NOT \
                 fidelity-matched to the other arms.",
                arm.name(),
                results.full_scan,
                reference.1.full_scan
            );
            continue;
        }
        assert_agreement((reference.0, &reference.1), (arm.name(), &results))
            .expect("arms must agree before timing is meaningful");
    }
    built
}

/// The result set an arm reports, assembled from its per-case paths.
///
/// The gate used to call [`Arm::query`], which answers everything in one pass over a table
/// it materialises whole — about 46 GB for a 177.8 M-point survey, so the CHECK was what
/// made the large tiles unmeasurable, not the measurement. Every `query_case` path streams
/// its scan, so the same comparison can be assembled from them at any scale.
///
/// Two consequences, both deliberate. It costs one pass per case rather than one in total,
/// which is paid once per run against cached artifacts. And `tree_id_max_bucket` has no
/// case, so it stays zero on both sides and no longer contributes to the check — the
/// distinct count still does.
///
/// A case an arm cannot answer counts as zero, exactly as `query` reported an absent
/// column, so a tile missing an Extra Bytes attribute does not fail the gate.
fn results_by_case(arm: &dyn Arm, artifact: &Artifact, window: Window) -> QueryResults {
    let mut r = QueryResults::default();
    for case in QueryCase::all() {
        let n = arm.query_case(artifact, case, window, DEFAULT_LEVEL).unwrap_or(0);
        match case {
            QueryCase::FullScan => r.full_scan = n,
            QueryCase::WindowLod => r.window_lod = n,
            QueryCase::WindowOnly => r.window_only = n,
            QueryCase::HeightBandZ => r.height_band = n,
            QueryCase::HeightAboveGround => r.height_above_ground = n,
            QueryCase::ClassificationGround => r.classification_ground = n,
            QueryCase::Verticality => r.verticality_hits = n,
            QueryCase::TreeIdHistogram => r.tree_id_distinct = n,
            QueryCase::LodRefine => r.lod_refine = n,
        }
    }
    r
}

/// Encode: source tile to each arm's format.
///
/// Ten samples rather than Criterion's hundred, because a conversion of tens of millions
/// of points takes seconds and the default would take hours. Ten is enough for the spread
/// Criterion reports to be meaningful at this magnitude.
fn bench_encode(c: &mut Criterion) {
    let Some(inputs) = prepare() else {
        return;
    };
    // Timed builds write to their own scratch directory, never the artifact cache's.
    // Each iteration overwrites what it wrote, and doing that inside the cache would
    // leave a file whose sidecar still declared it valid — so a later query run would
    // time an artifact it had not described.
    let Ok(scratch) = tempfile::TempDir::new() else {
        eprintln!("skipping encode: no scratch directory");
        return;
    };
    let root = artifact_root();
    let mut group = c.benchmark_group("encode");
    group.sample_size(10);
    for tile in &inputs.tiles {
        let dir = scratch.path().join(&tile.label);
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        for arm in arms::registry() {
            // Which arms can encode this tile, and how many points to express throughput
            // in, both come from the CACHED artifact. Building a probe here instead would
            // re-encode every arm even on a run whose filter selects none of them.
            let Ok(probe) = build_cached(arm.as_ref(), tile, &root) else {
                continue;
            };
            group.throughput(Throughput::Elements(probe.points));
            group.bench_with_input(BenchmarkId::new(arm.name(), &tile.label), &dir, |b, dir| {
                b.iter(|| {
                    let artifact =
                        arm.build(black_box(&tile.path), black_box(dir)).expect("build");
                    black_box(artifact.points)
                });
            });
        }
    }
    group.finish();
}

/// Every query case, per arm, over artifacts built once outside the timing loop.
fn bench_queries(c: &mut Criterion) {
    let Some(inputs) = prepare() else {
        return;
    };
    let root = artifact_root();

    // Every tile is built and gated before anything is timed, so a disagreement aborts
    // before publishing numbers rather than halfway through them.
    let mut prepared: Vec<(&Tile, Window, Vec<(Box<dyn Arm>, Artifact)>)> = Vec::new();
    for tile in &inputs.tiles {
        let bounds = match tile.source_bounds() {
            Ok(b) => b,
            Err(err) => {
                eprintln!("skipping {}: {err:#}", tile.label);
                continue;
            }
        };
        let window = centred_window(bounds, DEFAULT_WINDOW_FRACTION);
        let built = build_and_agree(tile, &root, window);
        if built.is_empty() {
            eprintln!("no arms could be built for {}; skipping it", tile.label);
            continue;
        }
        prepared.push((tile, window, built));
    }
    if prepared.is_empty() {
        eprintln!("no arms could be built; nothing to measure");
        return;
    }

    // Only warm-cache numbers are produced here. Cold-cache measurement needs eviction
    // this process cannot perform against a ZFS ARC, so rather than mislabel a warm run
    // as cold, the harness measures what it can and says which. See `measure::try_evict`.
    let state = CacheState::Warm;

    for case in QueryCase::all() {
        // A case an arm cannot answer — an Extra Bytes column the source does not carry —
        // is skipped rather than timed at zero, which would read as "infinitely fast".
        // Answerability is per tile: a column present in one tile may be absent in another.
        let answerable: Vec<_> = prepared
            .iter()
            .flat_map(|(tile, window, built)| {
                built.iter().map(move |(arm, artifact)| (*tile, *window, arm, artifact))
            })
            .filter(|(_, window, arm, artifact)| {
                arm.query_case(artifact, case, *window, DEFAULT_LEVEL)
                    .is_ok_and(|n| n > 0)
            })
            .collect();
        if answerable.is_empty() {
            eprintln!("no arm answers {}; skipping", case.label());
            continue;
        }

        let mut group = c.benchmark_group(format!("{}/{}", case.label(), state.label()));
        group.sample_size(10);
        for (tile, window, arm, artifact) in answerable {
            // The tile is part of the benchmark id, so Criterion files each tile's
            // baseline separately and `change:` compares like with like. Throughput turns
            // the result into points/sec, which is the only form in which two tiles of
            // different size can be read against each other at all.
            group.throughput(Throughput::Elements(artifact.points));
            group.bench_with_input(
                BenchmarkId::new(arm.name(), &tile.label),
                artifact,
                |b, artifact| {
                    b.iter(|| {
                        let n = arm
                            .query_case(
                                black_box(artifact),
                                black_box(case),
                                black_box(window),
                                black_box(DEFAULT_LEVEL),
                            )
                            .expect("query");
                        black_box(n)
                    });
                },
            );
        }
        group.finish();
    }
}

criterion_group!(benches, bench_encode, bench_queries);
criterion_main!(benches);
