// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Arm 2 — Parquet with separated coordinate columns.
//!
//! The control that keeps the headline claim honest. Most of any margin a columnar arm
//! shows over LAZ is "columnar beats record-oriented", not "Vortex" and not "our
//! ordering"; arm 2 minus arm 0 is that quantity, so arm 3 minus arm 2 can be attributed
//! to Vortex rather than to columnar-ness in general.
//!
//! Coordinates are stored as separated `x`/`y`/`z`, never WKB. Benchmarking a WKB
//! geometry column here would repeat the mistake the `vortex-geo` audit already caught
//! once: it measures a straw man no serious geospatial Parquet writer would produce.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use arrow::array::ArrayRef;
use arrow::array::BooleanArray;
use arrow::array::Float32Array;
use arrow::array::Float64Array;
use arrow::array::Int8Array;
use arrow::array::Int16Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StructArray;
use arrow::array::UInt8Array;
use arrow::array::UInt16Array;
use arrow::array::UInt32Array;
use arrow::array::UInt64Array;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Fields;
use arrow::datatypes::Schema;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ParquetRecordBatchReader;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::basic::Compression;
use parquet::basic::ZstdLevel;
use parquet::file::properties::WriterProperties;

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

/// Arm 2: Parquet, separated coordinates, zstd.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParquetArm;

fn struct_field(name: &str, children: Vec<Field>) -> (Field, Fields) {
    let fields: Fields = children.into();
    (
        Field::new(name, DataType::Struct(fields.clone()), false),
        fields,
    )
}

/// Build the Arrow schema and arrays for a column set, per `[[RFC-0002:C-ATTRS]]`.
///
/// Struct grouping is preserved because Parquet shreds struct fields into separate leaf
/// columns, so `scan.angle` projects exactly as a top-level column would — the grouping
/// costs nothing at read time and records which fields belong together.
/// Build one Arrow record batch from a block of columns.
///
/// Public so that `bin/ingest` can drive the same conversion batch by batch for a survey
/// too large to hold in memory. Both paths going through this function is what makes a
/// streamed artifact comparable with one built in core.
///
/// # Errors
/// Propagates Arrow construction failure.
pub fn to_record_batch(c: &Columns) -> anyhow::Result<RecordBatch> {
    let mut fields: Vec<Field> = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();

    let (pos_field, pos_children) = struct_field(
        "position",
        vec![
            Field::new("x", DataType::Float64, false),
            Field::new("y", DataType::Float64, false),
            Field::new("z", DataType::Float64, false),
        ],
    );
    fields.push(pos_field);
    arrays.push(Arc::new(StructArray::new(
        pos_children,
        vec![
            Arc::new(Float64Array::from(c.x.clone())) as ArrayRef,
            Arc::new(Float64Array::from(c.y.clone())),
            Arc::new(Float64Array::from(c.z.clone())),
        ],
        None,
    )));

    fields.push(Field::new("intensity", DataType::UInt16, false));
    arrays.push(Arc::new(UInt16Array::from(c.intensity.clone())));

    let (ret_field, ret_children) = struct_field(
        "returns",
        vec![
            Field::new("number", DataType::UInt8, false),
            Field::new("count", DataType::UInt8, false),
        ],
    );
    fields.push(ret_field);
    arrays.push(Arc::new(StructArray::new(
        ret_children,
        vec![
            Arc::new(UInt8Array::from(c.return_number.clone())) as ArrayRef,
            Arc::new(UInt8Array::from(c.return_count.clone())),
        ],
        None,
    )));

    fields.push(Field::new("classification", DataType::UInt8, false));
    arrays.push(Arc::new(UInt8Array::from(c.classification.clone())));

    // `overlap` and `channel` are present if and only if the source format carries them,
    // per [[RFC-0002:C-ATTRS]] 1a. The legacy formats 0-3 have neither, and emitting a
    // zero-length child of an otherwise full struct is not "absent" — it is malformed.
    let mut flag_names: Vec<&str> = vec!["synthetic", "key_point", "withheld"];
    let mut flag_arrays: Vec<ArrayRef> = vec![
        Arc::new(BooleanArray::from(c.synthetic.clone())),
        Arc::new(BooleanArray::from(c.key_point.clone())),
        Arc::new(BooleanArray::from(c.withheld.clone())),
    ];
    if c.has_overlap() {
        flag_names.push("overlap");
        flag_arrays.push(Arc::new(BooleanArray::from(c.overlap.clone())));
    }
    let (flag_field, flag_children) = struct_field(
        "flags",
        flag_names.iter().map(|n| Field::new(*n, DataType::Boolean, false)).collect(),
    );
    fields.push(flag_field);
    arrays.push(Arc::new(StructArray::new(flag_children, flag_arrays, None)));

    let mut scan_fields = vec![
        Field::new("angle", DataType::Int16, false),
        Field::new("direction_positive", DataType::Boolean, false),
        Field::new("edge_of_flight_line", DataType::Boolean, false),
    ];
    let mut scan_arrays: Vec<ArrayRef> = vec![
        Arc::new(Int16Array::from(c.scan_angle.clone())),
        Arc::new(BooleanArray::from(c.scan_direction.clone())),
        Arc::new(BooleanArray::from(c.edge_of_flight_line.clone())),
    ];
    if c.has_scanner_channel() {
        scan_fields.push(Field::new("channel", DataType::UInt8, false));
        scan_arrays.push(Arc::new(UInt8Array::from(c.scanner_channel.clone())));
    }
    let (scan_field, scan_children) = struct_field("scan", scan_fields);
    fields.push(scan_field);
    arrays.push(Arc::new(StructArray::new(scan_children, scan_arrays, None)));

    fields.push(Field::new("user_data", DataType::UInt8, false));
    arrays.push(Arc::new(UInt8Array::from(c.user_data.clone())));
    fields.push(Field::new("point_source_id", DataType::UInt16, false));
    arrays.push(Arc::new(UInt16Array::from(c.point_source_id.clone())));

    if c.has_gps_time() {
        fields.push(Field::new("gps_time", DataType::Float64, false));
        arrays.push(Arc::new(Float64Array::from(c.gps_time.clone())));
    }
    if c.has_color() {
        let (color_field, color_children) = struct_field(
            "color",
            ["red", "green", "blue"]
                .iter()
                .map(|n| Field::new(*n, DataType::UInt16, false))
                .collect(),
        );
        fields.push(color_field);
        arrays.push(Arc::new(StructArray::new(
            color_children,
            vec![
                Arc::new(UInt16Array::from(c.red.clone())) as ArrayRef,
                Arc::new(UInt16Array::from(c.green.clone())),
                Arc::new(UInt16Array::from(c.blue.clone())),
            ],
            None,
        )));
    }

    for (name, values) in &c.extra {
        let (dt, arr) = extra_to_arrow(values);
        fields.push(Field::new(name, dt, false));
        arrays.push(arr);
    }

    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
        .context("building Arrow record batch")
}

