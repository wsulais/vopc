// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Scratch storage for column batches that do not fit in memory.
//!
//! Deliberately not an artifact format. One process writes these files, reads them back and
//! deletes them, so there is no version tag, no portability guarantee and no validation
//! beyond what the reader needs to trust its own output. Anything richer would be paying
//! for properties this never uses.
//!
//! Each field is written as a length followed by its raw little-endian bytes, so a `Vec<T>`
//! costs one `write_all` and reads back with one `cast_slice`. That is the same traffic a
//! zero-copy archival format would produce for a struct-of-arrays, without the dependency:
//! the arrays are already contiguous, and nothing here needs to be readable by a different
//! program or a later version of this one.
//!
//! A zero length means the column is ABSENT, which is how the profile represents a field
//! the source format does not carry — see `[[RFC-0002:C-ATTRS]]` 1a. Absence therefore
//! survives a round trip through scratch, which it would not if a reader filled in zeroes.

use std::fs::File;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::path::Path;

use anyhow::Context as _;

use crate::columns::Columns;
use crate::extra::ExtraValues;

/// Append a length-prefixed array of plain-old-data.
fn put<T: bytemuck::Pod>(w: &mut impl Write, v: &[T]) -> std::io::Result<()> {
    w.write_all(&(v.len() as u64).to_le_bytes())?;
    w.write_all(bytemuck::cast_slice(v))
}

/// Read one length-prefixed array back.
///
/// Reads into the typed buffer directly rather than into bytes and casting: a `Vec<u8>` is
/// only byte-aligned, so casting it to `f64` fails the alignment check. Going the other way
/// — viewing `&mut [T]` as `&mut [u8]` — is always sound, and saves the copy as well.
fn get<T: bytemuck::Pod>(r: &mut impl Read) -> std::io::Result<Vec<T>> {
    let mut n = [0u8; 8];
    r.read_exact(&mut n)?;
    let n = usize::try_from(u64::from_le_bytes(n)).unwrap_or(0);
    let mut v: Vec<T> = vec![T::zeroed(); n];
    r.read_exact(bytemuck::cast_slice_mut(v.as_mut_slice()))?;
    Ok(v)
}

/// `Vec<bool>` has no guaranteed layout, so it travels as bytes.
fn put_bools(w: &mut impl Write, v: &[bool]) -> std::io::Result<()> {
    let bytes: Vec<u8> = v.iter().map(|b| u8::from(*b)).collect();
    put(w, &bytes)
}

fn get_bools(r: &mut impl Read) -> std::io::Result<Vec<bool>> {
    Ok(get::<u8>(r)?.into_iter().map(|b| b != 0).collect())
}

/// Writes column batches to one scratch file.
pub struct SpillWriter {
    out: BufWriter<File>,
    rows: u64,
}

impl SpillWriter {
    /// Create or truncate a scratch file.
    ///
    /// # Errors
    /// Propagates IO failure.
    pub fn create(path: &Path) -> anyhow::Result<Self> {
        let f = File::create(path)
            .with_context(|| format!("creating scratch file {}", path.display()))?;
        Ok(Self { out: BufWriter::with_capacity(1 << 20, f), rows: 0 })
    }

