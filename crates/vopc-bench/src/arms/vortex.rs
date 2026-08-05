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
fn session() -> VortexSession {
    // The session needs a runtime handle: reads and writes are async, and without one
    // every scan asserts. `with_tokio` binds the ambient runtime we create per call.
    let session = VortexSession::default().with_tokio();
    vortex_geo::initialize(&session);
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

/// The `vortex.geo.point` column: `Struct<x, y, z>` of non-nullable `f64` tagged with the
/// geometry extension type.
fn position_column(c: &Columns) -> anyhow::Result<ArrayRef> {
    let storage = StructArray::from_fields(
        [("x", prim!(&c.x)), ("y", prim!(&c.y)), ("z", prim!(&c.z))].as_slice(),
    )?
    .into_array();
    let storage_dtype = storage.dtype().clone();
    let ext = ExtDType::<Point>::try_new(GeoMetadata { crs: None }, storage_dtype)?;
    Ok(ExtensionArray::try_new(ext.erased(), storage)?.into_array())
}

fn table(c: &Columns) -> anyhow::Result<ArrayRef> {
    let returns = StructArray::from_fields(
        [
            ("number", prim!(&c.return_number)),
            ("count", prim!(&c.return_count)),
        ]
        .as_slice(),
    )?
    .into_array();
    let flags = StructArray::from_fields(
        [
            ("synthetic", bools(&c.synthetic)),
            ("key_point", bools(&c.key_point)),
            ("withheld", bools(&c.withheld)),
            ("overlap", bools(&c.overlap)),
        ]
        .as_slice(),
    )?
    .into_array();
    let scan = StructArray::from_fields(
        [
            ("angle", prim!(&c.scan_angle)),
            ("direction_positive", bools(&c.scan_direction)),
            ("edge_of_flight_line", bools(&c.edge_of_flight_line)),
            ("channel", prim!(&c.scanner_channel)),
        ]
        .as_slice(),
    )?
    .into_array();

    let mut owned: Vec<(String, ArrayRef)> = vec![
        ("position".into(), position_column(c)?),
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

    let refs: Vec<(&str, ArrayRef)> =
        owned.iter().map(|(n, a)| (n.as_str(), a.clone())).collect();
    Ok(StructArray::from_fields(refs.as_slice())?.into_array())
}

/// Split an array into fixed-size chunks so the writer sees a real stream.
fn chunk(array: ArrayRef, rows: Option<usize>) -> anyhow::Result<ArrayRef> {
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

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")
}

impl VortexArm {
    fn scan(artifact: &Artifact, projection: Option<Expression>) -> anyhow::Result<ArrayRef> {
        let session = session();
        let bytes = std::fs::read(&artifact.path)
            .with_context(|| format!("reading {}", artifact.path.display()))?;
        let rt = runtime()?;
        rt.block_on(async {
            let mut scan = session
                .open_options()
                .open_buffer(Buffer::copy_from(bytes.as_slice()).into_byte_buffer())?
                .scan()?;
            if let Some(p) = projection {
                scan = scan.with_projection(p);
            }
            scan.into_array_stream()?.read_all().await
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
        let array = chunk(table(&columns)?, self.chunk_rows)?;
        let path = out_dir.join(format!("{}.vortex", self.name));

        let session = session();
        let rt = runtime()?;
        let mut bytes = ByteBufferMut::empty();
        rt.block_on(async {
            session
                .write_options()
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
            QueryCase::WindowLod | QueryCase::HeightBandZ => Some(get_item("position", root())),
            QueryCase::HeightAboveGround => Some(get_item("HeightAboveGround", root())),
            QueryCase::ClassificationGround => Some(get_item("classification", root())),
            QueryCase::Verticality => Some(get_item("Verticality", root())),
            QueryCase::TreeIdHistogram => Some(get_item("tree_id", root())),
            QueryCase::LodRefine => Some(get_item("position", root())),
        };
        let session = session();
        let mut ctx = session.create_execution_ctx();
        let projected = Self::scan(artifact, projection)?;

        Ok(match case {
            QueryCase::FullScan => projected.len() as u64,
            QueryCase::WindowLod | QueryCase::HeightBandZ => {
                let ext = projected.execute::<ExtensionArray>(&mut ctx)?;
                let storage = ext.storage_array().clone().execute::<StructArray>(&mut ctx)?;
                let axis = |n: &str| -> anyhow::Result<Vec<f64>> {
                    let f = field(&storage, n).with_context(|| format!("no {n}"))?;
                    Ok(f.execute::<PrimitiveArray>(&mut session.create_execution_ctx())?
                        .as_slice::<f64>()
                        .to_vec())
                };
                if case == QueryCase::HeightBandZ {
                    axis("z")?.iter().filter(|v| in_height_band(**v as f32)).count() as u64
                } else {
                    let (x, y) = (axis("x")?, axis("y")?);
                    (0..x.len()).filter(|i| window.contains(x[*i], y[*i])).count() as u64
                }
            }
            QueryCase::ClassificationGround => {
                count_u8(Some(projected), &mut ctx, |v| v == CLASSIFICATION_GROUND)?
            }
            QueryCase::HeightAboveGround => count_f32(Some(projected), &mut ctx, in_height_band)?,
            QueryCase::Verticality => {
                count_f32(Some(projected), &mut ctx, |v| v > VERTICALITY_THRESHOLD)?
            }
            QueryCase::TreeIdHistogram => tree_id_stats(Some(projected), &mut ctx)?.0,
            QueryCase::LodRefine => {
                // No level column in this arm either: file order carries no hierarchy,
                // so the refinement costs the full window at every step.
                let ext = projected.execute::<ExtensionArray>(&mut ctx)?;
                let storage = ext.storage_array().clone().execute::<StructArray>(&mut ctx)?;
                let axis = |n: &str| -> anyhow::Result<Vec<f64>> {
                    let f = field(&storage, n).with_context(|| format!("no {n}"))?;
                    Ok(f.execute::<PrimitiveArray>(&mut session.create_execution_ctx())?
                        .as_slice::<f64>()
                        .to_vec())
                };
                let (x, y) = (axis("x")?, axis("y")?);
                (0..x.len()).filter(|i| window.contains(x[*i], y[*i])).count() as u64
                    * crate::LOD_REFINE_STEPS
            }
        })
    }
}

/// An optional column by name; absent columns yield `None` rather than an error, so a
/// file legitimately missing an Extra Bytes attribute reports zero rather than failing.
fn field(s: &StructArray, name: &str) -> Option<ArrayRef> {
    s.unmasked_field_by_name(name).ok().cloned()
}

fn in_height_band(v: f32) -> bool {
    f64::from(v) >= HEIGHT_BAND.0 && f64::from(v) <= HEIGHT_BAND.1
}

fn position_axes(
    s: &StructArray,
    ctx: &mut ExecutionCtx,
) -> anyhow::Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    let pos = field(s, "position").context("no position column")?;
    let storage = pos
        .execute::<ExtensionArray>(ctx)?
        .storage_array()
        .clone()
        .execute::<StructArray>(ctx)?;
    let mut axis = |name: &str| -> anyhow::Result<Vec<f64>> {
        let f = field(&storage, name).with_context(|| format!("no {name}"))?;
        Ok(f.execute::<PrimitiveArray>(ctx)?.as_slice::<f64>().to_vec())
    };
    Ok((axis("x")?, axis("y")?, axis("z")?))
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