fn extra_to_arrow(v: &ExtraValues) -> (DataType, ArrayRef) {
    match v {
        ExtraValues::U8(x) => (DataType::UInt8, Arc::new(UInt8Array::from(x.clone()))),
        ExtraValues::I8(x) => (DataType::Int8, Arc::new(Int8Array::from(x.clone()))),
        ExtraValues::U16(x) => (DataType::UInt16, Arc::new(UInt16Array::from(x.clone()))),
        ExtraValues::I16(x) => (DataType::Int16, Arc::new(Int16Array::from(x.clone()))),
        ExtraValues::U32(x) => (DataType::UInt32, Arc::new(UInt32Array::from(x.clone()))),
        ExtraValues::I32(x) => (DataType::Int32, Arc::new(Int32Array::from(x.clone()))),
        ExtraValues::U64(x) => (DataType::UInt64, Arc::new(UInt64Array::from(x.clone()))),
        ExtraValues::I64(x) => (DataType::Int64, Arc::new(Int64Array::from(x.clone()))),
        ExtraValues::F32(x) => (DataType::Float32, Arc::new(Float32Array::from(x.clone()))),
        ExtraValues::F64(x) => (DataType::Float64, Arc::new(Float64Array::from(x.clone()))),
    }
}

impl ParquetArm {
    fn open(artifact: &Artifact, paths: &[&str]) -> anyhow::Result<ParquetRecordBatchReader> {
        let file = File::open(&artifact.path)
            .with_context(|| format!("opening {}", artifact.path.display()))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
        let mask = if paths.is_empty() {
            ProjectionMask::all()
        } else {
            let schema = builder.parquet_schema();
            let leaves: Vec<usize> = (0..schema.num_columns())
                .filter(|i| {
                    let p = schema.column(*i).path().string();
                    paths.iter().any(|want| p == *want)
                })
                .collect();
            ProjectionMask::leaves(schema, leaves)
        };
        Ok(builder.with_projection(mask).build()?)
    }
}

