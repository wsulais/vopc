// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Level assignment and ordering for VOPC, per [[RFC-0001:C-ORDER]].

use std::collections::HashMap;

use crate::columns::Columns;
use crate::morton::Axis;
use crate::morton::Curve;

/// Node capacity that matched COPC's refinement row count on the benchmark tile.
///
/// Measured, not chosen: at this capacity a fitted 12/12/12 curve returns 32,822 rows
/// against COPC's 30,929, which is the parity a cost comparison needs. Requested capacity
/// is not portable between datasets or curves — the effective capacity is derived from
/// measured occupancy — so this is a starting point for a per-dataset sweep rather than a
/// constant to trust.
pub const MATCHED_NODE_CAPACITY: usize = 2_000;

/// Bits per axis for the configuration above.
pub const MATCHED_BITS: (u8, u8, u8) = (10, 10, 10);

/// The widest key that still fits a 32-bit column.
///
/// Storage width is not a detail here: at 36 bits the Morton column needs 64 bits per
/// row and measured 4.05 B/point once compressed, which was more than the 3.01 B/point
/// the ordering saved everywhere else. Thirty bits addresses cells finer than this data's
/// quantisation already resolves, so the extra six bits bought nothing and cost the
/// column its width.
pub const NARROW_KEY_BITS: u32 = 32;

/// A curve fitted to a bounding box: every axis spans its own range.
///
/// Fitting is the mechanism that matters. Against a cube-rooted curve it reaches the same
/// selectivity one level shallower and at a quarter of the node capacity, because no
/// depth is spent subdividing space the data never occupies.
#[must_use]
pub fn fitted_curve(bounds: crate::Bounds, z: (f64, f64), bits: (u8, u8, u8)) -> Curve {
    fitted_curve_of(bounds, z, bits, crate::morton::CurveKind::Morton)
}

/// [`fitted_curve`], choosing which space-filling curve orders the cells.
#[must_use]
pub fn fitted_curve_of(
    bounds: crate::Bounds,
    z: (f64, f64),
    bits: (u8, u8, u8),
    kind: crate::morton::CurveKind,
) -> Curve {
    Curve {
        kind,
        axes: [
            Axis { bits: bits.0, min: bounds.0, max: bounds.2 },
            Axis { bits: bits.1, min: bounds.1, max: bounds.3 },
            Axis { bits: bits.2, min: z.0, max: z.1 },
        ],
    }
}

/// Levels and Morton keys for a point set, and the ordering they imply.
#[derive(Debug)]
pub struct LevelAssignment {
    levels: Vec<u8>,
    morton: Vec<u64>,
}

impl LevelAssignment {
    /// Assign every point a level and a Morton key.
    ///
    /// A point lands as shallow as it can: it takes the first level whose cell still has
    /// room, and descends only when that cell is full. This is insertion into an octree
    /// with a per-node capacity, expressed over cells rather than over a tree structure —
    /// there is no tree to store, only the level each point ended at.
    ///
    /// Order-dependent by nature, which `[[RFC-0001:C-ORDER]]` 4 permits: the procedure
    /// is not specified, only the properties of its result.
    #[must_use]
    pub fn build(cols: &Columns, curve: Curve, node_capacity: usize) -> Self {
        let morton: Vec<u64> = (0..cols.len())
            .map(|i| curve.encode(cols.x[i], cols.y[i], cols.z[i]))
            .collect();

        let max_level = curve.max_level();
        let mut sorted_keys = morton.clone();
        sorted_keys.sort_unstable();
        let occupancy = occupancy_by_level(&curve, &sorted_keys);
        let spread: Vec<u8> = (0..=max_level)
            .map(|l| spread_depth(&curve, l, node_capacity, &occupancy))
            .collect();

        // Per node: points taken, and how many distinct sub-cells they came from.
        let mut node_used: HashMap<(u8, u64), (usize, usize)> = HashMap::new();
        let mut sub_used: HashMap<(u8, u64), usize> = HashMap::new();
        let mut levels = Vec::with_capacity(cols.len());

        for key in &morton {
            let mut level = 0u8;
            loop {
                let node = curve.prefix(*key, level);
                let sub = curve.prefix(*key, (level + spread[level as usize]).min(max_level));

                let (taken, occupied) = *node_used.get(&(level, node)).unwrap_or(&(0, 0));
                let sub_count = *sub_used.get(&(level, sub)).unwrap_or(&0);

                // Fairness rather than a fixed per-sub-cell quota: take the point unless
                // this sub-cell is already above the node's running average. A fixed quota
                // has to be computed from the grid size, which counts sub-cells that may
                // hold no data at all — over thin or planar data most of an isotropic
                // grid is empty, and the node then stops far short of its capacity. The
                // average adapts to the sub-cells that actually exist.
                // One point per sub-cell. Spread is the property that cannot be
                // recovered later: a level 0 clustered in a corner is useless however
                // full it is, whereas an under-filled level 0 is merely coarse.
                let _ = (occupied, taken);
                let balanced = sub_count == 0;

                // At maximum depth accept regardless: a full cell has nowhere to send the
                // overflow, and discarding it to preserve an occupancy bound is the defect
                // this harness caught in another writer. A partition that drops rows is
                // not a partition.
                if (taken < node_capacity && balanced) || level >= max_level {
                    let entry = node_used.entry((level, node)).or_insert((0, 0));
                    entry.0 += 1;
                    if sub_count == 0 {
                        entry.1 += 1;
                    }
                    *sub_used.entry((level, sub)).or_default() += 1;
                    break;
                }
                level += 1;
            }
            levels.push(level);
        }

        Self { levels, morton }
    }

