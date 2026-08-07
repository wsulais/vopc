<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Finding: the readers already stream; the harness and the sort do not

**Date:** 2026-08-06
**Question:** can the three large COPC blocks be measured, and is there a streaming
LAZ/COPC reader in Rust?
**Method:** source inspection of `las` 0.10.0, `copc-rs` 0.5.0 and
`360-geo/copc-converter` (git `main`, 9,570 lines); machine and file measurement.

## Yes, both readers stream

| crate | API | what it does |
| --- | --- | --- |
| `las` 0.10 | `Reader::read_points(n) -> PointData`, `fill_points(n, &mut PointData)`, `seek(pos)` | chunked decode into a reusable buffer; `fill_points` reuses the target's allocations |
| `copc-rs` 0.5 | `CopcReader::points(LodSelection, BoundsSelection) -> PointIter` | lazy per node — seeks to each selected node's offset and decompresses one point at a time (`copc-rs-0.5.0/src/reader.rs:363-420`) |

Neither reader is the constraint. `PointIter` in particular only touches nodes the bounds
and level selection admit, which is why a bounded extraction from a 13.7 GB file is cheap.

## What the constraint actually is

**One:** `Columns::from_las` calls `read_all()` and materialises every column, ~55 B/point.

| file | size | points | `Columns` at 55 B/pt |
| --- | --- | --- | --- |
| `block1.copc.laz` | 6.74 GB | ~1.13 G | ~62 GB |
| `block2.copc.laz` | 11.22 GB | — | — |
| `block3.copc.laz` | 13.76 GB | 2.71 G | ~149 GB |

Against 30 GB of RAM (≈10 GB available), 28 GB of free swap and 172 GB free on `/tank`.
So the flat arms — LAZ, Parquet, unordered Vortex — are blocked only by this: all three
writers accept a stream of chunks, so chunked ingest lifts the ceiling to disk.

**Two, and harder:** VOPC's file order is global. Rows go level-major, and within a level
in Morton order, so a writer must emit row 0 before it can know which row that is. A
comparison sort over 1.13 G rows needs the keys resident — 8 B of Morton plus 4 B of index
is 13.6 GB for block1 alone, already over budget — and level assignment (`LevelAssignment::build`)
needs occupancy over the whole dataset before it can assign any row a level.

## `copc-converter` solves exactly this, and its shape transfers

`360-geo/copc-converter` converts LAS/LAZ to COPC out of core under a memory budget. Its
pipeline (`src/chunking.rs`, `src/node_store.rs`, `src/octree.rs`):

1. **Count pass.** Stream every point, accumulating a dense grid histogram
   (`Box<[AtomicU32]>` at a grid size chosen from the budget, `select_grid_size`) plus the
   actual bounds. Memory is bounded by the grid, not by the data.
2. **Plan.** Partition the grid into chunks, each sized so its points fit
   (`compute_chunk_target`, `PER_POINT_OVERHEAD_BYTES = 170`, `SAFETY_FACTOR = 0.6`,
   `MIN_CHUNK_POINTS = 1_000_000`). Dense cells split further, capped at `SPLIT_LEVEL_CAP = 6`.
3. **Build pass.** Process one chunk at a time — a chunk is a spatially contiguous subtree,
   so it builds independently in RAM — spilling each node to a `NodeStore`
   (`FileNodeStore`, one file per node, or `PackedNodeStore` for filesystems with tight
   inode budgets; optional LZ4 on the temp records).
4. **Merge.** Read node data back in output order and write the final file.

**Why this maps onto VOPC.** Morton order is spatially local, so a grid cell is a
contiguous Morton range. Partition by Morton prefix, sort *within* each partition, and
concatenate: the result is globally sorted with no global sort — a distribution sort, which
is precisely what step 2 above is. Level-major output then falls out of spilling per
`(level, chunk)` and concatenating in `(level, chunk)` order, since chunks are already in
Morton order.

The one genuinely global step, level assignment, is served by the count pass: occupancy per
cell is exactly what step 1 accumulates.

`copc_converter` is on crates.io as a library, but its API is COPC-shaped. What transfers
is the architecture and the constants, not the types.

## Recommended order of work

1. **Chunked ingest** (`Columns::stream_las` yielding batches). Unblocks LAZ, Parquet and
   unordered Vortex at full scale — encode time and file size on 1.13 G points, which is a
   real result on its own and needs no sorting.
2. **Bounded extraction** for replication now. **Done** —
   `crates/vopc-bench/src/bin/extract.rs` streams a centred square through `PointIter`.
   The "no points in the selected window" symptom was not a bounds bug: copc-rs 0.5.0
   cannot read a multi-page hierarchy at all, so every query on every one of these files
   returned nothing. See `docs/upstream/copc-rs-hierarchy-paging.md`; patched in
   `vendor/copc-rs`. Results in `EVIDENCE.txt` run 19.
3. **Out-of-core VOPC** on the pattern above. This is the substantial piece and the only
   one that makes a full-scale VOPC-versus-COPC comparison possible.

Steps 1 and 2 are independent of step 3 and each other.
