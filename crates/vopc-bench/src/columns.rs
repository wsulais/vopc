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
#[derive(Debug, Default)]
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
}

impl Columns {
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

    /// Decode a LAS or LAZ file into columns.
    ///
    /// # Errors
    /// Propagates IO, decode and unsupported-format failures. Point formats outside
    /// 6, 7 and 8 are refused rather than partially converted, per `C-ATTRS` 1.
    pub fn from_las(path: &Path) -> anyhow::Result<Self> {
        let mut reader = las::Reader::from_path(path)
            .with_context(|| format!("opening {}", path.display()))?;

        let format = *reader.header().point_format();
        anyhow::ensure!(
            (6..=8).contains(&format.to_u8().unwrap_or(0)),
            "point data record format {} is outside this profile, which covers formats \
             6, 7 and 8; refusing rather than converting partially",
            format.to_u8().unwrap_or(0)
        );

        let layout = ExtraLayout::from_header(reader.header())?;
        let n = usize::try_from(reader.header().number_of_points()).unwrap_or(usize::MAX);
        let data = reader.read_all().context("decoding LAZ point records")?;

        let mut c = Self {
            x: Vec::with_capacity(n),
            y: Vec::with_capacity(n),
            z: Vec::with_capacity(n),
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
            c.overlap.push(p.is_overlap);
            c.scan_angle.push(p.scan_angle as i16);
            c.scan_direction
                .push(matches!(p.scan_direction, las::point::ScanDirection::LeftToRight));
            c.edge_of_flight_line.push(p.is_edge_of_flight_line);
            c.scanner_channel.push(p.scanner_channel);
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
}
