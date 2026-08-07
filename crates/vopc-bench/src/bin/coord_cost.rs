// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! What a coordinate costs, by representation and by row order.
//!
//! Run 19 found position to be 56% of a VOPC file on real survey data, and 14.58 bytes per
//! point for three coordinates against LAZ's 6.77 for the entire record. Two suspects: the
//! `f64` storage `vortex-geo` mandates, and the `(level, morton)` sort. This isolates both.
//!
//! LAS does not store coordinates as `f64`. It stores an `i32` per axis and a header
//! transform; the `f64` a reader hands back is the product. Storing the integers is
//! therefore not a lossy shortcut — it is storing what the file actually contained, and
//! `Columns::raw_axis` refuses unless every value round-trips bit-for-bit.
//!
//! Only the position column is written, so the numbers are the column's own cost with no
//! other field's compression mixed in.

use std::path::Path;

use anyhow::Context as _;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::columns::Columns;
use vopc_bench::measure::Inputs;
use vopc_bench::vopc::LevelAssignment;
use vopc_bench::vopc::MATCHED_BITS;
use vopc_bench::morton::CurveKind;
use vopc_bench::vopc::MATCHED_NODE_CAPACITY;
use vopc_bench::vopc::fitted_curve_of;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::arrays::ExtensionArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::extension::ExtensionArrayExt;
use vortex::array::dtype::extension::ExtDType;
use vortex::array::stream::ArrayStreamExt;
use vortex::array::validity::Validity;
use vortex::buffer::Buffer;
use vortex::buffer::ByteBufferMut;
use vortex_geo::extension::GeoMetadata;
use vortex_geo::extension::Point;

/// How the three axes are represented on disk.
#[derive(Clone, Copy)]
enum Repr {
    /// `vortex.geo.point` over `Struct<x, y, z>` of `f64` — the status quo, and the only
    /// form `vortex-geo` accepts: `coordinate.rs` bails on any field that is not
    /// non-nullable `f64`.
    GeoF64,
    /// The same `f64` struct with the extension tag removed, to separate the cost of the
    /// tag from the cost of the dtype.
    PlainF64,
    /// `Struct<x, y, z>` of `i32` — LAS's own representation, with the transform carried
    /// beside it. Cannot be a `vortex.geo.point`.
    ScaledI32,
    /// `f64` with the header offset subtracted — a frame of reference applied by hand,
    /// before the compressor sees the column, and still a `vortex.geo.point`.
    ///
    /// UTM eastings run to seven digits before the decimal point, so a 0.1 mm coordinate
    /// needs eleven significant digits and ALP has to find an exponent that survives all of
    /// them. Subtract the offset and the same value is a few hundred metres at the same
    /// precision — seven digits, an exponent ALP can actually use.
    ///
    /// Exactness is not assumed. By Sterbenz's lemma `x - c` is exact when the two are
    /// within a factor of two of each other, which a coordinate and its own header offset
    /// always are; `CentredF64` verifies the full round trip anyway, per value, and refuses
    /// rather than reporting a size for a lossy encoding.
    CentredF64,
    /// The raw LAS integers, held in an `f64` container.
    ///
    /// Not a usable representation — the column would hold counts where a consumer expects
    /// metres — but the decisive control. If this compresses like `struct<i32>` then the
    /// container is irrelevant and the only thing that matters is whether the VALUES have
    /// integer structure, which makes the upstream ask "recover an affine structure"
    /// rather than "accept an integer dtype".
    RawAsF64,
    /// The raw LAS integers as `i64` — a faithful proxy for what an affine ALP would emit.
    ///
    /// ALP's encoded buffer is `ALPInt` (i64 for f64 input) and is handed to the same
    /// FastLanes frame-of-reference bit-packer everything else uses. An ALP that recovered
    /// `v = k * scale + offset` would therefore write exactly this buffer plus a base in its
    /// per-array metadata, so this measures the patch's output without writing the patch.
    RawAsI64,
    /// `f64` with the column minimum subtracted — the "cheapest first step" run 24
    /// proposed for ALP: reuse the existing exponent search, just move the base.
    ///
    /// Included to test that suggestion rather than assert it. If run 23's diagnosis is
    /// right this must fail for the same reason `CentredF64` failed, and the proposal is
    /// wrong.
    MinCentredF64,
}

