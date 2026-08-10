// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Out-of-core VOPC ingest: level-major, curve-ordered output without holding the points.
//!
//! [`crate::vopc::LevelAssignment::build`] needs every column resident, which at the ~143
//! bytes per point run 39 measured puts a 1.13 G-point survey past any machine here. This
//! holds only the CURVE KEY and the assigned LEVEL in memory — 9 bytes per point — and
//! spills the points themselves to scratch exactly once. The ceiling moves by about 16x,
//! and the thing that scales is the part that was always small.
//!
//! ## Why it can be streamed at all
//!
//! Level assignment looks inherently global: the in-core form keeps two maps keyed by
//! `(level, cell)` and consults them for every point. But a cell at level L is a PREFIX of
//! the curve key, so in curve order the prefixes arrive non-decreasing, exactly one node and
//! one sub-cell are live per level, and anything left behind can never be revisited. The
//! maps collapse to arrays indexed by level — see [`crate::vopc::StreamingLevels`].
//!
//! That is a DIFFERENT procedure from the in-core one, which walks input order and so keeps
//! a different representative for each cell. `[[RFC-0001:C-ORDER]]` 4 permits it: the clause
//! constrains the properties of the result, not the method. The two will not agree row for
//! row and must agree on every property the clause names.
//!
//! ## The passes
//!
//! 1. **Bounds.** Stream once for the exact x/y/z extent, because the curve is fitted to it
//!    and a header cannot be trusted — run 42 found this corpus mislabelling its own GPS
//!    time representation.
//! 2. **Keys.** Stream again, computing one key per row into a `Vec<u64>`.
//! 3. **Assign.** Sort the keys, take occupancy and spread from them, and run
//!    `StreamingLevels` to get one level per row. Nothing is read here.
//! 4. **Distribute.** Stream a third time, appending each point to the scratch file for its
//!    `(level, key bucket)`. This is the only full-width write.
//! 5. **Emit.** For each level in turn, for each bucket in key order, load the scratch,
//!    recompute keys, sort within the bucket and hand the batch to the writer. Level-major
//!    outside, curve order inside, which is what `C-ORDER` asks for.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::arms::vortex as arm3;
use crate::columns::Columns;
use crate::morton::Curve;
use crate::spill::SpillReader;
use crate::spill::SpillWriter;
use crate::vopc::OccupancyCounter;
use crate::vopc::StreamingLevels;

/// Rows per ingest batch while streaming the source.
const BATCH_ROWS: u64 = 2_000_000;

/// Key-range buckets per level.
///
/// Sets how much has to be sorted in memory at once during the emit pass: one bucket's worth
/// of points at the deepest level. It also sets the scratch file count, at levels x buckets.
const BUCKETS: usize = 256;

/// Rows to accumulate before handing the writer a chunk.
///
/// Matches the block row cap the in-core arms are measured at, so a file built either way
/// presents the writer with the same shape.
const EMIT_ROWS: usize = 49_152;

/// What the ingest produced.
#[derive(Debug)]
pub struct Ingested {
    /// Rows written.
    pub points: u64,
    /// Levels actually used.
    pub levels: u8,
}