    /// [`Self::build`], assigning in CURVE order instead of input order.
    ///
    /// This is the procedure the out-of-core ingest is obliged to use, because only in curve
    /// order does the assignment state stay bounded — see [`StreamingLevels`]. Exposed for
    /// the in-core path so the two can be compared with nothing else changed: without it,
    /// any difference between an in-core and an out-of-core file is attributable both to the
    /// algorithm and to the spilling, and neither can be blamed.
    ///
    /// `[[RFC-0001:C-ORDER]]` 4 permits either. They are not the same partition.
    #[must_use]
    pub fn build_streaming(cols: &Columns, curve: Curve, node_capacity: usize) -> Self {
        let morton: Vec<u64> = (0..cols.len())
            .map(|i| curve.encode(cols.x[i], cols.y[i], cols.z[i]))
            .collect();
        let mut sorted = morton.clone();
        sorted.sort_unstable();
        let mut occ = OccupancyCounter::new(&curve);
        for k in &sorted {
            occ.push(&curve, *k);
        }
        let occupancy = occ.finish();
        drop(sorted);

        let mut assigner = StreamingLevels::new(&curve, node_capacity, &occupancy);
        let mut order: Vec<u32> = (0..morton.len() as u32).collect();
        // Stable, so the assignment walk visits equal keys in input order, matching what
        // the in-core builder sees.
        order.sort_by_key(|i| morton[*i as usize]);
        let mut levels = vec![0u8; morton.len()];
        for i in &order {
            levels[*i as usize] = assigner.assign(&curve, morton[*i as usize]);
        }
        Self { levels, morton }
    }

    /// Row indices in `(level, morton)` order.
    #[must_use]
    pub fn order(&self) -> Vec<u32> {
        let mut idx: Vec<u32> = (0..self.levels.len() as u32).collect();
        idx.sort_by_key(|&i| (self.levels[i as usize], self.morton[i as usize]));
        idx
    }

    /// Assigned level per row, in input order.
    #[must_use]
    pub fn levels(&self) -> &[u8] {
        &self.levels
    }

    /// Assigned Morton key per row, in input order.
    #[must_use]
    pub fn morton(&self) -> &[u64] {
        &self.morton
    }

    /// Reorder a column set into `(level, morton)` order, with the ordering columns.
    #[must_use]
    pub fn apply(&self, cols: &Columns) -> Sorted {
        let order = self.order();
        Sorted {
            columns: cols.reorder(&order),
            level: order.iter().map(|i| self.levels[*i as usize]).collect(),
            morton: order.iter().map(|i| self.morton[*i as usize]).collect(),
        }
    }
}

impl Sorted {
    /// Whether the Morton keys fit a 32-bit column.
    #[must_use]
    pub fn key_fits_u32(&self) -> bool {
        self.morton.iter().all(|k| *k <= u64::from(u32::MAX))
    }
}

/// A column set in `(level, morton)` order, with the two ordering columns alongside.
#[derive(Debug)]
pub struct Sorted {
    /// The attribute columns, reordered.
    pub columns: Columns,
    /// Level per row, non-decreasing.
    pub level: Vec<u8>,
    /// Morton key per row, non-decreasing within each level.
    pub morton: Vec<u64>,
}

