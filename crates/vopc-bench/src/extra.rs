// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Extra Bytes attributes, located by descriptor rather than by hardcoded offset.
//!
//! `docs/findings/dataset-block003.md` records this tile's five — `tree_id`, `seed_id`,
//! `HeightAboveGround`, `Planarity`, `Verticality`, 20 bytes per point on top of point
//! format 7's 36. Hardcoding those offsets would make the harness silently wrong on any
//! other survey, and Extra Bytes are the attributes the headline column-projection query
//! is built on.
//!
//! Every descriptor becomes its own column, per `[[RFC-0002:C-EXTRABYTES]]` 1 — including
//! the ones no query touches. Carrying only the queried attributes would make the size
//! comparison against LAZ dishonest, because part of any saving would be from storing
//! less rather than storing better.

use anyhow::Context as _;

/// One Extra Bytes descriptor's position and type within the per-point payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// Name from the descriptor record.
    pub name: String,
    offset: usize,
    width: usize,
    data_type: u8,
}

/// A decoded Extra Bytes column.
///
/// Raw values as stored: `C-EXTRABYTES` 2 requires a descriptor's scale and offset to be
/// preserved rather than applied, so an attribute declared as a scaled integer stays an
/// integer here and compresses as one.
#[derive(Debug, Clone, PartialEq)]
pub enum ExtraValues {
    /// Unsigned 8-bit.
    U8(Vec<u8>),
    /// Signed 8-bit.
    I8(Vec<i8>),
    /// Unsigned 16-bit.
    U16(Vec<u16>),
    /// Signed 16-bit.
    I16(Vec<i16>),
    /// Unsigned 32-bit.
    U32(Vec<u32>),
    /// Signed 32-bit.
    I32(Vec<i32>),
    /// Unsigned 64-bit.
    U64(Vec<u64>),
    /// Signed 64-bit.
    I64(Vec<i64>),
    /// 32-bit float.
    F32(Vec<f32>),
    /// 64-bit float.
    F64(Vec<f64>),
}

impl ExtraValues {
    /// Rows held.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::U8(v) => v.len(),
            Self::I8(v) => v.len(),
            Self::U16(v) => v.len(),
            Self::I16(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::U64(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::F64(v) => v.len(),
        }
    }

    /// Whether the column is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes one value occupies uncompressed.
    #[must_use]
    pub fn value_width(&self) -> usize {
        match self {
            Self::U8(_) | Self::I8(_) => 1,
            Self::U16(_) | Self::I16(_) => 2,
            Self::U32(_) | Self::I32(_) | Self::F32(_) => 4,
            Self::U64(_) | Self::I64(_) | Self::F64(_) => 8,
        }
    }

    fn empty_for(data_type: u8, capacity: usize) -> Option<Self> {
        Some(match data_type {
            1 => Self::U8(Vec::with_capacity(capacity)),
            2 => Self::I8(Vec::with_capacity(capacity)),
            3 => Self::U16(Vec::with_capacity(capacity)),
            4 => Self::I16(Vec::with_capacity(capacity)),
            5 => Self::U32(Vec::with_capacity(capacity)),
            6 => Self::I32(Vec::with_capacity(capacity)),
            7 => Self::U64(Vec::with_capacity(capacity)),
            8 => Self::I64(Vec::with_capacity(capacity)),
            9 => Self::F32(Vec::with_capacity(capacity)),
            10 => Self::F64(Vec::with_capacity(capacity)),
            _ => return None,
        })
    }

    fn push_from(&mut self, bytes: &[u8]) {
        macro_rules! push {
            ($v:expr, $t:ty) => {{
                let width = size_of::<$t>();
                match bytes.get(..width).and_then(|b| b.try_into().ok()) {
                    Some(a) => $v.push(<$t>::from_le_bytes(a)),
                    None => $v.push(<$t>::default()),
                }
            }};
        }
        match self {
            Self::U8(v) => push!(v, u8),
            Self::I8(v) => push!(v, i8),
            Self::U16(v) => push!(v, u16),
            Self::I16(v) => push!(v, i16),
            Self::U32(v) => push!(v, u32),
            Self::I32(v) => push!(v, i32),
            Self::U64(v) => push!(v, u64),
            Self::I64(v) => push!(v, i64),
            Self::F32(v) => push!(v, f32),
            Self::F64(v) => push!(v, f64),
        }
    }

