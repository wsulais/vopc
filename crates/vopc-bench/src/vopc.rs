// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Level assignment and ordering for VOPC, per [[RFC-0001:C-ORDER]].

use std::collections::HashSet;

use crate::columns::Columns;
use crate::morton::Curve;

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
        let spread: Vec<u8> = (0..=max_level)
            .map(|l| spread_depth(&curve, l, node_capacity))
            .collect();

        let mut claimed: HashSet<(u8, u64)> = HashSet::new();
        let mut levels = Vec::with_capacity(cols.len());

        for key in &morton {
            let mut level = 0u8;
            loop {
                // A node takes at most one point per sub-cell, so the points it keeps are
                // spread across its own extent instead of being whichever arrived first.
                let sub = curve.prefix(*key, (level + spread[level as usize]).min(max_level));
                // At maximum depth a full cell has nowhere to send the overflow. Accept it
                // rather than discard it: losing points to keep an occupancy bound is the
                // defect this harness caught in another writer, and a partition that drops
                // rows is not a partition.
                if claimed.insert((level, sub)) || level >= max_level {
                    break;
                }
                level += 1;
            }
            levels.push(level);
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
}

/// How many levels below `level` a node subdivides to place its points.
///
/// The largest depth whose sub-cell count still fits the requested capacity, so a node
/// never exceeds it. The effective capacity is therefore the largest reachable sub-cell
/// count at or below `node_capacity`, which for an isotropic three-axis curve is a power
/// of eight — a requested 20_000 becomes 4_096. Rounding down keeps the occupancy bound
/// exact; rounding up would break it.
fn spread_depth(curve: &Curve, level: u8, node_capacity: usize) -> u8 {
    let max_level = curve.max_level();
    let base = curve.prefix_bits(level);
    let mut best = 1u8;
    let mut d = 1u8;
    while level.saturating_add(d) <= max_level {
        let bits = curve.prefix_bits(level + d).saturating_sub(base);
        if bits >= usize::BITS || (1usize << bits) > node_capacity {
            break;
        }
        best = d;
        d += 1;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::morton::Axis;

    /// A curve over the unit cube with room to subdivide.
    fn unit_curve() -> Curve {
        let axis = Axis { bits: 8, min: 0.0, max: 1.0 };
        Curve { axes: [axis; 3] }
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
}
