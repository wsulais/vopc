// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Morton (Z-order) keys with a per-axis bit allocation.
//!
//! The per-axis allocation is what separates benchmark arm 4c from 4a. A cube-rooted
//! octree spends traversal depth on axes that carry no data — forestry lidar runs
//! roughly 50:1 in aspect ratio, so a cube covering the Y span wastes most of its Z
//! subdivisions on empty space. Allocating bits per axis lets the key match the data's
//! shape, and allocating zero bits to an axis degenerates the curve to 2-D.
//!
//! Implements `[[RFC-0001:C-KEY]]` in full: the quantisation of item 1, the
//! most-significant-bit-aligned interleave of item 2, and the level-to-prefix mapping of
//! item 3. That clause was written from this implementation after a test here caught the
//! interleave bug its rationale now warns about.

/// One axis of a Morton key: how many bits it gets, and the coordinate range they span.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    /// Number of bits allocated to this axis. Zero removes the axis from the curve.
    pub bits: u8,
    /// Inclusive lower bound of the coordinate range the bits span.
    pub min: f64,
    /// Inclusive upper bound of the coordinate range the bits span.
    pub max: f64,
}

impl Axis {
    /// Quantise a coordinate to this axis's integer cell index.
    ///
    /// Values outside `[min, max]` clamp rather than wrap: a coordinate marginally
    /// outside a declared extent is a rounding artefact, whereas a wrapped index would
    /// place a point on the opposite side of the file.
    #[must_use]
    pub fn quantise(&self, value: f64) -> u32 {
        if self.bits == 0 {
            return 0;
        }
        let levels = 1u64 << self.bits;
        let span = self.max - self.min;
        if span <= 0.0 {
            return 0;
        }
        let t = (value - self.min) / span;
        let scaled = t * levels as f64;
        // `levels - 1` is the last valid index; a value exactly at `max` would otherwise
        // quantise to `levels` and overflow the allocation.
        scaled.clamp(0.0, (levels - 1) as f64) as u32
    }
}

/// A Morton curve over up to three axes with independent bit allocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve {
    /// Which curve orders the cells. Defaults to Z-order.
    pub kind: CurveKind,
    /// Per-axis allocations, in `x`, `y`, `z` order.
    pub axes: [Axis; 3],
}

/// Which space-filling curve orders the cells.
///
/// Both are hierarchical in the same way — the top `3k` bits of a key name the level-`k`
/// cell — so `prefix`, level assignment and everything built on them are indifferent to the
/// choice. What differs is locality *within* a level: Z-order jumps the full width of the
/// cube whenever a high-order bit flips, where Hilbert's successive cells always share a
/// face. Fewer, shorter jumps should mean tighter per-zone bounding boxes and smoother
/// coordinate deltas, at the cost of a more expensive encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CurveKind {
    /// Z-order: interleave the axis bits. One shift and mask per bit.
    #[default]
    Morton,
    /// Hilbert order, via Skilling's transform.
    Hilbert,
}

impl Curve {
    /// Total bits consumed by the key. Must not exceed 64.
    #[must_use]
    pub fn total_bits(&self) -> u32 {
        self.axes.iter().map(|a| u32::from(a.bits)).sum()
    }

    /// Encode a coordinate to its Morton key.
    ///
    /// Axes are aligned by their *most significant* bit, not by absolute bit position:
    /// at each level, every axis that still has bits left contributes its next bit, most
    /// significant first. An axis with a smaller allocation therefore stops contributing
    /// once exhausted, rather than starting late.
    ///
    /// Getting this backwards is a subtle and costly error. If a short axis contributed
    /// its bits at the *deepest* levels instead, a level-1 cell would span that axis
    /// entirely — the coarse cells would be slabs, and the anisotropic key would prune
    /// worse than an isotropic one on exactly the thin data it exists to serve.
    #[must_use]
    pub fn encode(&self, x: f64, y: f64, z: f64) -> u64 {
        let mut q = [
            self.axes[0].quantise(x),
            self.axes[1].quantise(y),
            self.axes[2].quantise(z),
        ];
        if self.kind == CurveKind::Hilbert {
            // Skilling's transform needs every axis the same width, so a short axis is
            // shifted up to the widest and its low bits read as zero. That is the same
            // MSB-alignment the interleave below performs, applied before the transform
            // rather than during it.
            let width = self.axes.iter().map(|a| a.bits).max().unwrap_or(0);
            for (i, axis) in self.axes.iter().enumerate() {
                q[i] <<= width - axis.bits;
            }
            skilling_transform(&mut q, width);
        }
        let mut key = 0u64;
        let mut emitted = 0u32;
        let max_bits = self.axes.iter().map(|a| a.bits).max().unwrap_or(0);

        for level in 0..max_bits {
            for (axis_idx, axis) in self.axes.iter().enumerate() {
                // A Hilbert key is the transpose of all three transformed axes at the full
                // width; dropping a short axis's bits here would drop bits the transform
                // has already mixed across axes.
                let width = if self.kind == CurveKind::Hilbert { max_bits } else { axis.bits };
                if level >= width {
                    continue;
                }
                // The level-th bit of this axis, counting from its most significant.
                let shift = width - 1 - level;
                let bit = (q[axis_idx] >> shift) & 1;
                key = (key << 1) | u64::from(bit);
                emitted += 1;
            }
        }
        debug_assert!(
            self.kind == CurveKind::Hilbert || emitted == self.total_bits(),
            "Z-order must emit exactly the allocated bits"
        );
        key
    }