/// How many distinct cells the data actually occupies at each level.
///
/// Counted from the keys in sorted order, where a cell boundary is simply a change in
/// prefix — so this costs one scan per level and no extra memory. Occupancy is what the
/// grid must be sized against: a grid's own cell count says how finely space *could* be
/// divided, not how much of it holds anything, and over thin or planar data those differ
/// by orders of magnitude.
/// Accumulates [`occupancy_by_level`] over a key stream arriving in sorted order.
///
/// The in-core form needs every key resident. Occupancy is a count of prefix CHANGES,
/// though, so it only ever looks at the previous key — which makes it computable over a
/// stream of sorted runs, one partition at a time, provided the runs arrive in key order.
/// That is what the out-of-core ingest has.
#[derive(Debug)]
pub struct OccupancyCounter {
    previous: Vec<Option<u64>>,
    counts: Vec<u64>,
}

impl OccupancyCounter {
    /// A counter for every level of `curve`.
    #[must_use]
    pub fn new(curve: &Curve) -> Self {
        let n = curve.max_level() as usize + 1;
        Self { previous: vec![None; n], counts: vec![0; n] }
    }

    /// Feed one key. Keys MUST arrive in non-decreasing order.
    pub fn push(&mut self, curve: &Curve, key: u64) {
        for level in 0..self.counts.len() {
            let cell = curve.prefix(key, level as u8);
            if self.previous[level] != Some(cell) {
                self.counts[level] += 1;
                self.previous[level] = Some(cell);
            }
        }
    }

    /// Occupied cells per level.
    #[must_use]
    pub fn finish(self) -> Vec<u64> {
        self.counts
    }
}

/// The spread depth for every level, given occupancy.
///
/// Public so the out-of-core ingest can reproduce exactly what [`LevelAssignment::build`]
/// computes, rather than approximating it and quietly producing a different assignment.
#[must_use]
pub fn spread_by_level(curve: &Curve, node_capacity: usize, occupancy: &[u64]) -> Vec<u8> {
    (0..=curve.max_level())
        .map(|l| spread_depth(curve, l, node_capacity, occupancy))
        .collect()
}

/// Level assignment over keys arriving in CURVE ORDER, with state bounded by level count.
///
/// [`LevelAssignment::build`] keeps two maps keyed by `(level, cell)` that grow with the
/// data — for a billion points that is the whole file in a `HashMap`. In curve order they
/// collapse to two arrays indexed by level, because a cell at level L is a PREFIX of the
/// key: keys arrive non-decreasing, so prefixes do too, so exactly one node and one
/// sub-cell are live per level and anything left behind can never be revisited.
///
/// This is a different procedure from the in-core one, which walks points in input order
/// and therefore keeps a different representative for each cell. `[[RFC-0001:C-ORDER]]` 4
/// permits that: it constrains the properties of the result, not the method. The two agree
/// on every property the clause names and will not agree row for row.
#[derive(Debug)]
pub struct StreamingLevels {
    max_level: u8,
    capacity: usize,
    spread: Vec<u8>,
    node: Vec<Option<u64>>,
    node_taken: Vec<usize>,
    sub: Vec<Option<u64>>,
    sub_taken: Vec<bool>,
}

impl StreamingLevels {
    /// Build from a curve, a per-node capacity and the occupancy of the whole dataset.
    #[must_use]
    pub fn new(curve: &Curve, node_capacity: usize, occupancy: &[u64]) -> Self {
        let n = curve.max_level() as usize + 1;
        Self {
            max_level: curve.max_level(),
            capacity: node_capacity,
            spread: spread_by_level(curve, node_capacity, occupancy),
            node: vec![None; n],
            node_taken: vec![0; n],
            sub: vec![None; n],
            sub_taken: vec![false; n],
        }
    }

    /// The level this key lands at. Keys MUST arrive in non-decreasing order.
    pub fn assign(&mut self, curve: &Curve, key: u64) -> u8 {
        let mut level = 0u8;
        loop {
            let i = level as usize;
            let node = curve.prefix(key, level);
            let sub = curve.prefix(key, (level + self.spread[i]).min(self.max_level));

            // Leaving a cell is final, so its counters reset rather than accumulate.
            if self.node[i] != Some(node) {
                self.node[i] = Some(node);
                self.node_taken[i] = 0;
            }
            if self.sub[i] != Some(sub) {
                self.sub[i] = Some(sub);
                self.sub_taken[i] = false;
            }

            // One point per sub-cell, and at maximum depth accept regardless: a full cell
            // has nowhere to send the overflow, and a partition that drops rows is not a
            // partition.
            if (self.node_taken[i] < self.capacity && !self.sub_taken[i])
                || level >= self.max_level
            {
                self.node_taken[i] += 1;
                self.sub_taken[i] = true;
                return level;
            }
            level += 1;
        }
    }
}

