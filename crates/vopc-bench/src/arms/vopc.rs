// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 4a — VOPC: the ordering, and nothing else.
//!
//! Rows sorted `(level, morton)` and handed to the **unmodified** host writer, with the
//! two ordering columns stored alongside. No custom layout strategy, no boundary
//! alignment — this is the conformance level `[[RFC-0001]]` makes satisfiable with the
//! stock write path, and the arm that says whether the ordering alone is worth anything.

use std::path::Path;

use anyhow::Context as _;
use ::vortex::array::VortexSessionExecute;
use ::vortex::array::expr::and;
use ::vortex::array::expr::ext_storage;
use ::vortex::array::expr::get_item;
use ::vortex::array::expr::gt_eq;
use ::vortex::array::expr::lit;
use ::vortex::array::expr::lt_eq;
use ::vortex::array::expr::root;
use ::vortex::array::expr::select;
use ::vortex::array::IntoArray;
use ::vortex::array::arrays::PrimitiveArray;
use ::vortex::array::validity::Validity;
use ::vortex::buffer::Buffer;
use ::vortex::array::arrays::StructArray;
use ::vortex::array::stream::ArrayStreamExt;
use ::vortex::buffer::ByteBufferMut;
use ::vortex::file::WriteOptionsSessionExt;

use crate::CLASSIFICATION_GROUND;
use crate::HEIGHT_BAND;
use crate::VERTICALITY_THRESHOLD;
use crate::arm::Arm;
use crate::arm::Artifact;
use crate::arm::QueryCase;
use crate::arm::QueryResults;
use crate::arm::Window;
use crate::arms::vortex as arm3;
use crate::columns::Columns;
use crate::measure::SizeReport;
use crate::vopc::LevelAssignment;
use crate::vopc::MATCHED_BITS;
use crate::vopc::MATCHED_NODE_CAPACITY;
use crate::vopc::fitted_curve;

/// Arm 4a: `(level, morton)` ordering handed to the unmodified host writer.
#[derive(Debug, Clone, Copy)]
pub struct VopcArm {
    /// Rows per chunk handed to the writer.
    pub chunk_rows: Option<usize>,
    /// Whether to store a Morton column at all.
    ///
    /// Optional since `[[RFC-0001:C-COLUMNS]]` 5 was relaxed: no query prunes on Morton,
    /// the position column's bounding box carries the spatial statistics that pruning
    /// actually uses, and the full key measured 2.97-4.35 B/point depending on width.
    /// Omitting it is now the conforming default.
    pub store_morton: bool,
    /// Identifier, since several configurations share the implementation.
    pub name: &'static str,
    /// Bits per axis, overriding the measured default.
    pub bits: (u8, u8, u8),
    /// Also store x, y and z as flat top-level columns beside the geometry column.
    ///
    /// A deliberate cheat, to price the extension-shredding limitation. The geometry
    /// column stays so `GeometryAabb` and the spatial prune rules still apply; the flat
    /// copies give per-axis projection the host cannot currently provide through the
    /// extension. Duplicating position is not something a real format should do — it is
    /// two representations of one fact, which this corpus rejects everywhere else — but
    /// it bounds what the upstream patch is worth.
    pub duplicate_axes: bool,
    /// Store LAS's own signed integers plus the header transform, under
    /// `io.geovortex.point.scaled`, instead of the `f64` product `vortex-geo` requires.
    ///
    /// Option (c) of `EVIDENCE.txt` run 20. Lossless — `Columns::raw_axis` refuses unless
    /// every value round-trips bit-for-bit — and worth 2.7x to 3x on the position column of
    /// real survey data. What it forfeits is `GeometryAabb` and therefore
    /// `GeoIntersectsPrune`; for a point column the per-axis `min`/`max` the shred already
    /// produces is the same box, and run 18 measured it as the faster of the two.
    ///
    /// `Decimal` drops the extension type entirely. Run 61 measured that as free on a
    /// windowed scan once the declared precision keeps the column's canonical width at
    /// `i32`, which is what keeps its blocking — and therefore its pruning granularity —
    /// the same as the integer arm's.
    pub coords: arm3::CoordRepr,
    /// Which space-filling curve orders the cells.
    ///
    /// Z-order jumps the full width of the cube whenever a high-order bit flips; Hilbert's
    /// successive cells always share a face. The hypothesis is tighter per-zone bounding
    /// boxes and smoother coordinate deltas for a slower encode — testable, and tested.
    pub curve: crate::morton::CurveKind,
    /// Store only the cell id at this level instead of the full key.
    ///
    /// The full Morton key is 15% of a conforming file and nothing queries it. A
    /// truncated cell id keeps cell identity — which is what `C-ALIGN` and client-side
    /// cell addressing actually need — and, because sorted rows put a cell's points
    /// consecutively, should run-length encode the way the `level` column does.
    pub cell_level: Option<u8>,
    /// Which encoding schemes the compressor may choose from.
    ///
    /// Carried on the arm rather than read from the environment so that two arms differing
    /// only in their compressor appear in ONE run. See `EVIDENCE.txt` run 43, where Pco was
    /// worth 2.4x on size and 1.2-2.8x on decode depending entirely on how much of the file
    /// a query touches — a trade that has to be seen per case, not per run.
    pub encodings: arm3::Encodings,
}

