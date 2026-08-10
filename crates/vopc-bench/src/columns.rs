// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! LAS point records decoded into columns, per `[[RFC-0002:C-ATTRS]]`.
//!
//! Shared by every columnar arm so that they encode the *same* information. If the
//! Parquet arm carried fewer fields than the Vortex arm, the size comparison between
//! them would be measuring the schema rather than the format — which is the failure
//! `[[RFC-0002:C-ROUNDTRIP]]` exists to prevent, one level down.
//!
//! Bit-packed LAS fields are unpacked here rather than carried through, per
//! `C-ATTRS` 2: a packed byte has no useful per-zone minimum or maximum, so nothing
//! built on it can prune.

use std::path::Path;

use anyhow::Context as _;

use crate::extra::ExtraLayout;
use crate::extra::ExtraValues;

/// Every column the profile requires, decoded from a LAS source.
#[derive(Debug)]
pub struct Columns {
    /// Coordinates, kept as three parallel vectors because every consumer regroups
    /// them differently — Arrow wants a struct, the geometry type wants a struct of
    /// its own shape, and the size report wants them separable.
    pub x: Vec<f64>,
    /// See [`Columns::x`].
    pub y: Vec<f64>,
    /// See [`Columns::x`].
    pub z: Vec<f64>,
    /// Pulse return magnitude.
    pub intensity: Vec<u16>,
    /// `returns.number`.
    pub return_number: Vec<u8>,
    /// `returns.count`.
    pub return_count: Vec<u8>,
    /// ASPRS classification code.
    pub classification: Vec<u8>,
    /// `flags.synthetic`.
    pub synthetic: Vec<bool>,
    /// `flags.key_point`.
    pub key_point: Vec<bool>,
    /// `flags.withheld`.
    pub withheld: Vec<bool>,
    /// `flags.overlap`.
    pub overlap: Vec<bool>,
    /// `scan.angle`, in the source format's units — never converted to degrees, per
    /// `C-ATTRS` 4.
    pub scan_angle: Vec<i16>,
    /// `scan.direction_positive`.
    pub scan_direction: Vec<bool>,
    /// `scan.edge_of_flight_line`.
    pub edge_of_flight_line: Vec<bool>,
    /// `scan.channel`.
    pub scanner_channel: Vec<u8>,
    /// Per-point user data byte.
    pub user_data: Vec<u8>,
    /// Point source identifier.
    pub point_source_id: Vec<u16>,
    /// GPS time, empty when the source format carries none.
    pub gps_time: Vec<f64>,
    /// `color.red`, empty when the source format carries no colour.
    pub red: Vec<u16>,
    /// `color.green`.
    pub green: Vec<u16>,
    /// `color.blue`.
    pub blue: Vec<u16>,
    /// One column per Extra Bytes descriptor, in descriptor order.
    pub extra: Vec<(String, ExtraValues)>,
    /// The source's `(scale, offset)` per axis, in x, y, z order.
    ///
    /// LAS does not store coordinates as `f64`. It stores a signed 32-bit integer per axis
    /// and a header transform, and the `f64` this struct carries is the *product*. Keeping
    /// the transform makes the integers recoverable, which is the difference between
    /// storing a coordinate and storing an arithmetic result — and, on high-precision
    /// survey data, most of the file. See `EVIDENCE.txt` run 19.
    pub transforms: [(f64, f64); 3],
    /// The source's LAS point data record format.
    ///
    /// Recorded rather than inferred because three columns' presence and one column's
    /// UNITS depend on it: the legacy formats 0-3 carry `scan.angle` in whole degrees
    /// where 6-8 carry 0.006-degree units, and have neither an overlap flag nor a scanner
    /// channel. `[[RFC-0002:C-ATTRS]]` 1a makes each of those a schema question, and
    /// `[[RFC-0002:C-PROFILE-DECLARE]]` requires the format in the declaration so a reader
    /// can tell which unit it is holding.
    pub source_format: u8,
}

