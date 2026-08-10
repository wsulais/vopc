// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 0 — LAS 1.4 / LAZ, as delivered.
//!
//! The incumbent, and the arm every other number is ultimately relative to. It is also
//! what makes the decode-versus-IO honesty constraint concrete: LAZ arithmetic-decodes
//! every field of every point record even when a query touches one attribute, so a large
//! margin elsewhere may be decode cost rather than layout quality. `benches/decode_cost.rs`
//! separates the two.
//!
//! Every pushdown case below therefore costs the same here — a full decode — which is
//! precisely the baseline the columnar arms are trying to beat.

use std::path::Path;

use anyhow::Context as _;

use crate::CLASSIFICATION_GROUND;
use crate::HEIGHT_BAND;
use crate::VERTICALITY_THRESHOLD;
use crate::arm::Arm;
use crate::arm::Artifact;
use crate::arm::QueryResults;
use crate::arm::Window;
use crate::extra::ExtraLayout;
use crate::measure::SizeReport;

/// Arm 0: read the source tile directly, with no conversion.
#[derive(Debug, Clone, Copy, Default)]
pub struct LazArm;

impl Arm for LazArm {
    fn name(&self) -> &'static str {
        "0-laz"
    }

    fn isolates(&self) -> &'static str {
        "the incumbent: what the data arrives as"
    }

    fn build(&self, source: &Path, _out_dir: &Path) -> anyhow::Result<Artifact> {
        // Arm 0 builds nothing; the source *is* the artifact. Timing a conversion here
        // would charge LAZ for work it never does, and the encode benchmark reports it
        // as the zero it is.
        let reader = las::Reader::from_path(source)
            .with_context(|| format!("opening {}", source.display()))?;
        let points = reader.header().number_of_points();
        Ok(Artifact {
            path: source.to_path_buf(),
            points,
            size: SizeReport::total_only(source)?,
        })
    }

    fn query(
        &self,
        artifact: &Artifact,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<QueryResults> {
        let mut reader = las::Reader::from_path(&artifact.path)
            .with_context(|| format!("opening {}", artifact.path.display()))?;
        let layout = ExtraLayout::from_header(reader.header())?;
        let data = reader.read_all().context("decoding LAZ point records")?;

        let mut results = QueryResults::default();
        let mut histogram: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

        for point in data.points() {
            let point = point.context("decoding point record")?;
            results.full_scan += 1;

            // No level column exists, so the level-of-detail cut degenerates to a plain
            // window count. That is the honest answer a flat format can give, and
            // `has_levels()` reports that the comparison is not like-for-like.
            if window.contains(point.x, point.y) {
                results.window_lod += 1;
            }
            if point.z >= HEIGHT_BAND.0 && point.z <= HEIGHT_BAND.1 {
                results.height_band += 1;
            }
            if u8::from(point.classification) == CLASSIFICATION_GROUND {
                results.classification_ground += 1;
            }

            let extra = &point.extra_bytes;
            if let Some(tree_id) = layout.tree_id(extra) {
                *histogram.entry(tree_id).or_default() += 1;
            }
            if let Some(hag) = layout.height_above_ground(extra)
                && f64::from(hag) >= HEIGHT_BAND.0
                && f64::from(hag) <= HEIGHT_BAND.1
            {
                results.height_above_ground += 1;
            }
            if let Some(v) = layout.verticality(extra)
                && v > VERTICALITY_THRESHOLD
            {
                results.verticality_hits += 1;
            }
        }

        // A flat format has no level column, so its level-bounded answer and its
        // full-detail answer are the same number. `has_levels` is what tells a reader
        // that the first of those is not like-for-like against a levelled arm.
        results.window_only = results.window_lod;
        results.lod_refine = crate::flat_lod_refine(results.window_lod);
        results.tree_id_distinct = histogram.len() as u64;
        results.tree_id_max_bucket = histogram.values().copied().max().unwrap_or(0);
        Ok(results)
    }
}
