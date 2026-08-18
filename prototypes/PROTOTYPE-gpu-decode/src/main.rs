// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! PROTOTYPE — THROWAWAY. Delete once `NOTES.md` carries the verdict.
//!
//! # The question
//!
//! Vortex 0.83 ships the *hooks* for GPU decode — `BufferHandle::Device`, a `cudarc`
//! feature, and a writer-side preset `BtrBlocksCompressorBuilder::only_cuda_compatible()`
//! that removes every scheme without a CUDA kernel. It does **not** ship the kernels: no
//! `DeviceBuffer` implementation exists in any published `vortex-*` 0.83 crate, and the
//! `cudarc` feature's entire footprint is one `DeviceRepr` impl for `i256`. So "piggyback
//! on Vortex's GPU support" cannot mean "call their decoder" today.
//!
//! What it *can* mean is: write VOPC files that a CUDA decoder — theirs when it lands, or
//! ours — can decode with no CPU fallback. That is a format decision, and its price is
//! measurable right now, on the CPU, with no CUDA toolkit at all:
//!
//! > **If every column of a VOPC file is restricted to encodings that have a CUDA kernel,
//! > what does it cost in bytes, and which columns lose their best encoding?**
//!
//! The exclusions that matter here are `Delta`, `IntRLE`, `ALPRD`, `Pco`, `Sparse`, and the
//! dict schemes. `Delta` is the interesting one: `morton` is sorted ascending within a
//! level, so delta is exactly the encoding it wants, and upstream excludes it because
//! "its prefix-sum decode is inherently sequential". `RunEnd` survives, so `level` — a
//! non-decreasing run column — should be untouched. That contrast is the thing to check.
//!
//! # Configurations
//!
//! - `default` — the stock compressor. What VOPC writes today.
//! - `pco`     — stock plus Pco for integers and floats. The best CPU encoding available.
//! - `cuda`    — `only_cuda_compatible()`. What a pure-GPU decode path can read.
//! - `cuda+scan` — `cuda` with `Delta` and `ALPRD` put back. **Hypothetical.** Both are
//!   excluded upstream, but neither exclusion is forced by the hardware: a prefix sum is
//!   the canonical GPU scan primitive, and ALP-RD is per-value bit surgery, which is
//!   embarrassingly parallel. This arm prices what a kernel for each would be worth, which
//!   is the number an upstream contribution argument needs.
//!
//! # What this measures, and what it does not
//!
//! `ArrayRef::nbytes()` — the encoded in-memory size of the compressed array, summed over
//! 8192-row chunks. That is not file size: it excludes the layout tree, statistics and
//! segment padding, and it does not model the writer's dict-probe stage. It is the right
//! proxy for *this* question because the restriction acts on scheme selection, which is
//! per-chunk and per-column, and nothing else about the file changes.
//!
//! Run it: `cargo run --release -p prototype-gpu-decode`
//!    or: `cargo run --release -p prototype-gpu-decode -- --coord geo`

use std::collections::BTreeMap;

use anyhow::Context as _;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::columns::Columns;
use vopc_bench::measure::Inputs;
use vopc_bench::vopc::LevelAssignment;
use vopc_bench::vopc::MATCHED_BITS;
use vopc_bench::vopc::MATCHED_NODE_CAPACITY;
use vopc_bench::vopc::fitted_curve;
use vortex::array::ArrayRef;
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::validity::Validity;
use vortex::buffer::Buffer;
use vortex::compressor::BtrBlocksCompressor;
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex_btrblocks::schemes::float::ALPRDScheme;
use vortex_btrblocks::schemes::integer::DeltaScheme;

/// Chunk size the bench arms write at, so scheme selection sees the same sample size.
const CHUNK: usize = 8192;

/// `with_new_scheme` wants a `&'static dyn Scheme`, and `DeltaScheme::new` is `const`.
static DELTA: DeltaScheme = DeltaScheme::new(1.25);

/// Columns a point-cloud renderer binds directly into a vertex or storage buffer.
///
/// This subset decides whether GPU decode buys anything for a *viewer*. If the restriction
/// is free everywhere except the derived-attribute columns, a renderer never pays it — it
/// does not project them.
fn is_render_payload(path: &str) -> bool {
    path.contains("position")
        || path.ends_with(".red")
        || path.ends_with(".green")
        || path.ends_with(".blue")
        || path.ends_with("classification")
        || path.ends_with("intensity")
}

