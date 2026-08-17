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
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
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
    /// The tile single-input callers measure against — the first of [`Self::tiles`].
    pub tile: PathBuf,
    /// Every tile this run was pointed at, in the order given. Never empty.
    ///
    /// A measurement filed without its input's identity is a measurement that can be
    /// silently compared against a different input; see [`Tile::label`].
    pub tiles: Vec<Tile>,
    /// The 2.7 G-point source COPC, for the later scale test.
    pub scale: Option<PathBuf>,
}

/// One benchmark input, carrying the label its measurements are filed under.
///
/// The label exists because of a defect it is meant to make impossible. Criterion keys a
/// stored baseline by the benchmark's id; when the tile was not part of that id, a run
/// against a 17.6 M-point tile overwrote and then "compared against" a baseline built from
/// a 5.6 M-point one, and reported the difference in INPUT as a change in performance.
/// gungraun's half of the harness had the same bug by a different route — a cleared
/// environment meant the tile variable never arrived. Both come of letting the identity of
/// the input live outside the identity of the measurement. See `EVIDENCE.txt` runs 33
/// and 35.
#[derive(Debug, Clone)]
pub struct Tile {
    /// Where the source tile lives.
    pub path: PathBuf,
    /// Short stable name, from the file stem — `b1.laz` becomes `b1`.
    pub label: String,
}

impl Tile {
    /// Name a tile by its file stem, reduced to characters safe in a path and a report.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        let label = path
            .file_stem()
            .map_or_else(|| "tile".to_owned(), |s| s.to_string_lossy().into_owned());
        let label: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        Self { path, label }
    }

    /// Horizontal bounds of the source tile, read from its LAS header.
    ///
    /// # Errors
    /// Propagates failures opening or parsing the header.
    pub fn source_bounds(&self) -> anyhow::Result<crate::Bounds> {
        let reader = las::Reader::from_path(&self.path)?;
        let b = reader.header().bounds();
        Ok((b.min.x, b.min.y, b.max.x, b.max.y))
    }
}

impl Inputs {
    /// Default locations, overridable by `VOPC_BENCH_TILE` and `VOPC_BENCH_SCALE`.
    ///
    /// `VOPC_BENCH_TILE` takes a `:`-separated list, so a matrix run is one invocation and
    /// a single path behaves exactly as it always has.
    ///
    /// # Errors
    /// Returns an error naming the missing path and the override variable.
    pub fn discover() -> anyhow::Result<Self> {
        let raw = std::env::var("VOPC_BENCH_TILE").unwrap_or_else(|_| {
            "/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz".to_owned()
        });
        let tiles: Vec<Tile> = raw
            .split(':')
            .filter(|s| !s.is_empty())
            .map(|s| Tile::new(PathBuf::from(s)))
            .collect();
        anyhow::ensure!(!tiles.is_empty(), "VOPC_BENCH_TILE named no tiles");
        for tile in &tiles {
            anyhow::ensure!(
                tile.path.exists(),
                "benchmark tile not found at {}; set VOPC_BENCH_TILE to override",
                tile.path.display()
            );
        }
        // Two tiles whose stems collide would file their measurements under one id, which
        // is the very failure this label exists to prevent.
        for (i, tile) in tiles.iter().enumerate() {
            if let Some(other) = tiles[..i].iter().find(|t| t.label == tile.label) {
                anyhow::bail!(
                    "tiles {} and {} share the label {:?}; their measurements would collide",
                    other.path.display(),
                    tile.path.display(),
                    tile.label
                );
            }
        }
        let scale = std::env::var("VOPC_BENCH_SCALE")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.exists());
        Ok(Self { tile: tiles[0].path.clone(), tiles, scale })
    }

    /// Horizontal bounds of the primary source tile, read from its LAS header.
    ///
    /// # Errors
    /// Propagates failures opening or parsing the header.
    pub fn source_bounds(&self) -> anyhow::Result<crate::Bounds> {
        self.tiles[0].source_bounds()
    }
}

