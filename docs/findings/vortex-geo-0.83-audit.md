<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Finding: what `vortex-geo` 0.83.0 already does

**Date:** 2026-08-05
**Method:** source audit of the published crate
(`https://static.crates.io/crates/vortex-geo/vortex-geo-0.83.0.crate`)
**Why it exists:** this project was scoped on the premise that Vortex's
geospatial support was naive WKB/WKT. That premise is false, and acting on it
would have produced a benchmark against a straw man and a proposal that
signalled we had not read upstream's code.

## Provenance

| | |
| --- | --- |
| Crate | `vortex-geo` 0.83.0, Apache-2.0 |
| Owner | `vortex-admin` (official) |
| Repository | `spiraldb/vortex`, now `vortex-data/vortex` |
| Governance | LFAI & Data Incubation project, Linux Foundation |
| First published | 2026-06-12 |
| Last updated | 2026-07-24 |

The premise was probably accurate a couple of months before this audit. The
crate is nine releases old and moving.

## What it has

**Native GeoArrow-aligned storage, not blobs.** `src/extension/coordinate.rs`
documents the storage as `Struct<x, y[, z][, m]>` of non-nullable `f64`, and
says so explicitly:

> Coordinate dimensions, matching GeoArrow. Field order is fixed: `x`, `y`, then
> `z` before `m`.

It imports `geoarrow::datatypes::Dimension` and `geoarrow_cast::cast::cast`.
This is GeoArrow's *separated* coordinate encoding — the good one, where each
axis is its own buffer and therefore its own compression context.

**Full geometry coverage.** One module each: `point`, `linestring`, `polygon`,
`multipoint`, `multilinestring`, `multipolygon`, `rect`. Plus `wkb` — one
interchange type among twelve files, not the storage.

**All four dimensionalities.** `Xy`, `Xyz`, `Xym`, `Xyzm`. The 2D and 3D cases
this project cares about are both already handled, including a measure channel.

**Chunk pruning on spatial predicates.** `src/prune/` implements `intersects`
and `distance` against a per-chunk `GeometryAabb` statistic, as
statistics-rewrite rules over expressions — i.e. pruning is vectorised
expression evaluation over a stats array, exactly the mechanism that makes deep
layout trees affordable. The module documents its own extension path:

> To prune a new one: recover the geometry column and the constant … build the
> proof over `aabb_stat` … and register the rule in `initialize`. **No new
> statistic or file-format change is needed.**

## What it does not have

```
grep -rinE 'morton|hilbert|z-?order|zorder|level.of.detail|\blod\b|
            octree|quadtree|pyramid|decimat' src/
→ no matches
```

No spatial ordering. No level of detail. No hierarchy. No point-cloud attribute
vocabulary of any kind.

## Consequences

1. **The WKB-versus-separated-coordinates benchmark is dropped.** It would
   measure a solved problem.
2. **"Subsume `vortex-geo`" is not the framing.** Upstream is already
   GeoArrow-for-Vortex and did it well. VOPC composes on top; `GeometryAabb` is
   the substrate its chunk pruning rides on.
3. **The surviving contribution is the indexing and LOD layer**, plus the
   LAS/LAZ vocabulary — which is the part that was interesting anyway, and is
   now cleanly additive rather than competitive. Their documented "no new
   statistic or file-format change is needed" extension path is evidence the
   mechanism will accept it.
4. **The benchmark sequencing inverts.** VOPC versus COPC becomes the only
   comparison that demonstrates anything upstream does not already have.

## Not yet audited

`vortex-layout` 0.83.0 exposes layout kinds beyond the three assumed during
design — `zoned`, `partitioned`, `repartition`, `row_idx`, `file_stats`, `dict`,
`buffered`, `compressed`, `collect`, `table`. Whether `chunked` nests
arbitrarily, and whether `zoned` already provides part of the hierarchical
pruning story, is **unverified**. Design claims about deep layout trees rest on
this and must be confirmed before they enter a clause or a proposal.
