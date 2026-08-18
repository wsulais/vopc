// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! `io.geovortex.point.scaled` — a point whose storage is what LAS actually holds.
//!
//! **RETIRED AS A CANDIDATE REPRESENTATION.** `Decimal(p, s)` supersedes it exactly: run 61
//! measures the same bytes, the same blocking, the same splits, the same visited chunks and the
//! same query timings to within 2%, with nothing for a consumer to register and a checked
//! conversion to GeoArrow `f64`. Run 61 also found the one thing this type was supposed to add —
//! a column-level zone statistic — to be EMPTY, because `min_max` returns `None` for struct
//! storage and `GeometryAabb` binds only for native geometries, which this is not.
//!
//! It is kept, not deleted: runs 20 through 62 measured against it, and removing the arm would
//! make its own evidence unreproducible. Nothing new should be built on it.
//!
//! `Struct<x, y, z>` of non-nullable `i32`, plus a per-axis `(scale, offset)` in the
//! extension metadata, so `value = raw * scale + offset` recovers the `f64` coordinate
//! exactly. This is option (c) of `EVIDENCE.txt` run 20: a `vortex.geo.point`-shaped
//! extension over integer storage, worth 2.7x to 3x on the position column of real survey
//! data because folding LAS's offset into an `f64` destroys the small-integer structure the
//! transform exists to create.
//!
//! Why an extension type rather than a bare struct: the tag costs 0.03% (run 20) and it is
//! what tells a reader these three integers are one location in a stated reference system
//! rather than three unrelated counters. Losing that was never the saving.
//!
//! ## On `GeometryAabb`
//!
//! This type deliberately does not carry one, and for a *point* column it does not need to.
//! Once `[[RFC-0001]]`'s shredding lands, each axis is its own child with its own per-zone
//! `min`/`max` — and for points, per-axis min/max over a zone **is** the bounding box, by
//! definition. The aabb aggregate earns its keep on geometries whose storage is not one
//! coordinate per row: a polygon's coordinate buffer has no per-row extent to take a
//! minimum of. Run 18 measured the two routes against each other on a point column and the
//! per-axis one read *fewer* bytes (8,125,740 against 10,101,044).
//!
//! What is lost is that `GeoIntersectsPrune` matches on the aabb statistic, so an
//! `ST_Intersects` predicate will not fire against this type. The same window expressed as
//! per-axis ranges prunes, and prunes better. That is a statement about which predicate to
//! write, not about missing information.

use std::fmt::Display;
use std::fmt::Formatter;

use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::PType;
use vortex::array::dtype::extension::ExtDType;
use vortex::array::dtype::extension::ExtId;
use vortex::array::dtype::extension::ExtVTable;
use vortex::array::scalar::Scalar;
use vortex::array::scalar::ScalarValue;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_ensure;
use vortex::session::registry::CachedId;

/// The per-axis affine transform that turns stored integers back into coordinates.
///
/// Exactly LAS's header transform, carried with the column instead of beside it: a file
/// that loses the transform holds numbers, not positions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScaleOffset {
    /// `(scale, offset)` for x, y and z in that order.
    pub axes: [(f64, f64); 3],
}

impl ScaleOffset {
    /// Recover the coordinate for a stored integer on `axis`.
    #[must_use]
    pub fn decode(&self, axis: usize, raw: i32) -> f64 {
        let (scale, offset) = self.axes[axis];
        f64::from(raw) * scale + offset
    }
}

impl Eq for ScaleOffset {}

#[expect(clippy::derived_hash_with_manual_eq, reason = "hashed by bits, compared by value")]
impl std::hash::Hash for ScaleOffset {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for (scale, offset) in self.axes {
            scale.to_bits().hash(state);
            offset.to_bits().hash(state);
        }
    }
}

impl Display for ScaleOffset {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let [x, y, z] = self.axes;
        write!(
            f,
            "scale({},{},{}) offset({},{},{})",
            x.0, y.0, z.0, x.1, y.1, z.1
        )
    }
}

/// A location stored as LAS stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ScaledPoint;

/// The decoded value of one row.
#[derive(Clone, Copy, Debug)]
pub struct ScaledCoordinate {
    /// Decoded x.
    pub x: f64,
    /// Decoded y.
    pub y: f64,
    /// Decoded z.
    pub z: f64,
}

impl Display for ScaledCoordinate {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}, {}, {})", self.x, self.y, self.z)
    }
}

/// The storage dtype every `ScaledPoint` column has: `Struct<x, y, z>` of `i32`.
#[must_use]
pub fn storage_dtype() -> DType {
    let i32_ = DType::Primitive(PType::I32, Nullability::NonNullable);
    DType::Struct(
        vortex::array::dtype::StructFields::from_iter([
            ("x", i32_.clone()),
            ("y", i32_.clone()),
            ("z", i32_),
        ]),
        Nullability::NonNullable,
    )
}

impl ExtVTable for ScaledPoint {
    type Metadata = ScaleOffset;
    type NativeValue<'a> = ScaledCoordinate;

