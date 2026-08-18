// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! What a scan actually reads, counted at the IO boundary.
//!
//! `field_sizes` reports what a query *could* read — the on-disk size of the columns it
//! names, taken from the footer. That is an upper bound and it assumes pushdown works. This
//! binary settles the assumption: it wraps the file in a `VortexReadAt` that tallies every
//! byte the scan asks for, so projection and filter pushdown are measured rather than
//! inferred.
//!
//! Counting at `read_at` also makes the number cache-independent, which wall-clock on a
//! warm page cache is not — a projection that skips 15 MB of hot cache saves almost no time
//! locally and saves 15 MB over a network either way.
//!
//! `VORTEX_SHRED_EXTENSIONS=0` writes upstream 0.83.0's layout, so the same cases can be
//! run against both and compared.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use futures::future::BoxFuture;
use vopc_bench::CLASSIFICATION_GROUND;
use vopc_bench::DEFAULT_LEVEL;
use vopc_bench::DEFAULT_WINDOW_FRACTION;
use vopc_bench::HEIGHT_BAND;
use vopc_bench::arm::Arm;
use vopc_bench::arm::Artifact;
use vopc_bench::arms::vopc::VopcArm;
use vopc_bench::arms::vortex::CoordRepr;
use vopc_bench::arms::vortex as arm3;
use vopc_bench::centred_window;
use vopc_bench::measure::Inputs;
use vopc_bench::measure::build_primary;
use vortex::array::expr::Expression;
use vortex::array::expr::and;
use vortex::array::expr::eq;
use vortex::array::expr::get_item;
use vortex::array::expr::gt_eq;
use vortex::array::expr::lit;
use vortex::array::expr::lt_eq;
use vortex::array::expr::root;
use vortex::array::stream::ArrayStreamExt;
use vortex::buffer::Buffer;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::file::OpenOptionsSessionExt;
use vortex::array::buffer::BufferHandle;
use vortex::buffer::Alignment;
use vortex::io::VortexReadAt;
use vortex_geo::extension::GeoMetadata;
use vortex_geo::extension::Rect;

/// `ST_Intersects(position, <window box>)` — the form `GeoIntersectsPrune` recognises.
///
/// The per-axis range predicate elsewhere in this file prunes on ordinary `min`/`max`
/// statistics and is available only once the column is shredded. This one prunes on
/// `GeometryAabb`, which the zoned layer computes above the shred, and is the case that
/// says whether keeping the aabb bought anything.
fn intersects_window(w: vopc_bench::arm::Window) -> anyhow::Result<Expression> {
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::ExtensionArray;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::extension::ExtensionArrayExt;
    use vortex::array::dtype::extension::ExtDType;
    use vortex::array::scalar_fn::EmptyOptions;
    use vortex::array::scalar_fn::ScalarFnVTableExt;

    let session = arm3::session();
    let mut ctx = session.create_execution_ctx();
    let f = |v: f64| PrimitiveArray::from_iter([v]).into_array();
    let storage = StructArray::from_fields(
        [
            ("xmin", f(w.min_x)),
            ("ymin", f(w.min_y)),
            ("xmax", f(w.max_x)),
            ("ymax", f(w.max_y)),
        ]
        .as_slice(),
    )?
    .into_array();
    let dtype = storage.dtype().clone();
    let ext = ExtDType::<Rect>::try_new(GeoMetadata { crs: None }, dtype)?;
    let rect = ExtensionArray::try_new(ext.erased(), storage)?.into_array();
    let scalar = rect.execute_scalar(0, &mut ctx)?;
    Ok(vortex_geo::scalar_fn::intersects::GeoIntersects
        .new_expr(EmptyOptions, [position_expr(), lit(scalar)]))
}

/// `$.position`, as an expression.
fn position_expr() -> Expression {
    get_item("position", root())
}

