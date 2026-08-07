// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Wall-clock per arm per query case, with speed-up against the LAZ baseline.
//!
//! Criterion (`benches/queries.rs`) remains the rigorous instrument; this produces the
//! comparison table in one pass, which criterion's per-group statistics make impractical
//! when six arms each decode 5.6 M points.
//!
//! Warm cache only, and said so rather than assumed: `/tank` is ZFS and its ARC cannot
//! be evicted by an unprivileged process.

use std::time::Duration;
use std::time::Instant;

use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arm::Artifact;
use vopc_bench::arm::QueryCase;
use vopc_bench::arms;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;

/// Median of `n` runs, to blunt scheduler noise without pretending to be criterion.
fn median_time(reps: usize, mut f: impl FnMut() -> anyhow::Result<u64>) -> (Duration, u64) {
    let mut times = Vec::with_capacity(reps);
    let mut answer = 0;
    for _ in 0..reps {
        let start = Instant::now();
        match f() {
            Ok(v) => {
                times.push(start.elapsed());
                answer = v;
            }
            Err(_) => return (Duration::MAX, 0),
        }
    }
    times.sort();
    (times[times.len() / 2], answer)
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let dir = tempfile::TempDir::new()?;
    let window = centred_window(inputs.source_bounds()?, DEFAULT_WINDOW_FRACTION);
    let reps: usize = std::env::var("VOPC_BENCH_REPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);

    println!("=== encode, and size ===");
    println!("{:<20} {:>10} {:>14} {:>8}", "arm", "encode", "bytes", "B/pt");
    let mut built: Vec<(String, Box<dyn Arm>, Artifact)> = Vec::new();
    for arm in arms::registry() {
        let start = Instant::now();
        match arm.build(&inputs.tile, dir.path()) {
            Ok(a) => {
                println!(
                    "{:<20} {:>9.2?} {:>14} {:>8.2}",
                    arm.name(),
                    start.elapsed(),
                    a.size.total,
                    a.size.bytes_per_point(a.points)
                );
                built.push((arm.name().to_string(), arm, a));
            }
            Err(e) => println!("{:<20} unavailable: {e}", arm.name()),
        }
    }

    println!("\n=== query time (median of {reps}), warm cache ===");
    print!("{:<24}", "case");
    for (name, _, _) in &built {
        print!(" {:>18}", name);
    }
    println!();

    for case in QueryCase::all() {
        // The baseline is whichever arm reads the delivered format, so speed-up is
        // measured against what someone has today rather than against the best arm.
        let mut baseline: Option<Duration> = None;
        print!("{:<24}", case.label());
        for (name, arm, artifact) in &built {
            let (t, rows) = median_time(reps, || {
                arm.query_case(artifact, case, window, DEFAULT_LEVEL)
            });
            if name == "0-laz" {
                baseline = Some(t);
            }
            if t == Duration::MAX {
                print!(" {:>18}", "n/a");
                continue;
            }
            let speedup = baseline.map_or(1.0, |b| b.as_secs_f64() / t.as_secs_f64());
            print!(" {:>11.3?}x{:>5.1}", t, speedup);
            let _ = rows;
        }
        println!();
    }

    println!("\n=== rows returned (correctness, and what the hierarchy buys) ===");
    print!("{:<24}", "case");
    for (name, _, _) in &built {
        print!(" {:>18}", name);
    }
    println!();
    for case in QueryCase::all() {
        print!("{:<24}", case.label());
        for (_, arm, artifact) in &built {
            let rows = arm
                .query_case(artifact, case, window, DEFAULT_LEVEL)
                .unwrap_or(0);
            print!(" {:>18}", rows);
        }
        println!();
    }
    println!("\nArms with a hierarchy answer window_lod and lod_refine as a PREFIX;");
    println!("flat arms return the full-detail window, which is the only answer they have.");
    for (name, arm, _) in &built {
        if arm.has_levels() {
            println!("  hierarchical: {name}");
        }
    }
    Ok(())
}
