// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! What the affine ALP patch is worth, measured through the real file writer.
//!
//! `VORTEX_ALP_AFFINE=0` restores upstream 0.83.0's model — a decimal exponent pair with no
//! base — so both encodings are measured from one build, on one input, in one cache state.
//!
//! Columns are written whole, through `session.write_options()`, so the number is a file on
//! disk and not an estimate: every stage the real path applies (repartition, zone maps,
//! BtrBlocks, bit-packing) applies here too.
//!
//! The input is generated rather than read. A LAS reader computes exactly
//! `fl(fl(raw * scale) + offset)`, so reproducing that formula reproduces the
//! floating-point structure the patch exists to exploit — which is the only property of the
//! real data that matters here. `--tile <path>` measures a real file instead when one is
//! available.

use std::path::Path;

use anyhow::Context as _;
use vopc_bench::arms::vortex as arm3;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::stream::ArrayStreamExt;
use vortex::array::validity::Validity;
use vortex::buffer::Buffer;
use vortex::buffer::ByteBufferMut;

/// One axis of a LAS-shaped column: integer counts through the reader's own arithmetic.
///
/// `step_max` sets how far consecutive points move. Real scan lines advance a few counts at
/// a time, and it is that locality — not the span — that a bit-packer converts into bytes,
/// so the walk matters more than the range.
fn quantised(scale: f64, offset: f64, first: i64, step_max: u64, n: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(n);
    let mut count = first;
    let mut state: u64 = 0x2545_F491_4F6C_DD1D;
    for _ in 0..n {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        count += ((state >> 33) % step_max.max(1)) as i64;
        // The producer's own operation order: multiply, round, add, round.
        let scaled = count as f64 * scale;
        out.push(scaled + offset);
    }
    out
}

fn write_column(values: &[f64], dir: &Path, name: &str) -> anyhow::Result<u64> {
    let array = PrimitiveArray::new(Buffer::copy_from(values), Validity::NonNullable).into_array();
    let array: ArrayRef = arm3::chunk(array, Some(8192))?;
    let path = dir.join(format!("{name}.vortex"));
    let session = arm3::session();
    let rt = arm3::runtime()?;
    let mut bytes = ByteBufferMut::empty();
    rt.block_on(async {
        arm3::write_options(&session)
            .write(&mut bytes, array.to_array_stream())
            .await
    })
    .context("writing column")?;
    std::fs::write(&path, bytes.as_slice())?;
    Ok(std::fs::metadata(&path)?.len())
}

