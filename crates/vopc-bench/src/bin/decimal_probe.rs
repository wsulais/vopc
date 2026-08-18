// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Two questions run 58 left open about decimal coordinates.
//!
//! **Where the residual comes from.** Run 58 measured decimals 7-14% slower than `i32` on the
//! window-shaped cases and guessed a fixed per-chunk cost — canonicalising
//! `DecimalBytePartsArray` where the integer arm unwraps a bit-packed `i32`. A fixed per-chunk
//! cost grows as chunks shrink, so sweeping `chunk_rows` either shows the delta tracking chunk
//! count or refutes the guess.
//!
//! **Whether pruning suffers.** A decimal position column is a plain struct, so it has no
//! geometry aabb and prunes on per-axis zone maps instead. Counting the chunks a windowed scan
//! actually visits measures that directly: if the aabb mattered, the decimal arm visits more.

use anyhow::Context as _;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arm::QueryCase;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let window = centred_window(inputs.source_bounds()?, DEFAULT_WINDOW_FRACTION);
    let reps: usize = std::env::var("VOPC_BENCH_REPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);

    println!("\n=== residual against chunk size ===");
    println!(
        "{:>10} {:>8} {:>12} {:>12} {:>9} {:>12} {:>12} {:>9}",
        "chunk_rows", "chunks", "int wlod", "dec wlod", "delta", "int lodref", "dec lodref",
        "delta"
    );

    for chunk_rows in [1024usize, 8192, 32_768, 131_072] {
        let mut row: Vec<(f64, f64)> = Vec::new();
        let mut chunks_seen = 0u64;
        for case in [QueryCase::WindowLod, QueryCase::LodRefine] {
            let mut times = [0f64; 2];
            for (slot, arm) in [
                VopcArm { chunk_rows: Some(chunk_rows), ..VopcArm::with_scaled_coords() },
                VopcArm { chunk_rows: Some(chunk_rows), ..VopcArm::with_decimal_coords() },
            ]
            .into_iter()
            .enumerate()
            {
                let dir = tempfile::TempDir::new()?;
                let artifact = arm.build(&inputs.tile, dir.path())?;
                if slot == 0 && case == QueryCase::WindowLod {
                    // Chunk count is a property of the file, not the case.
                    chunks_seen = arm3::VortexArm::scan_fold(
                        &artifact,
                        Some(::vortex::array::expr::get_item(
                            "classification",
                            ::vortex::array::expr::root(),
                        )),
                        None,
                        0u64,
                        |acc, _, _| Ok(acc + 1),
                    )?;
                }
                let mut best = f64::INFINITY;
                for _ in 0..reps {
                    let t = std::time::Instant::now();
                    arm.query_case(&artifact, case, window, DEFAULT_LEVEL)?;
                    best = best.min(t.elapsed().as_secs_f64() * 1e3);
                }
                times[slot] = best;
            }
            row.push((times[0], times[1]));
        }
        let (iw, dw) = row[0];
        let (il, dl) = row[1];
        println!(
            "{chunk_rows:>10} {chunks_seen:>8} {iw:>11.3}ms {dw:>11.3}ms {:>+8.1}% \
             {il:>11.3}ms {dl:>11.3}ms {:>+8.1}%",
            (dw / iw - 1.0) * 100.0,
            (dl / il - 1.0) * 100.0,
        );
    }

    println!("\n=== pruning: chunks a windowed scan visits ===");
    println!(
        "{:<22} {:>8} {:>10} {:>10} {:>8}",
        "arm", "chunks", "visited", "fraction", "rows"
    );
    for arm in [
        VopcArm::default(),
        VopcArm::with_scaled_coords(),
        VopcArm::with_decimal_coords(),
    ] {
        let dir = tempfile::TempDir::new()?;
        let artifact = arm.build(&inputs.tile, dir.path())?;
        let total = arm3::VortexArm::scan_fold(
            &artifact,
            Some(::vortex::array::expr::get_item(
                "classification",
                ::vortex::array::expr::root(),
            )),
            None,
            0u64,
            |acc, _, _| Ok(acc + 1),
        )?;
        // The pushed window predicate is what a zone map can prune against. Chunks that
        // survive it are chunks the scan had to decode.
        let predicate = arm3::window_predicate(&artifact, window)
            .context("building the window predicate")?;
        let (visited, rows) = arm3::VortexArm::scan_fold(
            &artifact,
            Some(::vortex::array::expr::get_item(
                "classification",
                ::vortex::array::expr::root(),
            )),
            Some(predicate),
            (0u64, 0u64),
            |(c, r), chunk, _| Ok((c + 1, r + chunk.len() as u64)),
        )?;
        println!(
            "{:<22} {total:>8} {visited:>10} {:>7.1}% {rows:>8}",
            arm.name(),
            100.0 * visited as f64 / total as f64
        );
    }
    println!();
    Ok(())
}
