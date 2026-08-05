// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Diagnostic: which points does the COPC build lose?
//!
//! The agreement gate found arm 1 short by ten points out of 5.6M. Ten is small enough
//! to be a boundary condition and large enough not to be chance, so this finds them
//! rather than reasoning about them.

use std::collections::HashMap;

use anyhow::Context as _;
use copc_rs::BoundsSelection;
use copc_rs::CopcReader;
use copc_rs::LodSelection;
use las09::Read as _;

/// Quantised key: raw scaled integers, so comparison is exact rather than float-fuzzy.
fn key(p: &las09::Point) -> (i64, i64, i64) {
    (
        (p.x * 1000.0).round() as i64,
        (p.y * 1000.0).round() as i64,
        (p.z * 1000.0).round() as i64,
    )
}

fn main() -> anyhow::Result<()> {
    let src = std::env::var("VOPC_BENCH_TILE")
        .unwrap_or_else(|_| "/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz".into());
    let copc = std::env::var("VOPC_BENCH_COPC").context("set VOPC_BENCH_COPC")?;

    let mut reader = las09::Reader::from_path(&src)?;
    let header = reader.header().clone();
    let bounds = header.bounds();
    println!(
        "source bounds  x[{}, {}] y[{}, {}] z[{}, {}]",
        bounds.min.x, bounds.max.x, bounds.min.y, bounds.max.y, bounds.min.z, bounds.max.z
    );

    let mut source: HashMap<(i64, i64, i64), i32> = HashMap::new();
    let mut n_src = 0u64;
    for p in reader.points() {
        let p = p?;
        *source.entry(key(&p)).or_default() += 1;
        n_src += 1;
    }

    let mut r = CopcReader::from_path(&copc)?;
    let mut n_copc = 0u64;
    for p in r.points(LodSelection::All, BoundsSelection::All)? {
        *source.entry(key(&p)).or_default() -= 1;
        n_copc += 1;
    }

    println!("source {n_src} points, copc {n_copc} points, delta {}", n_src - n_copc);
    println!("\nmissing points (present in source, absent from COPC):");
    let mut missing: Vec<_> = source.into_iter().filter(|(_, c)| *c > 0).collect();
    missing.sort();
    for ((x, y, z), count) in &missing {
        let (fx, fy, fz) = (*x as f64 / 1000.0, *y as f64 / 1000.0, *z as f64 / 1000.0);
        let at_max = (fx >= bounds.max.x, fy >= bounds.max.y, fz >= bounds.max.z);
        let at_min = (fx <= bounds.min.x, fy <= bounds.min.y, fz <= bounds.min.z);
        println!(
            "  x={fx:.3} y={fy:.3} z={fz:.3}  n={count}  at_max={at_max:?} at_min={at_min:?}"
        );
    }
    println!("\n{} distinct missing positions", missing.len());

    // How crowded are those positions in the source? If a missing position holds many
    // exact duplicates, the cause is a leaf that cannot subdivide further rather than
    // anything to do with bounds.
    let targets: Vec<_> = missing.iter().map(|(k, _)| *k).collect();
    let mut reader = las09::Reader::from_path(&src)?;
    let mut dup: HashMap<(i64, i64, i64), u32> = HashMap::new();
    for p in reader.points() {
        let p = p?;
        let k = key(&p);
        if targets.contains(&k) {
            *dup.entry(k).or_default() += 1;
        }
    }
    println!("\nduplicate count in SOURCE at each missing position:");
    let mut d: Vec<_> = dup.into_iter().collect();
    d.sort();
    for ((x, y, z), n) in d {
        println!(
            "  x={:.3} y={:.3} z={:.3}  {} copies in source",
            x as f64 / 1000.0, y as f64 / 1000.0, z as f64 / 1000.0, n
        );
    }
    Ok(())
}
