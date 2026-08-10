// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! The contract every benchmark arm implements.
//!
//! Arms are defined in `prototypes/PROTOTYPE-vopc-vs-copc/NOTES.md`. Each isolates
//! exactly one mechanism from the arm above it, which only works if every arm answers
//! the *same* queries over the *same* data — so the query results are values, not
//! timings, and [`QueryResults`] is comparable across arms.
//!
//! That comparability is a correctness guard rather than a convenience. A layout that
//! prunes aggressively can silently drop rows it should have returned, and a benchmark
//! that only measured time would report that as a win.

use std::path::Path;
use std::path::PathBuf;

use crate::measure::SizeReport;

/// An axis-aligned query window in source coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// Inclusive minimum X.
    pub min_x: f64,
    /// Inclusive minimum Y.
    pub min_y: f64,
    /// Inclusive maximum X.
    pub max_x: f64,
    /// Inclusive maximum Y.
    pub max_y: f64,
}

impl Window {
    /// Whether a position falls inside the window.
    #[must_use]
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }
}

/// Results of the query set, as values so arms can be checked against each other.
///
/// Grouped by what they exercise: one decode case, several pushdown cases, and one
/// projection-only aggregate. Encode cost is measured separately, by timing
/// [`Arm::build`], because it is a property of conversion rather than of a query.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize)]
pub struct QueryResults {
    // -- decode --
    /// Total points returned by a full scan of every field. The upper bound on decode.
    pub full_scan: u64,

    // -- pushdown --
    /// Points inside the window at or below the level-of-detail cut.
    ///
    /// Arms with no level column report the count for the whole window, which is the
    /// same answer at the deepest level and is the only honest thing a flat format can
    /// say. [`Arm::has_levels`] reports whether the comparison is like-for-like.
    pub window_lod: u64,
    /// Points inside the window at full detail, with no level bound.
    ///
    /// Unlike [`Self::window_lod`] this is the same question for every arm, so it belongs in
    /// [`assert_agreement`] and is the only window figure that may be compared directly.
    pub window_only: u64,
    /// Points whose `z` falls in a height band.
    ///
    /// The sharpest test of the extension-column question: `z` is one axis of the
    /// position column, so an arm that cannot project a single axis reads `x` and `y`
    /// to answer this. See `docs/upstream/extension-struct-shredding.md`.
    pub height_band: u64,
    /// Points whose `HeightAboveGround` Extra Byte falls in a band.
    ///
    /// The same predicate shape against an ordinary attribute column, which isolates
    /// the axis-projection cost above from the cost of the predicate itself.
    pub height_above_ground: u64,
    /// Points classified as ground.
    ///
    /// Low cardinality and spatially clustered, so it is the case where separating the
    /// packed LAS flag bytes into typed columns should pay off most.
    pub classification_ground: u64,
    /// Points with `Verticality` above the threshold. Sparse and scattered.
    pub verticality_hits: u64,

    // -- projection-only aggregate --
    /// Distinct `tree_id` values.
    pub tree_id_distinct: u64,
    /// Largest `tree_id` bucket, as a checksum on the histogram itself.
    pub tree_id_max_bucket: u64,
    /// Total rows returned across a progressive level-of-detail refinement.
    ///
    /// Deliberately outside [`assert_agreement`]: a levelled format returns a coarse
    /// sample and a flat one returns full detail, so the counts differ *correctly*. The
    /// difference is the measurement, not a bug.
    pub lod_refine: u64,
}