impl Arm for ParquetArm {
    fn name(&self) -> &'static str {
        "2-parquet"
    }

    fn isolates(&self) -> &'static str {
        "columnar-ness alone, on the incumbent columnar format"
    }

    fn build(&self, source: &Path, out_dir: &Path) -> anyhow::Result<Artifact> {
        let columns = Columns::from_las(source)?;
        let batch = to_record_batch(&columns)?;
        let path = out_dir.join("arm2.parquet");
        let file =
            File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .build();
        let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(props))?;
        writer.write(&batch)?;
        writer.close()?;

        let mut size = SizeReport::total_only(&path)?;
        size.position = Some(position_bytes(&path)?);
        Ok(Artifact { path, points: columns.len() as u64, size })
    }

    fn query(
        &self,
        artifact: &Artifact,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<QueryResults> {
        let mut r = QueryResults::default();
        let mut counts: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

        for batch in Self::open(artifact, &[])? {
            let batch = batch?;
            r.full_scan += batch.num_rows() as u64;
            let pos = struct_col(&batch, "position")?;
            let (x, y, z) = (f64_field(pos, 0)?, f64_field(pos, 1)?, f64_field(pos, 2)?);
            let cls = u8_col(&batch, "classification");
            let hag = f32_col(&batch, "HeightAboveGround");
            let vert = f32_col(&batch, "Verticality");
            let tree = u32_col(&batch, "tree_id");

            for i in 0..batch.num_rows() {
                if window.contains(x.value(i), y.value(i)) {
                    r.window_lod += 1;
                }
                let zv = z.value(i);
                if zv >= HEIGHT_BAND.0 && zv <= HEIGHT_BAND.1 {
                    r.height_band += 1;
                }
                if let Some(c) = cls
                    && c.value(i) == CLASSIFICATION_GROUND
                {
                    r.classification_ground += 1;
                }
                if let Some(h) = hag {
                    let v = f64::from(h.value(i));
                    if v >= HEIGHT_BAND.0 && v <= HEIGHT_BAND.1 {
                        r.height_above_ground += 1;
                    }
                }
                if let Some(v) = vert
                    && v.value(i) > VERTICALITY_THRESHOLD
                {
                    r.verticality_hits += 1;
                }
                if let Some(t) = tree {
                    *counts.entry(t.value(i)).or_default() += 1;
                }
            }
        }
        // A flat format has no level column, so its level-bounded answer and its
        // full-detail answer are the same number. `has_levels` is what tells a reader
        // that the first of those is not like-for-like against a levelled arm.
        r.window_only = r.window_lod;
        r.lod_refine = crate::flat_lod_refine(r.window_lod);
        r.tree_id_distinct = counts.len() as u64;
        r.tree_id_max_bucket = counts.values().copied().max().unwrap_or(0);
        Ok(r)
    }

    fn query_case(
        &self,
        artifact: &Artifact,
        case: QueryCase,
        window: Window,
        _level: u8,
    ) -> anyhow::Result<u64> {
        // Each case names only the leaf columns it needs. This is the arm's whole point:
        // `height_band_z` reads `position.z` alone, where LAZ decodes every field of
        // every record to answer the same question.
        let paths: &[&str] = match case {
            QueryCase::FullScan => &[],
            QueryCase::WindowLod | QueryCase::WindowOnly => {
                &["position.x", "position.y"]
            }
            QueryCase::HeightBandZ => &["position.z"],
            QueryCase::HeightAboveGround => &["HeightAboveGround"],
            QueryCase::ClassificationGround => &["classification"],
            QueryCase::Verticality => &["Verticality"],
            QueryCase::TreeIdHistogram => &["tree_id"],
            QueryCase::LodRefine => &["position.x", "position.y"],
        };
        let mut count = 0u64;
        let mut distinct = std::collections::HashSet::new();

        for batch in Self::open(artifact, paths)? {
            let batch = batch?;
            match case {
                QueryCase::FullScan => count += batch.num_rows() as u64,
                // A flat format has no level column, so bounding by level is not a thing it
                // can do -- its answer to both window cases is the full-detail window, and
                // `has_levels` is how the report says so.
                QueryCase::WindowLod | QueryCase::WindowOnly => {
                    let pos = struct_col(&batch, "position")?;
                    let (x, y) = (f64_field(pos, 0)?, f64_field(pos, 1)?);
                    count += (0..batch.num_rows())
                        .filter(|i| window.contains(x.value(*i), y.value(*i)))
                        .count() as u64;
                }
                QueryCase::HeightBandZ => {
                    // Projected to one leaf, so the struct has a single child here.
                    let pos = struct_col(&batch, "position")?;
                    let z = f64_field(pos, 0)?;
                    count += (0..batch.num_rows())
                        .filter(|i| {
                            let v = z.value(*i);
                            v >= HEIGHT_BAND.0 && v <= HEIGHT_BAND.1
                        })
                        .count() as u64;
                }
                QueryCase::HeightAboveGround => {
                    if let Some(h) = f32_col(&batch, "HeightAboveGround") {
                        count += (0..batch.num_rows())
                            .filter(|i| {
                                let v = f64::from(h.value(*i));
                                v >= HEIGHT_BAND.0 && v <= HEIGHT_BAND.1
                            })
                            .count() as u64;
                    }
                }
                QueryCase::ClassificationGround => {
                    if let Some(c) = u8_col(&batch, "classification") {
                        count += (0..batch.num_rows())
                            .filter(|i| c.value(*i) == CLASSIFICATION_GROUND)
                            .count() as u64;
                    }
                }
                QueryCase::Verticality => {
                    if let Some(v) = f32_col(&batch, "Verticality") {
                        count += (0..batch.num_rows())
                            .filter(|i| v.value(*i) > VERTICALITY_THRESHOLD)
                            .count() as u64;
                    }
                }
                QueryCase::TreeIdHistogram => {
                    if let Some(t) = u32_col(&batch, "tree_id") {
                        for i in 0..batch.num_rows() {
                            distinct.insert(t.value(i));
                        }
                    }
                }
                QueryCase::LodRefine => {
                    // No level column: the only coarse sample this format can offer is
                    // the full-detail window, re-read at every refinement step.
                    let pos = struct_col(&batch, "position")?;
                    let (x, y) = (f64_field(pos, 0)?, f64_field(pos, 1)?);
                    count += (0..batch.num_rows())
                        .filter(|i| window.contains(x.value(*i), y.value(*i)))
                        .count() as u64
                        * crate::LOD_REFINE_STEPS;
                }
            }
        }
        Ok(if case == QueryCase::TreeIdHistogram {
            distinct.len() as u64
        } else {
            count
        })
    }
}