    /// Append `other`'s values to this column.
    ///
    /// A mismatched variant is ignored rather than coerced: two Extra Bytes columns of the
    /// same name and different declared type are not the same column, and silently widening
    /// one into the other would lose the descriptor `[[RFC-0002:C-EXTRABYTES]]` preserves.
    pub fn append(&mut self, other: &Self) {
        macro_rules! join {
            ($v:expr, $variant:ident) => {
                if let Self::$variant(o) = other {
                    $v.extend_from_slice(o);
                }
            };
        }
        match self {
            Self::U8(v) => join!(v, U8),
            Self::I8(v) => join!(v, I8),
            Self::U16(v) => join!(v, U16),
            Self::I16(v) => join!(v, I16),
            Self::U32(v) => join!(v, U32),
            Self::I32(v) => join!(v, I32),
            Self::U64(v) => join!(v, U64),
            Self::I64(v) => join!(v, I64),
            Self::F32(v) => join!(v, F32),
            Self::F64(v) => join!(v, F64),
        }
    }

    /// Reorder this column by a permutation of row indices.
    #[must_use]
    pub fn reorder(&self, order: &[u32]) -> Self {
        macro_rules! pick {
            ($v:expr, $variant:ident) => {
                Self::$variant(order.iter().map(|i| $v[*i as usize]).collect())
            };
        }
        match self {
            Self::U8(v) => pick!(v, U8),
            Self::I8(v) => pick!(v, I8),
            Self::U16(v) => pick!(v, U16),
            Self::I16(v) => pick!(v, I16),
            Self::U32(v) => pick!(v, U32),
            Self::I32(v) => pick!(v, I32),
            Self::U64(v) => pick!(v, U64),
            Self::I64(v) => pick!(v, I64),
            Self::F32(v) => pick!(v, F32),
            Self::F64(v) => pick!(v, F64),
        }
    }

    /// Read the value at `index` as `f64`, for predicates that do not care about width.
    #[must_use]
    pub fn as_f64(&self, index: usize) -> Option<f64> {
        Some(match self {
            Self::U8(v) => f64::from(*v.get(index)?),
            Self::I8(v) => f64::from(*v.get(index)?),
            Self::U16(v) => f64::from(*v.get(index)?),
            Self::I16(v) => f64::from(*v.get(index)?),
            Self::U32(v) => f64::from(*v.get(index)?),
            Self::I32(v) => f64::from(*v.get(index)?),
            Self::U64(v) => *v.get(index)? as f64,
            Self::I64(v) => *v.get(index)? as f64,
            Self::F32(v) => f64::from(*v.get(index)?),
            Self::F64(v) => *v.get(index)?,
        })
    }
}

/// Every Extra Bytes descriptor in a file, in payload order.
#[derive(Debug, Clone, Default)]
pub struct ExtraLayout {
    descriptors: Vec<Descriptor>,
}

impl ExtraLayout {
    /// Derive the layout from a LAS header's Extra Bytes VLR.
    ///
    /// # Errors
    /// Returns an error naming any descriptor whose declared data type is unsupported,
    /// rather than silently skipping it and shifting every later offset.
    pub fn from_header(header: &las::Header) -> anyhow::Result<Self> {
        Self::from_vlrs(
            header
                .vlrs()
                .iter()
                .map(|v| (v.user_id.as_str(), v.record_id, v.data.as_slice())),
        )
    }

