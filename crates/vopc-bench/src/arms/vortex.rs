// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 3 — Vortex with a `vortex-geo` point column, in file order.
//!
//! What you get today with no new work: upstream's format, upstream's geometry types,
//! upstream's default write pipeline, points in the order they arrived. Read against
//! arm 2 it isolates Vortex's encoding from generic columnar-ness, and it is the
//! baseline our ordering has to beat in arm 4a.
//!
//! Position uses `vortex.geo.point` per `[[RFC-0001:C-COLUMNS]]` 3, which brings the
//! per-zone bounding-box aggregate and the spatial prune rules along. It is also why the
//! height-band case on `z` cannot project a single axis here — see
//! `docs/upstream/extension-struct-shredding.md`.

use std::path::Path;

use anyhow::Context as _;
use vortex::VortexSessionDefault;
use vortex::array::ArrayRef;
use vortex::array::ExecutionCtx;
use vortex::array::IntoArray;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::BoolArray;
use vortex::array::arrays::ExtensionArray;
use vortex::array::arrays::extension::ExtensionArrayExt;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::struct_::StructArrayExt;
use vortex::array::dtype::extension::ExtDType;
use vortex::array::expr::Expression;
use vortex::array::expr::get_item;
use vortex::array::expr::root;
use vortex::array::stream::ArrayStreamExt;
use vortex::array::validity::Validity;
use vortex::buffer::Buffer;
use vortex::buffer::ByteBufferMut;
use vortex::file::OpenOptionsSessionExt;
use vortex::file::WriteOptionsSessionExt;
use vortex::io::session::RuntimeSessionExt;
use vortex::session::VortexSession;
use vortex_geo::extension::GeoMetadata;
use vortex_geo::extension::Point;

use crate::CLASSIFICATION_GROUND;
use crate::HEIGHT_BAND;
use crate::VERTICALITY_THRESHOLD;
use crate::arm::Arm;
use crate::arm::Artifact;
use crate::arm::QueryCase;
use crate::arm::QueryResults;
use crate::arm::Window;
use crate::columns::Columns;
use crate::extra::ExtraValues;
use crate::measure::SizeReport;

/// Arm 3: Vortex, file order.
///
/// `chunk_rows` decides how the array stream is split before the writer sees it. This
/// matters more than it looks: handing the writer one array yields one chunk, and a
/// single-chunk file has exactly one zone per column — so nothing can be pruned and the
/// compressor sees one enormous block. Carrying both configurations makes that cost
/// visible instead of accidental.
#[derive(Debug, Clone, Copy)]
pub struct VortexArm {
    /// Rows per chunk, or `None` to hand the writer a single array.
    pub chunk_rows: Option<usize>,
    /// Arm identifier, since two configurations share this implementation.
    pub name: &'static str,
    /// What this configuration isolates.
    pub isolates: &'static str,
}

impl Default for VortexArm {
    fn default() -> Self {
        Self::chunked()
    }
}

impl VortexArm {
    /// The realistic configuration: 8192-row chunks, matching the host's own default
    /// row block size.
    #[must_use]
    pub fn chunked() -> Self {
        Self {
            chunk_rows: Some(8192),
            name: "3-vortex",
            isolates: "Vortex's encoding over and above generic columnar",
        }
    }

    /// A control: one chunk for the whole file, which is what a naive writer produces.
    #[must_use]
    pub fn single_chunk() -> Self {
        Self {
            chunk_rows: None,
            name: "3s-vortex-1chunk",
            isolates: "the cost of writing Vortex as a single chunk",
        }
    }
}

/// A session with the geometry extension types, prune rules and AABB aggregate
/// registered.
///
/// Without `vortex_geo::initialize` the point column carries no bounding-box statistic,
/// which is exactly the case `[[RFC-0001:C-VERIFY]]` 6 calls "unperformed rather than
/// passed".
pub fn session() -> VortexSession {
    // The session needs a runtime handle: reads and writes are async, and without one
    // every scan asserts. `with_tokio` binds the ambient runtime we create per call.
    let session = VortexSession::default().with_tokio();
    vortex_geo::initialize(&session);
    // Our own point type, for the integer-coordinate experiment. Registered alongside
    // vortex-geo's rather than instead of it: the two arms must be readable by one session
    // or their timings are not comparable.
    vortex::array::dtype::session::DTypeSessionExt::dtypes(&session)
        .register(crate::scaled_point::ScaledPoint);
    session
}

macro_rules! prim {
    ($v:expr) => {
        PrimitiveArray::new(Buffer::copy_from($v), Validity::NonNullable).into_array()
    };
}

fn bools(v: &[bool]) -> ArrayRef {
    BoolArray::from_iter(v.iter().copied()).into_array()
}

fn extra_col(v: &ExtraValues) -> ArrayRef {
    match v {
        ExtraValues::U8(x) => prim!(x),
        ExtraValues::I8(x) => prim!(x),
        ExtraValues::U16(x) => prim!(x),
        ExtraValues::I16(x) => prim!(x),
        ExtraValues::U32(x) => prim!(x),
        ExtraValues::I32(x) => prim!(x),
        ExtraValues::U64(x) => prim!(x),
        ExtraValues::I64(x) => prim!(x),
        ExtraValues::F32(x) => prim!(x),
        ExtraValues::F64(x) => prim!(x),
    }
}

/// How an arm stores the three coordinate axes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CoordRepr {
    /// `vortex.geo.point` over `Struct<x, y, z>` of `f64` — GeoArrow's mandate.
    #[default]
    GeoF64,
    /// `io.geovortex.point.scaled` over `Struct<x, y, z>` of `i32`, the transform in the
    /// extension's metadata.
    ScaledI32,
    /// A plain `Struct<x, y, z>` of `Decimal(18, s)` — LAS's integers with the scale in the
    /// dtype and no extension type at all.
    ///
    /// The offset has no home in a decimal (run 56), so it travels in a file metadata
    /// segment, which is where a preserved LAS header belongs and, critically, is read from
    /// the footer rather than from a column — the mistake run 38 priced.
    Decimal,
}

/// The metadata-segment key carrying `(scale, offset)` per axis for [`CoordRepr::Decimal`].
pub const TRANSFORM_KEY: &str = "io.geovortex.position.transform";