    fn id(&self) -> ExtId {
        static ID: CachedId = CachedId::new("io.geovortex.point.scaled");
        *ID
    }

    fn serialize_metadata(&self, metadata: &Self::Metadata) -> VortexResult<Vec<u8>> {
        let mut out = Vec::with_capacity(48);
        for (scale, offset) in metadata.axes {
            out.extend_from_slice(&scale.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
        }
        Ok(out)
    }

    fn deserialize_metadata(&self, metadata: &[u8]) -> VortexResult<Self::Metadata> {
        vortex_ensure!(
            metadata.len() == 48,
            "io.geovortex.point.scaled metadata must be six little-endian f64, got {} bytes",
            metadata.len()
        );
        let f = |i: usize| {
            f64::from_le_bytes(
                metadata[i * 8..i * 8 + 8]
                    .try_into()
                    .expect("slice is 8 bytes"),
            )
        };
        Ok(ScaleOffset {
            axes: [(f(0), f(1)), (f(2), f(3)), (f(4), f(5))],
        })
    }

    fn validate_dtype(ext_dtype: &ExtDType<Self>) -> VortexResult<()> {
        // The struct's OWN nullability is not checked: vortex re-validates a dtype under
        // the opposite nullability while normalising, and rejecting that turns a routine
        // internal call into a panic. The fields are checked, because a nullable coordinate
        // is a different thing from an absent point.
        let i32_ = DType::Primitive(PType::I32, Nullability::NonNullable);
        let ok = ext_dtype
            .storage_dtype()
            .as_struct_fields_opt()
            .is_some_and(|f| {
                f.names().iter().map(AsRef::as_ref).eq(["x", "y", "z"])
                    && f.fields().all(|field| field == i32_)
            });
        if !ok {
            vortex_bail!(
                "io.geovortex.point.scaled storage must be {}, was {}",
                storage_dtype(),
                ext_dtype.storage_dtype()
            );
        }
        // A zero scale would make every stored integer decode to the offset, which is a
        // silently unreadable file rather than an error at read time.
        for (axis, (scale, _)) in ext_dtype.metadata().axes.iter().enumerate() {
            vortex_ensure!(
                scale.is_finite() && *scale != 0.0,
                "axis {axis} has a scale of {scale}, which decodes every point to its offset"
            );
        }
        Ok(())
    }

    fn unpack_native<'a>(
        ext_dtype: &'a ExtDType<Self>,
        storage_value: &'a ScalarValue,
    ) -> VortexResult<ScaledCoordinate> {
        let storage = Scalar::try_new(
            ext_dtype.storage_dtype().clone(),
            Some(storage_value.clone()),
        )?;
        let s = storage.as_struct();
        let axis = |i: usize| -> VortexResult<f64> {
            let field = s
                .field_by_idx(i)
                .ok_or_else(|| vortex::error::vortex_err!("null coordinate struct"))?;
            Ok(ext_dtype.metadata().decode(i, i32::try_from(&field)?))
        };
        Ok(ScaledCoordinate { x: axis(0)?, y: axis(1)?, z: axis(2)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(axes: [(f64, f64); 3]) -> VortexResult<ExtDType<ScaledPoint>> {
        ExtDType::<ScaledPoint>::try_new(ScaleOffset { axes }, storage_dtype())
    }

    #[test]
    fn the_transform_survives_a_round_trip_through_metadata() {
        let axes = [(0.0001, 357987.787454567), (0.0001, 3018428.934100859), (0.01, -2.5)];
        let bytes = ScaledPoint.serialize_metadata(&ScaleOffset { axes }).unwrap();
        let back = ScaledPoint.deserialize_metadata(&bytes).unwrap();
        assert_eq!(back.axes, axes, "a lost transform turns positions into counters");
    }

    #[test]
    fn decoding_reproduces_the_source_coordinate_exactly() {
        // The value LAS would have written for x = 357987.7874545670 + 12345 * 0.0001.
        let m = ScaleOffset { axes: [(0.0001, 357987.787454567); 3] };
        assert_eq!(m.decode(0, 12345), f64::from(12345) * 0.0001 + 357987.787454567);
    }

    #[test]
    fn a_zero_scale_is_refused() {
        let err = ext([(0.0, 0.0); 3]).unwrap_err();
        assert!(err.to_string().contains("decodes every point to its offset"));
    }

    #[test]
    fn f64_storage_is_refused() {
        let f64_ = DType::Primitive(PType::F64, Nullability::NonNullable);
        let storage = DType::Struct(
            vortex::array::dtype::StructFields::from_iter([
                ("x", f64_.clone()),
                ("y", f64_.clone()),
                ("z", f64_),
            ]),
            Nullability::NonNullable,
        );
        let err = ExtDType::<ScaledPoint>::try_new(
            ScaleOffset { axes: [(1.0, 0.0); 3] },
            storage,
        )
        .unwrap_err();
        assert!(err.to_string().contains("storage must be"));
    }
}
