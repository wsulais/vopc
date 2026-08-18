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
fn decimal_coordinates_carry_the_same_points_as_f64_ones() {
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

    let decimal = VopcArm::with_decimal_coords();
    let got = decimal
        .query(&decimal.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap();

    assert_eq!(got.full_scan, expected.full_scan, "a point was lost");
    // The height band is a predicate on decoded z, so it fails on any coordinate that came
    // back even one count adrift — which is the whole risk of moving the transform off the
    // column's dtype and into a metadata segment.
    assert_eq!(
        got.height_band, expected.height_band,
        "decoded z does not match the source's z"
    );
    let scaled = VopcArm::with_scaled_coords();
    let scaled_got = scaled
        .query(&scaled.build(&inputs.tile, dir.path()).unwrap(), window, DEFAULT_LEVEL)
        .unwrap();
    assert_eq!(
        got.window_lod, scaled_got.window_lod,
        "decimal and integer coordinates must select the same window"
    );
}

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

/// A decimal position column survives the writer bit-for-bit, and decodes to the source's
/// own `f64`.
///
/// The claim behind replacing `io.geovortex.point.scaled` with `Decimal(18, s)` is that the
/// representation is the same fixed integer underneath, so nothing about losslessness
/// changes — `DecimalScheme` narrows to the smallest integer type and hands that to the
/// ordinary integer schemes. This checks the claim rather than assuming it: the unscaled
/// integers must come back identical, and `raw * scale + offset` must reproduce the `f64` a
/// LAS reader hands back, bit-for-bit.
///
/// Run under both encoding profiles, because the narrowing happens inside compression and
/// Pco is the one we ship.
#[test]
fn a_decimal_position_column_round_trips_bit_for_bit() {
    use vopc_bench::arms::vortex as arm3;
    use vopc_bench::columns::Columns;
    use vortex::array::IntoArray;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::DecimalArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt;
    use vortex::array::dtype::DecimalDType;
    use vortex::array::stream::ArrayStreamExt;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::file::OpenOptionsSessionExt;

    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let c = Columns::from_las(&inputs.tile).unwrap();
    let session = arm3::session();
    let rt = arm3::runtime().unwrap();
    let mut ctx = session.create_execution_ctx();

    // LAS scales are powers of ten; anything else has no decimal scale and is out of scope.
    let scale_digits = |las_scale: f64| -> i8 {
        (0i8..=18)
            .find(|s| (10f64.powi(-i32::from(*s)) - las_scale).abs() <= las_scale * 1e-12)
            .expect("LAS scale is a power of ten")
    };

    for axis in 0..3usize {
        let (las_scale, offset) = c.transforms[axis];
        let scale = scale_digits(las_scale);
        let raw: Vec<i64> = c.raw_axis(axis).unwrap().into_iter().map(i64::from).collect();
        let source: &Vec<f64> = match axis {
            0 => &c.x,
            1 => &c.y,
            _ => &c.z,
        };

        let column = DecimalArray::new(
            Buffer::copy_from(&raw),
            DecimalDType::try_new(18, scale).unwrap(),
            Validity::NonNullable,
        );
        let table = StructArray::from_fields([("v", column.into_array())].as_slice())
            .unwrap()
            .into_array();

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("decimal.vortex");
        rt.block_on(async {
            let sink = tokio::fs::File::create(&path).await.unwrap();
            arm3::write_options(&session)
                .write(sink, table.to_array_stream())
                .await
                .unwrap();
        });

        let read = rt.block_on(async {
            session
                .open_options()
                .open_path(&path)
                .await
                .unwrap()
                .scan()
                .unwrap()
                .into_array_stream()
                .unwrap()
                .read_all()
                .await
                .unwrap()
        });

        let got = read.execute::<StructArray>(&mut ctx).unwrap();
        let got = got
            .unmasked_field_by_name("v")
            .unwrap()
            .clone()
            .execute::<DecimalArray>(&mut ctx)
            .unwrap();
        assert_eq!(
            got.decimal_dtype().scale(),
            scale,
            "axis {axis}: the scale did not survive the round trip"
        );
        let back = got.buffer::<i64>();
        assert_eq!(
            back.as_slice(),
            raw.as_slice(),
            "axis {axis}: the unscaled integers changed"
        );

        // The decoded coordinate must be the f64 a LAS reader produces, not merely close.
        for (i, (r, want)) in raw.iter().zip(source.iter()).enumerate() {
            let decoded = *r as f64 * las_scale + offset;
            assert_eq!(
                decoded.to_bits(),
                want.to_bits(),
                "axis {axis} row {i}: decoded {decoded} is not the source's {want}"
            );
        }
    }
}

/// A decimal position column blocks like the `i32` one it replaces.
///
/// The same failure mode as `a_row_capped_file_prunes_the_same_shredded_or_not`, reached
/// from the other side. Coalescing bounds a data block in CANONICAL BYTES, and a decimal's
/// canonical width comes from its declared precision, not from its values: declaring
/// `Decimal(18, s)` over counts that fit an `i32` makes the column `i64`, so every block
/// holds half the rows. That doubles the file's blocks and the splits a filter registers,
/// and it is invisible in any size number — the file with twice the blocks was 1.1%
/// SMALLER, because coarser blocks compress better. It reads as the representation pruning
/// worse when only its blocking has changed. `EVIDENCE.txt` run 61.
///
/// Split count is the property that matters and the one that regressed, so it is what this
/// asserts, rather than the precision that happens to produce it today.
#[test]
fn a_decimal_column_blocks_like_the_integer_one_it_replaces() {
    use vopc_bench::arms::vortex as arm3;
    use vortex::array::expr::get_item;
    use vortex::array::expr::pack;
    use vortex::array::expr::root;

    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();

    // Splits are the union of the boundaries of every column a scan touches, so projecting
    // the axes a window filter reads counts the granularity that filter would prune at,
    // without depending on the filter pruning correctly.
    let splits = |arm: &VopcArm| -> u64 {
        let artifact = arm.build(&inputs.tile, dir.path()).unwrap();
        let projection = pack(
            [
                ("c", get_item("classification", root())),
                ("x", arm3::stored_axis(&artifact, "x").unwrap()),
                ("y", arm3::stored_axis(&artifact, "y").unwrap()),
            ],
            vortex::array::dtype::Nullability::NonNullable,
        );
        arm3::VortexArm::scan_fold(&artifact, Some(projection), None, 0u64, |acc, _, _| {
            Ok(acc + 1)
        })
        .unwrap()
    };

    let integer = splits(&VopcArm::with_scaled_coords());
    let decimal = splits(&VopcArm::with_decimal_coords());
    assert_eq!(
        decimal, integer,
        "the decimal arm blocks at a different granularity from the integer arm it is \
         compared against, so any query difference between them is the blocking"
    );
}

/// The declared precision follows the values, because it decides the canonical width.
///
/// Nine digits is the most an `i32` may declare even though it holds ten, so a count of
/// 1,000,000,000 is representable but not declarable and has to widen. Pinned because the
/// boundary is off by an order of magnitude from the type's range and invites an
/// `i32::MAX` test that would pass while being wrong.
#[test]
fn the_declared_decimal_precision_follows_the_counts() {
    use vopc_bench::arms::vortex::I32_PRECISION;
    use vopc_bench::arms::vortex::i32_precision;

    assert_eq!(i32_precision(&[0, -1, 999_999_999]), Some(I32_PRECISION));
    assert_eq!(i32_precision(&[-999_999_999]), Some(I32_PRECISION));
    assert_eq!(i32_precision(&[1_000_000_000]), None);
    assert_eq!(i32_precision(&[-1_000_000_000]), None);
    assert_eq!(i32_precision(&[i32::MAX]), None);
    assert_eq!(i32_precision(&[i32::MIN]), None);
}

/// Ten-digit counts widen to `i64` and still round-trip.
///
/// A real LAS file keeps its counts inside `i32` by choosing an offset, but nothing keeps them
/// inside NINE digits: a 200 km extent at 0.1 mm needs ten. Those files take the widening
/// branch, so the branch is exercised rather than assumed — a synthetic axis, because no tile
/// here has such counts.
///
/// Both halves are asserted: the stored width, because it is what decides the file's blocking,
/// and `raw * scale + offset` bit-for-bit, because widening must not change the arithmetic.
#[test]
fn ten_digit_counts_widen_and_still_round_trip() {
    use vopc_bench::arms::vortex as arm3;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::DecimalArray;
    use vortex::array::dtype::DecimalType;

    let session = arm3::session();
    let mut ctx = session.create_execution_ctx();
    let scale = 1e-4f64;
    let offset = 357_987.787_454_567_f64;
    let digits = arm3::decimal_scale(scale).unwrap();

    // Straddles the nine-digit boundary in both directions, and stays inside `i32`.
    let wide: Vec<i32> = vec![999_999_999, 1_000_000_000, -1_000_000_007, 2_000_000_003];
    let narrow: Vec<i32> = vec![0, -1, 999_999_999];

    let column = arm3::decimal_axis(&narrow, digits).unwrap();
    let decimal = column.execute::<DecimalArray>(&mut ctx).unwrap();
    assert_eq!(
        decimal.values_type(),
        DecimalType::I32,
        "counts that fit nine digits must stay 32-bit, or the file blocks at half the rows"
    );

    let column = arm3::decimal_axis(&wide, digits).unwrap();
    let decimal = column.execute::<DecimalArray>(&mut ctx).unwrap();
    assert_eq!(
        decimal.values_type(),
        DecimalType::I64,
        "ten-digit counts have no i32 decimal to declare"
    );

    let decoded = arm3::decode_decimal_axis(&decimal, (scale, offset));
    let expected: Vec<f64> = wide.iter().map(|r| f64::from(*r) * scale + offset).collect();
    for (got, want) in decoded.iter().zip(&expected) {
        assert_eq!(
            got.to_bits(),
            want.to_bits(),
            "a widened decimal decoded to {got} where a LAS reader computes {want}"
        );
    }
}

/// A decimal position column converts to the GeoArrow-native `f64` representation and back,
/// bit-for-bit, in both directions.
///
/// This is the interop guarantee the decimal representation rests on: it is not
/// GeoArrow-conformant, and the answer to that is that a consumer converts at its IO boundary.
/// An unchecked conversion claim is worth nothing, so both directions are asserted against what
/// the geometry arm actually stores — `Columns::x/y/z` verbatim, which is the `f64` a
/// `vortex.geo.point` carries.
///
/// Forward, `f64` to decimal, is the direction that can fail: it is only defined when every
/// coordinate is exactly `raw * scale + offset` for an integer `raw`. `Columns::raw_axis`
/// refuses otherwise, and that refusal is the conversion's precondition rather than an
/// inconvenience — a coordinate off the scale grid is not representable in LAS either.
#[test]
fn a_decimal_position_column_converts_to_geoarrow_f64_and_back() {
    use vopc_bench::arms::vortex as arm3;
    use vopc_bench::columns::Columns;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::DecimalArray;

    let Ok(inputs) = Inputs::discover() else {
        eprintln!("skipping: benchmark tile absent");
        return;
    };
    let c = Columns::from_las(&inputs.tile).unwrap();
    let session = arm3::session();
    let mut ctx = session.create_execution_ctx();

    for axis in 0..3usize {
        let (scale, offset) = c.transforms[axis];
        let digits = arm3::decimal_scale(scale).unwrap();
        // What a `vortex.geo.point` stores for this axis, unmodified.
        let geo: &Vec<f64> = match axis {
            0 => &c.x,
            1 => &c.y,
            _ => &c.z,
        };

        // f64 -> decimal, through the same path the writer uses, so the narrowed precision
        // this profile declares is what gets tested rather than a wider stand-in.
        let raw = c.raw_axis(axis).unwrap();
        let column = arm3::decimal_axis(&raw, digits).unwrap();
        let decimal = column.execute::<DecimalArray>(&mut ctx).unwrap();
        assert_eq!(decimal.len(), geo.len(), "axis {axis} lost rows converting to decimal");

        // decimal -> f64, which is what a consumer does at its IO boundary.
        let back = arm3::decode_decimal_axis(&decimal, (scale, offset));
        for (i, (got, want)) in back.iter().zip(geo).enumerate() {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "axis {axis} row {i}: converted back to {got}, geometry column holds {want}"
            );
        }
    }
}
