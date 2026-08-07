// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Extract a bounded subset of a COPC into a LAZ tile the harness can measure.
//!
//! The source blocks are 1.1 to 2.7 billion points. The columnar arms materialise every
//! column, which at roughly 55 bytes per point is tens of gigabytes — far past what this
//! machine has. COPC, however, decodes only the octree nodes a bounds selection touches,
//! so a subset can be pulled without reading the whole file.
//!
//! The result is a genuine replication on different data, not on the same data at
//! greater scale. Say which when quoting it.
//!
//! Points are streamed to the writer rather than collected: a 30-million-point subset is
//! several gigabytes as `las::Point` values, and buffering it would reintroduce the very
//! limit this binary exists to work around.

use anyhow::Context as _;
use copc_rs::BoundsSelection;
use copc_rs::CopcReader;
use copc_rs::LodSelection;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let src = args.next().context("usage: extract <copc> <dest.laz> [side_metres]")?;
    let dest = args.next().context("usage: extract <copc> <dest.laz> [side_metres]")?;
    let side: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(64.0);

    let mut reader = CopcReader::from_path(&src)?;
    let header = reader.header().clone();
    let b = header.bounds();
    let (cx, cy) = ((b.min.x + b.max.x) / 2.0, (b.min.y + b.max.y) / 2.0);

    // A centred square, so the subset sits in the densest part of the survey rather than
    // at an edge where a window would be half empty. Full Z range: the vertical extent is
    // what distinguishes these blocks from one another, and clipping it would erase that.
    let sel = copc_rs::Bounds {
        min: las09::Vector { x: cx - side / 2.0, y: cy - side / 2.0, z: b.min.z },
        max: las09::Vector { x: cx + side / 2.0, y: cy + side / 2.0, z: b.max.z },
    };

    let mut out = las09::Builder::from(header.version());
    out.point_format = *header.point_format();
    out.transforms = *header.transforms();
    // Carry the CRS across. `CopcWriter` refuses a header with no CRS VLR, so a tile
    // written without one cannot serve as the COPC arm's input — and a point cloud whose
    // coordinates have no stated reference system is not a point cloud anyone should
    // benchmark. The COPC and LASzip VLRs are dropped: both describe the *source*
    // file's layout and would be wrong here.
    for vlr in header.all_vlrs() {
        let id = vlr.user_id.to_lowercase();
        if id == "copc" || id == "laszip encoded" {
            continue;
        }
        out.vlrs.push(vlr.clone());
    }
    let mut writer = las09::Writer::from_path(&dest, out.into_header()?)?;

    let mut n = 0u64;
    for point in reader.points(LodSelection::All, BoundsSelection::Within(sel))? {
        writer.write_point(point)?;
        n += 1;
    }
    writer.close()?;
    anyhow::ensure!(n > 0, "no points in the selected window");

    println!(
        "{src} -> {dest}  {n} points, {side:.0} m square centred at ({cx:.1}, {cy:.1}), \
         z [{:.2}, {:.2}]",
        b.min.z, b.max.z
    );
    Ok(())
}
