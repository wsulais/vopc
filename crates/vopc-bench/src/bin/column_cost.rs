// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Which columns does the `(level, morton)` ordering make bigger, and which smaller?
//!
//! Arm 4a is 16.6 MB larger than the same data unordered, and the ordering columns alone
//! do not account for it. Rather than walk a layout tree for per-column sizes, this
//! writes each column to its own file twice — once in file order, once in Morton order —
//! and compares. Crude, but it isolates the cost exactly, and a single-column file's size
//! is that column's cost with nothing else mixed in.

use std::path::Path;

use anyhow::Context as _;
use vortex::array::IntoArray as _;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::columns::Columns;
use vopc_bench::measure::Inputs;
use vopc_bench::vopc::LevelAssignment;
use vopc_bench::vopc::MATCHED_BITS;
use vopc_bench::vopc::MATCHED_NODE_CAPACITY;
use vopc_bench::vopc::fitted_curve;

/// A column set of the same length with every value constant.
///
/// Constant columns compress to almost nothing, so a file built from this plus one real
/// column measures that column and little else. Cleaner than leaving columns empty, which
/// the struct builders reject, and cleaner than subtracting a baseline.
fn flattened(cols: &Columns) -> Columns {
    let n = cols.len();
    Columns {
        transforms: cols.transforms,
        source_format: cols.source_format,
        x: vec![0.0; n],
        y: vec![0.0; n],
        z: vec![0.0; n],
        intensity: vec![0; n],
        return_number: vec![0; n],
        return_count: vec![0; n],
        classification: vec![0; n],
        synthetic: vec![false; n],
        key_point: vec![false; n],
        withheld: vec![false; n],
        overlap: vec![false; n],
        scan_angle: vec![0; n],
        scan_direction: vec![false; n],
        edge_of_flight_line: vec![false; n],
        scanner_channel: vec![0; n],
        user_data: vec![0; n],
        point_source_id: vec![0; n],
        gps_time: if cols.has_gps_time() { vec![0.0; n] } else { Vec::new() },
        red: if cols.has_color() { vec![0; n] } else { Vec::new() },
        green: if cols.has_color() { vec![0; n] } else { Vec::new() },
        blue: if cols.has_color() { vec![0; n] } else { Vec::new() },
        extra: Vec::new(),
    }
}

/// Write a file carrying one real column against a constant background.
fn size_of(name: &str, cols: &Columns, dir: &Path) -> anyhow::Result<u64> {
    let mut only = flattened(cols);
    match name {
        "position" => {
            only.x = cols.x.clone();
            only.y = cols.y.clone();
            only.z = cols.z.clone();
        }
        "intensity" => only.intensity = cols.intensity.clone(),
        "classification" => only.classification = cols.classification.clone(),
        "gps_time" => only.gps_time = cols.gps_time.clone(),
        "point_source_id" => only.point_source_id = cols.point_source_id.clone(),
        "user_data" => only.user_data = cols.user_data.clone(),
        "scan_angle" => only.scan_angle = cols.scan_angle.clone(),
        "color" => {
            only.red = cols.red.clone();
            only.green = cols.green.clone();
            only.blue = cols.blue.clone();
        }
        "returns" => {
            only.return_number = cols.return_number.clone();
            only.return_count = cols.return_count.clone();
        }
        other => {
            if let Some(v) = cols.extra_column(other) {
                only.extra = vec![(other.to_string(), v.clone())];
            }
        }
    }
    let array = arm3::chunk(arm3::table(&only, None)?, Some(8192))?;
    let path = dir.join(format!("{name}.vortex"));
    let session = arm3::session();
    let rt = arm3::runtime()?;
    let mut bytes = vortex::buffer::ByteBufferMut::empty();
    rt.block_on(async {
        use vortex::array::stream::ArrayStreamExt;
        use vortex::file::WriteOptionsSessionExt;
        session.write_options().write(&mut bytes, array.to_array_stream()).await
    })?;
    std::fs::write(&path, bytes.as_slice())?;
    Ok(std::fs::metadata(&path)?.len())
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let cols = Columns::from_las(&inputs.tile)?;
    let bounds = cols.bounds().context("no points")?;
    let zmin = cols.z.iter().copied().fold(f64::INFINITY, f64::min);
    let zmax = cols.z.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    let curve = fitted_curve(bounds, (zmin, zmax), MATCHED_BITS);
    let sorted = LevelAssignment::build(&cols, curve, MATCHED_NODE_CAPACITY).apply(&cols);

    let dir = tempfile::TempDir::new()?;
    // The constant background itself costs something; measure it once and subtract.
    let empty = flattened(&cols);
    let floor = size_of("__none__", &empty, dir.path())?;

    let mut names: Vec<String> = vec![
        "position".into(),
        "intensity".into(),
        "classification".into(),
        "gps_time".into(),
        "point_source_id".into(),
        "user_data".into(),
        "scan_angle".into(),
        "color".into(),
        "returns".into(),
    ];
    names.extend(cols.extra.iter().map(|(n, _)| n.clone()));

    println!(
        "{:<20} {:>12} {:>12} {:>10}  effect",
        "column", "file order", "morton order", "delta"
    );
    let mut worse = 0i64;
    let mut better = 0i64;
    for name in &names {
        let a = size_of(name, &cols, dir.path())?.saturating_sub(floor);
        let b = size_of(name, &sorted.columns, dir.path())?.saturating_sub(floor);
        let delta = b as i64 - a as i64;
        if delta > 0 { worse += delta } else { better += delta }
        println!(
            "{:<20} {:>12} {:>12} {:>+10}  {}",
            name,
            a,
            b,
            delta,
            if delta > 0 { "WORSE under ordering" } else { "better" }
        );
    }
    println!("\ntotal worse: {worse:+}   total better: {better:+}   net: {:+}", worse + better);

    // The ordering columns themselves, measured rather than inferred by subtraction.
    let empty = flattened(&cols);
    let with_ordering = {
        let array = arm3::chunk(
            arm3::table(&empty, Some((
                vortex::array::arrays::PrimitiveArray::new(
                    vortex::buffer::Buffer::copy_from(&sorted.level),
                    vortex::array::validity::Validity::NonNullable,
                ).into_array(),
                Some({
                    use vortex::array::IntoArray;
                    let narrow: Vec<u32> = sorted.morton.iter().map(|k| *k as u32).collect();
                    vortex::array::arrays::PrimitiveArray::new(
                        vortex::buffer::Buffer::copy_from(&narrow),
                        vortex::array::validity::Validity::NonNullable,
                    ).into_array()
                }),
            )))?,
            Some(8192),
        )?;
        let path = dir.path().join("ordering.vortex");
        let session = arm3::session();
        let rt = arm3::runtime()?;
        let mut bytes = vortex::buffer::ByteBufferMut::empty();
        rt.block_on(async {
            use vortex::array::stream::ArrayStreamExt;
            use vortex::file::WriteOptionsSessionExt;
            session.write_options().write(&mut bytes, array.to_array_stream()).await
        })?;
        std::fs::write(&path, bytes.as_slice())?;
        std::fs::metadata(&path)?.len()
    };
    let ordering_cost = with_ordering.saturating_sub(floor);
    println!(
        "\nordering columns (level u8 + morton u64): {ordering_cost} bytes, {:.2} B/point",
        ordering_cost as f64 / cols.len() as f64
    );
    println!(
        "net effect of the ordering: {:+} bytes  ({:.2} B/point)",
        ordering_cost as i64 + worse + better,
        (ordering_cost as i64 + worse + better) as f64 / cols.len() as f64
    );
    Ok(())
}