impl Repr {
    fn label(self) -> &'static str {
        match self {
            Repr::GeoF64 => "geo.point<f64>",
            Repr::PlainF64 => "struct<f64>",
            Repr::ScaledI32 => "struct<i32>",
            Repr::CentredF64 => "geo<f64> centred",
            Repr::RawAsF64 => "geo<f64> raw-ints",
            Repr::RawAsI64 => "affine-ALP proxy",
            Repr::MinCentredF64 => "geo<f64> min-centred",
        }
    }
}

/// `values` with `offset` subtracted, refusing unless adding it back is bit-exact.
fn centred(values: &[f64], offset: f64) -> anyhow::Result<Vec<f64>> {
    let mut out = Vec::with_capacity(values.len());
    for (i, v) in values.iter().enumerate() {
        let shifted = v - offset;
        anyhow::ensure!(
            (shifted + offset).to_bits() == v.to_bits(),
            "row {i}: {v} does not survive subtracting and re-adding {offset}"
        );
        out.push(shifted);
    }
    Ok(out)
}

fn position(c: &Columns, repr: Repr) -> anyhow::Result<ArrayRef> {
    let f = |v: &Vec<f64>| PrimitiveArray::new(Buffer::copy_from(v), Validity::NonNullable);
    let storage = match repr {
        Repr::MinCentredF64 => {
            let axis = |v: &Vec<f64>| -> anyhow::Result<ArrayRef> {
                let base = v.iter().copied().fold(f64::INFINITY, f64::min);
                let shifted = centred(v, base)?;
                Ok(PrimitiveArray::new(Buffer::copy_from(&shifted), Validity::NonNullable)
                    .into_array())
            };
            StructArray::from_fields(
                [("x", axis(&c.x)?), ("y", axis(&c.y)?), ("z", axis(&c.z)?)].as_slice(),
            )?
            .into_array()
        }
        Repr::RawAsI64 => {
            let axis = |i: usize| -> anyhow::Result<ArrayRef> {
                let raw: Vec<i64> = c.raw_axis(i)?.into_iter().map(i64::from).collect();
                Ok(PrimitiveArray::new(Buffer::copy_from(&raw), Validity::NonNullable)
                    .into_array())
            };
            StructArray::from_fields(
                [("x", axis(0)?), ("y", axis(1)?), ("z", axis(2)?)].as_slice(),
            )?
            .into_array()
        }
        Repr::RawAsF64 => {
            let axis = |i: usize| -> anyhow::Result<ArrayRef> {
                let raw: Vec<f64> = c.raw_axis(i)?.into_iter().map(f64::from).collect();
                Ok(PrimitiveArray::new(Buffer::copy_from(&raw), Validity::NonNullable)
                    .into_array())
            };
            StructArray::from_fields(
                [("x", axis(0)?), ("y", axis(1)?), ("z", axis(2)?)].as_slice(),
            )?
            .into_array()
        }
        Repr::CentredF64 => {
            let axis = |v: &Vec<f64>, i: usize| -> anyhow::Result<ArrayRef> {
                let shifted = centred(v, c.transforms[i].1)?;
                Ok(PrimitiveArray::new(Buffer::copy_from(&shifted), Validity::NonNullable)
                    .into_array())
            };
            StructArray::from_fields(
                [("x", axis(&c.x, 0)?), ("y", axis(&c.y, 1)?), ("z", axis(&c.z, 2)?)]
                    .as_slice(),
            )?
            .into_array()
        }
        Repr::ScaledI32 => {
            let i = |axis: usize| -> anyhow::Result<ArrayRef> {
                let raw = c.raw_axis(axis)?;
                Ok(PrimitiveArray::new(Buffer::copy_from(&raw), Validity::NonNullable)
                    .into_array())
            };
            StructArray::from_fields([("x", i(0)?), ("y", i(1)?), ("z", i(2)?)].as_slice())?
                .into_array()
        }
        _ => StructArray::from_fields(
            [
                ("x", f(&c.x).into_array()),
                ("y", f(&c.y).into_array()),
                ("z", f(&c.z).into_array()),
            ]
            .as_slice(),
        )?
        .into_array(),
    };
    if matches!(
        repr,
        Repr::GeoF64 | Repr::CentredF64 | Repr::RawAsF64 | Repr::MinCentredF64
    ) {
        let dtype = storage.dtype().clone();
        let ext = ExtDType::<Point>::try_new(GeoMetadata { crs: None }, dtype)?;
        return Ok(ExtensionArray::try_new(ext.erased(), storage)?.into_array());
    }
    Ok(storage)
}

