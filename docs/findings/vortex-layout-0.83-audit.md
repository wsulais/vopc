<!--
SPDX-License-Identifier: Apache-2.0
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Finding: what `vortex-layout` 0.83.0 permits

**Date:** 2026-08-05
**Method:** source audit of the published crates
(`vortex-layout-0.83.0`, `vortex-file-0.83.0`, `vortex-geo-0.83.0`)
**Why it exists:** `docs/findings/vortex-geo-0.83-audit.md` closed with the
admission that the layout crate was unaudited, and that "design claims about deep
layout trees rest on this and must be confirmed before they enter a clause or a
proposal." This is that confirmation. It answers yes to the blocking question and
then removes two things the design had assumed were free.

## The four questions, answered

### 1. Does `chunked` nest arbitrarily? Yes — and upstream tests it.

As a *layout structure*, unbounded. `ChunkedLayout::new(row_count, dtype,
children)` accepts any `LayoutRef` children, including other chunked layouts;
`child_dtype` returns the parent dtype at every index and `chunk_offsets` merely
sums child row counts (`layouts/chunked/mod.rs:100-141`).

Upstream has an explicit test for the two-level case
(`layouts/chunked/reader.rs:419-468`): `nested_chunked_layout()` builds
Chunked(30) → 3 × Chunked(10) → 2 × Flat(5), and
`test_nested_chunked_layout_splits` asserts that split registration descends
through both levels, including for a partial range (`7..23 → [7, 10, 15, 20,
23]`). `ChunkedReader::pruning_evaluation`, `filter_evaluation` and
`projection_evaluation` each recurse per child and recombine
(`reader.rs:213-339`).

**The premise holds.** A deep hierarchical tree over the row axis is a legal,
tested, first-class Vortex structure.

### 2. What does `zoned` already do? The pruning — at one fixed stride.

`zoned` is the statistics mechanism, and it is the thing VOPC's pruning must ride
on. A `ZonedLayout` has exactly two children: a transparent `data` child and an
auxiliary `zones` child holding one row of aggregates per zone
(`layouts/zoned/mod.rs:1-9`).

Default aggregates for a numeric column are Max, Min, Sum, NanCount, NullCount,
plus whatever the session registry contributes for the dtype
(`layouts/zoned/writer.rs:198-228`). Pruning is `expr.falsify(dtype)` rewritten
into a predicate evaluated vectorised over the zone-map struct array, yielding a
mask over zones (`layouts/zoned/pruning.rs:124-136`).

**The constraint:** `zone_len` is a single `u32` — one fixed logical row stride
for the entire layout (`layouts/zoned/mod.rs:78-82`, `ZonedMetadata` at
`:391-395`). A zone map has one row per zone and no per-zone length. It therefore
**cannot describe variable-length zones**. See "What this costs the design".

### 3. Can chunk boundaries be controlled? By the caller, yes — but the stock pipeline overrides it twice.

`ChunkedLayoutStrategy` emits exactly one child per input stream array
(`layouts/chunked/writer.rs:57-85`), so boundaries are the caller's to choose.
`ZonedLayoutOptions` states the contract outright: *"The input stream is assumed
to already be partitioned into one chunk per zone, except possibly the final
partial zone"* (`layouts/zoned/writer.rs:50-54`).

The default `vortex-file` write pipeline then discards that control at two
points. Reading `WriteStrategyBuilder::build` (`vortex-file/src/strategy.rs:274-403`)
outside-in, per leaf column:

```
TableStrategy                     split the root struct into columns
└─ RepartitionStrategy            ← step 1: force fixed row_block_size (8192)
   └─ ZonedStrategy               ← step 2: zone_len = row_block_size
      └─ DictStrategy
         └─ RepartitionStrategy   ← step 4: coalesce to ~1 MB byte target
            └─ CompressingStrategy
               └─ BufferedStrategy
                  └─ ChunkedLayoutStrategy → FlatLayout
```

Steps 1 and 4 are both `RepartitionStrategy`, which re-slices the stream to a
fixed row multiple and a byte-size target (`layouts/repartition.rs:133-177`).
Any Morton-prefix boundary in the input is gone by the time `chunked` sees it.

### 4. Are per-chunk `x`/`y`/`z` statistics reachable without registering a new statistic? Yes.

Min and Max are default zone aggregates for any numeric dtype, so `x`, `y` and
`z` stored as separate `f64` columns get min/max zone maps with no new code, and
an ordinary `x BETWEEN ? AND ?` falsifies against them directly.

