<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: hierarchical layout pages

**Target:** `vortex-layout`, `vortex-file`
**Observed in:** 0.83.0
**State:** implemented in `vendor/vortex-layout` and `vendor/vortex-file`; 320 tests pass,
including 10 new ones. **Ported to upstream `develop` and committed** on branch
`feat/hierarchical-layout-pages` in a separate checkout, where 391 tests pass with `cargo fmt` and
`cargo clippy` clean; PR description drafted, not yet pushed. Proven on the real artifact: the
15.8 GB file 0.83.0 writes and then refuses to open, opens in 54 ms when paged, rows identical.
**One thing to finish first** — an unattributed scan-time change, in "What is not settled".

Companion to [vortex-layout-table-limit.md](vortex-layout-table-limit.md), which asks only that
the *writer stop being silent*. This is the deeper fix that makes the limit stop binding.

## The claim

A Vortex layout is a single recursive flatbuffer, parsed whole before any data is read, and
verified against a table limit that defaults to 1,000,000. Every chunk of every column spends
one table. Past a certain size the writer therefore emits a file **its own reader rejects** —
the write reports success and the failure appears only at open.

A *paged* layout breaks the recursion. It reports no inline children and instead holds one
segment containing its subtree as a nested `Layout` flatbuffer, fetched on descent. Each page
is verified in its own right, so the table limit — and the depth limit — apply per page rather
than per file. The ceiling stops being a function of file size.

COPC, on identical data, has *more* hierarchy nodes and does not care, because its hierarchy is
a tree of pages fetched during descent. This is that, for Vortex.

## The control: what 0.83.0 does today

A real file, 2,714,867,981 points, 15.8 GB, written successfully by 0.83.0 at its default
49,152-row blocks:

```
$ layout_info 4a-hilbert-pco.vortex
Error: opening 4a-hilbert-pco.vortex
Caused by:
    0: Flat buffers error: Too many tables.
```

With the limit raised past the default, the same file opens and shows why:

```
$ VORTEX_MAX_LAYOUT_TABLES=1300000 layout_info 4a-hilbert-pco.vortex
  rows            2714867981
  segments        1215194
  footer bytes    53473504
  inline nodes by encoding:
      1215194  vortex.flat
           23  vortex.zoned
           22  vortex.chunked
            6  vortex.struct
            1  vortex.dict
  inline nodes    1215246
```

**1,215,246 tables against a 1,000,000 limit**, and a 53.5 MB footer. 55,234 blocks × 22 leaf
columns. The ceiling scales with column count and block count, not with point count — a wider
schema hits it sooner.

## The measurement

65,536 rows × 13 `i32` columns at 64-row blocks: 1,024 blocks per column, 13,312 chunks. Every
arm is verified to read back all rows and to select the same rows under a filter. `root tables`
and `max/page` are the smallest flatbuffer table budget each message verifies under, found by
bisection. Best of three after a warm-up; order-independent, checked by reversing the sweep.

| page_size | root tables | max/page | layout kB | file kB | segments | batches | scan ms | filter ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| inline | 13,352 | – | 366.4 | 2246.0 | 13,325 | 1024 | 35.6 | 9.7 |
| 8 | 1,704 | 9 | 125.9 | 2499.6 | 14,989 | 1024 | 45.5 | 5.8 |
| 32 | 456 | 33 | 33.3 | 2309.4 | 13,741 | 1024 | 44.7 | 5.2 |
| 128 | 144 | 129 | 10.1 | 2261.9 | 13,429 | 1024 | 45.1 | 5.5 |
| 1024 | 53 | 1025 | 3.4 | 2248.1 | 13,338 | 1024 | 44.1 | 5.9 |

Reproduce with
`cargo test --release -p vortex-file --lib measure_paging -- --ignored --nocapture`.

### The file that could not be opened

All 2,714,867,981 points, rewritten with `page_size = 1024` at the artifact's own 49,152-row block
geometry. 681 s, peak 21.8 GB RSS. Verified row-identical to the original through Arrow at three
ranges including the final rows. The open below has no `VORTEX_MAX_LAYOUT_TABLES` set.

| | inline (the original artifact) | paged @ 1024 |
| --- | --- | --- |
| inline layout nodes | 1,215,246 | **1,264** (1,188 pages) |
| **open at the default limit** | **`Flat buffers error: Too many tables.`** | **opens, 54.0 ms** |
| footer bytes | 53,473,504 | 19,558,192 |
| segments | 1,215,194 | 1,216,382 (+0.1%) |
| file bytes | 15,801,529,440 | 15,801,714,832 (**+0.001%**) |