    /// Rows written so far.
    #[must_use]
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Append one batch.
    ///
    /// # Errors
    /// Propagates IO failure.
    pub fn append(&mut self, c: &Columns) -> anyhow::Result<()> {
        let w = &mut self.out;
        w.write_all(&(c.len() as u64).to_le_bytes())?;
        w.write_all(&[c.source_format])?;
        for (s, o) in c.transforms {
            w.write_all(&s.to_le_bytes())?;
            w.write_all(&o.to_le_bytes())?;
        }
        // Coordinates go down as the source's own scaled integers wherever the transform
        // permits, which is 12 bytes a point rather than 24. On a 2.7 G-point block that is
        // 33 GB of scratch, and scratch is the binding constraint on what can be converted
        // at all. `raw_axis` refuses unless every value round-trips bit for bit, so this is
        // a storage choice and not a precision one; anything it refuses falls back to `f64`
        // and says so in the tag.
        match (c.raw_axis(0), c.raw_axis(1), c.raw_axis(2)) {
            (Ok(rx), Ok(ry), Ok(rz)) => {
                w.write_all(&[1u8])?;
                put(w, &rx)?;
                put(w, &ry)?;
                put(w, &rz)?;
            }
            _ => {
                w.write_all(&[0u8])?;
                put(w, &c.x)?;
                put(w, &c.y)?;
                put(w, &c.z)?;
            }
        }
        put(w, &c.intensity)?;
        put(w, &c.return_number)?;
        put(w, &c.return_count)?;
        put(w, &c.classification)?;
        put_bools(w, &c.synthetic)?;
        put_bools(w, &c.key_point)?;
        put_bools(w, &c.withheld)?;
        put_bools(w, &c.overlap)?;
        put(w, &c.scan_angle)?;
        put_bools(w, &c.scan_direction)?;
        put_bools(w, &c.edge_of_flight_line)?;
        put(w, &c.scanner_channel)?;
        put(w, &c.user_data)?;
        put(w, &c.point_source_id)?;
        put(w, &c.gps_time)?;
        put(w, &c.red)?;
        put(w, &c.green)?;
        put(w, &c.blue)?;

        w.write_all(&(c.extra.len() as u32).to_le_bytes())?;
        for (name, vals) in &c.extra {
            w.write_all(&(name.len() as u32).to_le_bytes())?;
            w.write_all(name.as_bytes())?;
            put_extra(w, vals)?;
        }
        self.rows += c.len() as u64;
        Ok(())
    }

    /// Flush and close.
    ///
    /// # Errors
    /// Propagates IO failure.
    pub fn finish(mut self) -> anyhow::Result<u64> {
        self.out.flush()?;
        Ok(self.rows)
    }
}

/// Reads back what [`SpillWriter`] wrote.
pub struct SpillReader {
    inp: BufReader<File>,
}

impl SpillReader {
    /// Open a scratch file for reading.
    ///
    /// # Errors
    /// Propagates IO failure.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let f = File::open(path)
            .with_context(|| format!("opening scratch file {}", path.display()))?;
        Ok(Self { inp: BufReader::with_capacity(1 << 20, f) })
    }

    /// Next batch, or `None` at end of file.
    ///
    /// # Errors
    /// Propagates IO failure other than a clean end of file.
    pub fn next_batch(&mut self) -> anyhow::Result<Option<Columns>> {
        let r = &mut self.inp;
        let mut n = [0u8; 8];
        match r.read_exact(&mut n) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut fmt = [0u8; 1];
        r.read_exact(&mut fmt)?;
        let mut transforms = [(0.0, 0.0); 3];
        for t in &mut transforms {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            t.0 = f64::from_le_bytes(b);
            r.read_exact(&mut b)?;
            t.1 = f64::from_le_bytes(b);
        }
        let mut tag = [0u8; 1];
        r.read_exact(&mut tag)?;
        let (x, y, z) = if tag[0] == 1 {
            let raw: [Vec<i32>; 3] = [get(r)?, get(r)?, get(r)?];
            let decode = |v: &[i32], (s, o): (f64, f64)| -> Vec<f64> {
                // NOT `mul_add`. `Columns::raw_axis` verifies the round trip with a
                // separate multiply and add, and a fused one differs in the last bit, so
                // decoding that way makes a value its own check will later reject.
                v.iter().map(|r| f64::from(*r) * s + o).collect()
            };
            (
                decode(&raw[0], transforms[0]),
                decode(&raw[1], transforms[1]),
                decode(&raw[2], transforms[2]),
            )
        } else {
            (get(r)?, get(r)?, get(r)?)
        };

        let mut c = Columns {
            source_format: fmt[0],
            transforms,
            x,
            y,
            z,
            intensity: get(r)?,
            return_number: get(r)?,
            return_count: get(r)?,
            classification: get(r)?,
            synthetic: get_bools(r)?,
            key_point: get_bools(r)?,
            withheld: get_bools(r)?,
            overlap: get_bools(r)?,
            scan_angle: get(r)?,
            scan_direction: get_bools(r)?,
            edge_of_flight_line: get_bools(r)?,
            scanner_channel: get(r)?,
            user_data: get(r)?,
            point_source_id: get(r)?,
            gps_time: get(r)?,
            red: get(r)?,
            green: get(r)?,
            blue: get(r)?,
            extra: Vec::new(),
        };
        let mut cnt = [0u8; 4];
        r.read_exact(&mut cnt)?;
        for _ in 0..u32::from_le_bytes(cnt) {
            let mut l = [0u8; 4];
            r.read_exact(&mut l)?;
            let mut name = vec![0u8; u32::from_le_bytes(l) as usize];
            r.read_exact(&mut name)?;
            c.extra.push((String::from_utf8(name)?, get_extra(r)?));
        }
        Ok(Some(c))
    }
}

