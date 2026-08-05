<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: shred extension columns whose storage is a struct

**Target:** `vortex-layout`
**Observed in:** 0.83.0
**State:** evidence not yet gathered — see "What would make this sendable"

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

Open questions a maintainer would rightly raise, and which this document does not
yet answer:

- **Round-trip fidelity.** The extension dtype and its metadata must survive; a
  shredded geometry column has to read back as a geometry column, not as a struct.
- **Statistics.** `GeometryAabb` self-declares as a zone statistic for geometry
  columns (`vortex-geo/src/lib.rs:74-76`). If the column shreds, does the aabb
  attach to the extension level, to the storage struct, or to both? Losing it
  would be a clear regression — the spatial prune rules ride on it
  (`vortex-geo/src/lib.rs:78-80`).
- **Backward compatibility.** Files written before the change have the leaf layout
  and must keep reading.
- **Opt-in or default?** If the aabb question is awkward, this could ship as a
  `TableStrategy` option rather than a behaviour change.

The statistics question is the one most likely to decide the shape of the patch,
and it should be settled before any code is written.

## What would make this sendable

A number. The benchmark in `prototypes/PROTOTYPE-vopc-vs-copc/` measures arm 4a
twice — once with a `vortex.geo.point` column, once with three bare `f64` columns
— on a single-axis projection query. The difference between those two is the
value of this patch, measured rather than asserted.

If the difference is small, this proposal should not be sent. Saying so is the
point of measuring first.

## Why it is not solved locally instead

Defining a private triple of coordinate columns would recover per-axis projection
for this project and forfeit `GeometryAabb`, both spatial prune rules, the CRS
convention and GeoArrow interop — and would produce files that geospatial tooling
reads as a table of numbers rather than as geometry. That trade was considered and
rejected; the reasoning is recorded in `[[RFC-0001:C-COLUMNS]]` 3 and its
`#### Note (per-axis projection)`.