/// Convert `source` into a level-major, curve-ordered Vortex file at `dest`.
///
/// # Errors
/// Propagates IO, decode and encoding failure.
pub fn ingest(
    source: &Path,
    dest: &Path,
    scratch: &Path,
    curve_kind: crate::morton::CurveKind,
    bits: (u8, u8, u8),
    node_capacity: usize,
    encodings: arm3::Encodings,
    scaled: bool,
) -> anyhow::Result<Ingested> {
    std::fs::create_dir_all(scratch)?;

    // 1. Bounds.
    let mut b = Bounds::default();
    let total = Columns::stream_las(source, BATCH_ROWS, |c| {
        b.extend(c);
        Ok(())
    })?;
    anyhow::ensure!(total > 0, "source produced no points");
    let curve = crate::vopc::fitted_curve_of(
        (b.min_x, b.min_y, b.max_x, b.max_y),
        (b.min_z, b.max_z),
        bits,
        curve_kind,
    );
    eprintln!("  bounds pass: {total} points");

    // 2. Keys. Eight bytes a point, and the only thing besides the levels that is resident.
    let mut keys: Vec<u64> = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
    Columns::stream_las(source, BATCH_ROWS, |c| {
        for i in 0..c.len() {
            keys.push(curve.encode(c.x[i], c.y[i], c.z[i]));
        }
        Ok(())
    })?;
    eprintln!("  key pass: {} keys", keys.len());

    // 3. Assign. Occupancy and spread come from the sorted keys, exactly as in core; the
    //    assignment then walks them in curve order rather than input order.
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    let mut occ = OccupancyCounter::new(&curve);
    for k in &sorted {
        occ.push(&curve, *k);
    }
    let occupancy = occ.finish();

    let mut assigner = StreamingLevels::new(&curve, node_capacity, &occupancy);
    // Levels are assigned in curve order, so the walk follows the sorted keys; the result is
    // scattered back to input order because the distribute pass reads the source that way.
    let mut order: Vec<u32> = (0..keys.len() as u32).collect();
    order.sort_unstable_by_key(|i| keys[*i as usize]);
    let mut level = vec![0u8; keys.len()];
    for i in &order {
        level[*i as usize] = assigner.assign(&curve, keys[*i as usize]);
    }
    drop(sorted);
    drop(order);
    let max_level = level.iter().copied().max().unwrap_or(0);
    eprintln!("  assign pass: levels 0..={max_level}");

    // Bucket boundaries by key quantile, so each bucket holds a comparable number of rows
    // whatever the data's density does.
    let bounds_of_bucket = quantiles(&keys, BUCKETS);
    let bucket_of = |k: u64| match bounds_of_bucket.binary_search(&k) {
        Ok(i) => i.min(BUCKETS - 1),
        Err(i) => i.saturating_sub(1).min(BUCKETS - 1),
    };

    // 4. Distribute: the only pass that writes point data.
    let path_of = |l: u8, bkt: usize| -> PathBuf { scratch.join(format!("l{l}b{bkt}.bin")) };
    let mut writers: std::collections::HashMap<(u8, usize), SpillWriter> =
        std::collections::HashMap::new();
    let mut row = 0usize;
    Columns::stream_las(source, BATCH_ROWS, |c| {
        // One batch fans out to several scratch files, so it is split by destination and
        // each piece appended whole rather than a row at a time.
        let mut groups: std::collections::HashMap<(u8, usize), Vec<u32>> =
            std::collections::HashMap::new();
        for i in 0..c.len() {
            let g = (level[row + i], bucket_of(keys[row + i]));
            groups.entry(g).or_default().push(i as u32);
        }
        for (g, idx) in groups {
            let part = c.reorder(&idx);
            let w = match writers.entry(g) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let p = path_of(g.0, g.1);
                    e.insert(SpillWriter::create(&p)?)
                }
            };
            w.append(&part)?;
        }
        row += c.len();
        Ok(())
    })?;
    let used: Vec<(u8, usize)> = {
        let mut k: Vec<_> = writers.keys().copied().collect();
        k.sort_unstable();
        k
    };
    for (_, w) in writers.drain() {
        w.finish()?;
    }
    eprintln!("  distribute pass: {} scratch files", used.len());

    // 5. Emit in (level, bucket, key) order.
    let (tx, rx) = std::sync::mpsc::sync_channel::<::vortex::array::ArrayRef>(2);
    let dest_owned = dest.to_path_buf();
    let writer = std::thread::spawn(move || arm3::write_stream_with(&dest_owned, rx, encodings));

    // Coalesced before it reaches the writer. One chunk per bucket meant ~1500-row chunks
    // here, which compressed 14% worse than the in-core path's contiguous array; consecutive
    // buckets within a level are contiguous in curve order, so they can be joined.
    //
    // Never across a LEVEL boundary, though. A chunk holding one level can be skipped whole
    // by a `level <= k` filter, and mixing levels would forfeit exactly the pruning the
    // ordering exists to enable.
    // Chunks may SPAN levels, and the level column carries the value per row. Forcing
    // level-homogeneous chunks looked better for pruning — a chunk of one level is skipped
    // whole by a `level <= k` filter — but it cost 12% of the file: with eleven levels of
    // which the deepest holds most points, every boundary left a short block, and Pco
    // compresses per block. The in-core writer splits the sorted array every `EMIT_ROWS`
    // rows and lets blocks straddle levels, so matching it is also what makes the two
    // comparable. Zone statistics on `level` still prune, just per block rather than
    // perfectly.
    let mut emitted = 0u64;
    let mut pending = Columns::default();
    let mut pending_levels: Vec<u8> = Vec::new();

    for (l, bkt) in &used {
        let p = path_of(*l, *bkt);
        let mut r = SpillReader::open(&p)?;
        while let Some(part) = r.next_batch()? {
            // Sorted within the bucket, which with the outer loop gives (level, curve) order.
            let ks: Vec<u64> = (0..part.len())
                .map(|i| curve.encode(part.x[i], part.y[i], part.z[i]))
                .collect();
            let mut idx: Vec<u32> = (0..part.len() as u32).collect();
            // STABLE, so rows sharing a curve key keep the order the source gave them. The
            // in-core `LevelAssignment::order` sorts stably too, and that tie order is
            // acquisition order — which is what makes gps_time and colour compress. An
            // unstable sort here cost 21-24% on exactly those columns.
            idx.sort_by_key(|i| ks[*i as usize]);
            let ordered = part.reorder(&idx);
            pending_levels.extend(std::iter::repeat_n(*l, ordered.len()));
            pending.append(&ordered);
            while pending.len() >= EMIT_ROWS {
                emitted += flush(&tx, &mut pending, &mut pending_levels, EMIT_ROWS, scaled)?;
            }
        }
        drop(r);
        std::fs::remove_file(&p).ok();
    }
    let rest = pending.len();
    emitted += flush(&tx, &mut pending, &mut pending_levels, rest, scaled)?;
    drop(tx);
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer thread panicked"))?
        .context("writing vortex file")?;

    anyhow::ensure!(
        emitted == total,
        "emitted {emitted} rows against {total} read; a partition that drops rows is not a \
         partition"
    );
    Ok(Ingested { points: total, levels: max_level + 1 })
}

