<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Finding: benchmark dataset characterisation

**Date:** 2026-08-05
**Method:** `tools/las-header.py`, `tools/las-extra-bytes.py` — direct binary
parse of the LAS 1.4 public header block, VLR chain, and Extra Bytes descriptors.
No LAS tooling was installed at audit time, so nothing here depends on PDAL.

## The files

| | tile | source COPC |
| --- | --- | --- |
| Path | `/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz` | `/tank/pointcloud/block3.copc.laz` → `aams/block3.copc.laz` |
| Size | 83,176,275 B (83 MB) | ~13.8 GB (implied by root hierarchy offset 13,760,887,452) |
| Points | 5,627,177 | 2,714,867,981 |
| LAS version | 1.4, point format 7 | 1.4, point format 7 |
| Record length | 56 B (36 base + 20 Extra Bytes) | 36 B (base only) |
| Scale | 0.01 (cm) | 0.0001 (0.1 mm) |
| Offset | (0, 0, 0) | (352067.942, 3023273.524, 1.068) |
| Extent | X 32.00 m, Y 32.00 m, **Z 1.82 m** | X 539.96 m, Y 571.34 m, **Z 10.47 m** |
| Density | ~5,495 pts/m² | ~8,800 pts/m² |
| Generating software | `laspy 2.7.0` | `LAS_CoPre2.0` (CHCNAV) |

The tile is a derived product: `laspy`-written, cm-quantised, Z running
0.01–1.83 m, which reads as normalised height rather than elevation. The source
COPC is the raw survey.

## Finding 1 — the Extra Bytes are the columnar argument

Five fields, 20 bytes/point, on top of format 7's 36:

| # | name | type | size |
| --- | --- | --- | --- |
| 0 | `tree_id` | `u32` | 4 B |
| 1 | `seed_id` | `u32` | 4 B |
| 2 | `HeightAboveGround` | `f32` | 4 B |
| 3 | `Planarity` | `f32` | 4 B |
| 4 | `Verticality` | `f32` | 4 B |

LAZ has no specialised encoder for Extra Bytes; it falls back to weak per-byte
context coding. Columnar handles them natively, and two properties follow:

- `tree_id` and `seed_id` are **segmentation labels over spatially compact
  regions**, so Morton ordering makes them heavily run-length compressible. The
  ordering VOPC imposes for indexing reasons improves attribute compression as a
  second-order effect, which is worth measuring separately.
- `tree_id` gives a clean column-projection query: a histogram by `tree_id`
  reads 4 bytes/point columnar against 56 bytes/point through LAZ, which must
  arithmetic-decode every field of every point record.

This is real forestry work rather than constructed evidence, which makes it
better than a synthetic benchmark would have been.

## Finding 2 — COPC's cube wastes traversal depth on thin data

From the COPC info VLR of `block3.copc.laz`:

```
center   = (352197.45, 3023371.65, 282.81)
halfsize = 285.67
spacing  = 4.4636
root hierarchy = 36,288 B = 1,134 node entries
```

COPC requires the octree root to be a **cube**, so `halfsize` is driven by the
largest span (571 m in Y). The cube therefore covers Z ∈ [−2.86, 568.48] while
the data occupies Z ∈ [−2.855, 7.61].

**The data fills 1.8% of the cube's Z extent.** The tile is the same shape:
32 × 32 × 1.82 m, a ~50:1 aspect ratio. Forestry lidar generally is.

The cost is not storage — COPC's hierarchy stores only occupied nodes, so empty
Z space is free in bytes. The cost is **traversal depth**: cell size per level is
set by the 571 m cube, so reaching a 32 m cell takes ⌈log₂(571/32)⌉ = 5 levels,
and cells do not become Z-tight until roughly level 6. A window query pays that
depth in hierarchy pages fetched.

VOPC's Morton key carries no cube constraint. It can be anisotropic — scaled per
axis — or degenerate to 2D when Z is thin. That is a concrete, measurable
advantage in precisely the target domain, and this dataset demonstrates it rather
than merely permitting it.

**Caveat before this becomes a claim:** the effect above is derived from header
geometry, not measured. It predicts fewer hierarchy fetches per window query; it
does not predict a full-scan or compression difference. Measure it before
asserting it.

## Consequences for the benchmark

- The **83 MB / 5.6 M-point tile** is the right scale for the first comparison.
  The 13.8 GB / 2.7 G-point source is the scale test, later.
- The tile is a **flat LAZ, not a COPC**, so an apples-to-apples baseline
  requires building a COPC from it — hence PDAL 2.9.3 in `devenv.nix`.
- Anisotropy is not a nice-to-have for this data. A cube-rooted octree and a
  per-axis-scaled Morton key will differ measurably at 50:1, so the benchmark
  should report both an isotropic and an anisotropic VOPC variant, or the result
  will not isolate which mechanism earned the win.

## Query set the data suggests

1. **Window + LOD** — `level <= k` and an XY box. COPC's home ground.
2. **Full scan** — every point, every attribute.
3. **Attribute-only aggregate** — histogram by `tree_id`. Tests column
   projection; expected to be the largest margin.
4. **Attribute predicate** — `Verticality > 0.9`. Sparse, scattered result;
   tests predicate pushdown and `take`.
5. **Size on disk** — LAZ vs COPC vs VOPC, reported per-column for VOPC so the
   Extra Bytes contribution is visible.