/// Serialise three `(scale, offset)` pairs for the metadata segment.
#[must_use]
pub fn encode_transform(axes: [(f64, f64); 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    for (scale, offset) in axes {
        out.extend_from_slice(&scale.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
    }
    out
}

/// Read three `(scale, offset)` pairs back.
pub fn decode_transform(bytes: &[u8]) -> anyhow::Result<[(f64, f64); 3]> {
    anyhow::ensure!(bytes.len() == 48, "transform segment is {} bytes, want 48", bytes.len());
    let f = |o: usize| f64::from_le_bytes(bytes[o..o + 8].try_into().expect("8 bytes"));
    Ok([(f(0), f(8)), (f(16), f(24)), (f(32), f(40))])
}

/// The decimal scale for a LAS header scale, which must be a power of ten.
pub fn decimal_scale(las_scale: f64) -> anyhow::Result<i8> {
    (0i8..=18)
        .find(|s| (10f64.powi(-i32::from(*s)) - las_scale).abs() <= las_scale * 1e-12)
        .with_context(|| format!("LAS scale {las_scale} is not a power of ten"))
}

/// The precision a 64-bit decimal declares: `i64`'s maximum, so any count fits.
pub const I64_PRECISION: u8 = 18;

/// The precision a 32-bit decimal declares: `i32`'s maximum.
pub const I32_PRECISION: u8 = 9;

/// The precision to declare over `raw` if a 32-bit decimal can hold it, else `None`.
///
/// A decimal's precision is a promise about digits, so nine digits is the most an `i32` may
/// declare even though it holds ten. Counts outside that need `i64`, which is a real cost
/// rather than a formality — see `position_column` — so the choice is made from the values
/// rather than fixed.
#[must_use]
pub fn i32_precision(raw: &[i32]) -> Option<u8> {
    const LIMIT: u32 = 999_999_999;
    raw.iter()
        .all(|v| v.unsigned_abs() <= LIMIT)
        .then_some(I32_PRECISION)
}

/// The `DecimalDType` a decimal position axis is stored as, read from the file's dtype.
///
/// A predicate literal has to carry the column's own precision and scale: the declared
/// precision is chosen from the data (see [`i32_precision`]), so assuming one makes a
/// malformed comparison rather than a wrong-but-typed one.
///
/// # Errors
/// Propagates failure to open the file, or a position column that is not a decimal struct.
pub fn decimal_axis_dtype(
    artifact: &Artifact,
    name: &str,
) -> anyhow::Result<::vortex::array::dtype::DecimalDType> {
    let session = session();
    let rt = runtime()?;
    let dtype = rt.block_on(async {
        anyhow::Ok(session.open_options().open_path(&artifact.path).await?.dtype().clone())
    })?;
    let position = dtype
        .as_struct_fields()
        .field("position")
        .context("no position column")?;
    let axis = position
        .as_struct_fields_opt()
        .context("position is not a struct")?
        .field(name)
        .with_context(|| format!("position has no {name}"))?;
    axis.as_decimal_opt()
        .copied()
        .with_context(|| format!("position.{name} is {axis}, not a decimal"))
}

/// One decimal coordinate axis over `raw` counts at `scale` decimal places.
///
/// The declared precision decides the column's CANONICAL WIDTH, and the coalescing stage sizes
/// a data block in canonical bytes. Declaring `Decimal(18, s)` unconditionally makes the axis
/// `i64`, so it holds half the rows of the `i32` it replaces: twice the blocks, twice the
/// splits a filter registers, and a file that prunes at a different granularity from the one it
/// is being compared to. Run 61 measured that as the whole of runs 58-60's decimal residual.
///
/// Counts that need ten digits have no `i32` decimal to declare and widen, paying exactly that
/// cost unless a row cap is set. Real LAS files keep counts inside `i32` by choosing an offset,
/// but nothing keeps them inside nine digits.
///
/// # Errors
/// Propagates an invalid precision/scale pairing.
pub fn decimal_axis(raw: &[i32], scale: i8) -> anyhow::Result<ArrayRef> {
    use ::vortex::array::arrays::DecimalArray;
    use ::vortex::array::dtype::DecimalDType;

    if let Some(precision) = i32_precision(raw) {
        return Ok(DecimalArray::new(
            Buffer::copy_from(raw),
            DecimalDType::try_new(precision, scale)?,
            Validity::NonNullable,
        )
        .into_array());
    }
    let wide: Vec<i64> = raw.iter().copied().map(i64::from).collect();
    Ok(DecimalArray::new(
        Buffer::copy_from(&wide),
        DecimalDType::try_new(I64_PRECISION, scale)?,
        Validity::NonNullable,
    )
    .into_array())
}

/// The position column in `repr`.
///
/// For `GeoF64` the geometry tag is kept unconditionally: shredding happens in the layout
/// writer — see `docs/upstream/extension-struct-shredding.md` — so the column is stored one
/// buffer per axis *and* still reads back as `vortex.geo.point`. Dropping the tag to get the
/// same layout would forfeit `GeometryAabb` and the spatial prune rules, the trade
/// `[[RFC-0001:C-COLUMNS]]` 3 already rejected. `Decimal` forfeits them by construction and
/// leans on per-axis zone maps instead, which run 61 measured as costing nothing on a
/// windowed scan: at matched blocking the two representations register the same splits and
/// visit the same chunks.
fn position_column(c: &Columns, repr: CoordRepr) -> anyhow::Result<ArrayRef> {
    if repr == CoordRepr::Decimal {
        let axis = |i: usize| -> anyhow::Result<ArrayRef> {
            decimal_axis(&c.raw_axis(i)?, decimal_scale(c.transforms[i].0)?)
        };
        // A plain struct: no extension, so a consumer needs to register nothing, and the
        // per-axis zone maps take over the spatial pruning a geometry aabb would have done.
        // For this column that is not a downgrade even in principle: an extension over
        // struct storage has no usable extrema either, because `min_max` returns `None` for
        // a struct, and `io.geovortex.point.scaled` is not a native geometry so nothing
        // binds an aabb to it.
        return Ok(StructArray::from_fields(
            [("x", axis(0)?), ("y", axis(1)?), ("z", axis(2)?)].as_slice(),
        )?
        .into_array());
    }
    if repr == CoordRepr::ScaledI32 {
        let axis = |i: usize| -> anyhow::Result<ArrayRef> {
            let raw = c.raw_axis(i)?;
            Ok(PrimitiveArray::new(Buffer::copy_from(&raw), Validity::NonNullable).into_array())
        };
        let storage = StructArray::from_fields(
            [("x", axis(0)?), ("y", axis(1)?), ("z", axis(2)?)].as_slice(),
        )?
        .into_array();
        let meta = crate::scaled_point::ScaleOffset { axes: c.transforms };
        let ext = ExtDType::<crate::scaled_point::ScaledPoint>::try_new(
            meta,
            storage.dtype().clone(),
        )?;
        return Ok(ExtensionArray::try_new(ext.erased(), storage)?.into_array());
    }
    let storage = StructArray::from_fields(
        [("x", prim!(&c.x)), ("y", prim!(&c.y)), ("z", prim!(&c.z))].as_slice(),
    )?
    .into_array();
    let storage_dtype = storage.dtype().clone();
    let ext = ExtDType::<Point>::try_new(GeoMetadata { crs: None }, storage_dtype)?;
    Ok(ExtensionArray::try_new(ext.erased(), storage)?.into_array())
}

pub fn table(
    c: &Columns,
    ordering: Option<(ArrayRef, Option<ArrayRef>)>,
) -> anyhow::Result<ArrayRef> {
    table_with(c, ordering, CoordRepr::GeoF64)
}

/// [`table`], choosing how `position` is represented.
///
/// `scaled` stores LAS's own signed integers under `io.geovortex.point.scaled` instead of
/// the `f64` product `vortex-geo` requires. Worth 2.7x to 3x on the position column of real
/// survey data — see `EVIDENCE.txt` run 20 and `docs/upstream/geoarrow-integer-coordinates.md`.
pub fn table_with(
    c: &Columns,
    ordering: Option<(ArrayRef, Option<ArrayRef>)>,
    repr: CoordRepr,
) -> anyhow::Result<ArrayRef> {
    let returns = StructArray::from_fields(
        [
            ("number", prim!(&c.return_number)),
            ("count", prim!(&c.return_count)),
        ]
        .as_slice(),
    )?
    .into_array();
    // `overlap` and `channel` are present if and only if the source format carries them,
    // per [[RFC-0002:C-ATTRS]] 1a — the legacy formats 0-3 have neither, and (5) forbids
    // representing an absent field as a null, so absence is structural.
    let mut flag_fields: Vec<(&str, ArrayRef)> = vec![
        ("synthetic", bools(&c.synthetic)),
        ("key_point", bools(&c.key_point)),
        ("withheld", bools(&c.withheld)),
    ];
    if c.has_overlap() {
        flag_fields.push(("overlap", bools(&c.overlap)));
    }
    let flags = StructArray::from_fields(flag_fields.as_slice())?.into_array();

    let mut scan_fields: Vec<(&str, ArrayRef)> = vec![
        ("angle", prim!(&c.scan_angle)),
        ("direction_positive", bools(&c.scan_direction)),
        ("edge_of_flight_line", bools(&c.edge_of_flight_line)),
    ];
    if c.has_scanner_channel() {
        scan_fields.push(("channel", prim!(&c.scanner_channel)));
    }
    let scan = StructArray::from_fields(scan_fields.as_slice())?.into_array();

    let mut owned: Vec<(String, ArrayRef)> = vec![
        ("position".into(), position_column(c, repr)?),
        ("intensity".into(), prim!(&c.intensity)),
        ("returns".into(), returns),
        ("classification".into(), prim!(&c.classification)),
        ("flags".into(), flags),
        ("scan".into(), scan),
        ("user_data".into(), prim!(&c.user_data)),
        ("point_source_id".into(), prim!(&c.point_source_id)),
    ];
    if c.has_gps_time() {
        owned.push(("gps_time".into(), prim!(&c.gps_time)));
    }
    if c.has_color() {
        let color = StructArray::from_fields(
            [
                ("red", prim!(&c.red)),
                ("green", prim!(&c.green)),
                ("blue", prim!(&c.blue)),
            ]
            .as_slice(),
        )?
        .into_array();
        owned.push(("color".into(), color));
    }
    for (n, v) in &c.extra {
        owned.push((n.clone(), extra_col(v)));
    }
    // The ordering columns are stored, not derived, per [[RFC-0001:C-COLUMNS]] 1 and 2:
    // a derived value carries no zone statistics and therefore prunes nothing.
    if let Some((level, morton)) = ordering {
        owned.push(("level".into(), level));
        // The Morton column is optional per [[RFC-0001:C-COLUMNS]] 5. Omitting it means
        // omitting it — a constant placeholder would still cost a column of statistics
        // and would misreport what the file carries.
        if let Some(m) = morton {
            owned.push(("morton".into(), m));
        }
    }

    let refs: Vec<(&str, ArrayRef)> =
        owned.iter().map(|(n, a)| (n.as_str(), a.clone())).collect();
    Ok(StructArray::from_fields(refs.as_slice())?.into_array())
}

/// Split an array into fixed-size chunks so the writer sees a real stream.
pub fn chunk(array: ArrayRef, rows: Option<usize>) -> anyhow::Result<ArrayRef> {
    let Some(rows) = rows.filter(|r| *r > 0 && *r < array.len()) else {
        return Ok(array);
    };
    let dtype = array.dtype().clone();
    let mut chunks = Vec::with_capacity(array.len().div_ceil(rows));
    let mut start = 0usize;
    while start < array.len() {
        let end = (start + rows).min(array.len());
        chunks.push(array.slice(start..end)?);
        start = end;
    }
    Ok(vortex::array::arrays::ChunkedArray::try_new(chunks, dtype)?.into_array())
}

/// Write options with the segment-size target under our control.
///
/// Shredding a 24-byte geometry column into three 8-byte axes does not change how many
/// *bytes* the coalescing stage puts in a segment — it changes how many *rows*. At the
/// default 1 MB target, an unshredded position column chunks at 49,152 rows and a shredded
/// one at 131,072, so the two files prune at different granularities and a filter
/// comparison between them measures the chunking as much as the layout. `VOPC_BLOCK_TARGET`
/// (bytes) sets the byte target; `VOPC_BLOCK_ROWS` caps rows directly, which is the
/// layout-independent way to match them.
/// The configured cap on rows per data block, from `VOPC_BLOCK_ROWS`.
#[must_use]
pub fn block_row_cap() -> Option<usize> {
    std::env::var("VOPC_BLOCK_ROWS")
        .ok()
        .map(|v| v.parse::<usize>().expect("VOPC_BLOCK_ROWS must be a row count"))
}

/// Rows per repartition block and zone, from `VOPC_ROW_BLOCK`.
///
/// Distinct from [`block_row_cap`], and the distinction matters: `VOPC_BLOCK_ROWS` caps a data
/// block's rows, but the coalescing stage still rounds to a multiple of the *row block size*, so
/// a cap below that size is rounded straight back up. Asking for 2,048-row blocks with only
/// `VOPC_BLOCK_ROWS=2048` silently yields 8,192, which is 0.83.0's default row block.
#[must_use]
pub fn row_block_size() -> Option<usize> {
    std::env::var("VOPC_ROW_BLOCK")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| v.parse::<usize>().expect("VOPC_ROW_BLOCK must be a row count"))
}

/// Chunks per layout page, from `VOPC_PAGE_SIZE`.
///
/// Unset leaves chunks inline, which is 0.83.0's behaviour. A layout is one recursive flatbuffer
/// verified against a table limit, so past roughly 2.2 G points at this profile's 13 columns the
/// writer emits a file its own reader rejects; paging bounds the tables in every flatbuffer.
/// Named in [`crate::measure`]'s encoding environment, so a paged artifact does not collide with
/// an inline one in the cache.
#[must_use]
pub fn page_size() -> Option<usize> {
    std::env::var("VOPC_PAGE_SIZE")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| v.parse::<usize>().expect("VOPC_PAGE_SIZE must be a chunk count"))
}