    /// Derive the layout from raw VLR triples.
    ///
    /// Version-agnostic on purpose: the COPC arm reads its header through a different
    /// `las` release than the rest of the harness, and a descriptor is just bytes.
    ///
    /// # Errors
    /// Returns an error naming any descriptor whose declared data type is unsupported.
    pub fn from_vlrs<'a>(
        vlrs: impl Iterator<Item = (&'a str, u16, &'a [u8])>,
    ) -> anyhow::Result<Self> {
        let mut descriptors: Vec<Descriptor> = Vec::new();
        let mut offset = 0usize;

        for (user_id, record_id, data) in vlrs {
            if user_id.trim_end_matches('\0').trim() != "LASF_Spec" || record_id != 4 {
                continue;
            }
            let vlr = RawVlr { data };
            // Each descriptor is a fixed 192-byte record; data_type is one byte at
            // offset 2, name 32 bytes at offset 4.
            for chunk in vlr.data.chunks_exact(192) {
                let data_type = chunk[2];
                let width = extra_type_width(data_type).with_context(|| {
                    format!("unsupported Extra Bytes data type {data_type}")
                })?;
                let mut name = descriptor_name(&chunk[4..36]);
                // A descriptor may collide with a fixed column name, and two may share
                // a name. Both would silently corrupt a column, so rename and record.
                while descriptors.iter().any(|d: &Descriptor| d.name == name)
                    || RESERVED_COLUMN_NAMES.contains(&name.as_str())
                {
                    name.push('_');
                }
                descriptors.push(Descriptor { name, offset, width, data_type });
                offset += width;
            }
        }
        Ok(Self { descriptors })
    }

    /// The descriptors, in payload order.
    #[must_use]
    pub fn descriptors(&self) -> &[Descriptor] {
        &self.descriptors
    }

    /// Allocate one empty column per descriptor.
    #[must_use]
    pub fn new_columns(&self, capacity: usize) -> Vec<(String, ExtraValues)> {
        self.descriptors
            .iter()
            .filter_map(|d| {
                ExtraValues::empty_for(d.data_type, capacity).map(|v| (d.name.clone(), v))
            })
            .collect()
    }

    /// Append one point's values to each column.
    pub fn push_all(&self, payload: &[u8], columns: &mut [(String, ExtraValues)]) {
        for (d, (_, col)) in self.descriptors.iter().zip(columns.iter_mut()) {
            col.push_from(payload.get(d.offset..d.offset + d.width).unwrap_or(&[]));
        }
    }

    fn field(&self, name: &str) -> Option<&Descriptor> {
        self.descriptors.iter().find(|d| d.name == name)
    }

    fn read_f32(&self, name: &str, extra: &[u8]) -> Option<f32> {
        let f = self.field(name)?;
        let bytes = extra.get(f.offset..f.offset + f.width)?;
        Some(f32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// Read `tree_id` from a point's Extra Bytes payload.
    #[must_use]
    pub fn tree_id(&self, extra: &[u8]) -> Option<u32> {
        let f = self.field("tree_id")?;
        let bytes = extra.get(f.offset..f.offset + f.width)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// Read `Verticality` from a point's Extra Bytes payload.
    #[must_use]
    pub fn verticality(&self, extra: &[u8]) -> Option<f32> {
        self.read_f32("Verticality", extra)
    }

    /// Read `HeightAboveGround` from a point's Extra Bytes payload.
    ///
    /// The attribute half of the height-pushdown pair: the same predicate shape as the
    /// `z` band, but against an ordinary attribute column rather than one axis of a
    /// geometry column.
    #[must_use]
    pub fn height_above_ground(&self, extra: &[u8]) -> Option<f32> {
        self.read_f32("HeightAboveGround", extra)
    }

    /// Whether every attribute the query set needs was found.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.field("tree_id").is_some()
            && self.field("Verticality").is_some()
            && self.field("HeightAboveGround").is_some()
    }
}

/// Column names the fixed vocabulary claims, which an Extra Bytes descriptor may not take.
const RESERVED_COLUMN_NAMES: &[&str] = &[
    "position", "level", "morton", "intensity", "returns", "classification", "flags",
    "scan", "user_data", "point_source_id", "gps_time", "color",
];

struct RawVlr<'a> {
    data: &'a [u8],
}

