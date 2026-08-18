// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Out-of-core conversion of a survey too large to hold in memory.
//!
//! The benchmark arms build their artifacts in core: `Columns::from_las` materialises every
//! `las::Point` and then every column built from them, which was measured at 262 bytes per
//! point across a whole arm build. That puts this machine's ceiling near 72 M points and a
//! 177.8 M-point survey at roughly 46 GB, so the large blocks could not be measured at all.
//!
//! This converts such a file by streaming: `Columns::stream_las` yields fixed-size batches,
//! and both writers here accept a sequence of batches, so peak memory is set by the batch
//! rather than by the file. Both ingests build their columns through the same function, so
//! an artifact produced here is comparable with one the harness produced in core — which is
//! the only thing that makes a scaling curve across the two meaningful.
//!
//! The output is written into the benchmark's artifact cache with a matching fingerprint
//! sidecar, so `cargo bench --bench queries` picks it up as though it had built it.
//!
//! ## What this does NOT do yet
//!
//! Only the FLAT arms — Parquet and unordered Vortex. The VOPC arms need a global
//! level-major, curve-ordered row order, which out of core means a distribution sort:
//! a counting pass for occupancy, level assignment from it, partition by curve-key range,
//! sort within each partition, and concatenate. That is the next step, and it will carry
//! the curve as a parameter so Morton and Hilbert can be compared on size and on queries.
//! See `docs/findings/out-of-core-ingest.md`.
//!
//! ```text
//! ingest <source.laz|copc> <arm> [batch_rows]
//!   arm: 2-parquet | 3-vortex
//! ```

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use vopc_bench::arm::Artifact;
use vopc_bench::columns::Columns;
use vopc_bench::measure::SizeReport;
use vopc_bench::measure::Tile;
use vopc_bench::measure::artifact_root;
use vopc_bench::measure::tile_dir;

/// Rows per ingest batch.
///
/// At roughly 262 bytes per point through the in-core path, four million rows is about a
/// gigabyte of transient columns — large enough that per-batch overhead is irrelevant and
/// small enough that the peak is bounded well under this machine.
const DEFAULT_BATCH_ROWS: u64 = 4_000_000;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let src = PathBuf::from(
        args.next().context("usage: ingest <source.laz> <arm> [batch_rows]")?,
    );
    let arm = args.next().context("usage: ingest <source.laz> <arm> [batch_rows]")?;
    let batch_rows =
        args.next().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_BATCH_ROWS);

    anyhow::ensure!(src.exists(), "no such file: {}", src.display());
    let tile = Tile::new(src.clone());
    let dir = tile_dir(&artifact_root(), &tile)?;

    eprintln!(
        "ingesting {} as {arm}\n  into {}\n  batches of {batch_rows} rows",
        src.display(),
        dir.display()
    );
    let started = std::time::Instant::now();

    let (path, points) = match arm.as_str() {
        "2-parquet" => parquet(&src, &dir, batch_rows)?,
        "3-vortex" => vortex(&src, &dir, batch_rows)?,
        // The ordered arms, through the curve-key distribution sort in `ooc`.
        other => vopc(&src, &dir, other)?,
    };

    let elapsed = started.elapsed();
    let size = SizeReport::total_only(&path)?;
    let artifact = Artifact { path: path.clone(), points, size };
    vopc_bench::measure::record_prebuilt(&arm, &tile, &dir, &artifact)?;

    println!(
        "{arm}  {points} points  {} bytes  {:.2} B/pt  {:.1}s  {:.2} M pts/s",
        artifact.size.total,
        artifact.size.total as f64 / points as f64,
        elapsed.as_secs_f64(),
        points as f64 / elapsed.as_secs_f64() / 1e6,
    );
    Ok(())
}

/// Stream into a Parquet file, one row group per batch.
fn parquet(src: &Path, dir: &Path, batch_rows: u64) -> anyhow::Result<(PathBuf, u64)> {
    use parquet::arrow::ArrowWriter;
    use parquet::basic::Compression;
    use parquet::basic::ZstdLevel;
    use parquet::file::properties::WriterProperties;

    let path = dir.join("arm2.parquet");
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .build();

    // The writer needs a schema before the first batch, and the schema depends on which
    // optional columns the source carries, so it is taken from the first batch and every
    // later batch is held to it. A mid-file change would corrupt the file silently.
    let mut writer: Option<ArrowWriter<File>> = None;
    let mut schema = None;
    let mut done = 0u64;
    let total = Columns::stream_las(src, batch_rows, |batch| {
        let rb = vopc_bench::arms::parquet::to_record_batch(batch)?;
        let w = match writer.as_mut() {
            Some(w) => w,
            None => {
                let f = File::create(&path)
                    .with_context(|| format!("creating {}", path.display()))?;
                schema = Some(rb.schema());
                writer.insert(ArrowWriter::try_new(f, rb.schema(), Some(props.clone()))?)
            }
        };
        anyhow::ensure!(
            schema.as_ref() == Some(&rb.schema()),
            "batch schema changed mid-file; refusing to write a file whose row groups \
             disagree"
        );
        w.write(&rb)?;
        done += rb.num_rows() as u64;
        progress(done);
        Ok(())
    })?;
    writer.context("source produced no points")?.close()?;
    eprintln!();
    Ok((path, total))
}