/// Environment variables that change what an arm writes, and therefore its cached artifact.
///
/// An artifact reused across a change to any of these would be measured under a
/// configuration that did not produce it. Adding a new encoding knob means adding it here.
const ENCODING_ENV: &[&str] = &[
    "VOPC_BLOCK_ROWS",
    "VOPC_BLOCK_TARGET",
    "VORTEX_ALP_AFFINE",
    "VORTEX_SHRED_EXTENSIONS",
    "VOPC_BENCH_COPC_ALLOW_LOSS",
    "VOPC_COMPACT",
    "VOPC_STREAM_LEVELS",
    "VOPC_PAGE_SIZE",
    "VOPC_ROW_BLOCK",
];

/// What an artifact on disk was built from. Any difference means rebuild.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Fingerprint {
    source: String,
    source_len: u64,
    source_mtime_secs: u64,
    source_mtime_nanos: u32,
    arm: String,
    env: Vec<(String, String)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedArtifact {
    fingerprint: Fingerprint,
    artifact: crate::arm::Artifact,
}

impl Fingerprint {
    fn of(arm_name: &str, source: &Path) -> io::Result<Self> {
        let meta = fs::metadata(source)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        Ok(Self {
            source: source.display().to_string(),
            source_len: meta.len(),
            source_mtime_secs: mtime.as_ref().map_or(0, std::time::Duration::as_secs),
            source_mtime_nanos: mtime.as_ref().map_or(0, std::time::Duration::subsec_nanos),
            arm: arm_name.to_owned(),
            env: ENCODING_ENV
                .iter()
                .map(|k| ((*k).to_owned(), std::env::var(k).unwrap_or_default()))
                .collect(),
        })
    }
}

/// Where built artifacts live between runs, overridable by `VOPC_BENCH_ARTIFACT_DIR`.
///
/// Deliberately not a `TempDir`: the point is to survive the process, so that a matrix over
/// tiles does not re-encode hundreds of millions of points on every invocation.
#[must_use]
pub fn artifact_root() -> PathBuf {
    std::env::var("VOPC_BENCH_ARTIFACT_DIR")
        .map_or_else(|_| std::env::temp_dir().join("vopc-bench-artifacts"), PathBuf::from)
}