/// Which extra encoding schemes to offer the compressor.
///
/// `with_compact` adds Zstd for strings and binary AND Pco for integers and floats, and its
/// documentation claims better ratios "especially for floating-point heavy datasets". This
/// profile is exactly that: `position` is three `f64` axes worth 39-58% of a file, and
/// `gps_time` another `f64` worth 27.5% of a dense tile. Every size in `EVIDENCE.txt`
/// before run 43 was measured with none of it.
///
/// The two are separable because they are not the same bet. Pco is a numeric codec and is
/// where the win on this data must come from; Zstd is a general byte compressor whose
/// schemes here apply to strings and binary, of which this profile has NONE. Keeping a
/// `Pco` setting distinct from `Compact` is what lets a size win be attributed to one of
/// them rather than assumed, and lets a decode cost be blamed correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encodings {
    /// The stock compressor.
    Default,
    /// Pco for integers and floats, and nothing else.
    Pco,
    /// Everything `with_compact` offers: Pco plus Zstd.
    Compact,
}

/// Extra encodings for this run, from `VOPC_COMPACT`.
///
/// Unset or `0` is [`Encodings::Default`], `pco` is [`Encodings::Pco`], anything else is
/// [`Encodings::Compact`]. This is named in `measure::ENCODING_ENV`, so artifacts built
/// under different settings do not collide in the cache.
///
/// An arm carrying its own [`Encodings`] overrides this; the variable remains so that the
/// arms which do not can still be swept without editing the registry.
#[must_use]
pub fn encodings() -> Encodings {
    match std::env::var("VOPC_COMPACT").unwrap_or_default().as_str() {
        "" | "0" => Encodings::Default,
        "pco" | "Pco" | "PCO" => Encodings::Pco,
        _ => Encodings::Compact,
    }
}

