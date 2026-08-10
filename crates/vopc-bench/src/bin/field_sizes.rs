// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Per-field compressed sizes for the Vortex arms, and the bytes each query must touch.
//!
//! `Footer::compressed_field_sizes` attributes every segment to the deepest field path
//! that references it, so this is the writer's own accounting rather than an estimate —
//! and far cheaper than run 7's technique of writing each column to its own file.
//!
//! Bytes-per-query is computed statically, as the on-disk size of the columns a query
//! must read. That is the right quantity for a fidelity-matched comparison: it does not
//! depend on cache state, readahead, or how much of a segment a reader happens to buffer.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context as _;
use vopc_bench::arm::Arm;
use vopc_bench::arm::QueryCase;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::arms::vortex::VortexArm;
use vopc_bench::measure::Inputs;
use vopc_bench::measure::build_primary;
use vortex::VortexSessionDefault;
use vortex::file::OpenOptionsSessionExt;
use vortex::session::VortexSession;

/// Compressed bytes per top-level field.
fn field_sizes(path: &Path) -> anyhow::Result<BTreeMap<String, u64>> {
    let session = VortexSession::default();
    vortex_geo::initialize(&session);
    let bytes = std::fs::read(path)?;
    let file = session
        .open_options()
        .open_buffer(vortex::buffer::Buffer::copy_from(bytes.as_slice()).into_byte_buffer())?;
    let sizes = file.footer().compressed_field_sizes()?;

    if std::env::var("FIELD_SIZES_RAW").is_ok() {
        eprintln!("--- raw paths for {} ---", path.display());
        for (p, size) in sizes.iter() {
            eprintln!("  {p:<40} {size:>12}");
        }
    }

    // Roll every nested path up to its top-level field: `position.x` and `scan.angle` are
    // costs of `position` and `scan` for the purpose of deciding what a query reads.
    //
    // The map already contains a rollup entry at every interior path — `$.position` holds
    // the sum of `$.position.$x`, `$.position.$y` and `$.position.$z` — so only the
    // one-part paths may be summed. Adding the children as well double-counts every
    // shredded column, which is exactly what it did before the shredding patch made
    // `position` an interior path rather than a leaf.
    //
    // Deeper paths are kept under their dotted name so a case that reads one axis can be
    // priced as `position.z` rather than as the whole geometry column.
    let mut rolled: BTreeMap<String, u64> = BTreeMap::new();
    for (path, size) in sizes.iter() {
        let parts = path.parts();
        if parts.is_empty() {
            continue;
        }
        let name = parts
            .iter()
            .map(|p| format!("{p}").trim_start_matches('$').to_string())
            .collect::<Vec<_>>()
            .join(".");
        if parts.len() == 1 {
            *rolled.entry(name).or_default() += size;
        } else {
            rolled.insert(name, size);
        }
    }
    Ok(rolled)
}