    /// The deepest level this allocation can address.
    ///
    /// Beyond it no axis has bits left, so no further subdivision is possible.
    #[must_use]
    pub fn max_level(&self) -> u8 {
        self.axes.iter().map(|a| a.bits).max().unwrap_or(0)
    }

    /// The number of leading key bits that identify a cell at `level`.
    ///
    /// A level consumes one bit from every axis that still has an allocation at that
    /// depth, so with an anisotropic allocation the prefix length is not `level * 3`.
    #[must_use]
    pub fn prefix_bits(&self, level: u8) -> u32 {
        let max_bits = self.axes.iter().map(|a| a.bits).max().unwrap_or(0);
        let depth = u32::from(level).min(u32::from(max_bits));
        (0..depth)
            .map(|l| {
                self.axes
                    .iter()
                    .filter(|a| u32::from(a.bits) > l)
                    .count() as u32
            })
            .sum()
    }

    /// The cell index at `level` that `key` belongs to.
    #[must_use]
    pub fn prefix(&self, key: u64, level: u8) -> u64 {
        let total = self.total_bits();
        let keep = self.prefix_bits(level);
        if keep == 0 || total == 0 {
            return 0;
        }
        let drop = total.saturating_sub(keep);
        key >> drop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iso(bits: u8) -> Curve {
        let axis = Axis { bits, min: 0.0, max: 1.0 };
        Curve { kind: Default::default(), axes: [axis; 3] }
    }

    #[test]
    fn quantise_clamps_at_upper_bound() {
        let axis = Axis { bits: 4, min: 0.0, max: 1.0 };
        // 4 bits => 16 levels, last valid index 15.
        assert_eq!(axis.quantise(1.0), 15);
        assert_eq!(axis.quantise(2.0), 15);
        assert_eq!(axis.quantise(-1.0), 0);
    }

    #[test]
    fn zero_bit_axis_degenerates_to_2d() {
        let curve = Curve {
            kind: Default::default(),
            axes: [
                Axis { bits: 8, min: 0.0, max: 1.0 },
                Axis { bits: 8, min: 0.0, max: 1.0 },
                Axis { bits: 0, min: 0.0, max: 1.0 },
            ],
        };
        assert_eq!(curve.total_bits(), 16);
        // Z cannot affect the key when it has no allocation.
        assert_eq!(curve.encode(0.3, 0.7, 0.0), curve.encode(0.3, 0.7, 0.99));
    }

    #[test]
    fn ordering_preserves_spatial_locality() {
        let curve = iso(8);
        // Two points in the same fine cell share a longer prefix than two far apart.
        let a = curve.encode(0.10, 0.10, 0.10);
        let b = curve.encode(0.11, 0.11, 0.11);
        let far = curve.encode(0.90, 0.90, 0.90);
        assert!((a ^ b).leading_zeros() > (a ^ far).leading_zeros());
    }

    #[test]
    fn prefix_identifies_cell_consistently() {
        let curve = iso(8);
        // Points within the same level-2 cell share a level-2 prefix.
        let a = curve.encode(0.01, 0.01, 0.01);
        let b = curve.encode(0.02, 0.02, 0.02);
        assert_eq!(curve.prefix(a, 2), curve.prefix(b, 2));
    }

    #[test]
    fn anisotropic_prefix_bits_are_not_three_per_level() {
        let curve = Curve {
            kind: Default::default(),
            axes: [
                Axis { bits: 8, min: 0.0, max: 1.0 },
                Axis { bits: 8, min: 0.0, max: 1.0 },
                Axis { bits: 2, min: 0.0, max: 1.0 },
            ],
        };
        // The two shallowest levels draw from all three axes; deeper ones only from x, y.
        assert_eq!(curve.prefix_bits(1), 3);
        assert_eq!(curve.prefix_bits(2), 6);
        assert_eq!(curve.prefix_bits(3), 8);
        assert_eq!(curve.total_bits(), 18);
    }

    #[test]
    fn encode_is_monotonic_within_an_axis_when_others_fixed() {
        let curve = iso(6);
        let lo = curve.encode(0.1, 0.5, 0.5);
        let hi = curve.encode(0.9, 0.5, 0.5);
        assert!(lo < hi);
    }
}

/// Skilling's transform: axes in, Hilbert transpose out.
///
/// From John Skilling, "Programming the Hilbert curve" (AIP Conf. Proc. 707, 2004). After
/// it runs, interleaving the words most-significant-bit first gives the Hilbert index; the
/// interleave itself is the same one Z-order uses, which is why only this step differs.
///
/// `width` is the number of bits each word carries; all three must already be equal.
fn skilling_transform(x: &mut [u32; 3], width: u8) {
    if width == 0 {
        return;
    }
    let n = x.len();

    // Inverse undo: walk the bits from the second-most-significant down, reflecting or
    // exchanging so that each sub-cube is entered on a face shared with the previous one.
    let mut q: u32 = 1 << (width - 1);
    while q > 1 {
        let p = q - 1;
        for i in 0..n {
            if x[i] & q != 0 {
                x[0] ^= p;
            } else {
                let t = (x[0] ^ x[i]) & p;
                x[0] ^= t;
                x[i] ^= t;
            }
        }
        q >>= 1;
    }

    // Gray encode, so that consecutive indices differ in one bit.
    for i in 1..n {
        x[i] ^= x[i - 1];
    }
    let mut t: u32 = 0;
    let mut q: u32 = 1 << (width - 1);
    while q > 1 {
        if x[n - 1] & q != 0 {
            t ^= q - 1;
        }
        q >>= 1;
    }
    for v in x.iter_mut() {
        *v ^= t;
    }
}

#[cfg(test)]
mod hilbert_tests {
    use super::*;

