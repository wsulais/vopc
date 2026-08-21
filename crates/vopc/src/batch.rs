// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

use vortex::array::ArrayRef;
use vortex::array::ExecutionCtx;
use vortex::array::arrays::DecimalArray;
use vortex::array::arrays::ExtensionArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use arrow_array::Array as _;
use vortex::array::dtype::DecimalType;
use vortex::buffer::Buffer;

use crate::Error;
use crate::Result;

/// The `(scale, offset)` recovering a coordinate from one stored integer.
///
/// `decode` is the arithmetic a LAS reader performs, and it is two roundings rather than one: a
/// fused multiply-add rounds once and does not reproduce it. The round trip is asserted
/// bit-for-bit against source coordinates, so this is a contract and not an implementation
/// detail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    pub scale: f64,
    pub offset: f64,
}

impl Transform {
    #[inline]
    #[must_use]
    pub fn decode(self, raw: i64) -> f64 {
        raw as f64 * self.scale + self.offset
    }
}

/// Stored integers for one axis, at the width the file actually holds.
///
/// The width follows what the compressor narrowed to, not the declared precision, which is why
/// this is an enum rather than one slice type.
#[derive(Debug, Clone)]
pub enum Stored {
    I8(Buffer<i8>),
    I16(Buffer<i16>),
    I32(Buffer<i32>),
    I64(Buffer<i64>),
}

impl Stored {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::I8(b) => b.len(),
            Self::I16(b) => b.len(),
            Self::I32(b) => b.len(),
            Self::I64(b) => b.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One coordinate axis, whatever the file stores.
///
/// Opaque over a private representation enum, so no caller matches on how coordinates are
/// stored — the same guarantee the file format gives, discharged by construction. The fast
/// paths stay reachable as probes: [`Axis::as_f64`] is `Some` only when the file already holds
/// `f64`, and [`Axis::stored`] is `Some` only under a fixed-point representation.
pub struct Axis<'a> {
    inner: AxisRepr<'a>,
}

enum AxisRepr<'a> {
    F64(&'a [f64]),
    Fixed { stored: Stored, transform: Transform },
}

impl<'a> Axis<'a> {
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.inner {
            AxisRepr::F64(s) => s.len(),
            AxisRepr::Fixed { stored, .. } => stored.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Write this axis's coordinates into `out`, which must be at least [`Axis::len`] long.
    ///
    /// THE primitive. The representation is resolved once here and the loop that follows is
    /// monomorphic; a per-element accessor would resolve it per element, putting a branch back
    /// inside the row loop. Per-batch dispatch costs nothing at these lengths.
    ///
    /// # Panics
    /// If `out` is shorter than [`Axis::len`].
    pub fn decode_into(&self, out: &mut [f64]) {
        assert!(
            out.len() >= self.len(),
            "decode_into needs {} slots, got {}",
            self.len(),
            out.len()
        );
        match &self.inner {
            AxisRepr::F64(src) => out[..src.len()].copy_from_slice(src),
            AxisRepr::Fixed { stored, transform } => {
                let t = *transform;
                macro_rules! decode {
                    ($s:expr) => {
                        for (o, raw) in out.iter_mut().zip($s.iter()) {
                            *o = t.decode(i64::from(*raw));
                        }
                    };
                }
                match stored {
                    Stored::I8(b) => decode!(b.as_slice()),
                    Stored::I16(b) => decode!(b.as_slice()),
                    Stored::I32(b) => decode!(b.as_slice()),
                    Stored::I64(b) => {
                        for (o, raw) in out.iter_mut().zip(b.as_slice().iter()) {
                            *o = t.decode(*raw);
                        }
                    }
                }
            }
        }
    }

    /// Coordinates without a copy, where the file already stores them as `f64`.
    #[must_use]
    pub fn as_f64(&self) -> Option<&'a [f64]> {
        match &self.inner {
            AxisRepr::F64(s) => Some(s),
            AxisRepr::Fixed { .. } => None,
        }
    }

    /// The stored integers and their transform, under a fixed-point representation.
    ///
    /// This is the renderer's path: the integers are already relative to the file's own offset,
    /// so they upload to a vertex buffer as they are and the transform belongs in a shader.
    /// Narrowing a decoded `f64` to `f32` instead loses centimetres at survey magnitudes.
    #[must_use]
    pub fn stored(&self) -> Option<(Stored, Transform)> {
        match &self.inner {
            AxisRepr::F64(_) => None,
            AxisRepr::Fixed { stored, transform } => Some((stored.clone(), *transform)),
        }
    }
}

/// The three axes of a batch's position column.
pub struct Coords<'a> {
    pub x: Axis<'a>,
    pub y: Axis<'a>,
    pub z: Axis<'a>,
}

/// A struct-of-arrays batch of points.
///
/// A thin wrapper: [`PointBatch::as_struct`] hands back the host's own array and
/// [`PointBatch::to_record_batch`] hands back Arrow's, so a consumer that wants either keeps
/// its data and stops depending on this crate.
pub struct PointBatch {
    inner: StructArray,
    /// The per-axis transform, where the file's position column needs one to be interpreted.
    transforms: Option<[Transform; 3]>,
    /// Position, executed once when the batch was built.
    ///
    /// Eager rather than lazy so [`PointBatch::coords`] can hand out slices that borrow from
    /// the batch. Executing on demand would return arrays local to the call, and slices into
    /// them could not outlive it.
    axes: Option<[AxisArray; 3]>,
}