/// Hand the writer the first `take` rows of `pending`, keeping the remainder buffered.
fn flush(
    tx: &std::sync::mpsc::SyncSender<::vortex::array::ArrayRef>,
    pending: &mut Columns,
    levels: &mut Vec<u8>,
    take: usize,
    scaled: bool,
) -> anyhow::Result<u64> {
    if take == 0 || pending.is_empty() {
        return Ok(0);
    }
    let take = take.min(pending.len());
    let head: Vec<u32> = (0..take as u32).collect();
    let chunk = pending.reorder(&head);
    let chunk_levels: Vec<u8> = levels[..take].to_vec();

    // The remainder is carried forward rather than dropped: a partition that loses rows is
    // not a partition.
    let tail: Vec<u32> = (take as u32..pending.len() as u32).collect();
    *pending = pending.reorder(&tail);
    levels.drain(..take);

    let array = arm3::table_with_levels(&chunk, &chunk_levels, scaled)?;
    tx.send(array).map_err(|_| anyhow::anyhow!("writer stopped early"))?;
    Ok(take as u64)
}

/// Key values splitting the data into `n` roughly equal buckets.
fn quantiles(keys: &[u64], n: usize) -> Vec<u64> {
    let mut s = keys.to_vec();
    s.sort_unstable();
    (0..n).map(|i| s[i * s.len() / n]).collect()
}

#[derive(Debug)]
struct Bounds {
    min_x: f64,
    min_y: f64,
    min_z: f64,
    max_x: f64,
    max_y: f64,
    max_z: f64,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            min_z: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
            max_z: f64::NEG_INFINITY,
        }
    }
}

impl Bounds {
    fn extend(&mut self, c: &Columns) {
        for i in 0..c.len() {
            self.min_x = self.min_x.min(c.x[i]);
            self.max_x = self.max_x.max(c.x[i]);
            self.min_y = self.min_y.min(c.y[i]);
            self.max_y = self.max_y.max(c.y[i]);
            self.min_z = self.min_z.min(c.z[i]);
            self.max_z = self.max_z.max(c.z[i]);
        }
    }
}

/// The curve a given configuration fits to a source, for callers needing it separately.
#[must_use]
pub fn curve_for(
    bounds: crate::Bounds,
    z: (f64, f64),
    bits: (u8, u8, u8),
    kind: crate::morton::CurveKind,
) -> Curve {
    crate::vopc::fitted_curve_of(bounds, z, bits, kind)
}
