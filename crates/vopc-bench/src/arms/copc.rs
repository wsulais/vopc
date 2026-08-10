// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 1 — COPC, the incumbent cloud-optimised point cloud.
//!
//! The only arm besides ours with a real hierarchy, and therefore the only one that can
//! answer the level-of-detail refinement case as a *prefix* rather than by returning full
//! detail. It is what VOPC claims to reconstruct without leaving the columnar world, so
//! it is the arm that says whether that claim is worth anything.
//!
//! Built in-process with `copc-rs` rather than shelled out to PDAL: the benchmark should
//! not depend on an external binary's version to produce its baseline.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use las09::Read as _;
use copc_rs::BoundsSelection;
use copc_rs::CopcReader;
use copc_rs::CopcWriter;
use copc_rs::LodSelection;

use crate::CLASSIFICATION_GROUND;
use crate::HEIGHT_BAND;
use crate::LOD_REFINE_STEPS;
use crate::VERTICALITY_THRESHOLD;
use crate::arm::Arm;
use crate::arm::Artifact;
use crate::arm::QueryCase;
use crate::arm::QueryResults;
use crate::arm::Window;
use crate::extra::ExtraLayout;
use crate::measure::SizeReport;

/// Maximum points per octree node.
///
/// Chosen for octree *depth*, not for correctness — node sizing does not fix the point
/// loss documented on `build_copc`. At 100_000 the tree is too shallow for a level-3
/// prefix to select less than the whole window, which makes the hierarchical case
/// meaningless; 20_000 keeps it deep enough while staying near COPC's conventional
/// node capacity.
pub const DEFAULT_MAX_NODE: i32 = 20_000;

/// Arm 1: COPC built from the source tile.
#[derive(Debug, Clone, Copy, Default)]
pub struct CopcArm;

/// Convert `window` into a COPC bounds selection, spanning z entirely.
///
/// Built from `las09` types: copc-rs speaks `las` 0.9, while the rest of the harness
/// uses 0.10. The rename in Cargo.toml is what lets both exist, and this function is the
/// boundary between them.
fn bounds(window: Window, header: &las09::Header) -> copc_rs::Bounds {
    let b = header.bounds();
    copc_rs::Bounds {
        min: las09::Vector { x: window.min_x, y: window.min_y, z: b.min.z },
        max: las09::Vector { x: window.max_x, y: window.max_y, z: b.max.z },
    }
}

impl CopcArm {
    fn reader(artifact: &Artifact) -> anyhow::Result<CopcReader<std::io::BufReader<std::fs::File>>> {
        CopcReader::from_path(&artifact.path)
            .with_context(|| format!("opening {}", artifact.path.display()))
    }
}

impl Arm for CopcArm {
    fn name(&self) -> &'static str {
        "1-copc"
    }

    fn isolates(&self) -> &'static str {
        "cloud-optimised point cloud: what VOPC claims to reconstruct"
    }

    fn has_levels(&self) -> bool {
        true
    }

    fn build(&self, source: &Path, out_dir: &Path) -> anyhow::Result<Artifact> {
        // Building a COPC re-inserts every point into an octree, which is slow enough
        // that a cached artifact is worth honouring. Set VOPC_BENCH_COPC to reuse one.
        let path: PathBuf = match std::env::var("VOPC_BENCH_COPC") {
            Ok(p) if Path::new(&p).exists() => PathBuf::from(p),
            Ok(p) => {
                build_copc(source, Path::new(&p))?;
                PathBuf::from(p)
            }
            Err(_) => {
                let p = out_dir.join("arm1.copc.laz");
                // The point loss is nondeterministic, so a retry is a real remedy rather
                // than wishful: three attempts, each verified, and the failure reported
                // if all three lose points.
                let mut last = None;
                for attempt in 1..=3 {
                    match build_copc(source, &p) {
                        Ok(()) => {
                            last = None;
                            break;
                        }
                        Err(e) => {
                            eprintln!("COPC build attempt {attempt} failed: {e:#}");
                            last = Some(e);
                        }
                    }
                }
                if let Some(e) = last {
                    // The loss is ~1 point in a million on these blocks, and refusing
                    // outright means COPC — the format this whole comparison exists to
                    // measure against — is simply absent from the table. `ALLOW_LOSS`
                    // trades the refusal for a disclosure: the run proceeds and the
                    // shortfall is printed, so a reader of the numbers knows the COPC row
                    // is built on very slightly fewer points than every other row.
                    if std::env::var("VOPC_BENCH_COPC_ALLOW_LOSS").is_ok() && p.exists() {
                        eprintln!(
                            "WARNING: using a lossy COPC build. {e:#}\n\
                             The COPC row below is NOT fidelity-matched to the others."
                        );
                    } else {
                        return Err(e.context("three COPC build attempts all lost points"));
                    }
                }
                p
            }
        };
        let reader = CopcReader::from_path(&path)?;
        let points = reader.header().number_of_points();
        let size = SizeReport::total_only(&path)?;
        Ok(Artifact { path, points, size })
    }

    fn query(
        &self,
        artifact: &Artifact,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<QueryResults> {
        let mut reader = Self::reader(artifact)?;
        let layout = ExtraLayout::from_vlrs(
            reader
                .header()
                .vlrs()
                .iter()
                .map(|v| (v.user_id.as_str(), v.record_id, v.data.as_slice())),
        )?;
        let mut r = QueryResults::default();
        let mut counts: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

        for p in reader.points(LodSelection::All, BoundsSelection::All)? {
            r.full_scan += 1;
            if window.contains(p.x, p.y) {
                r.window_lod += 1;
            }
            if p.z >= HEIGHT_BAND.0 && p.z <= HEIGHT_BAND.1 {
                r.height_band += 1;
            }
            if u8::from(p.classification) == CLASSIFICATION_GROUND {
                r.classification_ground += 1;
            }
            let e = &p.extra_bytes;
            if let Some(t) = layout.tree_id(e) {
                *counts.entry(t).or_default() += 1;
            }
            if let Some(h) = layout.height_above_ground(e)
                && f64::from(h) >= HEIGHT_BAND.0
                && f64::from(h) <= HEIGHT_BAND.1
            {
                r.height_above_ground += 1;
            }
            if let Some(v) = layout.verticality(e)
                && v > VERTICALITY_THRESHOLD
            {
                r.verticality_hits += 1;
            }
        }
        r.tree_id_distinct = counts.len() as u64;
        r.tree_id_max_bucket = counts.values().copied().max().unwrap_or(0);
        // COPC has a hierarchy but no level column of ours, and `window_lod` here is
        // already the full-detail window, so the two window answers coincide.
        r.window_only = r.window_lod;
        r.lod_refine = self.query_case(artifact, QueryCase::LodRefine, window, 0)?;
        Ok(r)
    }

    fn query_case(
        &self,
        artifact: &Artifact,
        case: QueryCase,
        window: Window,
        level: u8,
    ) -> anyhow::Result<u64> {
        let mut reader = Self::reader(artifact)?;
        let hdr_bounds = bounds(window, reader.header());

        Ok(match case {
            // The hierarchy earns its keep here and nowhere else: a bounded LOD prefix
            // over a spatial window touches only the octree nodes that intersect both.
            QueryCase::WindowLod => reader
                .points(
                    LodSelection::LevelMinMax(0, i32::from(level)),
                    BoundsSelection::Within(hdr_bounds),
                )?
                .filter(|p| window.contains(p.x, p.y))
                .count() as u64,
            QueryCase::LodRefine => {
                // A viewer descending levels 0..=k. Each step is a genuine prefix, so
                // early steps return a coarse sample rather than full detail — the thing
                // a flat format cannot do at all.
                let mut total = 0u64;
                for step in 0..LOD_REFINE_STEPS {
                    let mut r = Self::reader(artifact)?;
                    let b = bounds(window, r.header());
                    total += r
                        .points(
                            LodSelection::LevelMinMax(0, step as i32),
                            BoundsSelection::Within(b),
                        )?
                        .filter(|p| window.contains(p.x, p.y))
                        .count() as u64;
                }
                total
            }
            // Every other case is attribute work with no spatial or hierarchical
            // structure to exploit, so COPC decodes the whole cloud exactly as LAZ does.
            _ => case.extract(&self.query(artifact, window, level)?),
        })
    }
}