/// Compressed bytes the three coordinate leaf columns occupy on disk.
///
/// This is the like-for-like figure a Vortex position column is compared against for the
/// coordinate-cost question.
fn position_bytes(path: &Path) -> anyhow::Result<u64> {
    let file = File::open(path)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let mut total = 0u64;
    for rg in builder.metadata().row_groups() {
        for col in rg.columns() {
            if col.column_path().string().starts_with("position.") {
                total += u64::try_from(col.compressed_size()).unwrap_or(0);
            }
        }
    }
    Ok(total)
}

fn struct_col<'a>(batch: &'a RecordBatch, name: &str) -> anyhow::Result<&'a StructArray> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<StructArray>())
        .with_context(|| format!("column `{name}` is not a struct"))
}

fn f64_field(s: &StructArray, idx: usize) -> anyhow::Result<&Float64Array> {
    s.column(idx)
        .as_any()
        .downcast_ref::<Float64Array>()
        .context("coordinate field is not f64")
}

fn f32_col<'a>(batch: &'a RecordBatch, name: &str) -> Option<&'a Float32Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<Float32Array>())
}

fn u8_col<'a>(batch: &'a RecordBatch, name: &str) -> Option<&'a UInt8Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
}

fn u32_col<'a>(batch: &'a RecordBatch, name: &str) -> Option<&'a UInt32Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<UInt32Array>())
}