fn descriptor_name(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

/// Width in bytes of an Extra Bytes `data_type` code, per the LAS 1.4 specification.
fn extra_type_width(data_type: u8) -> Option<usize> {
    Some(match data_type {
        1 | 2 => 1,
        3 | 4 => 2,
        5 | 6 | 9 => 4,
        7 | 8 | 10 => 8,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(name: &str, offset: usize, width: usize, data_type: u8) -> Descriptor {
        Descriptor { name: name.to_string(), offset, width, data_type }
    }

    #[test]
    fn descriptor_name_stops_at_nul() {
        let mut raw = [0u8; 32];
        raw[..7].copy_from_slice(b"tree_id");
        assert_eq!(descriptor_name(&raw), "tree_id");
    }

    #[test]
    fn known_type_widths_match_the_spec() {
        assert_eq!(extra_type_width(5), Some(4)); // u32
        assert_eq!(extra_type_width(9), Some(4)); // f32
        assert_eq!(extra_type_width(10), Some(8)); // f64
        assert_eq!(extra_type_width(0), None); // undocumented: width is not declarable
        assert_eq!(extra_type_width(200), None);
    }

    #[test]
    fn missing_attributes_read_as_none_rather_than_garbage() {
        let layout = ExtraLayout::default();
        assert_eq!(layout.tree_id(&[1, 2, 3, 4]), None);
        assert_eq!(layout.verticality(&[1, 2, 3, 4]), None);
        assert!(!layout.is_complete());
    }

    #[test]
    fn reads_at_the_declared_offset() {
        let layout = ExtraLayout {
            descriptors: vec![
                descriptor("tree_id", 0, 4, 5),
                descriptor("HeightAboveGround", 8, 4, 9),
                descriptor("Verticality", 16, 4, 9),
            ],
        };
        let mut payload = vec![0u8; 20];
        payload[0..4].copy_from_slice(&7u32.to_le_bytes());
        payload[8..12].copy_from_slice(&1.25f32.to_le_bytes());
        payload[16..20].copy_from_slice(&0.95f32.to_le_bytes());
        assert_eq!(layout.tree_id(&payload), Some(7));
        assert_eq!(layout.height_above_ground(&payload), Some(1.25));
        assert_eq!(layout.verticality(&payload), Some(0.95));
        assert!(layout.is_complete());
    }

    #[test]
    fn a_short_payload_does_not_panic() {
        let layout = ExtraLayout {
            descriptors: vec![descriptor("Verticality", 16, 4, 9)],
        };
        assert_eq!(layout.verticality(&[0, 0, 0, 0]), None);
    }

    #[test]
    fn every_descriptor_becomes_a_column_in_order() {
        let layout = ExtraLayout {
            descriptors: vec![
                descriptor("tree_id", 0, 4, 5),
                descriptor("Verticality", 4, 4, 9),
            ],
        };
        let mut cols = layout.new_columns(2);
        assert_eq!(cols.len(), 2);
        let mut payload = vec![0u8; 8];
        payload[0..4].copy_from_slice(&3u32.to_le_bytes());
        payload[4..8].copy_from_slice(&0.5f32.to_le_bytes());
        layout.push_all(&payload, &mut cols);
        assert_eq!(cols[0].1, ExtraValues::U32(vec![3]));
        assert_eq!(cols[1].1, ExtraValues::F32(vec![0.5]));
        assert_eq!(cols[1].1.as_f64(0), Some(0.5));
    }

    #[test]
    fn a_descriptor_colliding_with_a_fixed_column_is_renamed() {
        // A descriptor named `intensity` would otherwise silently shadow the fixed
        // column of that name; renaming keeps both readable.
        let mut raw = vec![0u8; 192];
        raw[2] = 5;
        raw[4..13].copy_from_slice(b"intensity");
        let mut second = vec![0u8; 192];
        second[2] = 5;
        second[4..13].copy_from_slice(b"intensity");
        raw.extend(second);

        let mut descriptors: Vec<Descriptor> = Vec::new();
        let mut offset = 0usize;
        for chunk in raw.chunks_exact(192) {
            let width = extra_type_width(chunk[2]).unwrap();
            let mut name = descriptor_name(&chunk[4..36]);
            while descriptors.iter().any(|d| d.name == name)
                || RESERVED_COLUMN_NAMES.contains(&name.as_str())
            {
                name.push('_');
            }
            descriptors.push(Descriptor { name, offset, width, data_type: chunk[2] });
            offset += width;
        }
        assert_eq!(descriptors[0].name, "intensity_");
        assert_eq!(descriptors[1].name, "intensity__");
    }
}