`vortex-geo` reaches the same mechanism through the registry rather than around
it: `session.aggregate_fns().register(GeometryAabb)`, commented as
*"self-declares as a per-chunk zone stat for geometry columns"*, with
`GeoIntersectsPrune` and `GeoDistancePrune` registered as stats rewrites
(`vortex-geo/src/lib.rs:38-80`). Their documented "no new statistic or
file-format change is needed" claim is accurate.

## The declared-metadata key needs no format work at all

The design assumed the one thing wanting upstream standardisation was a
file-metadata key, the GeoParquet `geo`-block analogue. That mechanism already
exists, on both sides, as public API:

- **Write** — `VortexWriteOptions::with_metadata_segment(key, bytes)`, documented
  as "a user-defined metadata segment (keyed, opaque bytes); a repeated key
  replaces the" previous (`vortex-file/src/writer.rs:136-148`).
- **Read** — `Footer::metadata_segment(key) -> Option<&SegmentSpec>` and
  `Footer::metadata_segments()` (`vortex-file/src/footer/mod.rs:173-185`).

Limits are generous for this purpose: at most 16 segments, keys at most 64 UTF-8
bytes (`footer/mod.rs:42-51`). Upstream's own justification for the key budget
cites `org.apache.spark.sql.parquet.row.metadata` — so the facility was sized
deliberately for exactly this reverse-DNS, engine-declares-a-profile use.

Values are opaque bytes held in their **own segments**, located from the
postscript rather than inlined in the footer. A declaration is therefore one
extra small read, taken only by a reader that wants it, and it costs nothing on
the scan path.

**Consequence:** the upstream ask shrinks from "a format extension" to "an agreed
key name and payload schema" — a registered convention, not a change to Vortex.
That is a materially easier proposal to land, and it means a VOPC file written
today is a plain Vortex file that unaware readers read correctly.

## What this costs the design

Two assumptions did not survive.

### The writer does not compose to depth

`ChunkedLayoutStrategy::write_stream` collapses to its single child when it
produced only one (`layouts/chunked/writer.rs:90-92`):

```rust
if child_layouts.len() == 1 {
    Ok(child_layouts.pop().vortex_expect("must have one child"))
```

Nesting the strategy — `ChunkedLayoutStrategy::new(ChunkedLayoutStrategy::new(flat))`
— hands the inner strategy `stream::iter([chunk])`, exactly one array
(`writer.rs:74-78`). The inner level therefore *always* collapses, and the result
is one flat level of chunks. Stacking the stock strategy does not produce a deep
tree.

Depth requires either interposing a `RepartitionStrategy` between two chunked
levels — it re-slices one input array into many, which is how the default
pipeline gets its single level — or writing a `LayoutStrategy` that calls
`ChunkedLayout::new` with assembled children. Custom strategies are an intended
extension point, documented as such (`strategy.rs:23-29`), so this is supported
work rather than a fight with the grain. But it is *work*, and the design counted
it as free composition of stock parts.

**Consequence:** the stock pipeline's output is two levels deep in the row axis —
`Zoned{ data: Chunked[Flat…], zones: Flat }` — flat, not hierarchical. Every
claim about reading whole subtrees as coalesced sequential IO describes a tree
that no current writer emits.

### Fixed-stride zones cannot be Morton cells

The README states that "Morton order splits at prefix boundaries, so a chunk *is*
exactly one octree cell and its coordinate min/max statistics are that cell's
true extent." A Morton cell's population is density-dependent and therefore
variable; a zone map carries one stride for the whole layout. The claim is not
expressible in `zoned` as it stands. Two shapes are:

| | mechanism | cost |
| --- | --- | --- |
| **Ordering-only** | sort `(level, morton)`, hand the result to the *stock* writer; fixed-stride zones land wherever they land | zero new code; zone bboxes are near-tight by Morton locality, and a zone straddling two cells gets the union of both |
| **Cell-aligned** | custom strategy, variable-length chunks on prefix boundaries, one zone map per cell to get per-cell stats | loses stock repartitioning and byte-size coalescing; metadata per cell instead of one stats array per column |

The ordering-only shape is the surprise. It needs no format work, no custom
strategy and no upstream change — only that the rows arrive sorted — and it
captures whatever fraction of the win comes from spatial locality alone.

## Consequences

1. **The blocking question clears.** Nesting is real and tested; the prototype is
   no longer blocked on an unverified API premise. Landmine 3 in the handoff is
   discharged.
2. **`zoned`, not `chunked`, is the load-bearing layout.** Pruning statistics live
   in zone maps. Design discussion that reasoned about chunk statistics was
   reasoning about the wrong node.