/// The columns a query case must read.
fn columns_for(case: QueryCase) -> &'static [&'static str] {
    match case {
        QueryCase::FullScan => &[],
        QueryCase::WindowLod | QueryCase::LodRefine => &["position", "level"],
        // No level column: this case bounds by the window alone.
        QueryCase::WindowOnly => &["position"],
        // One axis, not the whole geometry column — reachable only once the layout shreds
        // the extension. `position` is the fallback when it does not; see `read_bytes`.
        QueryCase::HeightBandZ => &["position.z"],
        QueryCase::HeightAboveGround => &["HeightAboveGround"],
        QueryCase::ClassificationGround => &["classification"],
        QueryCase::Verticality => &["Verticality"],
        QueryCase::TreeIdHistogram => &["tree_id"],
    }
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let dir = tempfile::TempDir::new()?;

    // Chunk size is the lever most likely to matter for a monotonic column: a
    // frame-of-reference encoding stores the offset from a per-chunk base, so a narrower
    // chunk spans a narrower range and needs fewer bits per value.
    if std::env::var("VOPC_FIELD_SIZES_CHUNK_SWEEP").is_ok() {
        println!("=== morton cost against chunk size ===");
        for rows in [512usize, 2048, 8192, 32768] {
            let arm = VopcArm { chunk_rows: Some(rows), ..VopcArm::default() };
            let artifact = arm.build(&inputs.tile, dir.path())?;
            let sizes = field_sizes(&artifact.path)?;
            println!(
                "  chunk {rows:>6} rows   morton={:>10}  ({:.2} B/pt)   file={:>11}",
                sizes.get("morton").copied().unwrap_or(0),
                sizes.get("morton").copied().unwrap_or(0) as f64 / artifact.points as f64,
                artifact.size.total
            );
        }
        println!();
    }

    // Key-space occupancy is the driver of the Morton column's cost: a key wide enough
    // to be sparse gives large, near-random deltas, while a key the data saturates gives
    // deltas of zero or one. Widening the key per axis is the cheapest way to vary it.
    if std::env::var("VOPC_KEY_WIDTH_SWEEP").is_ok() {
        println!("=== Morton cost against key width (5,627,177 points) ===");
        for b in [6u8, 8, 10, 12, 14, 16] {
            let arm = VopcArm { bits: (b, b, b), ..VopcArm::default() };
            let artifact = arm.build(&inputs.tile, dir.path())?;
            let sizes = field_sizes(&artifact.path)?;
            let key_space = 2f64.powi(i32::from(b) * 3);
            let m = sizes.get("morton").copied().unwrap_or(0);
            println!(
                "  {:>2} bits/axis ({:>2} total)  occupancy={:>9.2e}  morton={:>10}  {:.2} B/pt",
                b,
                b as u32 * 3,
                5_627_177f64 / key_space,
                m,
                m as f64 / 5_627_177.0
            );
        }
        println!();
    }

    let arms: Vec<(&str, Box<dyn Arm>)> = vec![
        ("3-vortex", Box::new(VortexArm::chunked())),
        ("4a-ordering-only", Box::new(VopcArm::default())),
        ("4a-full-key", Box::new(VopcArm::with_full_key())),
        ("4a-cell-L6", Box::new(VopcArm::with_cell_id(6, "4a-cell-L6"))),
        ("4a-cell-L8", Box::new(VopcArm::with_cell_id(8, "4a-cell-L8"))),
        ("4a-cell-L10", Box::new(VopcArm::with_cell_id(10, "4a-cell-L10"))),
    ];

    let mut all: BTreeMap<&str, (BTreeMap<String, u64>, u64)> = BTreeMap::new();
    for (name, arm) in &arms {
        let artifact = build_primary(arm.as_ref(), &inputs).context("building arm")?;
        let sizes = field_sizes(&artifact.path)?;
        all.insert(name, (sizes, artifact.size.total));
    }

    println!("=== compressed bytes per field ===");
    let fields: Vec<String> = {
        let mut f: Vec<String> = all.values().flat_map(|(s, _)| s.keys().cloned()).collect();
        f.sort();
        f.dedup();
        f
    };
    for (name, (sizes, total)) in &all {
        println!(
            "{:<20} morton/cell={:>10}  total={:>11}  ({:.2} B/pt)",
            name,
            sizes.get("morton").copied().unwrap_or(0),
            total,
            *total as f64 / 5_627_177.0
        );
    }
    for (name, (_, total)) in &all {
        println!("{name} total on disk: {total}");
    }

    // EXACT for queries that scan a whole column (tree_id_histogram, verticality,
    // classification). An UPPER BOUND for spatially or level-pruned queries
    // (window_lod, lod_refine, height_band_z), because it counts the whole column where
    // a real read would skip zones the predicate falsifies. Comparing a pruned VOPC
    // figure against COPC's would therefore flatter COPC; comparing the full-column
    // figures is sound.
    println!("\n=== bytes a query must read, per case ===");
    println!("(exact for full-column scans; an upper bound where pruning applies)");
    println!("{:<24} {:>14} {:>14}", "case", "3-vortex", "4a-vopc");
    for case in QueryCase::all() {
        let cost = |arm: &str| -> u64 {
            let (sizes, total) = &all[arm];
            let wanted = columns_for(case);
            if wanted.is_empty() {
                return *total;
            }
            // A dotted name that the file does not shred falls back to its parent column,
            // which is what such a read actually costs there: all three axes for one.
            wanted
                .iter()
                .filter_map(|c| {
                    sizes.get(*c).or_else(|| sizes.get(c.split('.').next().unwrap_or(c)))
                })
                .sum()
        };
        println!(
            "{:<24} {:>14} {:>14}",
            case.label(),
            cost("3-vortex"),
            cost("4a-ordering-only")
        );
    }
    Ok(())
}