/// One executed position axis, at whichever representation the file uses.
enum AxisArray {
    F64(PrimitiveArray),
    Fixed(DecimalArray),
}

impl PointBatch {
    pub(crate) fn new(
        inner: StructArray,
        transforms: Option<[Transform; 3]>,
        ctx: &mut ExecutionCtx,
    ) -> Result<Self> {
        let axes = match inner.unmasked_field_by_name("position").ok() {
            None => None,
            Some(position) => {
                let storage = position_storage(position.clone(), ctx)?;
                let mut one = |name: &str| -> Result<AxisArray> {
                    let field = storage
                        .unmasked_field_by_name(name)
                        .map_err(|_| Error::NoColumn("position axis"))?;
                    if field.dtype().is_decimal() {
                        Ok(AxisArray::Fixed(field.clone().execute::<DecimalArray>(ctx)?))
                    } else {
                        Ok(AxisArray::F64(field.clone().execute::<PrimitiveArray>(ctx)?))
                    }
                };
                Some([one("x")?, one("y")?, one("z")?])
            }
        };
        Ok(Self { inner, transforms, axes })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The host's array for this batch. Zero cost, and every non-position column is an ordinary
    /// typed column its own accessors read correctly.
    #[must_use]
    pub fn as_struct(&self) -> &StructArray {
        &self.inner
    }

    /// One named column, if the batch carries it.
    ///
    /// Returns `None` rather than erroring, because a batch from a projected scan need not carry
    /// every column and an accessor over a projectable column has to admit that.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<ArrayRef> {
        self.inner.unmasked_field_by_name(name).ok().cloned()
    }

    /// This batch as an Arrow `RecordBatch`.
    ///
    /// Position exports as one Arrow type whatever the file stores. Note that the host maps
    /// every decimal to Arrow's 128-bit decimal regardless of precision, so transcribing a
    /// fixed-point column would cost 48 bytes per point against 24 for three `f64` — which is
    /// why this normalises rather than transcribes.
    ///
    /// # Errors
    /// Propagates a conversion the host cannot perform.
    pub fn to_record_batch(
        &self,
        session: &vortex::session::VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> Result<arrow_array::RecordBatch> {
        use vortex::array::IntoArray as _;
        use vortex::arrow::ArrowSessionExt as _;

        let normalised = self.normalised_position(session, ctx)?.into_array();
        // A target field is what makes the geometry column export AS geometry: with `None` the
        // host picks a preferred physical type and ignores extension types entirely, which
        // would flatten the column to three plain f64 fields and drop the reference system.
        let field = session.arrow().to_arrow_field("", normalised.dtype())?;
        let arrow = session.arrow().execute_arrow(normalised, Some(&field), ctx)?;
        let structs = arrow
            .as_any()
            .downcast_ref::<arrow_array::StructArray>()
            .ok_or_else(|| {
                Error::UnknownRepresentation("a batch did not export as an Arrow struct".into())
            })?
            .clone();
        Ok(arrow_array::RecordBatch::from(structs))
    }

    /// Coordinates for this batch, if it carries a position column.
    ///
    /// # Errors
    /// Propagates a decode failure, or a fixed-point column with no transform to read it by.
    pub fn coords(&self) -> Result<Option<Coords<'_>>> {
        let Some(axes) = self.axes.as_ref() else {
            return Ok(None);
        };
        let axis = |i: usize| -> Result<Axis<'_>> {
            Ok(match &axes[i] {
                AxisArray::F64(p) => Axis { inner: AxisRepr::F64(p.as_slice::<f64>()) },
                AxisArray::Fixed(d) => Axis {
                    inner: AxisRepr::Fixed {
                        stored: stored_slice(d)?,
                        transform: self.transforms.ok_or(Error::NoOffset)?[i],
                    },
                },
            })
        };
        Ok(Some(Coords { x: axis(0)?, y: axis(1)?, z: axis(2)? }))
    }

    /// This batch with position replaced by the one exported Arrow type.
    fn normalised_position(
        &self,
        _session: &vortex::session::VortexSession,
        _ctx: &mut ExecutionCtx,
    ) -> Result<StructArray> {
        // Under the geometry representation the column is already the exported type, so nothing
        // is done. Normalising a fixed-point column is not yet implemented and refuses rather
        // than exporting a schema that depends on storage.
        if self.transforms.is_some() {
            return Err(Error::UnknownRepresentation(
                "fixed-point position cannot yet be exported to Arrow; use coords()".into(),
            ));
        }
        Ok(self.inner.clone())
    }
}

/// Resolve a position column to its `Struct<x, y, z>` under either representation.
fn position_storage(position: ArrayRef, ctx: &mut ExecutionCtx) -> Result<StructArray> {
    if position.dtype().is_extension() {
        let ext = position.execute::<ExtensionArray>(ctx)?;
        return Ok(ext.storage_array().clone().execute::<StructArray>(ctx)?);
    }
    Ok(position.execute::<StructArray>(ctx)?)
}

fn stored_slice(d: &DecimalArray) -> Result<Stored> {
    Ok(match d.values_type() {
        DecimalType::I8 => Stored::I8(d.buffer::<i8>()),
        DecimalType::I16 => Stored::I16(d.buffer::<i16>()),
        DecimalType::I32 => Stored::I32(d.buffer::<i32>()),
        DecimalType::I64 => Stored::I64(d.buffer::<i64>()),
        other => {
            return Err(Error::UnknownRepresentation(format!(
                "decimal width {other:?} is not a coordinate width"
            )));
        }
    })
}