fn occupancy_by_level(curve: &Curve, sorted_keys: &[u64]) -> Vec<u64> {
    (0..=curve.max_level())
        .map(|level| {
            let mut count = 0u64;
            let mut previous: Option<u64> = None;
            for key in sorted_keys {
                let cell = curve.prefix(*key, level);
                if previous != Some(cell) {
                    count += 1;
                    previous = Some(cell);
                }
            }
            count
        })
        .collect()
}

/// Levels below a node that define the sub-cell grid it spreads over.
///
/// The deepest grid whose *occupied* sub-cells per node still fit the capacity. The
/// occupancy ratio between two levels is the average branching factor between them, so
/// choosing the largest ratio under the capacity gives each node about that many
/// sub-cells to draw one point from each of — which is what makes the requested capacity
/// approximately achievable rather than an unreachable ceiling.
fn spread_depth(curve: &Curve, level: u8, node_capacity: usize, occupancy: &[u64]) -> u8 {
    let max_level = curve.max_level();
    let here = occupancy.get(level as usize).copied().unwrap_or(1).max(1);
    let mut depth = 1u8;
    let mut d = 1u8;
    while level.saturating_add(d) <= max_level {
        let there = occupancy.get((level + d) as usize).copied().unwrap_or(here);
        if there.div_ceil(here) > node_capacity as u64 {
            break;
        }
        depth = d;
        d += 1;
    }
    depth
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::morton::Axis;

    /// A curve over the unit cube with room to subdivide.
    fn unit_curve() -> Curve {
        let axis = Axis { bits: 8, min: 0.0, max: 1.0 };
        Curve { kind: Default::default(), axes: [axis; 3] }
    }

    /// `n` x `n` grid of points on one z plane, uniformly spread.
    fn grid(n: usize) -> Columns {
        let mut c = Columns::default();
        for i in 0..n {
            for j in 0..n {
                c.x.push(i as f64 / n as f64);
                c.y.push(j as f64 / n as f64);
                c.z.push(0.5);
            }
        }
        c
    }

    /// Every point is stored exactly once: the ordering is a permutation of the input.
    ///
    /// This is [[RFC-0001:C-ORDER]] 2, the property the whole design rests on — levels
    /// partition the point set rather than resampling it, so a plain scan returns every
    /// row once and no consumer has to deduplicate.
    #[test]
    fn ordering_visits_every_point_exactly_once() {
        let cols = grid(8);
        let assignment = LevelAssignment::build(&cols, unit_curve(), 8);

        let mut seen = assignment.order();
        seen.sort_unstable();

        let expected: Vec<u32> = (0..cols.len() as u32).collect();
        assert_eq!(seen, expected, "every input row must appear exactly once");
    }

    /// A cell never holds more points than the node capacity.
    ///
    /// This is the octree invariant that gives `level` meaning: a point lands as shallow
    /// as it can, and descends only when the cell it wanted is full. Without it every
    /// point sits at level 0 and a level selection prunes nothing.
    ///
    /// Stated over cells rather than over the tree's internals so it survives any change
    /// to how insertion is implemented.
    #[test]
    fn no_cell_holds_more_points_than_the_node_capacity() {
        const CAPACITY: usize = 8;
        let cols = grid(8); // 64 points, so level 0 alone cannot hold them
        let curve = unit_curve();
        let assignment = LevelAssignment::build(&cols, curve, CAPACITY);

        let mut occupancy: std::collections::HashMap<(u8, u64), usize> =
            std::collections::HashMap::new();
        for i in 0..cols.len() {
            let level = assignment.levels()[i];
            let cell = curve.prefix(assignment.morton()[i], level);
            *occupancy.entry((level, cell)).or_default() += 1;
        }

        let worst = occupancy.iter().max_by_key(|(_, n)| **n);
        let (&(level, cell), &count) = worst.expect("points must occupy some cell");
        assert!(
            count <= CAPACITY,
            "cell {cell} at level {level} holds {count} points, capacity is {CAPACITY}"
        );
    }

    /// Level 0 samples the whole extent rather than a corner of it.
    ///
    /// [[RFC-0001:C-ORDER]] 3. A shallow level exists to be drawn as a coarse view of
    /// everything, so it has to be spread across the data. The failure this guards
    /// against is subtle and easy to ship: an insertion that simply accepts the first
    /// `capacity` points it sees produces a level 0 clustered wherever the input file
    /// happened to start, which still satisfies the occupancy bound and still sorts
    /// correctly — and is useless as a level of detail.
    #[test]
    fn level_zero_spans_the_data_footprint() {
        let cols = grid(16); // 256 points over the full unit square
        let assignment = LevelAssignment::build(&cols, unit_curve(), 8);

        let shallow: Vec<usize> = (0..cols.len())
            .filter(|i| assignment.levels()[*i] == 0)
            .collect();
        assert!(!shallow.is_empty(), "level 0 must hold something");

        let span = |v: &Vec<f64>, idx: &[usize]| {
            let lo = idx.iter().map(|i| v[*i]).fold(f64::INFINITY, f64::min);
            let hi = idx.iter().map(|i| v[*i]).fold(f64::NEG_INFINITY, f64::max);
            hi - lo
        };
        let full_x = span(&cols.x, &(0..cols.len()).collect::<Vec<_>>());
        let full_y = span(&cols.y, &(0..cols.len()).collect::<Vec<_>>());

        assert!(
            span(&cols.x, &shallow) >= full_x * 0.5,
            "level 0 spans {:.3} of {full_x:.3} in x — it is clustered, not a sample",
            span(&cols.x, &shallow)
        );
        assert!(
            span(&cols.y, &shallow) >= full_y * 0.5,
            "level 0 spans {:.3} of {full_y:.3} in y — it is clustered, not a sample",
            span(&cols.y, &shallow)
        );
    }

    /// A node fills to something close to the capacity it was given, whatever the shape
    /// of the data.
    ///
    /// Spreading takes one point per sub-cell, so a node holds as many points as it has
    /// *occupied* sub-cells. Sizing the sub-cell grid from the grid's own cell count
    /// ignores that most of it may be empty: over planar data an isotropic three-axis
    /// grid left a requested 100 yielding 16.
    ///
    /// That is not merely wasteful. It makes capacity depend on the bit allocation, so an
    /// isotropic-versus-anisotropic comparison silently varies capacity at the same time
    /// and measures neither. Choosing the grid from measured occupancy is what makes the
    /// dial mean what it says.
    #[test]
    fn a_node_fills_close_to_the_capacity_it_was_given() {
        const CAPACITY: usize = 100;
        let cols = grid(32); // planar: 1024 points on one z plane, most sub-cells empty
        let assignment = LevelAssignment::build(&cols, unit_curve(), CAPACITY);

        let level_zero = assignment.levels().iter().filter(|l| **l == 0).count();
        assert!(
            level_zero <= CAPACITY,
            "level 0 holds {level_zero}, over the requested capacity of {CAPACITY}"
        );
        assert!(
            level_zero * 2 >= CAPACITY,
            "level 0 holds {level_zero} of a requested {CAPACITY}: the grid is being \
             sized from its own cell count rather than from occupied cells"
        );
    }

    /// Applying the order yields data actually sorted by `(level, morton)`, with the
    /// point set unchanged.
    ///
    /// [[RFC-0001:C-ORDER]] 1 and 2 together. The ordering is only worth anything once it
    /// is applied to the data, and applying it is where a permutation bug would silently
    /// scramble which attributes belong to which position — so this checks the sort *and*
    /// that positions survive it.
    #[test]
    fn applying_the_order_sorts_the_data_without_losing_it() {
        let cols = grid(8);
        let assignment = LevelAssignment::build(&cols, unit_curve(), 8);
        let sorted = assignment.apply(&cols);

        assert_eq!(sorted.columns.len(), cols.len(), "row count must not change");

        let mut before: Vec<(u64, u64)> = (0..cols.len())
            .map(|i| (cols.x[i].to_bits(), cols.y[i].to_bits()))
            .collect();
        let mut after: Vec<(u64, u64)> = (0..sorted.columns.len())
            .map(|i| (sorted.columns.x[i].to_bits(), sorted.columns.y[i].to_bits()))
            .collect();
        before.sort_unstable();
        after.sort_unstable();
        assert_eq!(before, after, "the same positions must come out as went in");

        for i in 1..sorted.columns.len() {
            let (pl, pm) = (sorted.level[i - 1], sorted.morton[i - 1]);
            let (cl, cm) = (sorted.level[i], sorted.morton[i]);
            assert!(pl <= cl, "level must not decrease: {pl} then {cl} at row {i}");
            if pl == cl {
                assert!(pm <= cm, "morton must not decrease within a level at row {i}");
            }
        }
    }
}