fn put_extra(w: &mut impl Write, v: &ExtraValues) -> std::io::Result<()> {
    macro_rules! tagged {
        ($tag:expr, $vals:expr) => {{
            w.write_all(&[$tag])?;
            put(w, $vals)
        }};
    }
    match v {
        ExtraValues::U8(x) => tagged!(0, x),
        ExtraValues::I8(x) => tagged!(1, x),
        ExtraValues::U16(x) => tagged!(2, x),
        ExtraValues::I16(x) => tagged!(3, x),
        ExtraValues::U32(x) => tagged!(4, x),
        ExtraValues::I32(x) => tagged!(5, x),
        ExtraValues::U64(x) => tagged!(6, x),
        ExtraValues::I64(x) => tagged!(7, x),
        ExtraValues::F32(x) => tagged!(8, x),
        ExtraValues::F64(x) => tagged!(9, x),
    }
}

fn get_extra(r: &mut impl Read) -> anyhow::Result<ExtraValues> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    Ok(match tag[0] {
        0 => ExtraValues::U8(get(r)?),
        1 => ExtraValues::I8(get(r)?),
        2 => ExtraValues::U16(get(r)?),
        3 => ExtraValues::I16(get(r)?),
        4 => ExtraValues::U32(get(r)?),
        5 => ExtraValues::I32(get(r)?),
        6 => ExtraValues::U64(get(r)?),
        7 => ExtraValues::I64(get(r)?),
        8 => ExtraValues::F32(get(r)?),
        9 => ExtraValues::F64(get(r)?),
        t => anyhow::bail!("unknown extra-bytes tag {t} in scratch file"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_survives_a_round_trip_through_scratch() {
        let c = Columns {
            x: vec![1.0, 2.0],
            y: vec![3.0, 4.0],
            z: vec![5.0, 6.0],
            classification: vec![2, 12],
            gps_time: vec![1.5, 2.5],
            source_format: 3,
            extra: vec![("tree_id".into(), ExtraValues::U32(vec![7, 9]))],
            ..Columns::default()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("s.bin");
        let mut w = SpillWriter::create(&p).unwrap();
        w.append(&c).unwrap();
        assert_eq!(w.finish().unwrap(), 2);

        let mut r = SpillReader::open(&p).unwrap();
        let back = r.next_batch().unwrap().expect("one batch");
        assert_eq!(back.x, c.x);
        assert_eq!(back.z, c.z);
        assert_eq!(back.classification, c.classification);
        assert_eq!(back.gps_time, c.gps_time);
        assert_eq!(back.source_format, 3);
        assert_eq!(back.extra.len(), 1);
        assert!(r.next_batch().unwrap().is_none());
    }

    /// An absent column must come back absent, not zero-filled.
    ///
    /// The legacy formats omit `flags.overlap` and `scan.channel` entirely, and a scratch
    /// round trip that invented empty-but-present columns would silently change the schema
    /// of anything built from it.
    #[test]
    fn an_absent_column_stays_absent() {
        let c = Columns {
            x: vec![1.0],
            y: vec![2.0],
            z: vec![3.0],
            source_format: 3,
            ..Columns::default()
        };
        assert!(c.overlap.is_empty() && c.scanner_channel.is_empty());
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("s.bin");
        let mut w = SpillWriter::create(&p).unwrap();
        w.append(&c).unwrap();
        w.finish().unwrap();
        let back = SpillReader::open(&p).unwrap().next_batch().unwrap().unwrap();
        assert!(back.overlap.is_empty(), "overlap must stay absent");
        assert!(back.scanner_channel.is_empty(), "channel must stay absent");
        assert!(!back.has_overlap() && !back.has_scanner_channel());
    }
}