impl Default for VopcArm {
    fn default() -> Self {
        Self {
            chunk_rows: Some(8192),
            store_morton: false,
            name: "4a-ordering-only",
            bits: MATCHED_BITS,
            duplicate_axes: false,
            coords: arm3::CoordRepr::GeoF64,
            curve: crate::morton::CurveKind::Morton,
            cell_level: None,
            encodings: arm3::encodings(),
        }
    }
}

impl VopcArm {
    /// The same ordering with x, y and z duplicated as flat columns.
    #[must_use]
    pub fn with_duplicated_axes() -> Self {
        Self { duplicate_axes: true, name: "4a-dup-axes", ..Self::default() }
    }

    /// The same ordering with coordinates stored as LAS's scaled integers.
    #[must_use]
    pub fn with_scaled_coords() -> Self {
        Self { coords: arm3::CoordRepr::ScaledI32, name: "4a-int-coords", ..Self::default() }
    }

    /// The integer-coordinate arm ordered by a Hilbert curve instead of Z-order.
    ///
    /// The same ordering with coordinates as decimals and no extension type.
    ///
    /// The adopted alternative representation, opt-in beside `vortex.geo.point` rather than
    /// replacing it — the trade is declared per file, not chosen by encoding profile, because
    /// `[[RFC-0002:C-PROFILES]]` 7 rules the latter out. Run 62 prices it against the
    /// conforming representation: 5.5% off the file, 13.4% off a three-axis position read,
    /// 20.2% off one axis, 10.3% off a windowed filter, and `ST_Intersects` unavailable.
    ///
    /// The precision is chosen from the observed counts, which is what keeps the column's
    /// canonical width — and therefore the file's blocking — the same as the integers it
    /// stores. See `decimal_axis` and run 61.
    #[must_use]
    pub fn with_decimal_coords() -> Self {
        Self {
            coords: arm3::CoordRepr::Decimal,
            name: "4a-decimal-coords",
            ..Self::default()
        }
    }

    /// Built on `with_scaled_coords`, so this is i32+Hilbert. Kept under its original name
    /// because every measurement before run 44 used it.
    #[must_use]
    pub fn with_hilbert() -> Self {
        Self {
            curve: crate::morton::CurveKind::Hilbert,
            name: "4a-hilbert",
            ..Self::with_scaled_coords()
        }
    }

    /// One cell of the representation x curve x encoding matrix.
    ///
    /// Until run 44 the registry held f64+Morton, i32+Morton and i32+Hilbert but NOT
    /// f64+Hilbert, so "Morton against Hilbert" was only ever asked at one representation
    /// and the two factors could not be separated. This completes the factorial, which is
    /// what a decision rule needs: the question is not whether Hilbert helps but whether it
    /// helps INDEPENDENTLY of how coordinates are stored, and likewise for Pco.
    ///
    /// The `name` must be given because the cache and every stored baseline are keyed by
    /// it — see `measure::build_cached`.
    #[must_use]
    pub fn matrix(
        name: &'static str,
        coords: arm3::CoordRepr,
        curve: crate::morton::CurveKind,
        encodings: arm3::Encodings,
    ) -> Self {
        Self { name, coords, curve, encodings, ..Self::default() }
    }