/// Accept a source point format this profile covers, or refuse it by name.
///
/// Per `[[RFC-0002:C-ATTRS]]` 1: formats 0-3 and 6-8 are covered; 4, 5, 9 and 10 carry
/// waveform fields for which no columns are defined.
fn check_format(header: &las::Header) -> anyhow::Result<u8> {
    let f = header.point_format().to_u8().unwrap_or(255);
    anyhow::ensure!(
        matches!(f, 0..=3 | 6..=8),
        "point data record format {f} is outside this profile, which covers formats \
         0, 1, 2, 3, 6, 7 and 8; formats 4, 5, 9 and 10 carry waveform fields for which \
         it defines no columns. Refusing rather than converting partially."
    );
    Ok(f)
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            x: Vec::new(),
            y: Vec::new(),
            z: Vec::new(),
            intensity: Vec::new(),
            return_number: Vec::new(),
            return_count: Vec::new(),
            classification: Vec::new(),
            synthetic: Vec::new(),
            key_point: Vec::new(),
            withheld: Vec::new(),
            overlap: Vec::new(),
            scan_angle: Vec::new(),
            scan_direction: Vec::new(),
            edge_of_flight_line: Vec::new(),
            scanner_channel: Vec::new(),
            user_data: Vec::new(),
            point_source_id: Vec::new(),
            gps_time: Vec::new(),
            red: Vec::new(),
            green: Vec::new(),
            blue: Vec::new(),
            extra: Vec::new(),
            // An identity transform, so a `Columns` built by hand behaves as if its
            // coordinates were already raw.
            transforms: [(1.0, 0.0); 3],
            // Format 7 is the profile's centre case — the one carrying every column this
            // model defines — so a hand-built `Columns` exercises the full schema rather
            // than a reduced one.
            source_format: 7,
        }
    }
}

impl Columns {
    /// The raw signed integers LAS actually stores, for one axis.
    ///
    /// # Errors
    /// Fails if any value does not round-trip exactly, which would mean the `f64` column
    /// did not come from an integer at this transform and integer storage would be lossy.
    pub fn raw_axis(&self, axis: usize) -> anyhow::Result<Vec<i32>> {
        let (scale, offset) = self.transforms[axis];
        let values = [&self.x, &self.y, &self.z][axis];
        let mut out = Vec::with_capacity(values.len());
        for (i, v) in values.iter().enumerate() {
            let raw = ((v - offset) / scale).round();
            anyhow::ensure!(
                raw >= f64::from(i32::MIN) && raw <= f64::from(i32::MAX),
                "coordinate {v} on axis {axis} is outside i32 at this transform"
            );
            let raw = raw as i32;
            anyhow::ensure!(
                (f64::from(raw) * scale + offset).to_bits() == v.to_bits(),
                "row {i} axis {axis}: {v} does not round-trip through the header transform \
                 (scale {scale}, offset {offset}); integer storage would be lossy"
            );
            out.push(raw);
        }
        Ok(out)
    }