    fn hilbert(bits: u8) -> Curve {
        Curve {
            kind: CurveKind::Hilbert,
            axes: [
                Axis { bits, min: 0.0, max: 1.0 },
                Axis { bits, min: 0.0, max: 1.0 },
                Axis { bits, min: 0.0, max: 1.0 },
            ],
        }
    }

    /// The defining property: consecutive indices are adjacent cells.
    ///
    /// This is what Z-order does not guarantee and what the whole experiment rides on — a
    /// Hilbert key that jumps has no advantage over a Morton one.
    #[test]
    fn successive_cells_share_a_face() {
        let c = hilbert(3);
        let n = 8u32;
        let step = 1.0 / f64::from(n);
        let centre = |i: u32| (f64::from(i) + 0.5) * step;

        // Every cell, keyed and sorted by key: consecutive entries must be one step apart
        // on exactly one axis.
        let mut keyed: Vec<(u64, [u32; 3])> = Vec::new();
        for x in 0..n {
            for y in 0..n {
                for z in 0..n {
                    keyed.push((c.encode(centre(x), centre(y), centre(z)), [x, y, z]));
                }
            }
        }
        keyed.sort_unstable();
        assert_eq!(keyed.len(), (n * n * n) as usize);

        for pair in keyed.windows(2) {
            let (a, b) = (pair[0].1, pair[1].1);
            let d: u32 = (0..3).map(|i| a[i].abs_diff(b[i])).sum();
            assert_eq!(
                d, 1,
                "cells {a:?} and {b:?} are consecutive in Hilbert order but not adjacent"
            );
        }
    }

    /// Every cell gets a distinct key, so the ordering is a permutation and no point is
    /// silently merged with another.
    #[test]
    fn the_mapping_is_a_bijection() {
        let c = hilbert(4);
        let n = 16u32;
        let step = 1.0 / f64::from(n);
        let centre = |i: u32| (f64::from(i) + 0.5) * step;
        let mut keys: Vec<u64> = (0..n)
            .flat_map(|x| (0..n).flat_map(move |y| (0..n).map(move |z| (x, y, z))))
            .map(|(x, y, z)| c.encode(centre(x), centre(y), centre(z)))
            .collect();
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), before, "two cells share a Hilbert key");
        assert_eq!(*keys.last().unwrap(), (before - 1) as u64, "keys are not dense");
    }
}