/// Stream into a Vortex file, one chunk per batch.
///
/// The writer consumes an `ArrayStream` and the ingest is a synchronous callback loop, so
/// the two are joined by a bounded channel: the ingest thread blocks once the writer is a
/// few batches behind, which is what keeps this out of core rather than merely chunked.
fn vortex(src: &Path, dir: &Path, batch_rows: u64) -> anyhow::Result<(PathBuf, u64)> {
    use vopc_bench::arms::vortex as arm3;

    let path = dir.join("3-vortex.vortex");
    let (tx, rx) = std::sync::mpsc::sync_channel::<::vortex::array::ArrayRef>(2);

    let src = src.to_path_buf();
    let producer = std::thread::spawn(move || -> anyhow::Result<u64> {
        let mut done = 0u64;
        let total = Columns::stream_las(&src, batch_rows, |batch| {
            let array = arm3::table(batch, None)?;
            done += batch.len() as u64;
            progress(done);
            tx.send(array).map_err(|_| anyhow::anyhow!("writer stopped early"))?;
            Ok(())
        })?;
        Ok(total)
    });

    arm3::write_stream(&path, rx)?;
    eprintln!();
    let total = producer.join().map_err(|_| anyhow::anyhow!("ingest thread panicked"))??;
    Ok((path, total))
}

/// One of the ordered arms, out of core.
///
/// The arm's own `build` needs every column resident. This holds only the curve key and the
/// assigned level — nine bytes a point — and spills the points exactly once. See
/// [`vopc_bench::ooc`].
fn vopc(src: &Path, dir: &Path, name: &str) -> anyhow::Result<(PathBuf, u64)> {
    use vopc_bench::arms::vortex::Encodings;
    use vopc_bench::arms::vortex::CoordRepr;
    use vopc_bench::morton::CurveKind;

    // The matrix, spelled out rather than parsed, so an unknown name is refused instead of
    // silently becoming the default configuration.
    let (curve, repr, enc) = match name {
        "4a-ordering-only" => (CurveKind::Morton, CoordRepr::GeoF64, Encodings::Default),
        "4a-int-coords" => (CurveKind::Morton, CoordRepr::ScaledI32, Encodings::Default),
        "4a-hilbert" => (CurveKind::Hilbert, CoordRepr::ScaledI32, Encodings::Default),
        "4a-f64-hilbert" => (CurveKind::Hilbert, CoordRepr::GeoF64, Encodings::Default),
        "4a-pco" => (CurveKind::Morton, CoordRepr::GeoF64, Encodings::Pco),
        "4a-int-pco" => (CurveKind::Morton, CoordRepr::ScaledI32, Encodings::Pco),
        "4a-hilbert-pco" => (CurveKind::Hilbert, CoordRepr::ScaledI32, Encodings::Pco),
        "4a-f64-hilbert-pco" => (CurveKind::Hilbert, CoordRepr::GeoF64, Encodings::Pco),
        "4a-decimal-coords" => (CurveKind::Morton, CoordRepr::Decimal, Encodings::Default),
        "4a-decimal-pco" => (CurveKind::Morton, CoordRepr::Decimal, Encodings::Pco),
        other => anyhow::bail!(
            "arm {other} has no out-of-core path. Supported: the flat arms 2-parquet and \
             3-vortex, and the ordered arms 4a-ordering-only, 4a-int-coords, 4a-hilbert, \
             4a-f64-hilbert, 4a-decimal-coords and each of their -pco forms."
        ),
    };

    let path = dir.join(format!("{name}.vortex"));
    let scratch = dir.join(format!(".scratch-{name}"));
    let out = vopc_bench::ooc::ingest(
        src,
        &path,
        &scratch,
        curve,
        vopc_bench::vopc::MATCHED_BITS,
        vopc_bench::vopc::MATCHED_NODE_CAPACITY,
        enc,
        repr,
    )?;
    std::fs::remove_dir_all(&scratch).ok();
    Ok((path, out.points))
}

fn progress(done: u64) {
    eprint!("\r  {done} points");
}
