<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# PROTOTYPE: VOPC vs COPC

**Status:** not started — scaffold only. Unblocked: the layout audit closed the
three questions that were gating a start.
**Question it must answer:** how much of any win over COPC comes from being
columnar at all, how much from Vortex, and how much from the `(level, morton)`
ordering — and whether Morton-prefix boundary alignment adds anything on top.

This is a throwaway. It exists to produce `EVIDENCE.txt`, not to become the
implementation.

## Comparison

Five formats, and within the last one a small number of variants. Each row exists
to isolate exactly one mechanism from the row above it.

| Arm | Format | Isolates |
| --- | --- | --- |
| **0 — LAZ** | LAS 1.4 point format 7, as delivered | The incumbent. What the data actually arrives as |
| **1 — COPC** | COPC, built from the tile with PDAL (`devenv.nix`; 2.10.2 in this environment) | Cloud-optimised *point cloud*: the thing VOPC claims to reconstruct |
| **2 — Parquet** | Parquet, separated `x`/`y`/`z` columns + attributes | Columnar-ness alone, on the incumbent columnar format |
| **3 — Vortex** | Vortex + `vortex-geo` 0.83, points in file order, default chunking | Vortex's encoding, over and above generic columnar. What you get today with no new work |
| **4a — ordering only** | Arm 3 + `(level, morton)` ordering, handed to the **unmodified** stock writer | The ordering, and nothing else |
| **4b — cell-aligned** | Arm 4a + Morton-prefix-aligned partitions via a custom `LayoutStrategy` | Boundary alignment |
| **4c — cube-rooted** | Arm 4a with every axis forced to the same world extent | The cube constraint COPC carries, at ~50:1 aspect ratio |

Arm 2 is the arm that keeps the headline claim honest. Without it, any win over
LAZ or COPC could be credited to Vortex when it is really just "columnar beats a
record-oriented format" — and most of the column-projection margin will be exactly
that. Arm 2 minus arm 0 is the columnar win; arm 3 minus arm 2 is Vortex's win;
arm 4a minus arm 3 is ours.

**Arm 2 uses separated `x`/`y`/`z` columns, not WKB.** Benchmarking WKB here would
repeat the mistake the `vortex-geo` audit already caught once: it measures a straw
man that no serious geospatial Parquet writer would produce. GeoParquet is
therefore relevant to this project as the *metadata-convention precedent* for
`[[RFC-0001:C-DECLARE]]` — a reserved key carrying a JSON payload — rather than as
a separate performance arm. If a GeoParquet arm is added later it should use the
1.1 native GeoArrow encodings, for the same reason.

Arms 4a and 4b are split on the strength of
`docs/findings/vortex-layout-0.83-audit.md`. The original single arm bundled the
ordering with prefix-aligned boundaries, and the audit showed those are not one
mechanism: the ordering is free with the stock writer, while alignment requires a
custom write path that forgoes byte-size coalescing. **If 4b does not beat 4a, the
optional conformance level in `[[RFC-0001:C-ALIGN]]` has no reason to be
exercised** — a legitimate and useful result.

Arm 4c branches from 4a rather than 4b, so the cube constraint is measured against
the cheap baseline rather than compounded with alignment.

**4c was respecified after measurement.** It originally used a per-axis *bit
allocation* to express anisotropy, on the assumption that giving a thin axis fewer
bits was the mechanism the dataset finding predicted. It is not. At fidelity
matched to COPC, `fitted 15/15/6` needs depth 12 for worse selectivity than
`fitted 12/12/12` at depth 9 — starving an axis means later levels split fewer
axes, so more levels are needed to reach a given cell size.

The mechanism that *does* hold is per-axis **ranges**: a curve fitted to the
data's bounding box reaches COPC's selectivity one level shallower and at 4x less
node capacity than a cube-rooted one. But arm 4a already fits its axes to the data,
so 4a-vs-4c would have compared nothing. 4c is therefore now the **cube-rooted
control** — every axis forced to the same world extent, which is the constraint
COPC is actually required to carry and the thing
`docs/findings/dataset-block003.md` measured when it found the data filling 1.8% of
its cube's Z extent.

### Side measurement: position representation

`[[RFC-0001:C-COLUMNS]]` 3 requires position to be stored in `vortex-geo`'s
geometry extension type, which buys the `GeometryAabb` zone statistic, the spatial
prune rules and the CRS convention — at the cost of per-axis IO projection, because
the layout dispatcher does not currently shred an extension-typed column into its
storage struct's fields.

Measure arm 4a twice, once with a `vortex.geo.point` column and once with three
bare `f64` columns, on a single-axis projection query. **The difference is the
value of an upstream patch**, not of a design choice: teaching the dispatcher to
descend through extension storage would give every `vortex-geo` user per-axis
projection. Sizing it is the cheapest way to justify proposing it.

Arm 3 matters as much as the COPC baseline: it isolates *our* contribution from
what upstream already provides, and prevents crediting Vortex's ALP compression to
VOPC's ordering. Arm 4a does the same job one layer down, isolating the ordering
from the boundary policy.

## Queries

Three dimensions, because a format can win on one and lose on another, and reporting a
single number would hide which.