**961× fewer layout nodes, and the ceiling is gone.** 1,188 pages is exactly
`ceil(55,234 / 1024) × 22` as predicted. The footer floor is the segment map — 1,216,382 specs is
19.5 MB of the 19.6 MB remaining — so the layout's own contribution went from ~34 MB to
approximately nothing.

Artifacts: `/tank/temp/vopc-paging/full-paged1024.vortex`, built by
`crates/vopc-bench/src/bin/repage.rs` and inspected with `layout_info` and `vortex_diff_rows`.

### The same thing, cheap enough to re-run

The decisive experiment. 100,000,000 points of the corpus at 2,048-row blocks puts the *inline*
layout past the 1,000,000 default, so the control reproduces the original failure on a file small
enough to build in under a minute. Same data, same block size, same encodings; only the layout
differs. The writes need the limit raised to *read* the 2.71 G-point source; the opens below have
no override set at all, which matters because the verifier options are a `LazyLock` read once per
process.

| | inline (control) | paged @ 1024 |
| --- | --- | --- |
| inline layout nodes | 1,074,314 | **1,132** (1,056 pages) |
| **open at the default limit** | **`Flat buffers error: Too many tables.`** | **opens, 39.6 ms** |
| open with the limit raised | 108.0 ms | – |
| footer bytes | 47,272,496 | 17,291,136 |
| segments | 1,074,262 | 1,075,318 (+0.1%) |
| file bytes | 949,109,648 | 949,274,448 (+0.02%) |
| write wall clock | 49.3 s | 48.9 s |

The two open times are single measurements of `layout_info`'s `open_path`, unlike the sweep above,
and they are wall clock for the whole open — I/O, parse and verification together, against footers
that differ by 2.7×. Neither is a measurement of verification cost on its own.

**That is the whole proposal in one table.** A file 0.83.0 writes and then cannot read becomes one
it can read, at +0.02% size and no write-time cost.

Both files were then compared row by row through Arrow over three ranges, including one straddling
the page boundary at row 2,097,152:

```
IDENTICAL  20000 rows from 2090000 across 10 columns, 11 batches
IDENTICAL  16384 rows from 50000000 across 10 columns, 9 batches
IDENTICAL  10000 rows from 99990000 across 10 columns, 6 batches
```

The equal batch counts independently re-confirm that splits are unchanged at this scale. The
`position` column is excluded from that comparison — this profile's `io.geovortex.point.scaled`
extension has no Arrow plugin, so it cannot be compared through Arrow at all. It is covered
instead by `paged_chunks_round_trip_through_a_file`, which compares every column natively.

### Layout cost at default block size

The first 100,000,000 points of the corpus above, rewritten at Vortex's default 8,192-row block
so the geometry is a default-configured writer's rather than this profile's. 12,208 blocks × 22
leaf columns. Same data, same encodings, same block size in both arms; only the layout differs.

| | inline | paged @ 1024 |
| --- | --- | --- |
| inline layout nodes | 268,652 | **340** (264 pages) |
| footer bytes | 11,823,456 | **4,327,680** |
| segments | 268,600 | 268,864 (+0.1%) |
| **open time** | 22.9 ms | **7.9 ms** |
| file size | 2,948 MB | 2,949 MB |

The footer floor is the segment map — 268,864 specs is 4.3 MB of the 4.33 MB remaining — so the
layout's own contribution went from ~7.5 MB to approximately nothing. **Opening is 2.9× faster**,
which unlike the filter result below is straightforwardly attributable: there is less flatbuffer
to verify and fewer nodes to build.

Reading the table:

- **`root tables` falls by up to 252×**, and `max/page` is exactly `page_size + 1` at every
  setting. The bound is exact and predictable: `root ≈ chunks/page_size + 3×columns`.
- **`batches` is 1024 in every arm, including inline.** Paging does not coarsen the scan's batch
  boundaries — see "Planning without reading the page".
- **The layout shrinks 108×** at page_size 1024, and the file grows **0.09%**.
- Full scans cost ~20% more wall clock. Selective filters cost ~45% *less*, which is not yet
  attributed — see "What is not settled".

### Where paging stops being optional

Three ceilings are easy to conflate, and only one of them produces the `Too many tables` error:

1. **The verifier's table budget.** A policy knob over how the Rust flatbuffers binding achieves
   safety: accessors read unchecked, so the whole buffer is verified up front, and `max_tables`
   bounds that walk. Removable without touching the format — by checked accessors, a different
   binding generator, or verifying a layout table's children only on descent. That would open
   every file already written, including this one, with no rewrite and no opt-in. Paging does
   neither of those things.
