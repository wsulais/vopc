// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Size and compression reporter — query 5, plus the coordinate-cost question.
//!
//! Deliberately not a benchmark. Size on disk is a deterministic property of an
//! artifact, so measuring it with a timing harness would add noise to a number that has
//! none. Emits JSON so results can be diffed across runs.

use std::path::PathBuf;

use anyhow::Context as _;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::QueryResults;
use vopc_bench::arms;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::centred_window;
use vopc_bench::measure::CoordinateCostReport;
use vopc_bench::measure::Inputs;
use vopc_bench::measure::build_primary;

#[derive(serde::Serialize)]
struct ArmRow {
    arm: &'static str,
    isolates: &'static str,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_because: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_per_point: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    points: Option<u64>,
    /// Query results are deterministic values, so they are reported here rather than
    /// only inferred from timings. Cross-arm disagreement is a correctness failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<QueryResults>,
}

#[derive(serde::Serialize)]
struct Report {
    tile: PathBuf,
    arms: Vec<ArmRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinate_cost: Option<CoordinateCostReport>,
    notes: Vec<&'static str>,
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover().context("locating benchmark inputs")?;
    let out_dir = tempfile::TempDir::new().context("creating scratch directory")?;

    let window = centred_window(inputs.source_bounds()?, DEFAULT_WINDOW_FRACTION);
    let mut rows = Vec::new();
    let mut coordinate_cost = None;

    for arm in arms::registry() {
        match build_primary(arm.as_ref(), &inputs) {
            Ok(artifact) => {
                let results = arm.query(&artifact, window, DEFAULT_LEVEL).ok();
                // The coordinate-cost question is only answerable for arms that expose a
                // position column size. Where they do not, it stays absent rather than
                // being guessed at.
                if let Some(position) = artifact.size.position {
                    coordinate_cost
                        .get_or_insert_with(|| CoordinateCostReport::new(artifact.points, position));
                }
                rows.push(ArmRow {
                    arm: arm.name(),
                    isolates: arm.isolates(),
                    available: true,
                    unavailable_because: None,
                    total_bytes: Some(artifact.size.total),
                    bytes_per_point: Some(artifact.size.bytes_per_point(artifact.points)),
                    points: Some(artifact.points),
                    results,
                });
            }
            Err(err) => rows.push(ArmRow {
                arm: arm.name(),
                isolates: arm.isolates(),
                available: false,
                unavailable_because: Some(format!("{err:#}")),
                total_bytes: None,
                bytes_per_point: None,
                points: None,
                results: None,
            }),
        }
    }

    let report = Report {
        tile: inputs.tile.clone(),
        arms: rows,
        coordinate_cost,
        notes: vec![
            "Size comparisons are like-for-like only while every arm carries the same \
             fields; RFC-0002:C-ROUNDTRIP requires VOPC to be lossless against its LAS source.",
            "Coordinates are f64 per RFC-0001:C-COLUMNS 3, which is 24 B/point against LAS's \
             packed 12 B. `coordinate_cost.recovery_ratio` is how much of that ALP recovered.",
        ],
    };

    println!("{}", serde_json::to_string_pretty(&report)?);

    if let Some(cost) = &report.coordinate_cost {
        eprintln!(
            "coordinate cost: {:.2}x recovery, f64 {} free",
            cost.recovery_ratio(),
            if cost.f64_is_free() { "is" } else { "is NOT" }
        );
    }
    Ok(())
}