3. **The benchmark needs a new arm.** Arm B currently conflates two mechanisms —
   the `(level, morton)` ordering and prefix-aligned boundaries — and the audit
   shows the first is nearly free while the second is the expensive one. An
   ordering-only arm, stock writer, is required to isolate them, or the benchmark
   cannot say which mechanism earned the result. This is the same error the
   upstream arm was introduced to prevent, one layer down.
4. **No format extension is still true, and is now better supported.** Min/max
   zone stats on plain `f64` columns need nothing new, and `GeometryAabb` shows
   the registry path for a spatial statistic. What remains for standardisation is
   still only the metadata key declaring the Morton column and its parameters.
5. **A viewport query remains ordinary SQL.** `level <= k AND x BETWEEN …`
   falsifies against default min/max zone aggregates with no custom reader,
   independent of which of the two shapes above is chosen.

## Addendum: struct pushdown works, extension-wrapped struct pushdown does not

Prompted by the requirement that this work compose with `vortex-geo` rather than
run parallel to it, and by the challenge that Vortex pushes down on struct columns.

**It does.** `TableStrategy` dispatches a struct-typed stream to `StructStrategy`,
which writes one layout child per field — upstream's snapshot test shows
`vortex.struct, children: 2` over `a: vortex.flat, segment: 0` and
`b: vortex.flat, segment: 1` (`layouts/table.rs:388-405`). On read,
`StructReader::projection_evaluation` partitions the expression per field and
evaluates each against its own field reader
(`layouts/struct_/reader.rs:325-356`). Projecting one field of a struct reads
only that field's segments.

**An extension column does not get that treatment.** The dispatch is gated on
`DType::is_struct()`, defined as `matches!(self, Struct(_, _))`
(`vortex-array/src/dtype/dtype_impl.rs:266-268`). `DType::Extension` is a
separate variant, so a `vortex.geo.point` column — whose *storage* is
`Struct<x, y[, z][, m]>` but whose *dtype* is `Extension` — falls through to the
leaf strategy and is written as one column.

Two independent corroborations:

- `layouts/zoned/schema.rs:110-111` and `:177` must special-case extension columns
  by resolving statistics through `ext.storage_dtype()`. That special case exists
  because the zoned layer sees one extension column, not shredded fields.
- `vortex-array` ships a `vortex.ext.storage` scalar function, "extract the storage
  values from an extension array" (`scalar_fn/fns/ext_storage.rs:24-33`). Per-axis
  access is therefore *expressible* — `get_item(ext_storage(position), "z")` — but
  expressibility is not IO projection: the bytes still arrive from the single leaf
  column's segments.

**Consequence, and an upstream opportunity.** Composing on `vortex-geo`'s `Point`
costs per-axis IO projection: reading `z` reads `x` and `y` too. It does not
obviously cost per-axis *compression*, because the compressor still sees the
storage struct and can encode each field separately — that is inferred from the
compressor sitting below the leaf strategy, and is **not verified**.

The fix is small and belongs upstream rather than here: make the dispatcher
descend through an extension type whose storage is a struct, so geometry columns
shred like any other struct. That benefits every `vortex-geo` user, not only this
profile, and it is a better-shaped contribution than reimplementing separated
coordinates locally. Sizing it is a benchmark question — measure a `Point` column
against three bare `f64` columns on a projection-heavy query and the difference is
the patch's value.

## What composing on `vortex-geo` supplies

Confirmed present in 0.83.0, and therefore not to be reinvented:

| | |
| --- | --- |
| Separated coordinates | `Struct<x, y[, z][, m]>` of non-nullable `f64`, GeoArrow field order (`extension/coordinate.rs`) |
| CRS | carried as `GeoMetadata { crs }` on the extension type, round-tripping to GeoArrow `Metadata`/`Crs` (`extension/mod.rs:291-337`) |
| Per-zone bounding box | `GeometryAabb`, "self-declares as a per-chunk zone stat for geometry columns" (`lib.rs:74-76`) |
| Spatial pruning | `GeoIntersectsPrune`, `GeoDistancePrune` registered as stats rewrites (`lib.rs:78-80`) |
| Arrow interop | importer and exporter registered per geometry type |

The declaration in `[[RFC-0001:C-DECLARE]]` therefore carries no CRS field: restating
it would create two sources of truth for the same fact.

## Not audited

`dict`, `buffered`, `collect`, `compressed`, `row_idx`, `file_stats`,
`partitioned` and `list` were read only far enough to place them in the default
pipeline. `file_stats` holds file-level rather than zone-level aggregates; it is
no longer needed for the declared-metadata question, which the postscript
metadata segments answer, but it may still be the cheaper home for the per-level
summary and has not been examined.
