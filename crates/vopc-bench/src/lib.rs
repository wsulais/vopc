// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Benchmark harness comparing LAZ, COPC, Parquet, Vortex and VOPC.
//!
//! The comparison design, its arms and its honesty constraints live in
//! `prototypes/PROTOTYPE-vopc-vs-copc/NOTES.md`. This crate is the machinery that
//! executes it; the reasoning about *what* to measure belongs in that document and is
//! not duplicated here.
//!
//! # Why two benchmarking frameworks
//!
//! They answer different questions and the design needs both.
//!
//! - **Criterion** (`benches/queries.rs`) measures wall-clock time, which is what a user
//!   experiences. It is also the only one that can see IO, and therefore the only one
//!   that can distinguish a cold cache from a warm one. It is correspondingly noisy on a
//!   ZFS pool with an ARC.
//! - **gungraun/callgrind** (`benches/decode_cost.rs`) counts instructions and cache
//!   events deterministically. It cannot see IO at all, which is exactly what makes it
//!   useful: it isolates decode cost from everything else, answering the first honesty
//!   constraint — whether a win over LAZ is really "LAZ is slow to arithmetic-decode"
//!   rather than "the layout is better". A deterministic count also does not care what
//!   the ARC was holding.
//!
//! Reporting only wall-clock would leave the decode question unanswerable; reporting
//! only instruction counts would hide the IO behaviour that motivates a cloud-optimised
//! format in the first place.

#![forbid(unsafe_code)]

pub mod arm;
pub mod arms;
pub mod columns;
pub mod ooc;
pub mod spill;
pub mod extra;
pub mod measure;
pub mod morton;
pub mod scaled_point;
pub mod vopc;

pub use arm::Arm;
pub use arm::QueryResults;
pub use arm::Window;

/// The level-of-detail cut used by query 1 unless overridden.
///
/// Deliberately shallow: a viewport read is the case level-of-detail exists to serve, and
/// a deep cut would measure a full scan wearing a window's clothing.
pub const DEFAULT_LEVEL: u8 = 3;

/// Height band used by both height-pushdown cases, in metres.
///
/// The tile's Z runs 0.01–1.83 m — normalised height above ground rather than elevation
/// (`docs/findings/dataset-block003.md`) — so this band selects the mid-canopy and is
/// selective without being empty. Applied to `z` and to `HeightAboveGround` alike so the
/// two differ only in which column carries the value.
pub const HEIGHT_BAND: (f64, f64) = (0.5, 1.5);

/// ASPRS classification code for ground.
///
/// Low cardinality and spatially clustered, which is the case where separating LAS's
/// packed flag bytes into typed columns should pay off most.
pub const CLASSIFICATION_GROUND: u8 = 2;

/// Threshold for the sparse, scattered attribute predicate.
pub const VERTICALITY_THRESHOLD: f32 = 0.9;

/// Levels a viewer descends through in the refinement case: 0 through [`DEFAULT_LEVEL`].
pub const LOD_REFINE_STEPS: u64 = DEFAULT_LEVEL as u64 + 1;

/// Rows a format with no level column must return across a refinement sequence.
///
/// It cannot produce a coarse sample, so the only correct answer at every step is the
/// full-detail window — `steps` times the window's population. A levelled format returns
/// a prefix at each step and totals far less.
#[must_use]
pub fn flat_lod_refine(window_rows: u64) -> u64 {
    window_rows * LOD_REFINE_STEPS
}

/// Horizontal bounds of a source tile, as `(min_x, min_y, max_x, max_y)`.
pub type Bounds = (f64, f64, f64, f64);

/// A centred window covering `side_fraction` of each horizontal axis.
///
/// Derived from the file's own bounds rather than written as absolute coordinates.
/// Hardcoding a window is how a harness silently measures nothing: this tile is in a
/// projected system with a large false easting, so a window written for a
/// zero-origin extent falls outside the data entirely and every count comes back
/// zero — which reads as "pruned efficiently" rather than as "wrong".
#[must_use]
pub fn centred_window(bounds: Bounds, side_fraction: f64) -> Window {
    let (min_x, min_y, max_x, max_y) = bounds;
    let (cx, cy) = ((min_x + max_x) / 2.0, (min_y + max_y) / 2.0);
    let (hx, hy) = (
        (max_x - min_x) * side_fraction / 2.0,
        (max_y - min_y) * side_fraction / 2.0,
    );
    Window { min_x: cx - hx, min_y: cy - hy, max_x: cx + hx, max_y: cy + hy }
}

/// Side fraction giving a window of about one sixteenth of the tile's area.
///
/// Small enough that pruning has something to do, large enough to return a meaningful
/// number of points at a shallow level.
pub const DEFAULT_WINDOW_FRACTION: f64 = 0.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centred_window_is_centred_and_scaled() {
        let w = centred_window((0.0, 0.0, 32.0, 32.0), 0.25);
        assert_eq!(w.min_x, 12.0);
        assert_eq!(w.max_x, 20.0);
        assert_eq!(w.min_y, 12.0);
        assert_eq!(w.max_y, 20.0);
    }

    #[test]
    fn centred_window_survives_a_large_false_easting() {
        // The regression this function exists for: a projected tile whose origin is
        // nowhere near zero must still get a window inside its own data.
        let bounds = (352_301.0, 3_023_445.0, 352_333.0, 3_023_477.0);
        let w = centred_window(bounds, 0.25);
        assert!(w.min_x > bounds.0 && w.max_x < bounds.2);
        assert!(w.min_y > bounds.1 && w.max_y < bounds.3);
        assert!(w.contains((bounds.0 + bounds.2) / 2.0, (bounds.1 + bounds.3) / 2.0));
    }
}
