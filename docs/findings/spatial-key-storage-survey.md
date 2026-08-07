<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Finding: no level-of-detail format stores a per-point spatial key

**Date:** 2026-08-06
**Method:** source inspection of `copc-rs` 0.5.0's hierarchy types; specification reading
for EPT, Potree, 3D Tiles 1.1 and GeoParquet; measurement from
`prototypes/PROTOTYPE-vopc-vs-copc/EVIDENCE.txt` runs 9–11.
**Why it exists:** `[[RFC-0001:C-COLUMNS]]` 5 requires a Morton key on every row.
Measurement put that at 2.97 B/point on the benchmark tile and, extrapolated to a real
scan's key width, 4.35 B/point or worse — 15% of a conforming file, read by no query in
the set. Before relaxing the obligation it is worth asking what everyone else does.

## What everyone else does

| Format | Where the spatial key lives | Per-point cost |
| --- | --- | --- |
| **COPC** | Hierarchy VLR: one `Entry` per octree node, holding `VoxelKey { level, x, y, z }` plus offset, byte size and point count | none |
| **EPT** | JSON hierarchy, one entry per node keyed `z-x-y-d`; one file per node | none |
| **Potree** | Octree directory, node path encoded in the filename | none |
| **3D Tiles 1.1** | Implicit tiling: subtree availability bitstreams, one bit per tile | none |
| **LAStools `.lax`** | Sidecar index mapping cell to point ranges | none |
| **GeoParquet 1.1** | Per-row-group statistics and an optional `bbox` covering column; no curve key in the specification | none (bbox is per row group) |

Confirmed from source for COPC (`copc-rs-0.5.0/src/copc.rs:74-172`):

```rust
pub struct Entry {
    pub key: VoxelKey,     // { level, x, y, z }
    pub offset: u64,
    pub byte_size: i32,
    pub point_count: i32,
}
```

**The pattern is universal: the spatial key belongs to the addressable unit — node,
tile, row group — and never to the point.** A node's key is written once and amortised
over every point inside it. `block3.copc.laz` carries 2,714,867,981 points and a root
hierarchy page of 1,134 entries; even at tens of thousands of nodes the key costs on the
order of 10⁻³ bytes per point, against the 2.97–4.35 this specification currently
mandates. That is three to four orders of magnitude.

## What VOPC has instead of a node

This design has no stored tree — that is its point. The unit an ordered Vortex file
addresses is the **zone**, and a zone already carries a per-zone bounding box, because
`vortex-geo` registers `GeometryAabb` as a zone statistic for geometry columns
(`vortex-geo-0.83.0/src/lib.rs:74-76`).

So the equivalent of COPC's per-node `VoxelKey` **already exists and costs nothing
extra**. Requiring a Morton value on every row is the analogue of COPC writing its
`VoxelKey` into every point record, which no implementation does.

## Why the cost grows with the dataset

Measured on the 5.6 M-point tile, varying only the key width
(`EVIDENCE.txt` run 11):

| bits/axis | total bits | key-space occupancy | morton column | B/point |
| --- | --- | --- | --- | --- |
| 6 | 18 | 2.15 × 10¹ | 1,531,356 | 0.27 |
| 8 | 24 | 3.35 × 10⁻¹ | 7,307,356 | 1.30 |
| 10 | 30 | 5.24 × 10⁻³ | 16,715,068 | 2.97 |
| 14 | 42 | 1.28 × 10⁻⁶ | 19,824,352 | 3.52 |
| 16 | 48 | 2.00 × 10⁻⁸ | 24,498,632 | 4.35 |

Cost tracks sparsity: a key the data saturates gives deltas of zero or one and
compresses; a sparse key gives large, near-random deltas and does not.

The consequence is the wrong way round for this domain. A bigger, finer survey wants a
*wider* key — `source.las` is 1.13 G points at 0.1 mm quantisation over 295 m, which
needs roughly 64 bits to address at its own resolution — and a wider key is sparser, so
it compresses worse. **The obligation gets more expensive exactly where the data gets
more valuable.** At 64 bits the key column alone would run to several gigabytes on a
single block.

## Consequence

The premise behind `C-COLUMNS` 5 is sound in general — a derived column carries no zone
statistics and so cannot be pruned on. It does not hold here, for two reasons the
measurement makes plain: nothing in the query set prunes on Morton, and the statistic
the pruning actually uses is the position column's bounding box, which exists whether or
not a Morton column does.

The one capability with no substitute is verifying that the **declared curve** is the
curve the writer used. `C-COLUMNS` 5's correspondence check is the only thing tying
declared axis ranges and bit allocation to the data. That argues for making the column's
precision *declared and optional* rather than for deleting it outright: a file states how
many bits of cell identity it carries, a reader verifies exactly that much, and a writer
that wants none pays nothing.

A truncated cell id is the middle the survey suggests and the measurement supports — at
18 bits it costs 0.27 B/point, keeps the cell identity `C-ALIGN` and client-side cell
addressing need, and is what every other format stores anyway, merely per node rather
than per point.