/// The directory one tile's artifacts are written to.
///
/// Per-tile because arms name their output for themselves and not for their input —
/// `ParquetArm` writes `arm2.parquet` whatever it was given — so two tiles sharing a
/// directory would silently overwrite each other's artifacts and time whichever survived.
///
/// # Errors
/// Propagates failure to create the directory.
pub fn tile_dir(root: &Path, tile: &Tile) -> io::Result<PathBuf> {
    let dir = root.join(&tile.label);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Build one arm's artifact for one tile, reusing an identical one already on disk.
///
/// Reuse is refused unless the source's path, length and mtime, the arm, and every
/// variable in [`ENCODING_ENV`] all match what the artifact was built from, and the
/// artifact is still present at its recorded size. `VOPC_BENCH_NO_CACHE` disables it.
///
/// This is for artifacts a measurement reads. It must not be used where the BUILD is what
/// is being timed.
///
/// # The cache is keyed by `arm.name()`
///
/// So the name must uniquely determine what the arm writes. Every arm in
/// [`crate::arms::registry`] satisfies that, and the `with_cell_id`-style constructors take
/// their name for exactly this reason. An ad-hoc variant that changes configuration WITHOUT
/// changing its name — sweeping `VopcArm { chunk_rows, .. }` or `{ bits, .. }`, as
/// `bin/field_sizes` does — would have every value of the sweep collide on one sidecar and
/// silently receive the first one's artifact. Build those directly with [`crate::arm::Arm::build`].
///
/// # Errors
/// Propagates the arm's build failure, or IO failure writing the sidecar.
pub fn build_cached(
    arm: &dyn crate::arm::Arm,
    tile: &Tile,
    root: &Path,
) -> anyhow::Result<crate::arm::Artifact> {
    build_cached_in(arm, tile, root)
}

/// Build one arm's artifact for the run's primary tile, reusing the shared cache.
///
/// The same naming constraint as [`build_cached`] applies.
///
/// # Errors
/// Propagates the arm's build failure.
pub fn build_primary(
    arm: &dyn crate::arm::Arm,
    inputs: &Inputs,
) -> anyhow::Result<crate::arm::Artifact> {
    build_cached(arm, &inputs.tiles[0], &artifact_root())
}

/// Record an artifact built outside the harness so the benchmark reuses it.
///
/// Writes exactly the sidecar [`build_cached`] would have written, with the same
/// fingerprint, so an artifact produced out of core by `bin/ingest` is picked up by
/// `cargo bench --bench queries` as though the harness had built it in core. Without this
/// the harness would try to rebuild a 177.8 M-point survey in memory and die.
///
/// # Errors
/// Propagates IO failure reading the source or writing the sidecar.
pub fn record_prebuilt(
    arm_name: &str,
    tile: &Tile,
    dir: &Path,
    artifact: &crate::arm::Artifact,
) -> anyhow::Result<()> {
    let encoded = serde_json::to_vec_pretty(&CachedArtifact {
        fingerprint: Fingerprint::of(arm_name, &tile.path)?,
        artifact: artifact.clone(),
    })?;
    fs::write(dir.join(format!("{arm_name}.artifact.json")), encoded)?;
    Ok(())
}

fn build_cached_in(
    arm: &dyn crate::arm::Arm,
    tile: &Tile,
    root: &Path,
) -> anyhow::Result<crate::arm::Artifact> {
    let dir = tile_dir(root, tile)?;
    let sidecar = dir.join(format!("{}.artifact.json", arm.name()));
    let want = Fingerprint::of(arm.name(), &tile.path)?;
    let caching = std::env::var("VOPC_BENCH_NO_CACHE").is_err();

    if caching && let Ok(bytes) = fs::read(&sidecar) {
        if let Ok(cached) = serde_json::from_slice::<CachedArtifact>(&bytes) {
            let intact = fs::metadata(&cached.artifact.path)
                .is_ok_and(|m| m.len() == cached.artifact.size.total);
            if cached.fingerprint == want && intact {
                return Ok(cached.artifact);
            }
        }
        // A stale or unreadable sidecar is removed rather than left to be re-read: the
        // rebuild below would otherwise leave a file claiming the old configuration.
        let _ = fs::remove_file(&sidecar);
    }

    let artifact = arm.build(&tile.path, &dir)?;
    if caching {
        let encoded = serde_json::to_vec_pretty(&CachedArtifact {
            fingerprint: want,
            artifact: artifact.clone(),
        })?;
        fs::write(&sidecar, encoded)?;
    }
    Ok(artifact)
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

    #[test]
    fn a_tile_is_labelled_by_its_stem() {
        assert_eq!(Tile::new(PathBuf::from("/tank/temp/geovortex/b1.laz")).label, "b1");
        assert_eq!(Tile::new(PathBuf::from("t13_12.laz")).label, "t13_12");
    }

    #[test]
    fn a_label_is_safe_to_use_as_a_directory_and_a_benchmark_id() {
        // The label becomes both a path component and part of a Criterion id, so anything
        // that could escape a directory or split an id is flattened rather than passed on.
        let t = Tile::new(PathBuf::from("/src/../weird name.v1:2.laz"));
        assert_eq!(t.label, "weird_name_v1_2");
        assert!(!t.label.contains('/') && !t.label.contains(':'));
    }

    #[test]
    fn a_stemless_path_still_gets_a_label() {
        assert_eq!(Tile::new(PathBuf::from("/")).label, "tile");
    }
}
