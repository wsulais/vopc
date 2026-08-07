// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! What would a VOPC level-of-detail refinement return, before any file is written?
//!
//! The refinement metric counts rows returned, which depends only on the level
//! assignment — not on how those rows are stored. So the selectivity question can be
//! answered from `LevelAssignment` alone, and the file plumbing only has to be built if
//! the answer is competitive.

use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::LOD_REFINE_STEPS;
use vopc_bench::centred_window;
use vopc_bench::columns::Columns;
use vopc_bench::measure::Inputs;
use vopc_bench::morton::Axis;
use vopc_bench::morton::Curve;
use vopc_bench::vopc::LevelAssignment;

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let cols = Columns::from_las(&inputs.tile)?;
    let bounds = cols.bounds().expect("tile has points");
    let window = centred_window(bounds, DEFAULT_WINDOW_FRACTION);

    let zmin = cols.z.iter().copied().fold(f64::INFINITY, f64::min);
    let zmax = cols.z.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    // Isotropic in x and y, fewer bits in z: the tile is 32 x 32 x 1.8 m, so spending
    // equal depth on z would subdivide empty space. This is arm 4c's mechanism used at
    // its mildest; a truly isotropic run is the control.
    let make = |bx: u8, by: u8, bz: u8| Curve {
        kind: Default::default(),
        axes: [
            Axis { bits: bx, min: bounds.0, max: bounds.2 },
            Axis { bits: by, min: bounds.1, max: bounds.3 },
            Axis { bits: bz, min: zmin, max: zmax },
        ],
    };

    let flat = cols
        .x
        .iter()
        .zip(&cols.y)
        .filter(|(x, y)| window.contains(**x, **y))
        .count() as u64
        * LOD_REFINE_STEPS;

    const COPC: u64 = 30_929;

    // A curve fitted to the data: every axis spans its own range, so no depth is spent
    // subdividing space the data never occupies.
    let fitted = |bx: u8, by: u8, bz: u8| Curve {
        kind: Default::default(),
        axes: [
            Axis { bits: bx, min: bounds.0, max: bounds.2 },
            Axis { bits: by, min: bounds.1, max: bounds.3 },
            Axis { bits: bz, min: zmin, max: zmax },
        ],
    };

    // A cube-rooted curve: every axis spans the SAME world extent, centred on the data.
    // This is the constraint COPC actually labours under, and the honest control for the
    // anisotropy claim — the tile is 32 x 32 x 1.8 m, so a cube leaves the data filling
    // about 6% of its z extent.
    let cube = |bits: u8| {
        let span = (bounds.2 - bounds.0).max(bounds.3 - bounds.1).max(zmax - zmin);
        let axis = |lo: f64, hi: f64| {
            let mid = (lo + hi) / 2.0;
            Axis { bits, min: mid - span / 2.0, max: mid + span / 2.0 }
        };
        Curve {
            kind: Default::default(),
            axes: [
                axis(bounds.0, bounds.2),
                axis(bounds.1, bounds.3),
                axis(zmin, zmax),
            ],
        }
    };

    let refine = |curve: Curve, capacity: usize| -> (u64, usize, u8) {
        let a = LevelAssignment::build(&cols, curve, capacity);
        let mut total = 0u64;
        for step in 0..LOD_REFINE_STEPS {
            total += (0..cols.len())
                .filter(|i| {
                    u64::from(a.levels()[*i]) <= step && window.contains(cols.x[*i], cols.y[*i])
                })
                .count() as u64;
        }
        let level0 = a.levels().iter().filter(|l| **l == 0).count();
        (total, level0, a.levels().iter().copied().max().unwrap_or(0))
    };

    println!("flat arms: {flat}    COPC (lossless): {COPC}\n");

    // Requested capacity is NOT a fidelity control: the occupancy pre-pass derives the
    // effective capacity from the data AND the curve, so two curves at the same requested
    // capacity return different row counts. Each configuration therefore has to be
    // matched to COPC on its own before anything else about it is compared.
    let match_to_copc = |curve: Curve, label: &str| {
        let mut best = (0usize, u64::MAX, 0usize, 0u8);
        for capacity in [
            125usize, 250, 375, 500, 750, 1000, 1500, 2000, 3000, 4000, 6000, 8000,
        ] {
            let (total, level0, depth) = refine(curve, capacity);
            if total.abs_diff(COPC) < best.1.abs_diff(COPC) {
                best = (capacity, total, level0, depth);
            }
        }
        println!(
            "  {label}  capacity={:>5}  refine={:>7}  ({:>5.2}x COPC)  level0={:>5}  depth={:>2}",
            best.0,
            best.1,
            best.1 as f64 / COPC as f64,
            best.2,
            best.3
        );
        best
    };

    println!("--- each configuration tuned to COPC's row count independently ---");
    match_to_copc(fitted(12, 12, 12), "fitted      12/12/12");
    match_to_copc(cube(12), "cube-rooted 12/12/12");
    match_to_copc(fitted(15, 15, 6), "fitted      15/15/6 ");
    Ok(())
}
