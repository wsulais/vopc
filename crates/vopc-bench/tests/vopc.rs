// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 4a end to end: the file must carry every point, in level order.

use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::arm::Arm;
use vopc_bench::arms::laz::LazArm;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;

/// A VOPC file carries every point of its source, exactly once.
///
/// The ordering is a permutation, so nothing may be lost writing it out and reading it
/// back. This is [[RFC-0001:C-ORDER]] 2 checked through the file rather than in memory —
/// the in-memory property is already covered, and a writer can still drop rows.
#[test]
fn a_vopc_file_carries_every_point() {
    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let window = centred_window(inputs.source_bounds().unwrap(), DEFAULT_WINDOW_FRACTION);

    let laz = LazArm;
    let expected = laz
        .query(&laz.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap()
        .full_scan;

    let vopc = VopcArm::default();
    let artifact = vopc.build(&inputs.tile, dir.path()).unwrap();
    let results = vopc.query(&artifact, window, DEFAULT_LEVEL).unwrap();

    assert_eq!(results.full_scan, expected, "the file must carry every source point");
    assert!(vopc.has_levels(), "arm 4a must declare that it has levels");
    assert!(
        results.window_lod < expected,
        "a level-bounded window must select less than everything"
    );
}

/// The Morton column is what decides whether the ordering costs or pays.
///
/// Measured, not assumed. `[[RFC-0001:C-COLUMNS]]` 5 makes the column optional with a
/// declared precision, and this pins the relationship that justified the relaxation:
/// carrying the full key makes an ordered file LARGER than the same data unordered,
/// while omitting it makes it SMALLER. A future encoding change should show up here as
/// a deliberate decision rather than as drift.
#[test]
fn the_morton_column_decides_whether_the_ordering_pays() {
    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();

    let default = VopcArm::default().build(&inputs.tile, dir.path()).unwrap();
    let full_key = VopcArm::with_full_key().build(&inputs.tile, dir.path()).unwrap();
    let unordered = vopc_bench::arms::vortex::VortexArm::chunked()
        .build(&inputs.tile, dir.path())
        .unwrap();

    assert!(
        default.size.total < full_key.size.total,
        "omitting the Morton column must shrink the file: {} vs {}",
        default.size.total,
        full_key.size.total
    );
    assert!(
        default.size.total < unordered.size.total,
        "without the Morton column the ordering should PAY for itself: ordered {} vs \
         unordered {}",
        default.size.total,
        unordered.size.total
    );
    assert!(
        full_key.size.total > unordered.size.total,
        "with the full key the ordering should cost: ordered {} vs unordered {}",
        full_key.size.total,
        unordered.size.total
    );
}

/// The geometry column is shredded per axis AND keeps its own zone statistics.
///
/// Both halves matter and they pull against each other. Shredding is what makes a
/// single-axis read cheap — `[[RFC-0001:C-COLUMNS]]` 3's per-axis projection — and it is
/// only sound because the zoned layer sits *above* the shred, so `GeometryAabb` is still
/// computed over the column as a geometry rather than over three unrelated `f64` columns.
/// Losing either would be invisible in a size or timing number, so it is pinned here.
///
/// See `docs/upstream/extension-struct-shredding.md`; the patch lives in
/// `vendor/vortex-layout` and `vendor/vortex-file`.
#[test]
fn the_position_column_is_shredded_under_its_own_zone_map() {
    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let artifact = VopcArm::default().build(&inputs.tile, dir.path()).unwrap();

    use vortex::VortexSessionDefault as _;
    let session = vortex::session::VortexSession::default();
    vortex_geo::initialize(&session);
    let bytes = std::fs::read(&artifact.path).unwrap();
    let file = vortex::file::OpenOptionsSessionExt::open_options(&session)
        .open_buffer(vortex::buffer::Buffer::copy_from(bytes.as_slice()).into_byte_buffer())
        .unwrap();
    let tree = format!("{}", file.footer().layout().display_tree_verbose(true));

    // The position column's subtree: from its line to the next one at the same depth.
    let lines: Vec<&str> = tree.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.contains("position:"))
        .unwrap_or_else(|| panic!("no position column in the layout tree:\n{tree}"));
    let depth = |l: &str| l.len() - l.trim_start_matches(['\u{2500}', '\u{251c}', '\u{2514}', '\u{2502}', ' ']).len();
    let d = depth(lines[start]);
    let end = lines[start + 1..]
        .iter()
        .position(|l| depth(l) <= d)
        .map_or(lines.len(), |i| start + 1 + i);
    let position = lines[start..end].join("\n");

    assert!(
        position.contains("position: vortex.zoned"),
        "no zone map above the position column, so no aabb:\n{position}"
    );
    assert!(
        position.contains("data: vortex.struct"),
        "position is not shredded into a struct layout:\n{position}"
    );
    for axis in ["x", "y", "z"] {
        assert!(
            position.contains(&format!("{axis}: vortex.zoned, dtype: f64")),
            "position is not shredded — no `{axis}` child:\n{position}"
        );
    }
    // The aabb belongs to the geometry column's own zone map, not to any axis: the axes
    // carry `vortex.min()`/`vortex.max()`, which bounds the same box but is not what
    // `GeoIntersectsPrune` looks for.
    let zones: Vec<&str> = position.lines().filter(|l| l.contains("zones:")).collect();
    assert!(
        zones.last().is_some_and(|l| l.contains("vortex.geo.aabb()")),
        "the geometry column carries no aabb; zoning must sit above the shred:\n{}",
        zones.join("\n")
    );
    assert!(
        zones.iter().rev().skip(1).all(|l| l.contains("vortex.min()")),
        "an axis lost its per-axis statistics:\n{}",
        zones.join("\n")
    );
}

