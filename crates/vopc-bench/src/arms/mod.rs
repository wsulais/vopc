// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! The benchmark arms, one module each.
//!
//! Arms are numbered as in `prototypes/PROTOTYPE-vopc-vs-copc/NOTES.md`. Arms that are
//! not yet implemented return [`NotImplemented`] rather than panicking, so the harness
//! runs end-to-end from the first day and reports precisely which comparisons it cannot
//! yet make. A benchmark that refuses to start until every arm exists is a benchmark
//! nobody runs.

pub mod copc;
pub mod laz;
pub mod parquet;
pub mod vopc;

use crate::arms::vortex::CoordRepr as vopc_repr;
pub mod vortex;

use std::path::Path;

use crate::arm::Arm;
use crate::arm::Artifact;
use crate::arm::QueryResults;
use crate::arm::Window;

/// Error returned by an arm whose implementation is still outstanding.
#[derive(Debug, thiserror::Error)]
#[error("arm `{arm}` is not implemented yet: {blocker}")]
pub struct NotImplemented {
    /// The arm's identifier.
    pub arm: &'static str,
    /// What has to exist before it can be built.
    pub blocker: &'static str,
}

/// An arm that is declared but not yet built.
///
/// Carrying these in the registry rather than omitting them keeps the report honest:
/// a missing row reads as "not measured", where an absent arm reads as "not considered".
#[derive(Debug, Clone, Copy)]
pub struct Pending {
    name: &'static str,
    isolates: &'static str,
    blocker: &'static str,
    has_levels: bool,
}

impl Pending {
    /// Declare a pending arm.
    #[must_use]
    pub const fn new(
        name: &'static str,
        isolates: &'static str,
        blocker: &'static str,
        has_levels: bool,
    ) -> Self {
        Self { name, isolates, blocker, has_levels }
    }

    fn pending(&self) -> NotImplemented {
        NotImplemented { arm: self.name, blocker: self.blocker }
    }
}

impl Arm for Pending {
    fn name(&self) -> &'static str {
        self.name
    }

    fn isolates(&self) -> &'static str {
        self.isolates
    }

    fn build(&self, _source: &Path, _out_dir: &Path) -> anyhow::Result<Artifact> {
        Err(self.pending().into())
    }

    fn query(
        &self,
        _artifact: &Artifact,
        _window: Window,
        _level: u8,
    ) -> anyhow::Result<QueryResults> {
        Err(self.pending().into())
    }

    fn has_levels(&self) -> bool {
        self.has_levels
    }
}

/// Every arm the benchmark intends to report, in comparison order.
///
/// The order matters: each arm isolates one mechanism from the arm above it, and the
/// report subtracts adjacent rows to attribute the win.
#[must_use]
pub fn registry() -> Vec<Box<dyn Arm>> {
    vec![
        Box::new(laz::LazArm),
        Box::new(copc::CopcArm),
        Box::new(parquet::ParquetArm),
        Box::new(vortex::VortexArm::chunked()),
        Box::new(vortex::VortexArm::single_chunk()),
        // The representation x curve x encoding matrix. The first three keep the names
        // every measurement before run 44 used; the rest complete the factorial, which had
        // no f64+Hilbert cell at all and so could not separate the curve from the
        // representation. See `VopcArm::matrix`.
        //
        //   arm                    position   curve     encodings
        //   4a-ordering-only       f64        Morton    default
        //   4a-int-coords          i32        Morton    default
        //   4a-hilbert             i32        Hilbert   default
        //   4a-f64-hilbert         f64        Hilbert   default
        //   4a-*-pco               as above             Pco
        Box::new(vopc::VopcArm::default()),
        Box::new(vopc::VopcArm::with_scaled_coords()),
        Box::new(vopc::VopcArm::with_decimal_coords()),
        Box::new(vopc::VopcArm::with_hilbert()),
        Box::new(vopc::VopcArm::matrix(
            "4a-f64-hilbert",
            vopc_repr::GeoF64,
            crate::morton::CurveKind::Hilbert,
            vortex::Encodings::Default,
        )),
        Box::new(vopc::VopcArm::matrix(
            "4a-pco",
            vopc_repr::GeoF64,
            crate::morton::CurveKind::Morton,
            vortex::Encodings::Pco,
        )),
        Box::new(vopc::VopcArm::matrix(
            "4a-int-pco",
            vopc_repr::ScaledI32,
            crate::morton::CurveKind::Morton,
            vortex::Encodings::Pco,
        )),
        Box::new(vopc::VopcArm::matrix(
            "4a-hilbert-pco",
            vopc_repr::ScaledI32,
            crate::morton::CurveKind::Hilbert,
            vortex::Encodings::Pco,
        )),
        Box::new(vopc::VopcArm::matrix(
            "4a-f64-hilbert-pco",
            vopc_repr::GeoF64,
            crate::morton::CurveKind::Hilbert,
            vortex::Encodings::Pco,
        )),
        Box::new(vopc::VopcArm::with_duplicated_axes()),
        Box::new(Pending::new(
            "4b-cell-aligned",
            "Morton-prefix boundary alignment",
            "a custom LayoutStrategy; the only arm needing code upstream cannot supply",
            true,
        )),
        Box::new(Pending::new(
            "4c-anisotropic",
            "per-axis Morton scaling at ~50:1 aspect ratio",
            "arm 4a plus a per-axis bit allocation, which crate::morton already supports",
            true,
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_in_comparison_order() {
        let names: Vec<_> = registry().iter().map(|a| a.name()).collect();
        assert_eq!(names[0], "0-laz");
        assert_eq!(names[1], "1-copc");
        assert_eq!(names.last().copied(), Some("4c-anisotropic"));
    }

    #[test]
    fn every_arm_declares_what_it_isolates() {
        for arm in registry() {
            assert!(
                !arm.isolates().is_empty(),
                "arm {} does not say what it isolates",
                arm.name()
            );
        }
    }

    #[test]
    fn pending_arms_error_rather_than_panic() {
        let pending = Pending::new("x", "y", "z", false);
        let err = pending
            .build(Path::new("/nonexistent"), Path::new("/tmp"))
            .unwrap_err();
        assert!(err.to_string().contains("not implemented"));
    }

    #[test]
    fn implemented_arms_are_recorded_deliberately() {
        // Tightening this list is how the harness records progress: when an arm lands,
        // it is added here on purpose rather than by accident.
        let implemented =
        [
            "0-laz",
            "1-copc",
            "2-parquet",
            "3-vortex",
            "3s-vortex-1chunk",
            "4a-ordering-only",
            "4a-int-coords",
            "4a-hilbert",
        ];
        let names: Vec<_> = registry().iter().map(|a| a.name()).collect();
        for name in implemented {
            assert!(names.contains(&name), "{name} missing from the registry");
        }
    }
}