2. **One flatbuffer per layout.** `layout.fbs` declares `root_type Layout` and the Postscript
   points at its own segment. FlatBuffers offsets are 32-bit, so a single buffer tops out around
   2 GiB — which is what `max_apparent_size: 1 << 31` in `LAYOUT_VERIFIER` expresses. Unlike (1)
   this is the wire format, not a policy, and lazy validation does not move it. Splitting the
   layout across buffers is the only thing that does. **This is the case where paging is necessary
   rather than preferable.**
3. **One flatbuffer per segment map.** `[SegmentSpec]` on the `Footer` table is a *struct* vector,
   so it costs no tables and never trips (1) — but it is 16 bytes per segment in one buffer, and
   paging leaves it 1:1 with segments. It is the footer floor measured twice above: 19.5 MB of the
   paged 19.6 MB at 49,152-row blocks, 4.3 MB of 4.33 MB at 8,192. **Nothing in this proposal
   touches it**, and it reaches the same ~2 GiB ceiling not far behind the layout does.

Where (2) lands, extrapolated at the measured 27.9 bytes per layout node and 16 bytes per segment
spec, 22 leaf columns, leaves dominating:

| | 49,152 rows/block | 8,192 | 2,048 |
| --- | --- | --- | --- |
| 2,715,163,652 rows — Block_3 alone | 1.2M nodes, 34 MB | 7.3M, 203 MB | 29.2M, 814 MB |
| 6,104,995,918 rows — all three blocks | 2.7M, 76 MB | 16.4M, 457 MB | 65.6M, **1.83 GB** |

The corpus is three LAS 1.2 files, PDRF 3, 207.6 GB, 6,104,995,918 points; the row counts are
their headers'. Block size is derived from a byte target with `row_block_size: 8192` as the
multiple, which is why this profile's 4-byte coordinate columns landed at 49,152 while a schema of
8-byte columns stays near the floor — and finer blocks are the direction spatial pruning pushes.

So the artifact this proposal was built on is **not** a case where paging is required: at 34 MB of
layout, removing (1) opens it as written. The requirement appears an order of magnitude out, at a
geometry reachable from defaults, and (3) is waiting behind it either way.

## Planning without reading the page

`LayoutReader::register_splits` is synchronous, so a page cannot fetch its subtree to answer it.
Registering only the page's own end boundary would work but would make every page one scan
batch. Instead the writer promotes the subtree's chunk boundaries to the page.

Stored naively that is one integer per chunk, which then *dominates* the footer: at page_size
128 it was 26 kB of a 35 kB layout. So the uniform case is kept symbolic — a length and a
count — because fixed-size row blocks are exactly what a repartitioner emits:

```rust
pub enum ChunkBoundaries {
    Uniform { len: u64, count: usize, row_count: u64 },
    Explicit(Arc<[u64]>),
}
```

That is what took the layout at page_size 128 from 35.4 kB to 10.1 kB, and at 1024 from 39.2 kB
to 3.4 kB. Non-uniform subtrees fall back to explicit offsets and are still exact.

## The change

Smallest version, and **no flatbuffer schema change**:

1. A new layout encoding, `vortex.paged`, in `vortex-layout/src/layouts/paged/`. Its `segments`
   holds the page; its `metadata` holds the chunk boundaries and the page's encoding dictionary;
   `nchildren()` is 0.
2. `ChunkedLayoutStrategy::with_page_size`, which groups the chunks it collected into pages and
   writes each with `write_page`.
3. `WriteStrategyBuilder::with_page_size`, off by default.

Three properties of 0.83.0 make it fit without touching the schema:

- Layout encodings are an open registry; `Footer.layout_specs` dictionary-encodes ids resolved
  at read time.
- `Layout.metadata` is opaque per encoding.
- `LayoutReader`'s evaluation methods already return futures.

**`LayoutChildren` does not need to become async.** That was the obvious blocker — `child()` is
synchronous and a segment fetch is not — and it dissolves once the page reports no children and
the descent happens in the reader instead.

### The page carries its own encoding dictionary

It has to. The footer's dictionary is built by `FooterSerializer` *while serializing the root
layout* (`footer/serializer.rs:128`), long after the page segments were written, so a page
cannot index into it. `FlatLayout` already stores a `ReadContext` for the array side, so there
is precedent.

This is the one piece that would be worth doing differently upstream: threading one
`LayoutContext` through the writer and into `FooterSerializer` would let pages share the file's
dictionary, and would need `layout_read_ctx` added to `LayoutDeserializeArgs`. It costs ~30
bytes per page today — 8% of the layout at the recommended page sizes, but 60% of it at
page_size 8, which is why the small-page column above looks bad.

## Choosing a page size