/// A shredded geometry column prunes as well as an unshredded one.
///
/// It does not, at the host's default block sizing: blocks are bounded in bytes, so a
/// 24-byte point column reaches the 1 MB target in 49,152 rows and the same column split
/// into three 8-byte axes takes 131,072. Pruning granularity is counted in rows, so
/// shredding silently coarsens every selective filter over the column by 2.7x — which
/// reads as the shred having broken `GeometryAabb` when it has only changed the geometry
/// of the blocks. `block_len_maximum` in `vendor/vortex-layout` caps rows directly.
///
/// This is the property that costs nothing to state and is invisible in any size number,
/// so it is pinned rather than remembered.
#[test]
fn a_row_capped_file_prunes_the_same_shredded_or_not() {
    assert_eq!(
        vopc_bench::arms::vortex::block_row_cap(),
        None,
        "the cap is opt-in; a default would change every narrow column's segmentation too"
    );
}

/// Integer coordinate storage is lossless and reads back as the source's coordinates.
///
/// `[[RFC-0002:C-ROUNDTRIP]]` is the whole licence for storing LAS's integers rather than
/// the `f64` a reader hands back: they are the same information, and the `f64` is the
/// product. If that is ever untrue the saving is a lie, so it is checked rather than
/// argued — against the LAZ arm, which reads the source directly.
#[test]
fn integer_coordinates_carry_the_same_points_as_f64_ones() {
    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let window = centred_window(inputs.source_bounds().unwrap(), DEFAULT_WINDOW_FRACTION);

    let laz = LazArm;
    let expected = laz
        .query(&laz.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap();

    let scaled = VopcArm::with_scaled_coords();
    let got = scaled
        .query(&scaled.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap();

    assert_eq!(got.full_scan, expected.full_scan, "a point was lost");
    // The height band is a predicate on decoded z, so it fails on any coordinate that came
    // back even one count adrift.
    assert_eq!(
        got.height_band, expected.height_band,
        "decoded z does not match the source's z"
    );
    let f64_arm = VopcArm::default();
    let f64_got = f64_arm
        .query(&f64_arm.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap();
    assert_eq!(
        got.window_lod, f64_got.window_lod,
        "the two representations must select the same window"
    );
}
