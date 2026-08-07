// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! At what density does VOPC cost the same as COPC?
//!
//! Run 39 left a two-order-of-magnitude hole in the evidence. VOPC costs 1.04x COPC on a
//! real survey at 64 points per square metre and 2.0-2.35x on the 40 m extracts at 11k-42k,
//! and nothing was measured between. Those are also different surveys, so density was
//! confounded with whatever else differs between two projects.
//!
//! This closes both gaps at once by thinning ONE tile. Every decimation keeps the same
//! extent, the same instrument, the same scene and the same header; only the number of
//! points changes. Whatever the ratio does across the sweep is therefore density and not
//! provenance.
//!
//! Decimation takes every `n`-th point in file order. That is a spatially unbiased sample
//! of a tile that is not stored in spatial order, which is what makes it a thinning rather
//! than a crop.
//!
//! ```text
//! density_sweep <tile.laz> <factor>...
//! ```
//!
//! `VOPC_BENCH_COPC_ALLOW_LOSS=1` is set internally: copc-rs 0.5.0 drops roughly one point
//! per million, which would fail the fidelity gate but is irrelevant to bytes per point.

use anyhow::Context as _;
use vopc_bench::arm::Arm;
use vopc_bench::arms::copc::CopcArm;
use vopc_bench::arms::vopc::VopcArm;

fn main() -> anyhow::Result<()> {
    // Size, not fidelity, is the question here; see the module docs.
    // SAFETY: single-threaded, before any arm is built.
    unsafe { std::env::set_var("VOPC_BENCH_COPC_ALLOW_LOSS", "1") };

    let mut args = std::env::args().skip(1);
    let src = args.next().context("usage: density_sweep <tile.laz> <factor>...")?;
    let factors: Vec<u64> = args.filter_map(|a| a.parse().ok()).collect();
    anyhow::ensure!(!factors.is_empty(), "give at least one decimation factor");

    let dir = tempfile::TempDir::new()?;
    let arms: Vec<Box<dyn Arm>> = vec![
        Box::new(CopcArm),
        Box::new(VopcArm::default()),
        Box::new(VopcArm::with_hilbert()),
    ];

    println!(
        "{:>7}{:>13}{:>11}{:>11}{:>11}{:>11}{:>11}",
        "keep", "points", "pts/m2", "copc B/pt", "vopc B/pt", "hilb B/pt", "vopc/copc"
    );
    println!("{}", "-".repeat(75));

    for f in factors {
        let thinned = dir.path().join(format!("thin{f}.laz"));
        let (n, area) = decimate(src.as_ref(), &thinned, f)
            .with_context(|| format!("decimating by {f}"))?;
        if n == 0 {
            continue;
        }

        let mut bpp = Vec::new();
        for arm in &arms {
            let b = arm
                .build(&thinned, dir.path())
                .map(|a| a.size.total as f64 / a.points as f64);
            bpp.push(b.ok());
        }
        let cell = |v: Option<f64>| v.map_or_else(|| format!("{:>11}", "—"), |x| format!("{x:>11.2}"));
        let ratio = match (bpp[0], bpp[1]) {
            (Some(c), Some(v)) => format!("{:>10.2}x", v / c),
            _ => format!("{:>11}", "—"),
        };
        println!(
            "{f:>7}{n:>13}{:>11.0}{}{}{}{ratio}",
            n as f64 / area,
            cell(bpp[0]),
            cell(bpp[1]),
            cell(bpp[2])
        );
        std::fs::remove_file(&thinned).ok();
    }
    Ok(())
}

/// Write every `keep`-th point of `src` to `dst`, returning the count and the XY area.
///
/// The header is carried across verbatim apart from the COPC and LASzip VLRs, which
/// describe the SOURCE file's layout and would be wrong on the output.
fn decimate(
    src: &std::path::Path,
    dst: &std::path::Path,
    keep: u64,
) -> anyhow::Result<(u64, f64)> {
    use las09::Read as _;

    let mut reader = las09::Reader::from_path(src)
        .with_context(|| format!("opening {}", src.display()))?;
    let header = reader.header().clone();
    let b = header.bounds();
    let area = (b.max.x - b.min.x) * (b.max.y - b.min.y);

    let mut out = las09::Builder::from(header.version());
    out.point_format = *header.point_format();
    out.transforms = *header.transforms();
    for vlr in header.all_vlrs() {
        let id = vlr.user_id.to_lowercase();
        if id == "copc" || id == "laszip encoded" {
            continue;
        }
        out.vlrs.push(vlr.clone());
    }
    let mut writer = las09::Writer::from_path(dst, out.into_header()?)?;

    let mut n = 0u64;
    for (i, point) in reader.points().enumerate() {
        if i as u64 % keep == 0 {
            writer.write_point(point?)?;
            n += 1;
        }
    }
    writer.close()?;
    Ok((n, area))
}
