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
    /// Per-axis allocations, in `x`, `y`, `z` order.
    pub axes: [Axis; 3],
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
        let q = [
            self.axes[0].quantise(x),
            self.axes[1].quantise(y),
            self.axes[2].quantise(z),
        ];
        let mut key = 0u64;
        let mut emitted = 0u32;
        let max_bits = self.axes.iter().map(|a| a.bits).max().unwrap_or(0);

        for level in 0..max_bits {
            for (axis_idx, axis) in self.axes.iter().enumerate() {
                if level >= axis.bits {
                    continue;
                }
                // The level-th bit of this axis, counting from its most significant.
                let shift = axis.bits - 1 - level;
                let bit = (q[axis_idx] >> shift) & 1;
                key = (key << 1) | u64::from(bit);
                emitted += 1;
            }
        }
        debug_assert_eq!(emitted, self.total_bits());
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
        Curve { axes: [axis; 3] }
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
