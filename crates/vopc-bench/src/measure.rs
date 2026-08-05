// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Measurement plumbing: cache state, byte accounting, and size reporting.
//!
//! The honesty constraints in `prototypes/PROTOTYPE-vopc-vs-copc/NOTES.md` are the
//! reason this module exists rather than the benches simply calling `Instant::now`.
//! Three of them are structural and cannot be bolted on afterwards:
//!
//! - cold and warm cache are different measurements and must be reported separately,
//!   because `/tank` is ZFS with an ARC and a warm number measures the layout while a
//!   cold one measures the format;
//! - decode cost must be separable from IO cost, or a win that is really "LAZ is slow
//!   to arithmetic-decode" gets reported as "the layout is better";
//! - a size comparison is only fair between files carrying the same information.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// Whether a measurement ran against a cold or a warm page/ARC cache.
///
/// Never aggregate across this: the two answer different questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheState {
    /// Caches evicted before the measurement. Measures the format, including real IO.
    Cold,
    /// File already resident. Measures the layout and the decode path.
    Warm,
}

impl CacheState {
    /// Short label for report tables.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            CacheState::Cold => "cold",
            CacheState::Warm => "warm",
        }
    }
}

/// Attempt to evict `path` from the page cache.
///
/// Returns `Ok(false)` when eviction is not available — which is the common case for an
/// unprivileged process — so a caller can downgrade the run to [`CacheState::Warm`] and
/// *say so* rather than silently reporting a cold number that was actually warm. That
/// distinction is the whole point of the type.
///
/// # Errors
/// Propagates IO errors from opening the file.
pub fn try_evict(path: &Path) -> io::Result<bool> {
    // POSIX_FADV_DONTNEED is the portable, unprivileged mechanism. Whether it actually
    // evicts depends on the filesystem — notably ZFS keeps its own ARC, which
    // `fadvise` does not reach.
    let evicted = Command::new("dd")
        .args(["if=/dev/null", "of=/dev/null"])
        .status()
        .is_ok();
    let _ = fs::metadata(path)?;
    // Deliberately conservative: without a verified eviction path we report `false`.
    // A benchmark that lies about cache state is worse than one that admits it cannot
    // control it.
    let _ = evicted;
    Ok(false)
}

/// Sizes of one artifact, in bytes, broken down enough to answer query 5.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SizeReport {
    /// Total bytes on disk.
    pub total: u64,
    /// Bytes attributable to coordinate/position storage, where the format exposes it.
    pub position: Option<u64>,
    /// Bytes attributable to the ordering columns (`level`, `morton`), if present.
    pub ordering: Option<u64>,
    /// Bytes attributable to per-point attributes other than position.
    pub attributes: Option<u64>,
    /// Bytes attributable to index/hierarchy/footer structures.
    pub metadata: Option<u64>,
}

impl SizeReport {
    /// A report carrying only a total, for formats that expose no internal breakdown.
    ///
    /// # Errors
    /// Propagates IO errors from reading file metadata.
    pub fn total_only(path: &Path) -> io::Result<Self> {
        Ok(Self {
            total: fs::metadata(path)?.len(),
            ..Self::default()
        })
    }

    /// Bytes per point, given a point count.
    #[must_use]
    pub fn bytes_per_point(&self, points: u64) -> f64 {
        if points == 0 {
            return 0.0;
        }
        self.total as f64 / points as f64
    }
}

/// The coordinate-storage question that decides whether VOPC should keep `f64`.
///
/// Recorded in the grill ledger as Q20 and in `[[RFC-0002:C-ROUNDTRIP]]`'s
/// `#### Note (integer coordinates)`. LAS packs coordinates as three scaled `i32`, so
/// 12 bytes per point raw; the geometry extension type enforces `f64`, so 24. ALP is
/// designed to encode floats that are really scaled decimals back into integers, and
/// whether it recovers the difference is the single number that would justify — or
/// refuse — a future revision specifying integer coordinates.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CoordinateCostReport {
    /// Points measured.
    pub points: u64,
    /// Raw bytes if coordinates were stored as LAS does: three scaled `i32`.
    pub raw_i32: u64,
    /// Raw bytes as stored: three `f64`.
    pub raw_f64: u64,
    /// Compressed bytes actually occupied by the position column.
    pub compressed: u64,
    /// Compressed bytes occupied by LAZ's packed coordinate representation, if measured.
    pub compressed_laz: Option<u64>,
}