    /// The same ordering carrying a full-precision Morton column.
    #[must_use]
    pub fn with_full_key() -> Self {
        Self { store_morton: true, name: "4a-full-key", ..Self::default() }
    }

    /// The same ordering storing only a cell id at `level` in place of the full key.
    #[must_use]
    pub fn with_cell_id(level: u8, name: &'static str) -> Self {
        Self { cell_level: Some(level), name, ..Self::default() }
    }
}

impl Arm for VopcArm {
    fn name(&self) -> &'static str {
        self.name
    }

    fn isolates(&self) -> &'static str {
        "the (level, morton) ordering and nothing else"
    }

    fn has_levels(&self) -> bool {
        true
    }

    fn build(&self, source: &Path, out_dir: &Path) -> anyhow::Result<Artifact> {
        let columns = Columns::from_las(source)?;
        let bounds = columns.bounds().context("source has no points")?;
        let zmin = columns.z.iter().copied().fold(f64::INFINITY, f64::min);
        let zmax = columns.z.iter().copied().fold(f64::NEG_INFINITY, f64::max);

        let curve = crate::vopc::fitted_curve_of(bounds, (zmin, zmax), self.bits, self.curve);
        // `VOPC_STREAM_LEVELS` assigns in curve order rather than input order — the procedure
        // the out-of-core ingest must use. Switchable here so the two can be compared with
        // nothing else changed; it is named in `measure::ENCODING_ENV` so the two do not
        // share a cache entry.
        let assignment = if std::env::var("VOPC_STREAM_LEVELS").is_ok_and(|v| v != "0") {
            LevelAssignment::build_streaming(&columns, curve, MATCHED_NODE_CAPACITY)
        } else {
            LevelAssignment::build(&columns, curve, MATCHED_NODE_CAPACITY)
        };
        let mut sorted = assignment.apply(&columns);
        if self.duplicate_axes {
            use crate::extra::ExtraValues;
            sorted.columns.extra.push(("ax".into(), ExtraValues::F64(sorted.columns.x.clone())));
            sorted.columns.extra.push(("ay".into(), ExtraValues::F64(sorted.columns.y.clone())));
            sorted.columns.extra.push(("az".into(), ExtraValues::F64(sorted.columns.z.clone())));
        }

        // Store the key no wider than it needs to be. The column is mandated by
        // [[RFC-0001:C-COLUMNS]] 2 because a derived value carries no zone statistics,
        // and that obligation costs real bytes — so the width is worth minding.
        let level_col =
            PrimitiveArray::new(Buffer::copy_from(&sorted.level), Validity::NonNullable)
                .into_array();
        let morton_col = if let Some(k) = self.cell_level {
            let cells: Vec<u32> = sorted
                .morton
                .iter()
                .map(|m| curve.prefix(*m, k) as u32)
                .collect();
            Some(PrimitiveArray::new(Buffer::copy_from(&cells), Validity::NonNullable).into_array())
        } else if !self.store_morton {
            None
        } else if sorted.key_fits_u32() {
            let narrow: Vec<u32> = sorted.morton.iter().map(|k| *k as u32).collect();
            Some(
                PrimitiveArray::new(Buffer::copy_from(&narrow), Validity::NonNullable)
                    .into_array(),
            )
        } else {
            Some(
                PrimitiveArray::new(Buffer::copy_from(&sorted.morton), Validity::NonNullable)
                    .into_array(),
            )
        };

        let array = arm3::chunk(
            arm3::table_with(
                &sorted.columns,
                Some((level_col, morton_col)),
                self.coords,
            )?,
            self.chunk_rows,
        )?;

        let path = out_dir.join(format!("{}.vortex", self.name));
        let session = arm3::session();
        let rt = arm3::runtime()?;
        let mut bytes = ByteBufferMut::empty();
        rt.block_on(async {
            let mut opts = arm3::write_options_with(&session, self.encodings);
            // A decimal carries its scale in the dtype but not its offset, so the transform
            // travels in a metadata segment — read from the footer, never from a column.
            if self.coords == arm3::CoordRepr::Decimal {
                opts = opts.with_metadata_segment(
                    arm3::TRANSFORM_KEY,
                    ::vortex::buffer::ByteBuffer::copy_from(arm3::encode_transform(
                        sorted.columns.transforms,
                    )),
                );
            }
            opts.write(&mut bytes, array.to_array_stream()).await
        })
        .context("writing VOPC file")?;
        std::fs::write(&path, bytes.as_slice())
            .with_context(|| format!("writing {}", path.display()))?;

        let size = SizeReport::total_only(&path)?;
        Ok(Artifact { path, points: sorted.columns.len() as u64, size })
    }

    fn query(
        &self,
        artifact: &Artifact,
        window: Window,
        level: u8,
    ) -> anyhow::Result<QueryResults> {
        let session = arm3::session();
        let mut ctx = session.create_execution_ctx();
        let table = VopcArm::scan_table(artifact, &mut ctx)?;

        // A decimal states its scale but not its offset, so the pair comes from the file's
        // metadata segment rather than from the column's dtype.
        let supplied = if self.coords == arm3::CoordRepr::Decimal {
            Some(arm3::decimal_transform_of(artifact)?)
        } else {
            None
        };
        let (x, y, z) = arm3::position_axes_with(&table, &mut ctx, supplied)?;
        let levels = arm3::field(&table, "level")
            .context("no level column")?
            .execute::<PrimitiveArray>(&mut ctx)?
            .as_slice::<u8>()
            .to_vec();

        let mut r = QueryResults { full_scan: table.len() as u64, ..QueryResults::default() };
        let mut counts: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

        let hag = numeric(&table, "HeightAboveGround", &mut ctx);
        let vert = numeric(&table, "Verticality", &mut ctx);
        let cls = arm3::field(&table, "classification")
            .map(|f| f.execute::<PrimitiveArray>(&mut ctx))
            .transpose()?
            .map(|p| p.as_slice::<u8>().to_vec());
        let tree = arm3::field(&table, "tree_id")
            .map(|f| f.execute::<PrimitiveArray>(&mut ctx))
            .transpose()?
            .map(|p| p.as_slice::<u32>().to_vec());

        for i in 0..table.len() {
            // The level column is what turns a viewport read into a prefix: a coarse
            // sample of the window is `level <= k`, not a decimation of everything in it.
            if window.contains(x[i], y[i]) {
                // Full detail inside the box, which every arm can answer identically and
                // which `assert_agreement` therefore checks.
                r.window_only += 1;
                // The level column is what turns that into a prefix.
                if levels[i] <= level {
                    r.window_lod += 1;
                }
            }
            if z[i] >= HEIGHT_BAND.0 && z[i] <= HEIGHT_BAND.1 {
                r.height_band += 1;
            }
            if let Some(c) = &cls
                && c[i] == CLASSIFICATION_GROUND
            {
                r.classification_ground += 1;
            }
            if let Some(h) = &hag
                && h[i] >= HEIGHT_BAND.0
                && h[i] <= HEIGHT_BAND.1
            {
                r.height_above_ground += 1;
            }
            if let Some(v) = &vert
                && v[i] > f64::from(VERTICALITY_THRESHOLD)
            {
                r.verticality_hits += 1;
            }
            if let Some(t) = &tree {
                *counts.entry(t[i]).or_default() += 1;
            }
        }

        // A genuine prefix at every refinement step, which is the whole point.
        r.lod_refine = (0..crate::LOD_REFINE_STEPS)
            .map(|step| {
                (0..table.len())
                    .filter(|i| u64::from(levels[*i]) <= step && window.contains(x[*i], y[*i]))
                    .count() as u64
            })
            .sum();
        r.tree_id_distinct = counts.len() as u64;
        r.tree_id_max_bucket = counts.values().copied().max().unwrap_or(0);
        Ok(r)
    }

    fn query_case(
        &self,
        artifact: &Artifact,
        case: QueryCase,
        window: Window,
        level: u8,
    ) -> anyhow::Result<u64> {
        let session = arm3::session();
        let mut ctx = session.create_execution_ctx();

        // The point of the ordering: a level-bounded read is a filter the host can push
        // into its zone maps, so zones holding only deeper levels are never touched. The
        // projection then limits what is decoded from the zones that survive.
        let level_filter =
            |k: u8| lt_eq(get_item("level", root()), lit(k));

        Ok(match case {
            // Materialised, not counted off the footer. See `arm3::decode_chunk`.
            QueryCase::FullScan => {
                arm3::VortexArm::scan_fold(artifact, None, None, 0u64, |acc, chunk, ctx| {
                    Ok(acc + arm3::decode_chunk(chunk, ctx)?)
                })?
            }

            QueryCase::WindowLod if self.duplicate_axes => arm3::VortexArm::scan_fold(
                artifact,
                // Both axes in ONE scan. Reading them as two scans and pairing by index
                // afterwards forces each to be materialised whole before either can be
                // used, which is the copy this arm exists to avoid.
                Some(select(["ax", "ay"], root())),
                Some(level_filter(level)),
                0u64,
                |acc, chunk, ctx| {
                    let t = chunk.execute::<StructArray>(ctx)?;
                    let x = arm3::field(&t, "ax")
                        .context("no ax")?
                        .execute::<PrimitiveArray>(ctx)?;
                    let y = arm3::field(&t, "ay")
                        .context("no ay")?
                        .execute::<PrimitiveArray>(ctx)?;
                    let (xs, ys) = (x.as_slice::<f64>(), y.as_slice::<f64>());
                    Ok(acc
                        + (0..xs.len()).filter(|i| window.contains(xs[*i], ys[*i])).count()
                            as u64)
                },
            )?,

            QueryCase::WindowLod => count_in_window(
                artifact,
                Some(get_item("position", root())),
                Some(level_filter(level)),
                window,
            )?,

            // The same window with no level bound, and the window PUSHED rather than
            // applied in memory. `WindowLod` pushes only the level bound, which selects
            // 0.6% of the file on its own and leaves the ordering curve nothing to prune --
            // run 45 measured the two curves 0.3% apart there against 16-25% of bytes read
            // on a pushed spatial predicate. This case is what times that.
            QueryCase::WindowOnly => count_in_window(
                artifact,
                Some(get_item("position", root())),
                Some(arm3::window_predicate(artifact, window)?),
                window,
            )?,

            // A viewer descending levels 0..=k. Each step is its own pruned read, which
            // is what a real refinement does — not one scan filtered k times in memory.
            QueryCase::LodRefine => {
                let mut total = 0u64;
                for step in 0..crate::LOD_REFINE_STEPS {
                    total += count_in_window(
                        artifact,
                        Some(get_item("position", root())),
                        Some(level_filter(step as u8)),
                        window,
                    )?;
                }
                total
            }

            // With a flat copy present, this is a single-column read — which is the
            // whole point of the experiment.
            QueryCase::HeightBandZ if self.duplicate_axes => arm3::VortexArm::scan_fold(
                artifact,
                Some(get_item("az", root())),
                None,
                0u64,
                |acc, chunk, ctx| {
                    let p = chunk.execute::<PrimitiveArray>(ctx)?;
                    Ok(acc
                        + p.as_slice::<f64>()
                            .iter()
                            .filter(|v| **v >= HEIGHT_BAND.0 && **v <= HEIGHT_BAND.1)
                            .count() as u64)
                },
            )?,

            // One axis out of three, projected in the scan rather than sliced after it.
            // `ext_storage` is the only form that type-checks against an extension column,
            // and with the shredding patch in `vendor/vortex-layout` the layout resolves it
            // to the `z` child — so this reads a third of the coordinate bytes. Without the
            // patch the expression is still legal and still correct, but all three axes
            // arrive from one leaf column: that difference is what this case prices.
            QueryCase::HeightBandZ => {
                // A decimal position column is a plain struct, so the axis is projected
                // directly; only an extension needs unwrapping first.
                let z_axis = if self.coords == arm3::CoordRepr::Decimal {
                    get_item("z", get_item("position", root()))
                } else {
                    get_item("z", ext_storage(get_item("position", root())))
                };
                let in_band = |v: f64| v >= HEIGHT_BAND.0 && v <= HEIGHT_BAND.1;
                // An integral axis arrives as the stored counts; the transform that turns
                // them back into metres lives on the column's dtype, not here. That
                // transform must allocate, so the scaled arm pays for a buffer the f64
                // arm does not.
                let transform = match self.coords {
                    arm3::CoordRepr::ScaledI32 => Some(self.axis_transform(artifact)?),
                    arm3::CoordRepr::Decimal => Some(arm3::decimal_transform_of(artifact)?),
                    arm3::CoordRepr::GeoF64 => None,
                };
                // Folded chunk by chunk rather than materialised. Counting over one
                // canonical 141 MB buffer measured the allocation, not the format — and
                // the Parquet arm this is compared against decodes a batch, counts it,
                // and drops it. See EVIDENCE.txt run 35.
                let decimal = self.coords == arm3::CoordRepr::Decimal;
                arm3::VortexArm::scan_fold(artifact, Some(z_axis), None, 0u64, |acc, chunk, ctx| {
                    if decimal {
                        let d = chunk.execute::<::vortex::array::arrays::DecimalArray>(ctx)?;
                        let t = transform.context("decimal column carries no transform")?;
                        return Ok(acc
                            + arm3::decode_decimal_axis(&d, t[2])
                                .into_iter()
                                .filter(|v| in_band(*v))
                                .count() as u64);
                    }
                    let p = chunk.execute::<PrimitiveArray>(ctx)?;
                    Ok(acc
                        + match transform {
                            Some(t) => arm3::decode_axis(&p, t[2])
                                .into_iter()
                                .filter(|v| in_band(*v))
                                .count() as u64,
                            None => p
                                .as_slice::<f64>()
                                .iter()
                                .copied()
                                .filter(|v| in_band(*v))
                                .count() as u64,
                        })
                })?
            }

            // Attribute predicates project a single column and let the host prune on its
            // zone statistics, which is the ordinary columnar path with no hierarchy
            // involved.
            QueryCase::HeightAboveGround => count_f32_filtered(
                artifact,
                "HeightAboveGround",
                Some(and(
                    gt_eq(get_item("HeightAboveGround", root()), lit(HEIGHT_BAND.0 as f32)),
                    lt_eq(get_item("HeightAboveGround", root()), lit(HEIGHT_BAND.1 as f32)),
                )),
                |v| f64::from(v) >= HEIGHT_BAND.0 && f64::from(v) <= HEIGHT_BAND.1,
            )?,

            QueryCase::Verticality => {
                count_f32_filtered(artifact, "Verticality", None, |v| v > VERTICALITY_THRESHOLD)?
            }

            QueryCase::ClassificationGround => arm3::VortexArm::scan_fold(
                artifact,
                Some(get_item("classification", root())),
                None,
                0u64,
                |acc, chunk, ctx| {
                    let p = chunk.execute::<PrimitiveArray>(ctx)?;
                    Ok(acc
                        + p.as_slice::<u8>()
                            .iter()
                            .filter(|c| **c == CLASSIFICATION_GROUND)
                            .count() as u64)
                },
            )?,

            // The accumulator is the distinct set, so only it crosses a chunk boundary —
            // the column itself never exists whole.
            QueryCase::TreeIdHistogram => arm3::VortexArm::scan_fold(
                artifact,
                Some(get_item("tree_id", root())),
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

/// Count points inside the window, folding chunk by chunk.
///
/// The transform comes off the column's own dtype, so this one function serves both
/// representations and the two arms stay comparable rather than each measuring its own
/// bespoke read path. Neither branch allocates: the integral one applies `raw * scale +
/// offset` at the point of comparison rather than building a decoded column first.
fn count_in_window(
    artifact: &Artifact,
    projection: Option<::vortex::array::expr::Expression>,
    filter: Option<::vortex::array::expr::Expression>,
    window: Window,
) -> anyhow::Result<u64> {
    // One footer read, outside the fold: a decimal states its scale but not its offset, and
    // fetching the pair per chunk is the mistake run 38 priced.
    let supplied = arm3::decimal_transform_of(artifact).ok();
    arm3::VortexArm::scan_fold(artifact, projection, filter, 0u64, |acc, chunk, ctx| {
        let transform = arm3::position_transform(&chunk);
        let storage = arm3::position_storage(chunk, ctx)?;
        // A decimal axis holds the same counts an i32 axis does, one width wider.
        if arm3::field(&storage, "x").is_some_and(|f| f.dtype().is_decimal()) {
            use ::vortex::array::dtype::DecimalType;
            let t = supplied.context("decimal position column carries no transform")?;
            let d = |n: &str, ctx: &mut ::vortex::array::ExecutionCtx| {
                arm3::field(&storage, n)
                    .with_context(|| format!("no {n}"))
                    .and_then(|f| Ok(f.execute::<::vortex::array::arrays::DecimalArray>(ctx)?))
            };
            let (dx, dy) = (d("x", ctx)?, d("y", ctx)?);
            anyhow::ensure!(
                dx.values_type() == dy.values_type(),
                "x and y narrowed to different widths, {:?} and {:?}",
                dx.values_type(),
                dy.values_type()
            );
            let ((sx, ox), (sy, oy)) = (t[0], t[1]);
            // Monomorphised per width and read straight from the buffer. Collecting the
            // values into a common type first would measure that allocation rather than the
            // representation — the i32 arm this is compared against reads its slice in
            // place, and run 38 is what happens when the two are not matched.
            macro_rules! count_at {
                ($ty:ty) => {{
                    let (bx, by) = (dx.buffer::<$ty>(), dy.buffer::<$ty>());
                    let (xs, ys) = (bx.as_slice(), by.as_slice());
                    (0..xs.len())
                        .filter(|i| {
                            window.contains(
                                (xs[*i] as f64).mul_add(sx, ox),
                                (ys[*i] as f64).mul_add(sy, oy),
                            )
                        })
                        .count()
                }};
            }
            let hits = match dx.values_type() {
                DecimalType::I8 => count_at!(i8),
                DecimalType::I16 => count_at!(i16),
                DecimalType::I32 => count_at!(i32),
                DecimalType::I64 => count_at!(i64),
                other => anyhow::bail!("decimal values_type {other:?} is not a coordinate width"),
            };
            return Ok(acc + hits as u64);
        }
        let axis = |n: &str, ctx: &mut ::vortex::array::ExecutionCtx| {
            arm3::field(&storage, n)
                .with_context(|| format!("no {n}"))
                .and_then(|f| Ok(f.execute::<PrimitiveArray>(ctx)?))
        };
        let px = axis("x", ctx)?;
        let py = axis("y", ctx)?;
        let hits = match transform {
            Some(t) => {
                let (xs, ys) = (px.as_slice::<i32>(), py.as_slice::<i32>());
                let ((sx, ox), (sy, oy)) = (t[0], t[1]);
                (0..xs.len())
                    .filter(|i| {
                        window.contains(
                            f64::from(xs[*i]).mul_add(sx, ox),
                            f64::from(ys[*i]).mul_add(sy, oy),
                        )
                    })
                    .count()
            }
            None => {
                let (xs, ys) = (px.as_slice::<f64>(), py.as_slice::<f64>());
                (0..xs.len()).filter(|i| window.contains(xs[*i], ys[*i])).count()
            }
        };
        Ok(acc + hits as u64)
    })
}

fn count_f32_filtered(
    artifact: &Artifact,
    column: &str,
    filter: Option<::vortex::array::expr::Expression>,
    pred: impl Fn(f32) -> bool,
) -> anyhow::Result<u64> {
    arm3::VortexArm::scan_fold(
        artifact,
        Some(get_item(column, root())),
        filter,
        0u64,
        |acc, chunk, ctx| {
            let p = chunk.execute::<PrimitiveArray>(ctx)?;
            Ok(acc + p.as_slice::<f32>().iter().copied().filter(|v| pred(*v)).count() as u64)
        },
    )
}

impl VopcArm {
    /// The `(scale, offset)` triple this artifact's position column decodes with.
    fn axis_transform(&self, artifact: &Artifact) -> anyhow::Result<[(f64, f64); 3]> {
        arm3::axis_transform_of(artifact)?.context("position column carries no transform")
    }

    fn scan_table(
        artifact: &Artifact,
        ctx: &mut ::vortex::array::ExecutionCtx,
    ) -> anyhow::Result<StructArray> {
        Ok(arm3::VortexArm::scan(artifact, None)?.execute::<StructArray>(ctx)?)
    }
}

fn numeric(
    table: &StructArray,
    name: &str,
    ctx: &mut ::vortex::array::ExecutionCtx,
) -> Option<Vec<f64>> {
    let f = arm3::field(table, name)?;
    let p = f.execute::<PrimitiveArray>(ctx).ok()?;
    Some(p.as_slice::<f32>().iter().map(|v| f64::from(*v)).collect())
}
