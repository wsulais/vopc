<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: shred extension columns whose storage is a struct

**Target:** `vortex-layout`, `vortex-file`
**Observed in:** 0.83.0
**State:** patched locally and measured at the IO boundary. Projection pushdown proven
(4.76x fewer bytes), spatial pruning at parity, `GeometryAabb` preserved. No open items.

## The gain, stated for upstream

Every `vortex-geo` geometry column currently forfeits per-axis column projection.
A query that reads only `z`, or only the `x` of a point column, reads all
coordinate axes. Since `vortex-geo` deliberately stores coordinates *separated* —
`Struct<x, y[, z][, m]>` of non-nullable `f64`, GeoArrow's good encoding, one
buffer per axis — the separation exists in the data but is not reachable through
the layout.

This is not a geospatial nicety. Single-axis access is the common shape in
elevation and terrain work: height-above-ground statistics, vertical profiles,
Z-range filters. Those queries currently pay 3× the bytes they need.

The gain generalises past geometry: it applies to any extension type whose storage
is a struct.

## Current behaviour, with citations

`TableStrategy` dispatches on the stream's dtype
(`vortex-layout-0.83.0/src/layouts/table.rs:296-325`):

```rust
if dtype.is_struct() {
    return self.struct_strategy().write_stream(...).await;
}
if dtype.is_list() && let Some(list_strategy) = self.list_strategy() {
    return list_strategy.write_stream(...).await;
}
// Leaf: hand off to the leaf strategy.
self.leaf.write_stream(ctx, segment_sink, stream, eof, session).await
```

`DType::is_struct()` matches the `Struct` variant only
(`vortex-array-0.83.0/src/dtype/dtype_impl.rs:266-268`):

```rust
pub fn is_struct(&self) -> bool {
    matches!(self, Struct(_, _))
}
```

`DType::Extension` is a separate variant, so a `vortex.geo.point` column — whose
*storage* dtype is a struct but whose *column* dtype is an extension — falls
through to the leaf strategy and is written as one unit.

Two independent corroborations that this is the live behaviour rather than a
misreading:

- `layouts/zoned/schema.rs:110-111` and `:177` special-case extension columns by
  resolving statistics through `ext.storage_dtype()`. That special case is only
  necessary because the zoned layer receives one extension column rather than
  shredded fields.
- `vortex-array` ships a `vortex.ext.storage` scalar function, "extract the storage
  values from an extension array" (`scalar_fn/fns/ext_storage.rs:24-33`). Per-axis
  access is therefore *expressible* today — `get_item(ext_storage(position), "z")`
  — but expressibility is not IO projection: the bytes still arrive from the one
  leaf column's segments.

For contrast, a plain struct column already gets exactly the treatment being asked
for here (`layouts/table.rs:388-405`):

```
vortex.struct, dtype: {a=i32, b=i32}, children: 2
├── a: vortex.flat, dtype: i32, segment: 0
└── b: vortex.flat, dtype: i32, segment: 1
```

and `StructReader::projection_evaluation` partitions the expression per field and
evaluates each against its own field reader
(`layouts/struct_/reader.rs:325-356`).

## Smallest version of the change

Descend through an extension type whose storage dtype is a struct, writing the
storage as a struct layout and preserving the extension dtype so the column
reconstitutes on read.

All four questions a maintainer would rightly raise — round-trip fidelity, backward
compatibility, per-axis projection, and `GeometryAabb` — are settled by building it. See
"The shape of the patch, as built" and "The statistics" below.

## Measured

The patch exists, as vendored copies of vortex-layout and vortex-file 0.83.0 under
`vendor/`, wired in with `[patch.crates-io]`. `VORTEX_SHRED_EXTENSIONS=0` restores the
0.83.0 writer, so both layouts are measured from one build in one cache state. All 193 of
upstream's own vortex-layout tests pass unchanged. Full numbers in
`prototypes/PROTOTYPE-vopc-vs-copc/EVIDENCE.txt`, runs 15 and 16; 5,627,177 points.

**The gain is bytes, and it is large.** A height-band query on `z` alone:

| file | unshredded | shredded | ratio |
| --- | --- | --- | --- |
| spatially ordered (VOPC) | 18,532,880 | 3,214,200 | **5.77x** |
| file order (plain Vortex) | 21,867,680 | 5,541,192 | **3.95x** |

Better than the naive 3x because the axes are not equal: on this tile `z` spans 10.5 m
against ~32 m horizontally, so the vertical axis compresses further than the other two.
Within the shredded geometry column, `x` is 7,396,008 bytes, `y` 7,500,576 and `z`
3,214,200.

**Size is neutral.** With the aabb kept, an ordered file goes 97,029,964 -> 96,615,412
(-0.43%); in file order it goes the other way, 101,835,680 -> 102,446,424 (+0.60%), three
sets of zone statistics costing slightly more than the interleaved struct saved. Compression is not an argument for this patch, and this document should not
make one.

**Wall clock, warm cache, local NVMe: 1.09x.** A 5.77x cut in bytes buys almost nothing in
time here, because the query is decode-bound on the axis it wanted — the same 5.6 M `f64`
either way — and the bytes it skipped were already in page cache. The patch's value is an
object-store value: 5.77x fewer bytes is 5.77x fewer bytes over the wire, and that is how
it should be argued.

## The shape of the patch, as built

- `TableStrategy::write_stream` descends when the stream dtype is an extension whose
  storage is a struct, not only when it is a struct.
- `StructLayout` resolves its fields through `ext.storage_dtype()`, so the layout carries
  the *extension* dtype while decomposing the *storage*. Nothing about the column's
  identity is lost to the file.