    /// Rows decoded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.x.len()
    }

    /// Whether any row was decoded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.x.is_empty()
    }

    /// Whether the source carried colour, and therefore whether a `color` column exists.
    #[must_use]
    /// Whether the source format carries an overlap flag.
    ///
    /// The legacy record has none and encodes overlap as classification value 12, so
    /// `flags.overlap` is omitted rather than fabricated, per `[[RFC-0002:C-ATTRS]]` 1a.
    #[must_use]
    pub fn has_overlap(&self) -> bool {
        matches!(self.source_format, 6..=8)
    }

    /// Whether the source format carries a scanner channel.
    ///
    /// Absent from the legacy record, so `scan.channel` is omitted per
    /// `[[RFC-0002:C-ATTRS]]` 1a.
    #[must_use]
    pub fn has_scanner_channel(&self) -> bool {
        matches!(self.source_format, 6..=8)
    }

    pub fn has_color(&self) -> bool {
        !self.red.is_empty()
    }

    /// Whether the source carried GPS time.
    #[must_use]
    pub fn has_gps_time(&self) -> bool {
        !self.gps_time.is_empty()
    }

    /// Look up an Extra Bytes column by descriptor name.
    #[must_use]
    pub fn extra_column(&self, name: &str) -> Option<&ExtraValues> {
        self.extra.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// Horizontal bounds, as `(min_x, min_y, max_x, max_y)`.
    #[must_use]
    pub fn bounds(&self) -> Option<crate::Bounds> {
        let min_x = self.x.iter().copied().fold(f64::INFINITY, f64::min);
        let min_y = self.y.iter().copied().fold(f64::INFINITY, f64::min);
        let max_x = self.x.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let max_y = self.y.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        min_x.is_finite().then_some((min_x, min_y, max_x, max_y))
    }

    /// Reorder every column by a permutation of row indices.
    ///
    /// Every column moves together or none does — an attribute left in input order while
    /// positions are sorted would silently attach the wrong values to the wrong points,
    /// and nothing downstream could detect it.
    #[must_use]
    pub fn reorder(&self, order: &[u32]) -> Self {
        let take = |v: &Vec<f64>| -> Vec<f64> {
            if v.is_empty() { Vec::new() } else { order.iter().map(|i| v[*i as usize]).collect() }
        };
        let take_u16 = |v: &Vec<u16>| -> Vec<u16> {
            if v.is_empty() { Vec::new() } else { order.iter().map(|i| v[*i as usize]).collect() }
        };
        let take_u8 = |v: &Vec<u8>| -> Vec<u8> {
            if v.is_empty() { Vec::new() } else { order.iter().map(|i| v[*i as usize]).collect() }
        };
        let take_i16 = |v: &Vec<i16>| -> Vec<i16> {
            if v.is_empty() { Vec::new() } else { order.iter().map(|i| v[*i as usize]).collect() }
        };
        let take_bool = |v: &Vec<bool>| -> Vec<bool> {
            if v.is_empty() { Vec::new() } else { order.iter().map(|i| v[*i as usize]).collect() }
        };
        Self {
            x: take(&self.x),
            y: take(&self.y),
            z: take(&self.z),
            intensity: take_u16(&self.intensity),
            return_number: take_u8(&self.return_number),
            return_count: take_u8(&self.return_count),
            classification: take_u8(&self.classification),
            synthetic: take_bool(&self.synthetic),
            key_point: take_bool(&self.key_point),
            withheld: take_bool(&self.withheld),
            overlap: take_bool(&self.overlap),
            scan_angle: take_i16(&self.scan_angle),
            scan_direction: take_bool(&self.scan_direction),
            edge_of_flight_line: take_bool(&self.edge_of_flight_line),
            scanner_channel: take_u8(&self.scanner_channel),
            user_data: take_u8(&self.user_data),
            point_source_id: take_u16(&self.point_source_id),
            gps_time: take(&self.gps_time),
            red: take_u16(&self.red),
            green: take_u16(&self.green),
            blue: take_u16(&self.blue),
            extra: self.extra.iter().map(|(n, v)| (n.clone(), v.reorder(order))).collect(),
            transforms: self.transforms,
            source_format: self.source_format,
        }
    }

    /// Append every column of `other` to this one.
    ///
    /// Exists so the out-of-core ingest can coalesce. It emits in `(level, key bucket)`
    /// order, and handing the writer one chunk per bucket produced ~1500-row chunks that
    /// compressed 14% worse than the in-core path's contiguous array. Consecutive buckets
    /// within a level ARE contiguous in curve order, so joining them does not disturb the
    /// ordering `[[RFC-0001:C-ORDER]]` requires.
    ///
    /// Absent columns stay absent: a column empty on both sides stays empty, which is what
    /// `[[RFC-0002:C-ATTRS]]` 1a requires of a field the source format does not carry.
    pub fn append(&mut self, other: &Self) {
        if self.is_empty() {
            self.transforms = other.transforms;
            self.source_format = other.source_format;
        }
        self.x.extend_from_slice(&other.x);
        self.y.extend_from_slice(&other.y);
        self.z.extend_from_slice(&other.z);
        self.intensity.extend_from_slice(&other.intensity);
        self.return_number.extend_from_slice(&other.return_number);
        self.return_count.extend_from_slice(&other.return_count);
        self.classification.extend_from_slice(&other.classification);
        self.synthetic.extend_from_slice(&other.synthetic);
        self.key_point.extend_from_slice(&other.key_point);
        self.withheld.extend_from_slice(&other.withheld);
        self.overlap.extend_from_slice(&other.overlap);
        self.scan_angle.extend_from_slice(&other.scan_angle);
        self.scan_direction.extend_from_slice(&other.scan_direction);
        self.edge_of_flight_line.extend_from_slice(&other.edge_of_flight_line);
        self.scanner_channel.extend_from_slice(&other.scanner_channel);
        self.user_data.extend_from_slice(&other.user_data);
        self.point_source_id.extend_from_slice(&other.point_source_id);
        self.gps_time.extend_from_slice(&other.gps_time);
        self.red.extend_from_slice(&other.red);
        self.green.extend_from_slice(&other.green);
        self.blue.extend_from_slice(&other.blue);
        for (name, vals) in &other.extra {
            match self.extra.iter_mut().find(|(n, _)| n == name) {
                Some((_, mine)) => mine.append(vals),
                None => self.extra.push((name.clone(), vals.clone())),
            }
        }
    }

    /// Decode a LAS or LAZ file into columns.
    ///
    /// # Errors
    /// Propagates IO, decode and unsupported-format failures. Point formats outside
    /// 6, 7 and 8 are refused rather than partially converted, per `C-ATTRS` 1.
    pub fn from_las(path: &Path) -> anyhow::Result<Self> {
        let mut reader = las::Reader::from_path(path)
            .with_context(|| format!("opening {}", path.display()))?;

        let format = check_format(reader.header())?;

        let t = *reader.header().transforms();
        let transforms =
            [(t.x.scale, t.x.offset), (t.y.scale, t.y.offset), (t.z.scale, t.z.offset)];

        let layout = ExtraLayout::from_header(reader.header())?;
        let n = usize::try_from(reader.header().number_of_points()).unwrap_or(usize::MAX);
        let data = reader.read_all().context("decoding LAZ point records")?;
        Self::from_point_data(&data, transforms, &layout, n, format)
    }

    /// Decode a LAS or LAZ file in batches, without ever holding the whole file.
    ///
    /// [`Self::from_las`] calls `read_all`, which materialises every `las::Point` AND the
    /// columns built from them at the same time. That was measured at 262 bytes per point
    /// across a whole arm build, which puts a 177.8 M-point survey at ~46 GB — well past
    /// this machine, and the reason the large blocks could not be measured at all. This
    /// decodes `batch_rows` at a time into a reusable buffer and hands each batch to
    /// `sink`, so peak memory is set by the batch rather than by the file.
    ///
    /// Both paths build their columns through the same function, so an arm sees identical
    /// data whichever way it ingested — which is the only thing that makes a streamed
    /// artifact comparable with an in-core one.
    ///
    /// See `docs/findings/out-of-core-ingest.md`.
    ///
    /// # Errors
    /// Propagates IO, decode and unsupported-format failures, and anything `sink` returns.
    pub fn stream_las(
        path: &Path,
        batch_rows: u64,
        mut sink: impl FnMut(&Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let mut reader = las::Reader::from_path(path)
            .with_context(|| format!("opening {}", path.display()))?;

        let format = check_format(reader.header())?;

        let t = *reader.header().transforms();
        let transforms =
            [(t.x.scale, t.x.offset), (t.y.scale, t.y.offset), (t.z.scale, t.z.offset)];
        let layout = ExtraLayout::from_header(reader.header())?;

        let mut total = 0u64;
        loop {
            let data = reader
                .read_points(batch_rows)
                .context("decoding LAZ point records")?;
            let n = data.len();
            if n == 0 {
                break;
            }
            total += n as u64;
            let batch = Self::from_point_data(&data, transforms, &layout, n, format)?;
            sink(&batch)?;
        }
        Ok(total)
    }

    /// Build columns from an already-decoded block of point records.
    fn from_point_data(
        data: &las::PointData,
        transforms: [(f64, f64); 3],
        layout: &ExtraLayout,
        n: usize,
        source_format: u8,
    ) -> anyhow::Result<Self> {
        let mut c = Self {
            x: Vec::with_capacity(n),
            y: Vec::with_capacity(n),
            z: Vec::with_capacity(n),
            transforms,
            source_format,
            ..Self::default()
        };
        let mut extra = layout.new_columns(n);

        for point in data.points() {
            let p = point.context("decoding point record")?;
            c.x.push(p.x);
            c.y.push(p.y);
            c.z.push(p.z);
            c.intensity.push(p.intensity);
            c.return_number.push(p.return_number);
            c.return_count.push(p.number_of_returns);
            c.classification.push(u8::from(p.classification));
            c.synthetic.push(p.is_synthetic);
            c.key_point.push(p.is_key_point);
            c.withheld.push(p.is_withheld);
            // Omitted rather than defaulted for the legacy record, which has no overlap
            // flag at all: `[[RFC-0002:C-ATTRS]]` 1a makes presence a schema question, and
            // pushing `false` would assert something the source never said.
            if c.source_format >= 6 {
                c.overlap.push(p.is_overlap);
            }
            c.scan_angle.push(p.scan_angle as i16);
            c.scan_direction
                .push(matches!(p.scan_direction, las::point::ScanDirection::LeftToRight));
            c.edge_of_flight_line.push(p.is_edge_of_flight_line);
            if c.source_format >= 6 {
                c.scanner_channel.push(p.scanner_channel);
            }
            c.user_data.push(p.user_data);
            c.point_source_id.push(p.point_source_id);
            if let Some(t) = p.gps_time {
                c.gps_time.push(t);
            }
            if let Some(col) = p.color {
                c.red.push(col.red);
                c.green.push(col.green);
                c.blue.push(col.blue);
            }
            layout.push_all(&p.extra_bytes, &mut extra);
        }

        c.extra = extra;
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_columns_report_no_bounds() {
        assert_eq!(Columns::default().bounds(), None);
        assert!(Columns::default().is_empty());
    }

    #[test]
    fn bounds_span_the_data() {
        let c = Columns {
            x: vec![1.0, 5.0, 3.0],
            y: vec![10.0, 12.0, 11.0],
            z: vec![0.0, 0.0, 0.0],
            ..Columns::default()
        };
        assert_eq!(c.bounds(), Some((1.0, 10.0, 5.0, 12.0)));
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn absent_optional_columns_are_reported_as_absent() {
        let c = Columns { x: vec![0.0], y: vec![0.0], z: vec![0.0], ..Columns::default() };
        assert!(!c.has_color());
        assert!(!c.has_gps_time());
        assert!(c.extra_column("tree_id").is_none());
    }

    /// Streaming must produce exactly what reading the whole file produces.
    ///
    /// This is the property that lets an artifact built out of core be compared against one
    /// built in core. If the two ingests disagreed by even a row order, every size and
    /// timing measured at scale would be against a different dataset from the ones measured
    /// at small scale, and the scaling curve would be meaningless.
    #[test]
    fn streaming_ingest_matches_reading_the_whole_file() {
        let Ok(inputs) = crate::measure::Inputs::discover() else {
            eprintln!("skipping: benchmark tile absent");
            return;
        };
        let whole = Columns::from_las(&inputs.tile).expect("whole-file ingest");

        // A batch size that does not divide the point count, so the final short batch is
        // exercised rather than assumed. `Columns` is deliberately not `Clone` — it is the
        // large thing this whole exercise exists to avoid holding — so the batches are
        // accumulated field by field rather than kept.
        let (mut x, mut y, mut z) = (Vec::new(), Vec::new(), Vec::new());
        let mut cls = Vec::new();
        let mut batches = 0usize;
        let mut transforms = None;
        let total = Columns::stream_las(&inputs.tile, 100_003, |b| {
            x.extend_from_slice(&b.x);
            y.extend_from_slice(&b.y);
            z.extend_from_slice(&b.z);
            cls.extend_from_slice(&b.classification);
            transforms.get_or_insert(b.transforms);
            batches += 1;
            Ok(())
        })
        .expect("streamed ingest");

        assert_eq!(total as usize, whole.len(), "streaming lost or invented points");
        assert!(batches > 1, "batch size must actually split this tile");
        assert_eq!(x, whole.x, "x differs");
        assert_eq!(y, whole.y, "y differs");
        assert_eq!(z, whole.z, "z differs");
        assert_eq!(cls, whole.classification, "classification differs");
        assert_eq!(transforms, Some(whole.transforms), "transform differs");
    }
}