/// One query case, asked in isolation.
///
/// The benchmark times these individually rather than timing [`Arm::query`], because a
/// single call that computes every result must read every column — which would make
/// column projection, the property most of this comparison exists to measure,
/// invisible. Asking for one case at a time is what lets a columnar arm read only the
/// columns that case needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryCase {
    /// Every point, every field. The decode upper bound.
    FullScan,
    /// Spatial window at or below a level-of-detail cut.
    WindowLod,
    /// The same spatial window with NO level bound: full detail inside the box.
    ///
    /// Exists because [`Self::WindowLod`] cannot see the ordering curve. Its level bound
    /// selects 0.6% of the file on its own, leaving the curve to prune a set that is already
    /// tiny — run 45 measured the two curves 0.3% apart on it, while a pushed spatial
    /// predicate separated them by 16-25% of bytes read. This case pushes the WINDOW and
    /// nothing else, so what it times is spatial pruning.
    ///
    /// It is also the only window case that is like-for-like across every arm: `WindowLod`
    /// asks something a flat format cannot answer, which is why [`Arm::has_levels`] exists.
    /// Full detail inside a box is the same question for all of them.
    WindowOnly,
    /// `z` within a height band — one axis of the position column.
    HeightBandZ,
    /// `HeightAboveGround` within the same band — an ordinary attribute column.
    HeightAboveGround,
    /// Ground classification: low cardinality, spatially clustered.
    ClassificationGround,
    /// Sparse, scattered attribute predicate.
    Verticality,
    /// Distinct `tree_id` count: projection-only aggregate.
    TreeIdHistogram,
    /// Progressive level-of-detail refinement over a window — the viewer's actual
    /// access pattern, and the case this whole design exists to serve.
    ///
    /// A viewer descends levels `0..=k`, drawing a coarse sample first and refining.
    /// A format with a level column answers step `j` as a *prefix* of the window; a flat
    /// format has no way to return a coarse sample at all, so its only correct answer at
    /// every step is the full-detail window. The asymmetry is the point: flat formats do
    /// not merely answer this more slowly, they cannot answer the question that was
    /// asked.
    LodRefine,
}

impl QueryCase {
    /// Every case, in report order.
    #[must_use]
    pub fn all() -> [QueryCase; 9] {
        [
            QueryCase::FullScan,
            QueryCase::WindowLod,
            QueryCase::WindowOnly,
            QueryCase::HeightBandZ,
            QueryCase::HeightAboveGround,
            QueryCase::ClassificationGround,
            QueryCase::Verticality,
            QueryCase::TreeIdHistogram,
            QueryCase::LodRefine,
        ]
    }

    /// Stable identifier used in benchmark group names.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            QueryCase::FullScan => "full_scan",
            QueryCase::WindowLod => "window_lod",
            QueryCase::WindowOnly => "window_only",
            QueryCase::HeightBandZ => "height_band_z",
            QueryCase::HeightAboveGround => "height_above_ground",
            QueryCase::ClassificationGround => "classification_ground",
            QueryCase::Verticality => "verticality",
            QueryCase::TreeIdHistogram => "tree_id_histogram",
            QueryCase::LodRefine => "lod_refine",
        }
    }

    /// Pull this case's answer out of a full result set.
    #[must_use]
    pub fn extract(self, r: &QueryResults) -> u64 {
        match self {
            QueryCase::FullScan => r.full_scan,
            QueryCase::WindowLod => r.window_lod,
            QueryCase::WindowOnly => r.window_only,
            QueryCase::HeightBandZ => r.height_band,
            QueryCase::HeightAboveGround => r.height_above_ground,
            QueryCase::ClassificationGround => r.classification_ground,
            QueryCase::Verticality => r.verticality_hits,
            QueryCase::TreeIdHistogram => r.tree_id_distinct,
            QueryCase::LodRefine => r.lod_refine,
        }
    }
}

/// A built artifact for one arm.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Artifact {
    /// Where the artifact was written.
    pub path: PathBuf,
    /// Points it contains.
    pub points: u64,
    /// Size breakdown for query 5.
    pub size: SizeReport,
}

/// One benchmark arm: builds an artifact, then answers the query set over it.
pub trait Arm {
    /// Short stable identifier used in report tables, e.g. `"4a-ordering-only"`.
    fn name(&self) -> &'static str;

    /// One-line description of what this arm isolates.
    fn isolates(&self) -> &'static str;

    /// Convert the source tile into this arm's format.
    ///
    /// # Errors
    /// Conversion, IO, or encoding failure.
    fn build(&self, source: &Path, out_dir: &Path) -> anyhow::Result<Artifact>;

    /// Run the query set against a built artifact.
    ///
    /// # Errors
    /// Read or decode failure.
    fn query(&self, artifact: &Artifact, window: Window, level: u8)
    -> anyhow::Result<QueryResults>;

