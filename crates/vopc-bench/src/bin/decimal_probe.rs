// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Whether the decimal arm's pruning gap is a property of decimals or of block sizing.
//!
//! Run 59 measured the decimal arm decoding 49 chunks where the integer arm decodes 40, for the
//! same window and the same filtered row count. Run 60 attributed it to the column-level zone
//! node the extension path adds and the decimal path lacks.
//!
//! That attribution cannot be right. The extra node holds `Min`/`Max` over an extension whose
//! storage is a struct, and `min_max` returns `None` for a struct — `minmax_supported_dtype`
//! excludes it — so the node's statistics are null. It also holds no `GeometryAabb`, because
//! `zone_stat_default` binds that only for `is_native_geometry` and
//! `io.geovortex.point.scaled` is not one. A node whose statistics are null prunes nothing.
//!
//! The candidate that does fit both of run 60's loose ends — 9 extra visited chunks AND 95 extra
//! flat nodes — is block sizing. Coalescing targets a byte size, so a block's row span depends on
//! element width: an `i32` axis holds twice the rows of a `Decimal(18, s)` axis, whose canonical
//! form is `i64`. Twice the blocks is twice the splits, which is more nodes and finer chunks. That
//! is the confound `block_row_cap`'s own documentation warns about.
//!
//! This binary reports, for the current environment, what each arm's file is made of and what a
//! windowed scan visits. Run it twice: once bare, once with `VOPC_BLOCK_ROWS=49152` to cap rows
//! per block so both arms block identically. If the gap is blocking, it closes.

use anyhow::Context as _;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arm::Artifact;
use vopc_bench::arm::QueryCase;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;
use vortex::file::OpenOptionsSessionExt;
use vortex::layout::DynLayout;

/// Count layout nodes by encoding id.
fn walk(layout: &dyn DynLayout, counts: &mut Vec<(String, usize)>) {
    let id = layout.encoding_id().as_ref().to_string();
    match counts.iter_mut().find(|(name, _)| *name == id) {
        Some((_, n)) => *n += 1,
        None => counts.push((id, 1)),
    }
    for child in layout.children().unwrap_or_default() {
        walk(child.as_ref(), counts);
    }
}

/// `(flat nodes, zoned nodes)` in the file's inline layout tree.
fn nodes(artifact: &Artifact) -> anyhow::Result<(usize, usize)> {
    let session = arm3::session();
    let rt = arm3::runtime()?;
    rt.block_on(async {
        let file = session.open_options().open_path(&artifact.path).await?;
        let mut counts = vec![];
        walk(file.footer().layout().as_ref(), &mut counts);
        let of = |id: &str| {
            counts
                .iter()
                .find(|(name, _)| name == id)
                .map_or(0, |(_, n)| *n)
        };
        anyhow::Ok((of("vortex.flat"), of("vortex.zoned")))
    })
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let window = centred_window(inputs.source_bounds()?, DEFAULT_WINDOW_FRACTION);
    let reps: usize = std::env::var("VOPC_BENCH_REPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);

    println!(
        "\nVOPC_BLOCK_ROWS={} VOPC_ROW_BLOCK={} VOPC_BLOCK_TARGET={}",
        std::env::var("VOPC_BLOCK_ROWS").unwrap_or_else(|_| "unset".into()),
        std::env::var("VOPC_ROW_BLOCK").unwrap_or_else(|_| "unset".into()),
        std::env::var("VOPC_BLOCK_TARGET").unwrap_or_else(|_| "unset".into()),
    );
    println!(
        "{:<22} {:>9} {:>7} {:>7} {:>7} {:>8} {:>8} {:>9} {:>11} {:>11}",
        "arm", "bytes", "flat", "zoned", "splits", "visited", "empty", "rows", "window_lod",
        "lod_refine"
    );

    for arm in [
        VopcArm::with_scaled_coords(),
        VopcArm::with_decimal_coords(),
    ] {
        let dir = tempfile::TempDir::new()?;
        let artifact = arm.build(&inputs.tile, dir.path())?;
        let (flat, zoned) = nodes(&artifact)?;

        let classification =
            || ::vortex::array::expr::get_item("classification", ::vortex::array::expr::root());
        // The denominator has to be the split count of the scan being measured, not of some
        // other scan. Splits are the union of the boundaries of every column a scan touches,
        // so a filter on x and y contributes the position column's blocks whether or not the
        // projection names it. Projecting the same columns with no filter registers the same
        // splits and prunes nothing, which is exactly the baseline.
        let axes = ::vortex::array::expr::pack(
            [
                ("c", classification()),
                ("x", arm3::stored_axis(&artifact, "x")?),
                ("y", arm3::stored_axis(&artifact, "y")?),
            ],
            ::vortex::array::dtype::Nullability::NonNullable,
        );
        let splits =
            arm3::VortexArm::scan_fold(&artifact, Some(axes), None, 0u64, |acc, _, _| {
                Ok(acc + 1)
            })?;

        // The pushed window predicate is what a zone map can prune against. A batch that
        // survives it but carries no rows is a chunk the zone map failed to eliminate, so
        // `empty` isolates pruning quality from the data's own distribution.
        let predicate =
            arm3::window_predicate(&artifact, window).context("building the window predicate")?;
        let (visited, empty, rows) = arm3::VortexArm::scan_fold(
            &artifact,
            Some(classification()),
            Some(predicate),
            (0u64, 0u64, 0u64),
            |(c, e, r), chunk, _| {
                let len = chunk.len() as u64;
                Ok((c + 1, e + u64::from(len == 0), r + len))
            },
        )?;

        let mut times = [f64::INFINITY; 2];
        for (slot, case) in [QueryCase::WindowLod, QueryCase::LodRefine].into_iter().enumerate() {
            for _ in 0..reps {
                let t = std::time::Instant::now();
                arm.query_case(&artifact, case, window, DEFAULT_LEVEL)?;
                times[slot] = times[slot].min(t.elapsed().as_secs_f64() * 1e3);
            }
        }

        println!(
            "{:<22} {:>9} {flat:>7} {zoned:>7} {splits:>7} {visited:>8} {empty:>8} {rows:>9} \
             {:>10.3}ms {:>10.3}ms",
            arm.name(),
            artifact.size.total,
            times[0],
            times[1],
        );
    }
    println!();
    Ok(())
}