/// A `VortexReadAt` that tallies what passes through it.
///
/// Backed by a `ByteBuffer` rather than a file so the tally is of bytes the scan *asked
/// for*, uncontaminated by readahead or by the coalescing a filesystem source applies.
#[derive(Clone)]
struct Counting {
    inner: ByteBuffer,
    bytes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

impl VortexReadAt for Counting {
    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn size(&self) -> BoxFuture<'static, VortexResult<u64>> {
        self.inner.size()
    }

    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> BoxFuture<'static, VortexResult<BufferHandle>> {
        self.bytes.fetch_add(length as u64, Ordering::Relaxed);
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read_at(offset, length, alignment).boxed()
    }
}

/// Scan `artifact` through a counting reader, returning `(rows, bytes, reads)`.
fn measure(
    artifact: &Artifact,
    projection: Option<Expression>,
    filter: Option<Expression>,
) -> anyhow::Result<(usize, u64, u64)> {
    let session = arm3::session();
    let raw = std::fs::read(&artifact.path)?;
    let counting = Counting {
        inner: Buffer::copy_from(raw.as_slice()).into_byte_buffer(),
        bytes: Arc::new(AtomicU64::new(0)),
        reads: Arc::new(AtomicU64::new(0)),
    };
    let (bytes, reads) = (Arc::clone(&counting.bytes), Arc::clone(&counting.reads));

    let rt = arm3::runtime()?;
    let rows = rt.block_on(async {
        let mut scan = session
            .open_options()
            .open_read(counting)
            .await?
            .scan()?;
        if let Some(f) = filter {
            scan = scan.with_filter(f);
        }
        if let Some(p) = projection {
            scan = scan.with_projection(p);
        }
        VortexResult::Ok(scan.into_array_stream()?.read_all().await?.len())
    })?;

    // The footer read happens before any case-specific work and is the same for all of
    // them, so it is left in: subtracting it would flatter every row equally.
    Ok((rows, bytes.load(Ordering::Relaxed), reads.load(Ordering::Relaxed)))
}