    /// Answer a single case, reading as little as the format allows.
    ///
    /// The default implementation computes the whole result set and extracts one value,
    /// which is correct but reads everything. An arm that can project or prune should
    /// override it — that difference is the measurement.
    ///
    /// # Errors
    /// Read or decode failure.
    fn query_case(
        &self,
        artifact: &Artifact,
        case: QueryCase,
        window: Window,
        level: u8,
    ) -> anyhow::Result<u64> {
        Ok(case.extract(&self.query(artifact, window, level)?))
    }

    /// Whether this arm stores a level column and can therefore answer the window case
    /// as a genuine level-of-detail selection rather than a plain window.
    fn has_levels(&self) -> bool {
        false
    }
}

/// Compare two arms' query results, describing the first mismatch.
///
/// Used as a correctness gate before any timing is reported: arms that disagree are
/// measuring different things, and the faster one is not therefore better.
///
/// # Errors
/// Returns a description of the disagreement.
pub fn assert_agreement(
    reference: (&str, &QueryResults),
    other: (&str, &QueryResults),
) -> anyhow::Result<()> {
    let (ref_name, r) = reference;
    let (other_name, o) = other;
    let mismatch = |field: &str, a: u64, b: u64| {
        anyhow::anyhow!("{ref_name} and {other_name} disagree on {field}: {a} vs {b}")
    };
    for (field, a, b) in [
        ("full_scan", r.full_scan, o.full_scan),
        ("window_only", r.window_only, o.window_only),
        ("height_band", r.height_band, o.height_band),
        ("height_above_ground", r.height_above_ground, o.height_above_ground),
        ("classification_ground", r.classification_ground, o.classification_ground),
        ("verticality_hits", r.verticality_hits, o.verticality_hits),
        ("tree_id_distinct", r.tree_id_distinct, o.tree_id_distinct),
        ("tree_id_max_bucket", r.tree_id_max_bucket, o.tree_id_max_bucket),
    ] {
        if a != b {
            return Err(mismatch(field, a, b));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results() -> QueryResults {
        QueryResults {
            full_scan: 100,
            window_lod: 10,
            window_only: 12,
            height_band: 40,
            height_above_ground: 35,
            classification_ground: 60,
            verticality_hits: 4,
            tree_id_distinct: 7,
            tree_id_max_bucket: 30,
            lod_refine: 250,
        }
    }

    #[test]
    fn identical_results_agree() {
        assert!(assert_agreement(("a", &results()), ("b", &results())).is_ok());
    }

    #[test]
    fn a_dropped_row_is_caught() {
        let mut other = results();
        other.full_scan -= 1;
        let err = assert_agreement(("a", &results()), ("b", &other)).unwrap_err();
        assert!(err.to_string().contains("full_scan"));
    }

    #[test]
    fn window_lod_may_differ_between_arms() {
        // A flat format answers query 1 for the whole window; a levelled one cuts by
        // level. Both are correct answers to different questions, so agreement does not
        // cover this field.
        let mut other = results();
        other.window_lod = 999;
        assert!(assert_agreement(("a", &results()), ("b", &other)).is_ok());
    }

    #[test]
    fn every_case_has_a_distinct_label() {
        let labels: std::collections::HashSet<_> =
            QueryCase::all().iter().map(|c| c.label()).collect();
        assert_eq!(labels.len(), QueryCase::all().len());
    }

    #[test]
    fn extract_matches_the_named_field() {
        let r = results();
        assert_eq!(QueryCase::FullScan.extract(&r), r.full_scan);
        assert_eq!(QueryCase::Verticality.extract(&r), r.verticality_hits);
        assert_eq!(QueryCase::TreeIdHistogram.extract(&r), r.tree_id_distinct);
    }

    #[test]
    fn window_contains_is_inclusive() {
        let w = Window { min_x: 0.0, min_y: 0.0, max_x: 1.0, max_y: 1.0 };
        assert!(w.contains(0.0, 1.0));
        assert!(!w.contains(1.0001, 0.5));
    }
}