Two counts must stay under the verifier's limit: the root's tables, `≈ chunks/page_size`, and a
page's, `= page_size + 1`. Balancing them gives `page_size ≈ sqrt(total chunks)`, but both are
so far under the limit across a wide range that this is rarely the binding constraint. What
actually varies is footer size against how much must be parsed to reach one chunk.

Measured anchors for where the ceiling actually is, both on this corpus: **268,652 inline nodes
opens in 22.9 ms**, and **1,074,314 does not open at all**. The limit is a hard cliff, not a
gradient, so the only question is which side of it a file lands on.

| Situation | Page size | Why |
| --- | --- | --- |
| Under ~250 K chunks | **leave inline** | The limit is not close. Paging adds a segment and an indirection for nothing. |
| Approaching the limit | **1024** | Smallest footer; a page is ~30 kB of flatbuffer, trivial against a 1 MB data segment. |
| Latency-sensitive point lookups | **128** | A page is ~4 kB, so descending to one chunk parses less. Costs a larger footer. |
| Object storage, cold opens | **1024+** | The footer is one read; pages are separate reads. Fewer, larger pages means fewer round trips per query. |
| Don't | **< 32** | Per-page dictionary overhead dominates and the file grows measurably — 12% at page_size 8. |

**This profile** (`[[RFC-0002:C-SCALE]]`): 55,234 blocks × 22 leaf columns = 1,215,194 chunks.

| page_size | root tables | max/page |
| --- | --- | --- |
| 128 | ~9,600 | 129 |
| **1024** | **~1,240** | **1,025** |
| 4096 | ~360 | 4,097 |

**1024.** Both counts land three orders of magnitude under the default, the footer is smallest,
and at 49,152 rows per block the boundaries are uniform so they cost two integers per page. With
this the ceiling `C-SCALE` works around stops binding, and the clause can be revisited.

Confirmed at 2,048-row blocks rather than 49,152, where the same arithmetic predicted 1,056 pages
and produced exactly 1,056.

## Deliberately left out

- **Paging any layout other than chunked.** `write_page` is generic, but only
  `ChunkedLayoutStrategy` calls it. Struct layouts with thousands of columns would want it too.
- **Automatic page sizing.** A writer could page only once a chunked layout exceeds a threshold,
  rather than always. That is probably what upstream wants; it needs a policy discussion.
- **Sharing one dictionary across pages.** Above.
- **Promoting summary statistics to the page boundary.** Pruning across a page boundary still
  fetches the page. COPC puts point counts in hierarchy entries and derives bounds from the
  octree key; the Vortex equivalent would be zone-map summaries on the paged node, which would
  let a page be pruned without reading it at all. This is the largest piece of remaining value.

## What is not settled

- **The selective-filter speedup is unattributed.** Paging makes the filter in the table above
  ~1.8× faster. The obvious explanation — that `ChunkedReader::register_splits` builds a reader
  per chunk (`chunked/reader.rs:192`) where a page answers from metadata — was tested with
  `SplitBy::RowCount`, which bypasses `register_splits` entirely. The gap did not move, so that
  explanation is **wrong**. Until it is instrumented this should be reported as an observation,
  not a benefit.
- **Write-path memory is high but bounded, and paging is not the cause.** The full 15.8 GB rewrite
  peaked at 21.8 GB RSS and completed in 681 s; an earlier attempt was killed prematurely when the
  growth looked unbounded, but it plateaus and releases rather than climbing. A/B'd on an identical
  100,000,000-row prefix, paging costs **+5%**: 1,565 MB peak inline against 1,642 MB paged, 5.2 s
  against 5.3 s. So the growth is pre-existing in the write path and orthogonal to this proposal —
  but it is why the numbers above stop at prefixes of the corpus rather than all 2.71 G points.
  Paging does not *help* either: `ChunkedLayoutStrategy` collects every chunk layout before it
  pages any of them, so peak retained layout memory is unchanged. Paging lazily, as chunks
  accumulate, would fix that and is the obvious follow-up.
- **Paging is mandatory-to-implement.** A reader without the encoding can inspect the tree via
  the `foreign` layout but cannot scan it: `ForeignLayout::dyn_new_reader` bails
  (`layouts/foreign/mod.rs:176`). COPC 1.0 made the same choice, but it means a paged file is not
  readable by an older Vortex, so this cannot be on by default in a minor release.
- **`display_tree` and `depth_first_traversal` stop at a page.** A debuggability regression that
  wants a `--follow-pages` equivalent.
- **`ChunkedLayoutStrategy` gained a public field**, so struct-literal construction breaks.
- Only measured in memory, via `open_buffer` and `TestSegments`. The read-amplification argument
  for page sizes above assumes object-storage round trips and has not been measured on one.