/// Read the column back and demand every value bit-for-bit.
///
/// A size number for a lossy encoding is worse than no number, so the round trip is checked
/// here rather than assumed from the unit tests.
fn verify(values: &[f64], dir: &Path, name: &str) -> anyhow::Result<()> {
    use vortex::array::VortexSessionExecute;
    use vortex::file::OpenOptionsSessionExt;

    let session = arm3::session();
    let mut ctx = session.create_execution_ctx();
    let raw = std::fs::read(dir.join(format!("{name}.vortex")))?;
    let rt = arm3::runtime()?;
    let got = rt.block_on(async {
        session
            .open_options()
            .open_buffer(Buffer::copy_from(raw.as_slice()).into_byte_buffer())?
            .scan()?
            .into_array_stream()?
            .read_all()
            .await
    })?;
    let got = got.execute::<PrimitiveArray>(&mut ctx)?;
    let got = got.as_slice::<f64>();
    anyhow::ensure!(got.len() == values.len(), "row count changed on the way back");
    for (i, (a, b)) in got.iter().zip(values).enumerate() {
        anyhow::ensure!(
            a.to_bits() == b.to_bits(),
            "row {i}: read back {a} for {b} — the encoding is lossy and its size means nothing"
        );
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    let affine = std::env::var("VORTEX_ALP_AFFINE").as_deref() != Ok("0");
    let n = 2_000_000usize;

    println!(
        "affine ALP {}   —   {n} values per column, written through the real file writer",
        if affine { "ON" } else { "off (upstream 0.83.0)" }
    );
    println!(
        "{:<44} {:>14} {:>10}",
        "column", "bytes", "bits/value"
    );

    // Each case names a shape that reaches a reader as `integer * scale + offset`.
    let cases: Vec<(&str, Vec<f64>)> = vec![
        (
            "UTM easting, 0.1 mm  (LAS block1)",
            quantised(0.0001, 357987.787454567, 2_186_875, 40, n),
        ),
        (
            "UTM northing, 0.1 mm (LAS block1)",
            quantised(0.0001, 3018428.934100859, 1_500_000, 40, n),
        ),
        (
            "height, 0.1 mm, offset near zero",
            quantised(0.0001, 1.7837299490347505, -20_000, 40, n),
        ),
        (
            "local grid, 1 cm, zero offset",
            quantised(0.01, 0.0, 0, 40, n),
        ),
        (
            "GPS time, 1 us, week-scale offset",
            quantised(0.000001, 1_234_567_890.123456, 0, 40, n),
        ),
        (
            "fixed-point price, 1 cent",
            quantised(0.01, 0.0, 1_000, 5, n),
        ),
    ];

    let mut total_on = 0u64;
    for (label, values) in &cases {
        let name = "col";
        let bytes = write_column(values, dir.path(), name)?;
        verify(values, dir.path(), name)?;
        total_on += bytes;
        println!(
            "{label:<44} {bytes:>14} {:>10.2}",
            8.0 * bytes as f64 / values.len() as f64
        );
    }
    println!("{:<44} {total_on:>14}", "total");

    // The comparison the upstream argument turns on. `EVIDENCE.txt` run 20 proposed
    // changing GeoArrow's coordinate dtype to an integer because `f64` cost 2.7x; run 24
    // showed the integer container itself was worth only 1.26x of that. If an affine `f64`
    // now matches the integer column, the dtype proposal is unnecessary and the whole
    // saving is available without diverging from the interchange format.
    println!("\n=== against storing the integers outright ===");
    println!(
        "{:<44} {:>14} {:>14} {:>9}",
        "column", "f64", "i32", "f64 / i32"
    );
    for (label, values) in &cases {
        // The counts the producer started from, recovered exactly.
        let (scale, offset) = match *label {
            l if l.starts_with("UTM easting") => (0.0001, 357987.787454567),
            l if l.starts_with("UTM northing") => (0.0001, 3018428.934100859),
            l if l.starts_with("height") => (0.0001, 1.7837299490347505),
            l if l.starts_with("local grid") => (0.01, 0.0),
            l if l.starts_with("GPS time") => (0.000001, 1_234_567_890.123456),
            _ => (0.01, 0.0),
        };
        let raw: Vec<i64> = values.iter().map(|v| ((v - offset) / scale).round() as i64).collect();
        if raw.iter().any(|k| i32::try_from(*k).is_err()) {
            println!("{label:<44} {:>14} {:>14} {:>9}", "-", "out of i32", "-");
            continue;
        }
        let raw: Vec<i32> = raw.into_iter().map(|k| k as i32).collect();
        let as_f64 = write_column(values, dir.path(), "f")?;
        let ints =
            PrimitiveArray::new(Buffer::copy_from(&raw), Validity::NonNullable).into_array();
        let ints = arm3::chunk(ints, Some(8192))?;
        let path = dir.path().join("i.vortex");
        let session = arm3::session();
        let rt = arm3::runtime()?;
        let mut bytes = ByteBufferMut::empty();
        rt.block_on(async {
            arm3::write_options(&session)
                .write(&mut bytes, ints.to_array_stream())
                .await
        })?;
        std::fs::write(&path, bytes.as_slice())?;
        let as_i32 = std::fs::metadata(&path)?.len();
        println!(
            "{label:<44} {as_f64:>14} {as_i32:>14} {:>8.2}x",
            as_f64 as f64 / as_i32 as f64
        );
    }
    Ok(())
}