/// Flatten a struct/extension array to its primitive leaves, with dotted paths.
fn leaves(array: &ArrayRef, prefix: &str, out: &mut Vec<(String, ArrayRef)>) {
    let children = array.children();
    if children.is_empty() {
        out.push((prefix.to_owned(), array.clone()));
        return;
    }
    let names = array.children_names();
    for (i, child) in children.iter().enumerate() {
        let name = names.get(i).cloned().unwrap_or_else(|| i.to_string());
        // The extension wrapper contributes a `storage` hop that says nothing.
        let path = if name == "storage" || name.is_empty() {
            prefix.to_owned()
        } else if prefix.is_empty() {
            name
        } else {
            format!("{prefix}.{name}")
        };
        leaves(child, &path, out);
    }
}

/// The encoding cascade as one line, e.g. `for(bitpacked)`.
fn cascade(array: &ArrayRef, depth: usize) -> String {
    let id = array.encoding_id().as_ref().to_string();
    let short = id
        .rsplit('.')
        .next()
        .unwrap_or(&id)
        .to_owned();
    let children = array.children();
    if children.is_empty() || depth == 0 {
        return short;
    }
    let inner: Vec<String> = children.iter().map(|c| cascade(c, depth - 1)).collect();
    // Children that are all bare buffers add noise, not information.
    if inner
        .iter()
        .all(|s| s == "primitive" || s == "bool" || s == "null" || s == "constant")
    {
        return short;
    }
    format!("{short}({})", inner.join(","))
}

/// What one column costs under one compressor.
struct Measured {
    bytes: u64,
    /// Cascade chosen per chunk, counted. A column is not obliged to pick one scheme for
    /// every chunk, and reporting only the widest chunk's choice hid a real difference.
    schemes: BTreeMap<String, usize>,
}

impl Measured {
    /// The cascade most chunks chose, with its share.
    fn dominant(&self) -> String {
        let total: usize = self.schemes.values().sum();
        let (name, n) = self
            .schemes
            .iter()
            .max_by_key(|(_, n)| **n)
            .map(|(k, v)| (k.clone(), *v))
            .unwrap_or_else(|| ("-".to_owned(), 0));
        if n == total || total == 0 {
            name
        } else {
            format!("{name} [{}/{total}]", n)
        }
    }
}

/// Compress one column chunk by chunk.
fn measure(
    column: &ArrayRef,
    compressor: &BtrBlocksCompressor,
    session: &vortex::session::VortexSession,
) -> anyhow::Result<Measured> {
    let mut ctx = session.create_execution_ctx();
    let mut out = Measured { bytes: 0, schemes: BTreeMap::new() };
    let mut start = 0usize;
    while start < column.len() {
        let end = (start + CHUNK).min(column.len());
        let chunk = column.slice(start..end)?;
        let compressed = compressor.compress(&chunk, &mut ctx)?;
        out.bytes += compressed.nbytes();
        *out.schemes.entry(cascade(&compressed, 3)).or_default() += 1;
        start = end;
    }
    Ok(out)
}

/// The four compressor configurations under comparison.
fn configs() -> Vec<(&'static str, BtrBlocksCompressor)> {
    vec![
        ("default", BtrBlocksCompressorBuilder::default().build()),
        (
            "pco",
            BtrBlocksCompressorBuilder::default()
                .with_new_scheme(&vortex_btrblocks::schemes::integer::PcoScheme)
                .with_new_scheme(&vortex_btrblocks::schemes::float::PcoScheme)
                .build(),
        ),
        (
            "cuda",
            BtrBlocksCompressorBuilder::default().only_cuda_compatible().build(),
        ),
        (
            "cuda+scan",
            BtrBlocksCompressorBuilder::default()
                .only_cuda_compatible()
                .with_new_scheme(&DELTA)
                .with_new_scheme(&ALPRDScheme)
                .build(),
        ),
    ]
}

fn coord_repr(name: &str) -> anyhow::Result<arm3::CoordRepr> {
    Ok(match name {
        "geo" => arm3::CoordRepr::GeoF64,
        "scaled" => arm3::CoordRepr::ScaledI32,
        "decimal" => arm3::CoordRepr::Decimal,
        other => anyhow::bail!("unknown --coord {other}; want geo|scaled|decimal"),
    })
}