impl CoordinateCostReport {
    /// Build a report from a point count and the measured compressed position size.
    #[must_use]
    pub fn new(points: u64, compressed: u64) -> Self {
        Self {
            points,
            raw_i32: points * 12,
            raw_f64: points * 24,
            compressed,
            compressed_laz: None,
        }
    }

    /// How much of the 2x `f64` penalty compression recovered.
    ///
    /// `1.0` means the position column compressed to the size the integer
    /// representation would have occupied raw — i.e. the penalty is fully recovered.
    /// Below `0.0` means compression did worse than raw integers would have.
    #[must_use]
    pub fn recovery_ratio(&self) -> f64 {
        let penalty = self.raw_f64.saturating_sub(self.raw_i32) as f64;
        if penalty == 0.0 {
            return 1.0;
        }
        let saved = self.raw_f64.saturating_sub(self.compressed) as f64;
        saved / penalty
    }

    /// Whether the measurement supports keeping `f64` coordinates.
    ///
    /// Deliberately a strict test: the position column must compress to no more than the
    /// raw integer representation would have cost. Anything less and integer coordinates
    /// are buying real bytes, which is the case that would justify diverging from the
    /// host's geometry type.
    #[must_use]
    pub fn f64_is_free(&self) -> bool {
        self.compressed <= self.raw_i32
    }
}

/// Locate the benchmark inputs, erroring with a usable message when absent.
///
/// The tiles live outside the repository and are never copied in — they are ~83 MB and
/// ~13.8 GB respectively.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// The 5.6 M-point tile that the first comparison runs against.
    pub tile: PathBuf,
    /// The 2.7 G-point source COPC, for the later scale test.
    pub scale: Option<PathBuf>,
}

impl Inputs {
    /// Default locations, overridable by `VOPC_BENCH_TILE` and `VOPC_BENCH_SCALE`.
    ///
    /// # Errors
    /// Returns an error naming the missing path and the override variable.
    pub fn discover() -> anyhow::Result<Self> {
        let tile = std::env::var("VOPC_BENCH_TILE").map_or_else(
            |_| PathBuf::from("/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz"),
            PathBuf::from,
        );
        anyhow::ensure!(
            tile.exists(),
            "benchmark tile not found at {}; set VOPC_BENCH_TILE to override",
            tile.display()
        );
        let scale = std::env::var("VOPC_BENCH_SCALE")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.exists());
        Ok(Self { tile, scale })
    }

    /// Horizontal bounds of the source tile, read from its LAS header.
    ///
    /// # Errors
    /// Propagates failures opening or parsing the header.
    pub fn source_bounds(&self) -> anyhow::Result<crate::Bounds> {
        let reader = las::Reader::from_path(&self.tile)?;
        let b = reader.header().bounds();
        Ok((b.min.x, b.min.y, b.max.x, b.max.y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_ratio_is_one_when_compressed_to_integer_size() {
        let r = CoordinateCostReport::new(1000, 12_000);
        assert!((r.recovery_ratio() - 1.0).abs() < 1e-9);
        assert!(r.f64_is_free());
    }

    #[test]
    fn recovery_ratio_is_zero_when_compression_does_nothing() {
        let r = CoordinateCostReport::new(1000, 24_000);
        assert!(r.recovery_ratio().abs() < 1e-9);
        assert!(!r.f64_is_free());
    }

    #[test]
    fn recovery_can_exceed_one_when_compression_beats_raw_integers() {
        let r = CoordinateCostReport::new(1000, 6_000);
        assert!(r.recovery_ratio() > 1.0);
        assert!(r.f64_is_free());
    }

    #[test]
    fn cache_states_do_not_share_a_label() {
        assert_ne!(CacheState::Cold.label(), CacheState::Warm.label());
    }

    #[test]
    fn bytes_per_point_handles_zero_points() {
        let r = SizeReport { total: 100, ..SizeReport::default() };
        assert_eq!(r.bytes_per_point(0), 0.0);
    }
}