### Encode

Source tile to each arm's format. Arm 0 is the identity. For arms 4a-4c this is where
global level assignment shows up — a counting pass plus an external sort — which is the
cost ADR-0003 accepts without quantifying. This benchmark is what quantifies it.

### Decode

Full scan, every point, every field. The upper bound, and the number every pushdown case
should beat by more than noise if pruning is working at all. Reported separately from IO
via the callgrind harness, so that "LAZ is slow to arithmetic-decode" cannot be reported
as "the layout is better".

### Pushdown

Five predicate shapes, chosen to separate mechanisms rather than to flatter:

| Case | Predicate | What it isolates |
| --- | --- | --- |
| `window_lod` | `level <= k` and an XY box | The viewport case; COPC's home ground |
| `height_band_z` | `z BETWEEN 0.5 AND 1.5` | **One axis of the position column.** An arm that cannot project a single axis reads `x` and `y` to answer it |
| `height_above_ground` | `HeightAboveGround BETWEEN 0.5 AND 1.5` | The same predicate against an ordinary attribute column |
| `classification_ground` | `classification = 2` | Low cardinality, spatially clustered — where unpacking LAS's bit fields should pay most |
| `verticality` | `Verticality > 0.9` | Sparse, scattered result; predicate pushdown and `take` |

The middle two are deliberately the same predicate over the same value range, differing
only in which column carries it. **Their difference is the cost of not being able to
project a single axis of a geometry column** — which is exactly the quantity
`docs/upstream/extension-struct-shredding.md` needs to justify the patch it proposes.
Running them as a pair is what turns that proposal from an assertion into a measurement.

### Projection-only aggregate

Histogram by `tree_id`: 4 bytes per point columnar against the 56 that LAZ must
arithmetic-decode. Expected to be the largest margin, and the reason the Extra Bytes
vocabulary in `[[RFC-0002:C-EXTRABYTES]]` is worth specifying.

### Size on disk

Per arm, and per column for the Vortex arms. Includes the coordinate-cost measurement
that decides whether `f64` positions are affordable — see "Remaining risk".

## Data

- Tile: `/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz`
  — 5,627,177 points, 83 MB, LAS 1.4 format 7 + 20 B Extra Bytes
- Scale test, later: `/tank/pointcloud/block3.copc.laz` — 2,714,867,981 points, ~13.8 GB

Read via the `las` crate (v0.10.0, LAZ support) and `copc-rs` (v0.5.0) for the
COPC baseline. Neither is a dependency of anything shipped.

## Open questions — resolved, nothing blocks a start

All three were answered by source audit on 2026-08-05; see
`docs/findings/vortex-layout-0.83-audit.md` for the evidence.

1. **Does `chunked` nest arbitrarily?** Yes, and upstream tests it directly
   (`chunked/reader.rs::test_nested_chunked_layout_splits`). But the *writer*
   does not compose to depth: `ChunkedLayoutStrategy` collapses to its single
   child, so stacking it yields one flat level. Depth needs a custom
   `LayoutStrategy` — which is arm 4b's actual work item.
2. **Can chunk boundaries be controlled?** By the caller, yes: one chunk per
   input stream array. The stock pipeline then overrides it twice, repartitioning
   to a fixed row multiple and again to a ~1 MB byte target. Arm B0 accepts
   this; arm 4b is precisely the writer that does not.
3. **Are `x`/`y`/`z` statistics reachable without a new statistic?** Yes. Min and
   max are default zone aggregates for any numeric column, so a `BETWEEN`
   predicate falsifies against them directly. `GeometryAabb` reaches the same
   mechanism through the aggregate registry.

## Remaining risk

Arm 4b is the only arm requiring code that does not exist yet. If it proves
expensive to build, arms 0-3, 4a and 4c still constitute a complete and
publishable comparison — 4b's absence would leave the alignment question
open rather than the benchmark incomplete.

## Honesty constraints

- Report LAZ decode cost separately from IO. A win that is really "LAZ is slow to
  decompress" is a true result but a different claim than "the layout is better".
- Cold and warm cache separately, and say which. `/tank` is a ZFS pool with ARC;
  a warm-cache number measures the layout, a cold one measures the format.
- Single-threaded first. Vortex parallelises and LASzip largely does not;
  conflating the two would flatter VOPC for the wrong reason.
- **Compare like for like on size.** `[[RFC-0002:C-ROUNDTRIP]]` makes VOPC
  lossless against its LAS source, so query 5 is a fair comparison only because
  both files carry the same information. If any arm is built with fields dropped,
  say so next to the number — a size win that comes from storing less is a
  different claim from one that comes from storing better.
- **Report raw and compressed position separately.** Coordinates are `f64` per
  `[[RFC-0001:C-COLUMNS]]` 3, which is 24 B/point against LAS's packed 12 B.
  Whether ALP recovers that 2x is an open question and the single number most
  likely to decide whether a future revision specifies integer coordinates.
- The anisotropy advantage in `dataset-block003.md` is *derived from header
  geometry, not measured*. It predicts fewer hierarchy fetches per window query
  and nothing else. Do not let it into a claim until arm 4c measures it.