/// Write options for an arm that takes whatever `VOPC_COMPACT` says.
pub fn write_options(session: &VortexSession) -> vortex::file::VortexWriteOptions {
    write_options_with(session, encodings())
}

/// Write options for an arm that names its own encodings.
///
/// Threaded as an argument rather than read from the environment inside here, so that two
/// arms differing only in their compressor can be measured in ONE run and compared by
/// Criterion directly. Read from the environment, the comparison took two runs and a saved
/// baseline, which is how run 43 had to do it.
pub fn write_options_with(
    session: &VortexSession,
    enc: Encodings,
) -> vortex::file::VortexWriteOptions {
    let opts = session.write_options();
    let target = std::env::var("VOPC_BLOCK_TARGET")
        .ok()
        .map(|v| v.parse::<u64>().expect("VOPC_BLOCK_TARGET must be a byte count"));
    let rows = block_row_cap();
    let pages = page_size();
    let row_block = row_block_size();
    if target.is_none()
        && rows.is_none()
        && pages.is_none()
        && row_block.is_none()
        && enc == Encodings::Default
    {
        return opts;
    }
    let mut builder = vortex::file::WriteStrategyBuilder::default()
        .with_data_block_row_maximum(rows);
    if let Some(bytes) = target {
        builder = builder.with_data_block_target_bytes(Some(bytes));
    }
    if let Some(page_size) = pages {
        builder = builder.with_page_size(page_size);
    }
    if let Some(rows) = row_block {
        builder = builder.with_row_block_size(rows);
    }
    let base = ::vortex::compressor::BtrBlocksCompressorBuilder::default;
    match enc {
        Encodings::Default => {}
        Encodings::Pco => {
            builder = builder.with_btrblocks_builder(
                base()
                    .with_new_scheme(&::vortex_btrblocks::schemes::integer::PcoScheme)
                    .with_new_scheme(&::vortex_btrblocks::schemes::float::PcoScheme),
            );
        }
        Encodings::Compact => {
            builder = builder.with_btrblocks_builder(base().with_compact());
        }
    }
    opts.with_strategy(builder.build())
}

pub fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")
}

impl VortexArm {
    pub fn scan_filtered(
        artifact: &Artifact,
        projection: Option<Expression>,
        filter: Option<Expression>,
    ) -> anyhow::Result<ArrayRef> {
        let session = session();
        let rt = runtime()?;
        // Opened by path, not slurped into a buffer. Reading the whole file first and
        // then projecting measures `read(2)` over the entire artifact no matter what the
        // projection asks for, which is precisely the cost projection pushdown exists to
        // avoid — so a buffer-backed arm reports the same time for one column as for
        // thirty and hides the thing being measured.
        rt.block_on(async {
            let mut scan = session
                .open_options()
                .open_path(&artifact.path)
                .await?
                .scan()?;
            if let Some(f) = filter {
                scan = scan.with_filter(f);
            }
            if let Some(p) = projection {
                scan = scan.with_projection(p);
            }
            scan.into_array_stream()?.read_all().await
        })
        .context("scanning vortex file")
    }

    /// Scan with a projection and no filter.
    pub fn scan(artifact: &Artifact, projection: Option<Expression>) -> anyhow::Result<ArrayRef> {
        Self::scan_filtered(artifact, projection, None)
    }

    /// Scan and fold over the stream's chunks, one at a time, without collecting them.
    ///
    /// The difference from [`Self::scan_filtered`] is where the decoded bytes live, and it
    /// is the difference between measuring this format and measuring an allocation.
    /// `read_all` yields a `ChunkedArray` holding each block still encoded; calling
    /// `execute::<PrimitiveArray>` on that canonicalises every chunk into ONE contiguous
    /// buffer — 141 MB for a single `f64` axis on b1 — which is then walked once and
    /// dropped. Nothing that large fits in any cache, so the walk misses to DRAM on every
    /// line and the `memcpy` that built it misses again on the way in.
    ///
    /// The Parquet arm never builds such a buffer: it decodes a record batch, counts it,
    /// and drops it, so its working set is one batch and stays resident. Folding chunk by
    /// chunk asks the same question with the same memory shape, which is the only footing
    /// on which the two numbers compare. See `EVIDENCE.txt` run 35.
    pub fn scan_fold<T, F>(
        artifact: &Artifact,
        projection: Option<Expression>,
        filter: Option<Expression>,
        init: T,
        mut f: F,
    ) -> anyhow::Result<T>
    where
        F: FnMut(T, ArrayRef, &mut ExecutionCtx) -> anyhow::Result<T>,
    {
        let session = session();
        let rt = runtime()?;
        rt.block_on(async {
            let mut scan = session
                .open_options()
                .open_path(&artifact.path)
                .await?
                .scan()?;
            if let Some(filter) = filter {
                scan = scan.with_filter(filter);
            }
            if let Some(projection) = projection {
                scan = scan.with_projection(projection);
            }
            let mut stream = std::pin::pin!(scan.into_array_stream()?);
            let mut ctx = session.create_execution_ctx();
            let mut acc = init;
            while let Some(chunk) = futures::TryStreamExt::try_next(&mut stream).await? {
                acc = f(acc, chunk, &mut ctx)?;
            }
            anyhow::Ok(acc)
        })
        .context("scanning vortex file")
    }
}