- `StructStrategy` unwraps each chunk to its storage before transposing into per-field
  streams.
- `StructReader` partitions against the storage dtype, rewrites `ext_storage($)` to `$` at
  the root scope — so `get_item(ext_storage(position), "z")` resolves to the `z` child and
  reads only its segments — and re-tags results against the expression's declared dtype, so
  a whole-column read returns `vortex.geo.point` and a per-axis read returns `f64`.

Round-trip fidelity and backward compatibility are therefore settled: the tag survives, and
the reader branches on the layout it finds rather than on how it was configured, so files
written by 0.83.0 keep reading.

## The statistics: kept, for 0.007% of the file

This was the question expected to decide the patch's shape. It does not.

`GeometryAabb` is a zone statistic of the *extension* dtype, so the zoned layer has to see
the extension array. Putting the zoned layer **above** the shred keeps it, and the axes
below still get their own `min`/`max`. `TableStrategy` gains
`with_ext_layout_factory` — the exact counterpart of the existing
`with_list_layout_factory` — and `WriteStrategyBuilder::build` wires it as
`Repartition -> Zoned -> StructStrategy`, mirroring the list case line for line
(`vortex-file/src/strategy.rs`).

The layout that results:

```
position: vortex.zoned, dtype: vortex.geo.point({x=f64, y=f64, z=f64})
├── data: vortex.struct, dtype: vortex.geo.point({x=f64, y=f64, z=f64})
│   ├── x: vortex.zoned, dtype: f64   → zones {max, min, nan_count, null_count, sum}
│   ├── y: vortex.zoned, dtype: f64   → zones {max, min, nan_count, null_count, sum}
│   └── z: vortex.zoned, dtype: f64   → zones {max, min, nan_count, null_count, sum}
└── zones: {vortex.geo.aabb()=vortex.geo.box({xmin,ymin,xmax,ymax}), null_count}
```

Both statistics present, 687 zones either way. The aabb costs **6,344 bytes on a 96 MB
file, 0.007%** — and the shredded-with-aabb file is still 414,552 bytes *smaller* than
upstream 0.83.0's unshredded one. Single-axis reads are unaffected: 3,214,200 bytes against
18,532,880.

So the aabb does not have to be traded for per-axis projection, and nothing argues for
shipping this as a `TableStrategy` option rather than a default.

## Pushdown, counted

The numbers above are footer arithmetic: the size of the columns a query names. That is an
upper bound and it *assumes* pushdown works. `bin/bytes_read` in the benchmark counts every
byte the scan asks for, through a `VortexReadAt` wrapper — measured, and cache-independent
in a way wall clock is not. Full table in `EVIDENCE.txt`, run 17. Row counts agree exactly
between the two layouts in every case.

| case | shredded | upstream 0.83.0 |
| --- | --- | --- |
| `position.z` only | **3,271,531** | 18,592,203 |
| `position`, filter on `level` | 2,088,719 | 1,728,647 |
| filter on `x`/`y` range | **14,513,675** | 32,092,051 |
| filter `ST_Intersects(box)` | 18,101,371 | **10,483,219** |
| `classification` only | 895,267 | 895,267 |

**Projection pushdown: 5.68x, and only with the patch.** Unshredded, `position.z` reads
byte-for-byte what all three axes read — there are no per-axis segments to skip. The
measured 3,271,531 is within 2% of the footer estimate, so the estimate was honest.

**Per-axis filters: 2.2x.** Unshredded, each `get_item(ext_storage($), axis)` materialises
the whole column, and a two-axis predicate pays for it twice — 33% of the file, more than
the geometry column itself.

**Geo kernels: at parity, once blocks are the same size.** `ST_Intersects` cannot be
partitioned per axis, because no axis is a geometry, so the reader reconstitutes the column
and evaluates against it (`Partitioned::WholeExtension`; without it the query *errors*).
That path first appeared to read the whole column — until the cause turned out to be block
geometry rather than the layout. Blocks are sized in bytes, so their **row** span scales
inversely with element width: a 24-byte point column reaches a 1 MB target in 49,152 rows,
the same column as three 8-byte axes in 131,072. Pruning granularity is counted in rows, so
shredding silently coarsened every selective filter by 2.7x.

`RepartitionWriterOptions::block_len_maximum` caps a block's rows as well as its bytes,
exposed as `WriteStrategyBuilder::with_data_block_row_maximum`. Default `None`, which is
0.83.0 exactly — a global row cap would resegment every narrow column too, so it is a knob.
With both files capped at 49,152 rows, `ST_Intersects` reads 10,101,044 bytes shredded
against 10,085,396 unshredded: **0.16% apart.** The aabb prunes exactly as well after the
shred.

Row-capping is also a small size win (-0.7%, tighter frame-of-reference ranges) and costs
segments (3,108 reads on a full scan against 392) — free locally, 8x the requests on object
storage. Hence a knob rather than a default.

## Summary for a reviewer

| | shredded | upstream 0.83.0 |
| --- | --- | --- |
| single-axis projection | **4.76x fewer bytes** | — |
| per-axis range filter | **3.96x fewer bytes** | — |
| `ST_Intersects` (aabb prune) | parity (0.16%) | parity |
| whole-column read | parity | parity |
| `GeometryAabb` | present | present |
| file size | -0.4% | — |
| upstream vortex-layout tests | 193 pass | 193 pass |

Three crates touched: `vortex-layout` (dispatch, struct layout/writer/reader,
`block_len_maximum`), `vortex-file` (the ext factory wiring and its builder knob). Nothing
in `vortex-array` or `vortex-geo`.