fn main() -> anyhow::Result<()> {
    let inputs = Inputs::discover()?;
    let dir = tempfile::TempDir::new()?;
    let window = centred_window(inputs.source_bounds()?, DEFAULT_WINDOW_FRACTION);

    // `VOPC_BENCH_ARM=int` measures the integer-coordinate arm instead. Its position
    // column is a plain `Struct<x, y, z>` of `i32` under our own extension type, never an
    // ALP column — so the affine pushdown guard cannot apply to it, and whether range
    // predicates actually prune is a question this binary can answer rather than argue.
    // Also selects a curve, because "Hilbert packs space better" is a claim about how much
    // a spatial query has to READ, and wall clock cannot separate that from decode cost.
    // Bytes at the IO boundary can. See `EVIDENCE.txt` run 45.
    let arm = match std::env::var("VOPC_BENCH_ARM").as_deref() {
        Ok("int") | Ok("i32-morton") => VopcArm::with_scaled_coords(),
        // `decimal` is the case for dropping the geometry extension type. It cannot express
        // the `ST_Intersects` row at all — `GeoIntersects` needs a geometry column — so what
        // this arm prices is the per-axis range predicate standing in for an aabb prune.
        Ok("decimal") => VopcArm::with_decimal_coords(),
        Ok("i32-hilbert") => VopcArm::with_hilbert(),
        Ok("f64-hilbert") => VopcArm::matrix(
            "4a-f64-hilbert",
            CoordRepr::GeoF64,
            vopc_bench::morton::CurveKind::Hilbert,
            vopc_bench::arms::vortex::Encodings::Default,
        ),
        Ok("i32-hilbert-pco") => VopcArm::matrix(
            "4a-hilbert-pco",
            CoordRepr::ScaledI32,
            vopc_bench::morton::CurveKind::Hilbert,
            vopc_bench::arms::vortex::Encodings::Pco,
        ),
        Ok("i32-morton-pco") => VopcArm::matrix(
            "4a-int-pco",
            CoordRepr::ScaledI32,
            vopc_bench::morton::CurveKind::Morton,
            vopc_bench::arms::vortex::Encodings::Pco,
        ),
        _ => VopcArm::default(),
    };
    let artifact = build_primary(&arm, &inputs)?;

    let position = position_expr;
    // The axis path differs by representation: a decimal column is a plain struct, an
    // extension column keeps its storage one level down.
    let axis = |name: &str| {
        arm3::stored_axis(&artifact, name).expect("resolving the stored axis path")
    };
    let level_at_most = |k: u8| lt_eq(get_item("level", root()), lit(k));
    let between = |e: Expression, lo: f64, hi: f64| {
        and(gt_eq(e.clone(), lit(lo)), lt_eq(e, lit(hi)))
    };

    let cases: Vec<(&str, Option<Expression>, Option<Expression>)> = vec![
        ("whole file", None, None),
        ("position (all 3 axes)", Some(position()), None),
        ("position.z only", Some(axis("z")), None),
        (
            "position.z, filtered on z",
            Some(axis("z")),
            Some(arm3::axis_range(&artifact, "z", 2, HEIGHT_BAND.0, HEIGHT_BAND.1)?),
        ),
        (
            "position, filtered on level",
            Some(position()),
            Some(level_at_most(DEFAULT_LEVEL)),
        ),
        // Translated into stored counts when the column holds integers, so this row is
        // answerable for every arm rather than only the `f64` ones. See
        // `arm3::window_predicate`.
        (
            "position, filtered on x and y",
            Some(position()),
            Some(arm3::window_predicate(&artifact, window)?),
        ),
        (
            "position, ST_Intersects(box)",
            Some(position()),
            Some(intersects_window(window)?),
        ),
        // Filter cost isolated from projection cost: `classification` is 0.9% of the file,
        // so what these two rows measure is how much of the geometry column a spatial
        // predicate has to touch before it can prune.
        (
            "classification, x/y filter",
            Some(get_item("classification", root())),
            Some(arm3::window_predicate(&artifact, window)?),
        ),
        (
            "classification, ST_Intersects",
            Some(get_item("classification", root())),
            Some(intersects_window(window)?),
        ),
        (
            "classification only",
            Some(get_item("classification", root())),
            Some(eq(
                get_item("classification", root()),
                lit(CLASSIFICATION_GROUND),
            )),
        ),
    ];

    if std::env::var("DUMP_LAYOUT").is_ok() {
        let session = arm3::session();
        let raw = std::fs::read(&artifact.path)?;
        let file = session
            .open_options()
            .open_buffer(Buffer::copy_from(raw.as_slice()).into_byte_buffer())?;
        let tree = format!("{}", file.footer().layout().display_tree_verbose(true));
        let lines: Vec<&str> = tree.lines().collect();
        let start = lines.iter().position(|l| l.contains("position:")).unwrap_or(0);
        let depth = |l: &str| {
            l.len() - l.trim_start_matches(['\u{2500}', '\u{251c}', '\u{2514}', '\u{2502}', ' ']).len()
        };
        let d = depth(lines[start]);
        let end = lines[start + 1..]
            .iter()
            .position(|l| depth(l) <= d)
            .map_or(lines.len(), |i| start + 1 + i);
        for l in &lines[start..end] {
            if !l.contains("vortex.flat, dtype: f64, rows") {
                println!("{l}");
            }
        }
        println!();
    }

    println!(
        "file: {} bytes, {} points, shredding {}",
        artifact.size.total,
        artifact.points,
        if std::env::var("VORTEX_SHRED_EXTENSIONS").as_deref() == Ok("0") { "off" } else { "on" }
    );
    println!("{:<28} {:>12} {:>14} {:>8} {:>9}", "case", "rows", "bytes read", "reads", "of file");
    for (label, projection, filter) in cases {
        // A case a representation cannot express is a result, not a failure to report. The
        // decimal arm cannot run `ST_Intersects` at all — `GeoIntersects` refuses a column
        // that is not a native geometry — and that refusal is precisely what dropping the
        // geometry extension type costs, so it is printed rather than aborting the table.
        match measure(&artifact, projection, filter) {
            Ok((rows, bytes, reads)) => println!(
                "{label:<28} {rows:>12} {bytes:>14} {reads:>8} {:>8.1}%",
                100.0 * bytes as f64 / artifact.size.total as f64
            ),
            Err(err) => println!(
                "{label:<28} {:>12} {:>14} {:>8} {:>9}   ({})",
                "-",
                "unavailable",
                "-",
                "-",
                err.root_cause()
            ),
        }
    }
    Ok(())
}