impl Arm for VortexArm {
    fn name(&self) -> &'static str {
        self.name
    }

    fn isolates(&self) -> &'static str {
        self.isolates
    }

    fn build(&self, source: &Path, out_dir: &Path) -> anyhow::Result<Artifact> {
        let columns = Columns::from_las(source)?;
        let array = chunk(table(&columns, None)?, self.chunk_rows)?;
        let path = out_dir.join(format!("{}.vortex", self.name));

        let session = session();
        let rt = runtime()?;
        let mut bytes = ByteBufferMut::empty();
        rt.block_on(async {
            write_options(&session)
                .write(&mut bytes, array.to_array_stream())
                .await
        })
        .context("writing vortex file")?;
        std::fs::write(&path, bytes.as_slice())
            .with_context(|| format!("writing {}", path.display()))?;

        let size = SizeReport::total_only(&path)?;
        Ok(Artifact {
            path,
            points: columns.len() as u64,
            size,
        })
    }

    fn query(
        &self,
        artifact: &Artifact,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<QueryResults> {
        let session = session();
        let mut ctx = session.create_execution_ctx();
        let s = Self::scan(artifact, None)?.execute::<StructArray>(&mut ctx)?;

        let (x, y, z) = position_axes(&s, &mut ctx)?;
        let mut r = QueryResults { full_scan: s.len() as u64, ..QueryResults::default() };
        for i in 0..s.len() {
            if window.contains(x[i], y[i]) {
                r.window_lod += 1;
            }
            if z[i] >= HEIGHT_BAND.0 && z[i] <= HEIGHT_BAND.1 {
                r.height_band += 1;
            }
        }
        r.classification_ground =
            count_u8(field(&s, "classification"), &mut ctx, |v| v == CLASSIFICATION_GROUND)?;
        r.height_above_ground =
            count_f32(field(&s, "HeightAboveGround"), &mut ctx, in_height_band)?;
        r.verticality_hits =
            count_f32(field(&s, "Verticality"), &mut ctx, |v| v > VERTICALITY_THRESHOLD)?;
        // A flat format has no level column, so its level-bounded answer and its
        // full-detail answer are the same number. `has_levels` is what tells a reader
        // that the first of those is not like-for-like against a levelled arm.
        r.window_only = r.window_lod;
        r.lod_refine = crate::flat_lod_refine(r.window_lod);
        let (distinct, max) = tree_id_stats(field(&s, "tree_id"), &mut ctx)?;
        r.tree_id_distinct = distinct;
        r.tree_id_max_bucket = max;
        Ok(r)
    }

    fn query_case(
        &self,
        artifact: &Artifact,
        case: QueryCase,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<u64> {
        // Projection is expressed per case, and `position` is the interesting one: it
        // cannot be narrowed to a single axis, because it is an extension column and the
        // layout dispatcher does not shred extension storage. The height-band case
        // therefore reads x and y as well as z. The gap between it and
        // `height_above_ground` — the same predicate over an ordinary column — is the
        // size of that cost, and the value of the upstream patch.
        let projection = match case {
            QueryCase::FullScan => None,
            QueryCase::WindowLod | QueryCase::WindowOnly | QueryCase::HeightBandZ => {
                Some(get_item("position", root()))
            }
            QueryCase::HeightAboveGround => Some(get_item("HeightAboveGround", root())),
            QueryCase::ClassificationGround => Some(get_item("classification", root())),
            QueryCase::Verticality => Some(get_item("Verticality", root())),
            QueryCase::TreeIdHistogram => Some(get_item("tree_id", root())),
            QueryCase::LodRefine => Some(get_item("position", root())),
        };
        // Every case folds over the scan's chunks. Collecting the scan and canonicalising
        // it whole would build one buffer the size of the projected column — 141 MB for a
        // single `f64` axis on b1 — and walk it once; see `Self::scan_fold`.
        Ok(match case {
            // Materialised, not counted off the footer. See `decode_chunk`.
            QueryCase::FullScan => {
                Self::scan_fold(artifact, projection, None, 0u64, |acc, chunk, ctx| {
                    Ok(acc + decode_chunk(chunk, ctx)?)
                })?
            }

            // No level column in this arm: file order carries no hierarchy, so a
            // refinement costs the full window at every step. That is the arm's honest
            // answer, and the multiplier says so rather than hiding it.
            QueryCase::WindowLod
            | QueryCase::WindowOnly
            | QueryCase::HeightBandZ
            | QueryCase::LodRefine => {
                // `WindowOnly` pushes the window so the scan can prune on it; the others
                // filter in memory, which is what makes the pair comparable.
                let pushed = if case == QueryCase::WindowOnly {
                    Some(window_predicate(artifact, window)?)
                } else {
                    None
                };
                let hits = Self::scan_fold(
                    artifact,
                    projection,
                    pushed,
                    0u64,
                    |acc, chunk, ctx| {
                        let ext = chunk.execute::<ExtensionArray>(ctx)?;
                        let storage =
                            ext.storage_array().clone().execute::<StructArray>(ctx)?;
                        let axis = |n: &str, ctx: &mut ExecutionCtx| {
                            field(&storage, n)
                                .with_context(|| format!("no {n}"))
                                .and_then(|f| Ok(f.execute::<PrimitiveArray>(ctx)?))
                        };
                        let n = if case == QueryCase::HeightBandZ {
                            let z = axis("z", ctx)?;
                            z.as_slice::<f64>()
                                .iter()
                                .filter(|v| in_height_band(**v as f32))
                                .count()
                        } else {
                            let x = axis("x", ctx)?;
                            let y = axis("y", ctx)?;
                            let (xs, ys) = (x.as_slice::<f64>(), y.as_slice::<f64>());
                            (0..xs.len()).filter(|i| window.contains(xs[*i], ys[*i])).count()
                        };
                        Ok(acc + n as u64)
                    },
                )?;
                if case == QueryCase::LodRefine { hits * crate::LOD_REFINE_STEPS } else { hits }
            }

            QueryCase::ClassificationGround => {
                Self::scan_fold(artifact, projection, None, 0u64, |acc, chunk, ctx| {
                    Ok(acc + count_u8(Some(chunk), ctx, |v| v == CLASSIFICATION_GROUND)?)
                })?
            }
            QueryCase::HeightAboveGround => {
                Self::scan_fold(artifact, projection, None, 0u64, |acc, chunk, ctx| {
                    Ok(acc + count_f32(Some(chunk), ctx, in_height_band)?)
                })?
            }
            QueryCase::Verticality => {
                Self::scan_fold(artifact, projection, None, 0u64, |acc, chunk, ctx| {
                    Ok(acc + count_f32(Some(chunk), ctx, |v| v > VERTICALITY_THRESHOLD)?)
                })?
            }
            // Only the distinct set crosses a chunk boundary; the column never exists whole.
            QueryCase::TreeIdHistogram => Self::scan_fold(
                artifact,
                projection,
                None,
                std::collections::HashSet::new(),
                |mut seen, chunk, ctx| {
                    let p = chunk.execute::<PrimitiveArray>(ctx)?;
                    seen.extend(p.as_slice::<u32>().iter().copied());
                    Ok(seen)
                },
            )?
            .len() as u64,
        })
    }
}

/// Write a sequence of chunk arrays to a Vortex file without holding the file in memory.
///
/// `Arm::build` encodes into a `ByteBufferMut` and then dumps it to disk. That is fine for
/// a tile and impossible for a survey: the OUTPUT alone for 177.8 M points is gigabytes,
/// before counting the columns it was built from. This writes to the file as chunks arrive.
///
/// Chunks are taken from a bounded channel, so a slow writer blocks the ingest rather than
/// letting it queue — which is what makes this out of core rather than merely chunked. The
/// receive is blocking inside an async context, which is not elegant; it is correct here
/// because this runtime drives nothing else and the producer is a separate OS thread.
///
/// # Errors
/// Propagates IO and encoding failure, or an empty input.
pub fn write_stream(
    path: &std::path::Path,
    rx: std::sync::mpsc::Receiver<ArrayRef>,
) -> anyhow::Result<()> {
    write_stream_with(path, rx, encodings())
}

/// [`write_stream`], with the encoding profile given rather than read from the environment.
///
/// # Errors
/// Propagates IO and encoding failure, or an empty input.
pub fn write_stream_with(
    path: &std::path::Path,
    rx: std::sync::mpsc::Receiver<ArrayRef>,
    enc: Encodings,
) -> anyhow::Result<()> {
    let session = session();
    let rt = runtime()?;
    rt.block_on(async {
        // The stream needs its dtype up front, and the only honest source of it is the
        // first chunk.
        let first = rx.recv().map_err(|_| anyhow::anyhow!("source produced no chunks"))?;
        let dtype = first.dtype().clone();
        let chunks = std::iter::once(Ok(first)).chain(rx.into_iter().map(Ok));
        let stream = ::vortex::array::stream::ArrayStreamAdapter::new(
            dtype,
            futures::stream::iter(chunks),
        );
        let file = tokio::fs::File::create(path)
            .await
            .with_context(|| format!("creating {}", path.display()))?;
        write_options_with(&session, enc).write(file, stream).await?;
        anyhow::Ok(())
    })
    .context("writing vortex file")
}

/// One VOPC chunk: the columns plus the `level` column that makes the ordering readable.
///
/// `[[RFC-0001:C-COLUMNS]]` 1 requires `level` to be stored rather than derived, because a
/// derived value carries no zone statistics and therefore prunes nothing. The Morton column
/// is optional per (5) and omitted here — the out-of-core path has the key in hand and could
/// write it, but a chunk-at-a-time writer cannot decide the file-wide width it should use,
/// and a wrong guess costs real bytes.
///
/// # Errors
/// Propagates array construction failure.
pub fn table_with_levels(
    c: &Columns,
    levels: &[u8],
    repr: CoordRepr,
) -> anyhow::Result<ArrayRef> {
    let level = ::vortex::array::arrays::PrimitiveArray::new(
        Buffer::copy_from(levels),
        Validity::NonNullable,
    )
    .into_array();
    table_with(c, Some((level, None)), repr)
}

/// An optional column by name; absent columns yield `None` rather than an error, so a
/// file legitimately missing an Extra Bytes attribute reports zero rather than failing.
pub fn field(s: &StructArray, name: &str) -> Option<ArrayRef> {
    s.unmasked_field_by_name(name).ok().cloned()
}

/// Force every leaf column of one chunk into canonical form, and report its row count.
///
/// This exists so that `full_scan` is the same question for a Vortex arm as for the
/// others. A Vortex scan is lazy, so `scan(...).len()` takes the row count off the footer
/// and DECODES NOTHING, while LAZ answers by decoding every record and Parquet by reading
/// every column. Counting that way made the Vortex arms look 2,800x cheaper than LAZ while
/// doing no work at all — no format reads the same data 2,800 times more cheaply, which is
/// how `EVIDENCE.txt` run 29 caught it.
///
/// Canonicalising the chunk is not enough by itself. A canonical struct may still hold ALP-
/// or bit-packed children, and an extension column keeps its storage one level further
/// down again, so both are walked to the leaves. Anything less would leave a column
/// undecoded and quietly restore the same defect in a smaller form.
///
/// # Errors
/// Propagates decode failure.
pub fn decode_chunk(chunk: ArrayRef, ctx: &mut ExecutionCtx) -> anyhow::Result<u64> {
    let rows = chunk.len() as u64;
    decode_every_leaf(chunk, ctx)?;
    Ok(rows)
}

fn decode_every_leaf(array: ArrayRef, ctx: &mut ExecutionCtx) -> anyhow::Result<()> {
    match array.execute::<::vortex::array::Canonical>(ctx)? {
        ::vortex::array::Canonical::Struct(s) => {
            for child in s.unmasked_fields().iter() {
                decode_every_leaf(child.clone(), ctx)?;
            }
        }
        ::vortex::array::Canonical::Extension(e) => {
            decode_every_leaf(e.storage_array().clone(), ctx)?;
        }
        _ => {}
    }
    Ok(())
}

fn in_height_band(v: f32) -> bool {
    f64::from(v) >= HEIGHT_BAND.0 && f64::from(v) <= HEIGHT_BAND.1
}

/// Unwrap an extension array to its struct storage.
pub fn storage_of(
    ext: &::vortex::array::Array<::vortex::array::arrays::Extension>,
    ctx: &mut ExecutionCtx,
) -> anyhow::Result<StructArray> {
    Ok(ext.storage_array().clone().execute::<StructArray>(ctx)?)
}

/// Resolve a `position` column to its `Struct<x, y, z>` whether or not it is tagged with
/// the geometry extension type.
///
/// The shredded arm stores the storage struct directly, so every reader has to cope with
/// both shapes; branching on the dtype rather than on the arm's configuration keeps the
/// query code identical across arms, which is what makes their timings comparable.
pub fn position_storage(
    pos: ArrayRef,
    ctx: &mut ExecutionCtx,
) -> anyhow::Result<StructArray> {
    if pos.dtype().is_extension() {
        let ext = pos.execute::<ExtensionArray>(ctx)?;
        return Ok(ext.storage_array().clone().execute::<StructArray>(ctx)?);
    }
    Ok(pos.execute::<StructArray>(ctx)?)
}

/// The `(scale, offset)` a position column decodes with, or `None` if it stores `f64`.
///
/// Read from the column's own dtype rather than passed in: a file states its transform, and
/// a reader that has to be told it separately can be told the wrong one.
#[must_use]
pub fn position_transform(pos: &ArrayRef) -> Option<[(f64, f64); 3]> {
    let ext = pos.dtype().as_extension_opt()?;
    ext.metadata_opt::<crate::scaled_point::ScaledPoint>()
        .map(|m| m.axes)
}

/// The `(scale, offset)` triple an integral position column decodes with, read from the
/// file's FOOTER.
///
/// No column data is read at all. The transform is metadata on the position column's
/// dtype, but the obvious route to it — `scan(artifact, None)?.execute::<StructArray>()`
/// and then look at the field — MATERIALISES EVERY COLUMN OF THE FILE to fetch three pairs
/// of `f64`. The integer arms were doing exactly that on every `height_band_z` query, and
/// it, rather than `decode_axis`, is most of why they measured twice the `f64` arm. See
/// `EVIDENCE.txt` run 38.
///
/// # Errors
/// Propagates failure to open the file or read its footer.
pub fn axis_transform_of(artifact: &Artifact) -> anyhow::Result<Option<[(f64, f64); 3]>> {
    let session = session();
    let rt = runtime()?;
    let dtype = rt.block_on(async {
        anyhow::Ok(session.open_options().open_path(&artifact.path).await?.dtype().clone())
    })?;
    Ok(dtype.as_struct_fields().field("position").and_then(|pos| {
        pos.as_extension_opt()
            .and_then(|e| e.metadata_opt::<crate::scaled_point::ScaledPoint>())
            .map(|m| m.axes)
    }))
}

/// The `(scale, offset)` triple a decimal position column decodes with, from the file's
/// metadata segment.
///
/// A footer read, like `axis_transform_of`: run 38 priced what happens when this is fetched
/// by materialising columns instead.
pub fn decimal_transform_of(artifact: &Artifact) -> anyhow::Result<[(f64, f64); 3]> {
    let session = session();
    let rt = runtime()?;
    let bytes = rt.block_on(async {
        // Metadata segments are not loaded unless asked for, which is the point: this is a
        // footer read that a scan never pays for.
        let file = session
            .open_options()
            .include_metadata()
            .open_path(&artifact.path)
            .await?;
        anyhow::Ok(
            file.metadata_segment(TRANSFORM_KEY)
                .with_context(|| format!("no {TRANSFORM_KEY} metadata segment"))?
                .clone(),
        )
    })?;
    decode_transform(bytes.as_ref())
}

/// Decode one stored decimal axis into coordinates.
///
/// Deliberately the same arithmetic as [`decode_axis`], per value, so a decimal arm and an
/// integer arm differ in representation and nothing else. Comparing in stored units instead
/// — translating the bound once rather than decoding every value — is available to both and
/// is what `window_predicate` already does for the window cases.
#[must_use]
pub fn decode_decimal_axis(
    d: &::vortex::array::arrays::DecimalArray,
    (scale, offset): (f64, f64),
) -> Vec<f64> {
    use ::vortex::array::dtype::DecimalType;
    // One allocation, like `decode_axis`. Going via a common integer type first would cost a
    // second one and make the arms differ in allocations rather than in representation.
    macro_rules! decode_at {
        ($ty:ty) => {{
            let b = d.buffer::<$ty>();
            // `fl(fl(raw * scale) + offset)`, exactly as a LAS reader computes it. A fused
            // multiply-add rounds once and would not reproduce it.
            b.as_slice().iter().map(|raw| *raw as f64 * scale + offset).collect()
        }};
    }
    match d.values_type() {
        DecimalType::I8 => decode_at!(i8),
        DecimalType::I16 => decode_at!(i16),
        DecimalType::I32 => decode_at!(i32),
        DecimalType::I64 => decode_at!(i64),
        other => panic!("decimal values_type {other:?} is not a coordinate width"),
    }
}

/// The path to one stored position axis, in whichever representation the column uses.
///
/// A decimal column is a plain struct and the axis is a field of it; an extension column keeps
/// its storage one level further down. `axis_range` makes the same choice for the same reason;
/// this exposes it on its own so a caller can project an axis without predicating on it.
///
/// # Errors
/// Propagates failure to read the file's dtype.
pub fn stored_axis(artifact: &Artifact, name: &str) -> anyhow::Result<Expression> {
    use ::vortex::array::expr as E;
    let position = E::get_item("position", E::root());
    if decimal_transform_of(artifact).is_ok() {
        return Ok(E::get_item(name, position));
    }
    Ok(E::get_item(name, E::ext_storage(position)))
}

/// A pushable predicate selecting `window`, in whichever representation the column stores.
///
/// For `f64` storage the window's own metres ARE the stored values and the bound goes down
/// unchanged. For the integer representation they are not: the column holds counts, and a
/// bound in metres has to be divided by the scale before anything can be compared to it.
/// Without that translation a range predicate on an integer-coordinate file cannot be pushed
/// at all, which is the open item the 2026-08-07 handoff named and which blocked measuring
/// the ordering curve at the representation run 44 recommends shipping.
///
/// The translated bound is WIDENED by one count. `(metres - offset) / scale` is computed in
/// floating point, and a bound that rounded inward would silently drop qualifying points;
/// rounding outward can only admit points that an exact recheck then removes. Every caller
/// rechecks on decoded values, so the pushed predicate only has to be a conservative
/// superset — which is what makes the slack safe rather than sloppy.
///
/// # Errors
/// Propagates failure to read the file's dtype.
/// A pushable range predicate on one stored axis, translating metres to counts if needed.
///
/// For `f64` storage the bound's metres ARE the stored values. For the integer
/// representation they are not: the column holds counts, so a bound in metres must be
/// divided by the scale before anything can be compared to it. Without that translation no
/// range predicate can be pushed into an integer-coordinate file at all -- the open item the
/// 2026-08-07 handoff named, which blocked measuring the ordering curve at the
/// representation run 44 recommends shipping.
///
/// The translated bound is WIDENED by one count. `(metres - offset) / scale` is computed in
/// floating point, and a bound that rounded inward would silently drop qualifying points,
/// while rounding outward can only admit points an exact recheck then removes. Callers
/// recheck on decoded values, so the pushed predicate need only be a conservative superset --
/// which is what makes the slack safe rather than sloppy.
///
/// `idx` selects the axis's entry in the coordinate transform: 0 for x, 1 for y, 2 for z.
///
/// # Errors
/// Propagates failure to read the file's dtype.
pub fn axis_range(
    artifact: &Artifact,
    name: &str,
    idx: usize,
    lo: f64,
    hi: f64,
) -> anyhow::Result<Expression> {
    use ::vortex::array::expr as E;
    // A decimal position column is a plain struct and states its scale but not its offset, so
    // both the path to the axis and the source of the transform differ from an extension's.
    if let Ok(t) = decimal_transform_of(artifact) {
        use ::vortex::array::dtype::Nullability;
        use ::vortex::array::scalar::DecimalValue;
        use ::vortex::array::scalar::Scalar;
        let axis = E::get_item(name, E::get_item("position", E::root()));
        let (scale, offset) = t[idx];
        // Translate the bound into stored units, as the integer path does, and widen by one
        // so a rounding at the boundary cannot exclude a point that belongs in the window.
        let l = ((lo - offset) / scale).floor() - 1.0;
        let h = ((hi - offset) / scale).ceil() + 1.0;
        // The column's own precision and scale, not an assumed pair: the writer picks the
        // precision from the data.
        let dtype = decimal_axis_dtype(artifact, name)?;
        let narrow = dtype.precision() <= I32_PRECISION;
        let dec = |v: f64| {
            let value = if narrow {
                DecimalValue::I32(v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
            } else {
                DecimalValue::I64(v.clamp(-9e18, 9e18) as i64)
            };
            Scalar::decimal(value, dtype, Nullability::NonNullable)
        };
        return Ok(E::and(
            E::gt_eq(axis.clone(), E::lit(dec(l))),
            E::lt_eq(axis, E::lit(dec(h))),
        ));
    }
    let axis = E::get_item(name, E::ext_storage(E::get_item("position", E::root())));
    Ok(match axis_transform_of(artifact)? {
        // `f64` storage holds metres, so the bound goes down unchanged.
        None => E::and(
            E::gt_eq(axis.clone(), E::lit(lo)),
            E::lt_eq(axis, E::lit(hi)),
        ),
        Some(t) => {
            let (scale, offset) = t[idx];
            let l = ((lo - offset) / scale).floor() - 1.0;
            let h = ((hi - offset) / scale).ceil() + 1.0;
            let clamp = |v: f64| v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
            E::and(
                E::gt_eq(axis.clone(), E::lit(clamp(l))),
                E::lt_eq(axis, E::lit(clamp(h))),
            )
        }
    })
}

/// A pushable predicate selecting `window`, in whichever representation the column stores.
///
/// # Errors
/// Propagates failure to read the file's dtype.
pub fn window_predicate(artifact: &Artifact, window: Window) -> anyhow::Result<Expression> {
    Ok(::vortex::array::expr::and(
        axis_range(artifact, "x", 0, window.min_x, window.max_x)?,
        axis_range(artifact, "y", 1, window.min_y, window.max_y)?,
    ))
}

pub fn position_axes(
    s: &StructArray,
    ctx: &mut ExecutionCtx,
) -> anyhow::Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    position_axes_with(s, ctx, None)
}

/// [`position_axes`], with a transform supplied for representations that cannot state their
/// own.
///
/// An extension column carries its transform on its dtype and needs nothing here. A decimal
/// column carries only its scale there, so the caller — which has the artifact and can read
/// the metadata segment — supplies the pair.
pub fn position_axes_with(
    s: &StructArray,
    ctx: &mut ExecutionCtx,
    supplied: Option<[(f64, f64); 3]>,
) -> anyhow::Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    let pos = field(s, "position").context("no position column")?;
    let transform = position_transform(&pos).or(supplied);
    let storage = position_storage(pos, ctx)?;
    let mut axis = |name: &str, i: usize| -> anyhow::Result<Vec<f64>> {
        let f = field(&storage, name).with_context(|| format!("no {name}"))?;
        if f.dtype().is_decimal() {
            let d = f.execute::<::vortex::array::arrays::DecimalArray>(ctx)?;
            let t = transform.with_context(|| format!("{name} is a decimal with no transform"))?;
            return Ok(decode_decimal_axis(&d, t[i]));
        }
        let p = f.execute::<PrimitiveArray>(ctx)?;
        Ok(match transform {
            Some(t) => decode_axis(&p, t[i]),
            None => p.as_slice::<f64>().to_vec(),
        })
    };
    Ok((axis("x", 0)?, axis("y", 1)?, axis("z", 2)?))
}