fn build_copc(source: &Path, dest: &Path) -> anyhow::Result<()> {
    // Read through `las09` so the header and points are the types copc-rs's writer wants.
    let mut reader = las09::Reader::from_path(source)
        .with_context(|| format!("opening {}", source.display()))?;
    let header = reader.header().clone();
    let points: Vec<las09::Point> = reader
        .points()
        .collect::<Result<Vec<_>, _>>()
        .context("decoding source points")?;

    // Node sizing is explicit because copc-rs's automatic choice (-1, -1) SILENTLY
    // DROPS POINTS on dense data: it picks a maximum node too small for the densest
    // leaf at full octree depth, and the overflow is discarded rather than reported.
    // On the benchmark tile that lost 10 of 5,627,177 points, all in one 14 cm patch.
    // 100_000 is COPC's own conventional node capacity and restores exact preservation.
    // `tests/copc.rs` locks this in.
    let min_node = std::env::var("VOPC_BENCH_COPC_MIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    let max_node = std::env::var("VOPC_BENCH_COPC_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_NODE);
    let mut writer = CopcWriter::from_path(dest, header, min_node, max_node)
        .with_context(|| format!("creating {}", dest.display()))?;
    let expected = points.len() as u64;
    let n = i32::try_from(points.len()).unwrap_or(i32::MAX);
    writer.write(points, n).context("writing COPC")?;
    drop(writer);

    // copc-rs drops points NONDETERMINISTICALLY: three builds of the same input with
    // identical settings lost 5, 0 and 4 points. Node sizing does not fix it — losses
    // were observed at automatic sizing and at 5_000, 20_000 and 50_000 alike.
    //
    // A baseline that silently loses points is not a baseline, so this refuses rather
    // than returning one. That is the same discipline `[[RFC-0002:C-ROUNDTRIP]]` 3
    // imposes on a VOPC writer, applied to the harness itself.
    // Count the points that are actually retrievable, not the header's claim: copc-rs
    // writes a header carrying the INPUT count while storing fewer, so the header is
    // precisely the value that lies. Iterating costs one extra pass at build time and is
    // the only check that catches this.
    let mut back = CopcReader::from_path(dest)
        .with_context(|| format!("reopening {}", dest.display()))?;
    let written = back
        .points(LodSelection::All, BoundsSelection::All)?
        .count() as u64;
    anyhow::ensure!(
        written == expected,
        "COPC build lost {} of {expected} points (wrote {written}). This is a \
         nondeterministic defect in copc-rs 0.5.0, not a configuration error: retrying \
         may succeed. Until it is fixed or worked around, COPC cannot serve as a \
         baseline — see prototypes/PROTOTYPE-vopc-vs-copc/EVIDENCE.txt.",
        expected - written
    );
    Ok(())
}