fn write(array: ArrayRef, dir: &Path, name: &str) -> anyhow::Result<u64> {
    let array = arm3::chunk(array, Some(8192))?;
    let path = dir.join(format!("{name}.vortex"));
    let session = arm3::session();
    let rt = arm3::runtime()?;
    let mut bytes = ByteBufferMut::empty();
    rt.block_on(async {
        arm3::write_options(&session)
            .write(&mut bytes, array.to_array_stream())
            .await
    })
    .context("writing position column")?;
    std::fs::write(&path, bytes.as_slice())?;
    Ok(std::fs::metadata(&path)?.len())
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let dir = tempfile::TempDir::new()?;

    let file_order = Columns::from_las(&inputs.tile)?;
    let n = file_order.len() as f64;
    let bounds = file_order.bounds().context("source has no points")?;
    let zmin = file_order.z.iter().copied().fold(f64::INFINITY, f64::min);
    let zmax = file_order.z.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let sort_by = |kind: CurveKind| {
        let curve = fitted_curve_of(bounds, (zmin, zmax), MATCHED_BITS, kind);
        LevelAssignment::build(&file_order, curve, MATCHED_NODE_CAPACITY)
            .apply(&file_order)
            .columns
    };
    let morton = sort_by(CurveKind::Morton);
    let hilbert = sort_by(CurveKind::Hilbert);

    let [(sx, ox), (sy, _), (sz, _)] = file_order.transforms;
    println!(
        "{} — {} points, transform scale ({sx}, {sy}, {sz}), x offset {ox}",
        inputs.tile.display(),
        file_order.len()
    );
    println!(
        "{:<16} {:>13} {:>7} {:>13} {:>7} {:>13} {:>7} {:>9}",
        "", "file order", "B/pt", "morton", "B/pt", "hilbert", "B/pt", "H vs M"
    );

    for repr in [
        Repr::GeoF64,
        Repr::PlainF64,
        Repr::CentredF64,
        Repr::MinCentredF64,
        Repr::RawAsF64,
        Repr::RawAsI64,
        Repr::ScaledI32,
    ] {
        let u = write(position(&file_order, repr)?, dir.path(), "u")?;
        let m = write(position(&morton, repr)?, dir.path(), "m")?;
        let h = write(position(&hilbert, repr)?, dir.path(), "h")?;
        println!(
            "{:<16} {u:>13} {:>7.2} {m:>13} {:>7.2} {h:>13} {:>7.2} {:>8.1}%",
            repr.label(),
            u as f64 / n,
            m as f64 / n,
            h as f64 / n,
            100.0 * (h as f64 - m as f64) / m as f64,
        );
    }
    println!(
        "\n`H vs M` is Hilbert against Z-order at the same representation; negative is \
         smaller."
    );
    Ok(())
}