fn pct(now: u64, was: u64) -> f64 {
    if was == 0 { 0.0 } else { (now as i64 - was as i64) as f64 * 100.0 / was as f64 }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut repr_name = "scaled".to_owned();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--coord" => repr_name = args.next().context("--coord wants a value")?,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let repr = coord_repr(&repr_name)?;

    let inputs = Inputs::discover()?;
    eprintln!("reading {}", inputs.tile.display());
    let cols = Columns::from_las(&inputs.tile)?;
    let bounds = cols.bounds().context("no points")?;
    let zmin = cols.z.iter().copied().fold(f64::INFINITY, f64::min);
    let zmax = cols.z.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    eprintln!("assigning levels over {} points", cols.len());
    let curve = fitted_curve(bounds, (zmin, zmax), MATCHED_BITS);
    let sorted = LevelAssignment::build(&cols, curve, MATCHED_NODE_CAPACITY).apply(&cols);

    // The ordering columns, exactly as `column_cost` builds them: `level` as u8, `morton`
    // narrowed to u32 because MATCHED_BITS is 10/10/10 and a 64-bit key costs more than the
    // ordering saves.
    let level =
        PrimitiveArray::new(Buffer::copy_from(&sorted.level), Validity::NonNullable).into_array();
    let morton_narrow: Vec<u32> = sorted.morton.iter().map(|k| *k as u32).collect();
    let morton =
        PrimitiveArray::new(Buffer::copy_from(&morton_narrow), Validity::NonNullable).into_array();

    let session = arm3::session();
    let table = arm3::table_with(&sorted.columns, Some((level, Some(morton))), repr)?;

    let mut columns = Vec::new();
    leaves(&table, "", &mut columns);

    let configs = configs();
    eprintln!("compressing {} leaf columns under {} configs\n", columns.len(), configs.len());

    let mut results: Vec<(String, Vec<Measured>)> = Vec::new();
    for (path, array) in &columns {
        let mut row = Vec::new();
        for (_, compressor) in &configs {
            row.push(measure(array, compressor, &session)?);
        }
        results.push((path.clone(), row));
    }

    let points = sorted.columns.len() as f64;
    println!(
        "VOPC leaf columns — coord repr {repr_name}, {} points, {CHUNK}-row chunks",
        sorted.columns.len()
    );
    println!("bytes = ArrayRef::nbytes() summed over chunks: encoded payload, not file size");
    println!("* marks a column a point-cloud renderer binds directly\n");
    println!(
        "{:<22} {:>11} {:>11} {:>11} {:>11} {:>8} {:>8}",
        "column", "default", "pco", "cuda", "cuda+scan", "vs dflt", "vs pco"
    );
    println!("{}", "-".repeat(92));

    let mut totals = vec![0u64; configs.len()];
    let mut payload = vec![0u64; configs.len()];

    for (path, row) in &results {
        for (i, m) in row.iter().enumerate() {
            totals[i] += m.bytes;
            if is_render_payload(path) {
                payload[i] += m.bytes;
            }
        }
        println!(
            "{:<22} {:>11} {:>11} {:>11} {:>11} {:>7.0}% {:>7.0}%",
            format!("{}{}", path, if is_render_payload(path) { " *" } else { "" }),
            row[0].bytes,
            row[1].bytes,
            row[2].bytes,
            row[3].bytes,
            pct(row[2].bytes, row[0].bytes),
            pct(row[2].bytes, row[1].bytes),
        );
    }

    println!("{}", "-".repeat(92));
    let line = |label: &str, v: &[u64]| {
        println!(
            "{:<22} {:>11} {:>11} {:>11} {:>11} {:>7.0}% {:>7.0}%",
            label,
            v[0],
            v[1],
            v[2],
            v[3],
            pct(v[2], v[0]),
            pct(v[2], v[1])
        );
    };
    line("TOTAL", &totals);
    line("RENDER PAYLOAD *", &payload);
    println!(
        "\nbytes/point   total: {:.2} default | {:.2} pco | {:.2} cuda | {:.2} cuda+scan",
        totals[0] as f64 / points,
        totals[1] as f64 / points,
        totals[2] as f64 / points,
        totals[3] as f64 / points,
    );
    println!(
        "bytes/point payload: {:.2} default | {:.2} pco | {:.2} cuda | {:.2} cuda+scan",
        payload[0] as f64 / points,
        payload[1] as f64 / points,
        payload[2] as f64 / points,
        payload[3] as f64 / points,
    );
    println!(
        "\nputting Delta and ALPRD back recovers {} bytes ({:.0}% of the restriction's cost)",
        totals[2] - totals[3],
        if totals[2] > totals[0] {
            (totals[2] - totals[3]) as f64 * 100.0 / (totals[2] - totals[0]) as f64
        } else {
            0.0
        }
    );

    // Which schemes the restriction actually swapped, per column, so the verdict names
    // mechanisms rather than columns.
    println!("\nencodings chosen (dominant cascade per column, [n/total] when chunks disagree):");
    println!(
        "{:<22} {:<30} {:<30}",
        "column", "default", "cuda"
    );
    println!("{}", "-".repeat(84));
    for (path, row) in &results {
        let before = row[0].dominant();
        let after = row[2].dominant();
        let mark = if before == after && row[0].bytes == row[2].bytes { "" } else { "  <-- changed" };
        println!("{path:<22} {before:<30} {after:<30}{mark}");
    }

    println!(
        "\n--- record the verdict in prototypes/PROTOTYPE-gpu-decode/NOTES.md, then delete this crate ---"
    );
    Ok(())
}