/// Decode one stored axis into coordinates, applying `(scale, offset)` if it is integral.
#[must_use]
pub fn decode_axis(p: &PrimitiveArray, (scale, offset): (f64, f64)) -> Vec<f64> {
    p.as_slice::<i32>()
        .iter()
        .map(|raw| f64::from(*raw) * scale + offset)
        .collect()
}

fn count_u8(
    f: Option<ArrayRef>,
    ctx: &mut ExecutionCtx,
    pred: impl Fn(u8) -> bool,
) -> anyhow::Result<u64> {
    let Some(f) = f else { return Ok(0) };
    let p = f.execute::<PrimitiveArray>(ctx)?;
    Ok(p.as_slice::<u8>().iter().copied().filter(|v| pred(*v)).count() as u64)
}

fn count_f32(
    f: Option<ArrayRef>,
    ctx: &mut ExecutionCtx,
    pred: impl Fn(f32) -> bool,
) -> anyhow::Result<u64> {
    let Some(f) = f else { return Ok(0) };
    let p = f.execute::<PrimitiveArray>(ctx)?;
    Ok(p.as_slice::<f32>().iter().copied().filter(|v| pred(*v)).count() as u64)
}

fn tree_id_stats(f: Option<ArrayRef>, ctx: &mut ExecutionCtx) -> anyhow::Result<(u64, u64)> {
    let Some(f) = f else { return Ok((0, 0)) };
    let p = f.execute::<PrimitiveArray>(ctx)?;
    let mut counts: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    for v in p.as_slice::<u32>() {
        *counts.entry(*v).or_default() += 1;
    }
    Ok((counts.len() as u64, counts.values().copied().max().unwrap_or(0)))
}
