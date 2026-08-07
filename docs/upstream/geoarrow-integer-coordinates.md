<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: allow integer coordinate storage with a declared transform

**Target:** `vortex-alp` first, `vortex-geo`/GeoArrow second — see "The bigger half is ALP"
**Also:** `vortex-alp`
**Observed in:** vortex-geo 0.83.0
**State:** SUPERSEDED by [alp-affine-model.md](alp-affine-model.md), which implements the
affine ALP this document argued for. With that patch a `geo.point<f64>` column lands within
~1.3x of storing raw integers, so the dtype change is no longer worth its cost in interop.
Kept for the measurements and for the case where the ALP route is rejected upstream.

## The claim

Mandating `f64` coordinate storage costs **2.7× to 3×** on the position column of real
survey point clouds. Not because `f64` is wide — the same data as `i32` is half the width
and compresses more than four times better — but because the conversion destroys the
structure the source format built.

## Current behaviour

`vortex-geo` validates that a coordinate struct is non-nullable `f64`
(`extension/coordinate.rs:138-152`):

```rust
vortex_ensure!(
    field == DType::Primitive(PType::F64, Nullability::NonNullable),
    "coordinate field {name} must be non-nullable f64, was {field}"
);
```

This is faithful to GeoArrow, which specifies `f64` coordinates. So the constraint is not a
vortex-geo choice to relax unilaterally.

## Why it costs what it does

LAS/LAZ — and COPC, and every point-cloud format on disk — do not store `f64` coordinates.
They store a signed 32-bit integer per axis plus a header transform:

```
x = x_raw * scale + offset          scale 0.0001, offset 357987.787454567
```

The transform exists precisely so `x_raw` is a small integer with local structure: adjacent
points differ by a few counts, and delta plus bit-packing is very effective on that. Folding
the offset in and handing the product to a float compressor asks it to rediscover a decimal
structure that was deliberately factored out — and on an arbitrary base like
`357987.787454567` it cannot.

Storing the integers is **not lossy**. The `f64` is the product; the integer is what the
file contained. Our conversion refuses unless every value round-trips bit-for-bit through
the declared transform.

## The measurement

Position column only, so no other field's compression is mixed in. Full table in
`EVIDENCE.txt` run 20.

| tile | transform | `geo.point<f64>` | `struct<i32>` | ratio |
| --- | --- | --- | --- | --- |
| aerial, 5.6 M pts | scale 0.01, offset 0 | 3.30 B/pt | 3.12 B/pt | 1.06× |
| block1, 17.7 M pts | scale 1e-4, offset 357987.787454567 | 14.58 B/pt | 5.37 B/pt | **2.72×** |
| block2, 42.1 M pts | scale 1e-4, offset 356411.1334394993 | 13.47 B/pt | 4.57 B/pt | **2.95×** |

Spatially ordered rows. The aerial tile's near-parity is the tell: two decimal places on a
zero offset is a case ALP handles well, and it is why nineteen benchmark runs did not
surface this.

Two side results worth stating because they close off cheaper explanations:

- **The extension tag is free.** `geo.point<f64>` against a bare `struct<f64>` differs by
  59 KB on 220 MB — 0.03%. Nothing is to be gained by dropping the geometry type; the cost
  is entirely the `f64` requirement.
- **The representation was masking an ordering result.** Under `f64`, spatial sorting grows
  block1's position column by 17%. Under `i32` it shrinks it by 4.4%, and block2's by 8.0%.

## What we would ask for

A coordinate storage type of `Struct<x, y[, z][, m]>` of a signed integer type, carrying a
per-axis `scale` and `offset` in the extension metadata, with `f64` remaining the default
and the only form required of readers that do not opt in. Concretely, in `GeoMetadata`
alongside `crs`.

This is what the domain's own formats already do, and a geospatial column type that cannot
represent a LAS coordinate without a 3× penalty is not serving the domain's largest
datasets.

## Alternatives, and why they are worse

- **Store both.** Pay for both.
- **Diverge privately** — an extension over integer storage with the transform in file
  metadata. Recovers the bytes and forfeits zero-copy GeoArrow interop, which
  `[[RFC-0001:C-COLUMNS]]` 3 weighed and kept. That clause was written believing the host
  geometry type was free; it is, at 0.01 scale, and it is not at 0.0001.
- **Rescale to a zero offset before writing.** Changes the coordinates, so it is lossy
  against `[[RFC-0002:C-ROUNDTRIP]]`, and it does not help: the values are still `f64` with
  ten significant digits.


## The bigger half is ALP, not the dtype

Measured after this document was first written (`EVIDENCE.txt` run 23). Keeping `f64` as the
*container* but giving it the LAS integers as *values* recovers 2.15× of the 2.72×. So the
integer dtype is worth only 1.26×; the rest is entirely about whether the values have
integer structure.

| b1, Morton order | B/pt | vs status quo |
| --- | --- | --- |
| `geo.point<f64>` | 14.58 | 1.00 |
| `geo.point<f64>` with the offset subtracted | 15.41 | 0.95 — **worse** |
| `geo.point<f64>` holding the raw integers | 6.78 | 2.15 |
| `struct<i32>` | 5.37 | 2.72 |

**Subtracting the offset makes it worse, and that is the whole diagnosis.** A reader computes
`x = fl(raw * scale + offset)`, and that addition *rounds*: at an offset of
357987.787454567 an ulp is ~5.8e-11, so `x` is not a clean decimal on a clean base. Taking
the offset back out is exact (Sterbenz), but exactness recovers the perturbation, not the
original — a small magnitude with a dirty mantissa, which is the worst case ALP can be
handed.

So the ask is better aimed at ALP:

> **Search for an affine structure `v = a*k + b` with integer `k`, not only a decimal
> exponent.**

ALP already searches `(e, f)` such that `round(v * 10^e) * 10^-f` round-trips. Adding a
frame-of-reference base to that search would let it recognise
`raw * 0.0001 + 357987.787454567` for what it is and store `raw`. A `vortex.geo.point`
holding UTM coordinates would cost 6.78 B/point instead of 14.58, losslessly, with no dtype
change and nothing for a caller to opt into.

This generalises well past geospatial: any `f64` column produced as `integer * scale +
offset` — quantised sensor readings, fixed-point currency, instrument counts — has this
shape, and today each one pays for the rounding noise of its own reconstruction.


## And the dtype change is not needed at all

`EVIDENCE.txt` run 24. ALP's encoded buffer is `ALPInt` — i64 for `f64` input — handed to the
same FastLanes frame-of-reference bit-packer every integer column uses. Writing the LAS
integers as i64 through that path therefore measures what an affine ALP would emit:

| b1 position, Morton order | B/pt |
| --- | --- |
| `geo.point<f64>` today | 14.58 |
| affine-ALP proxy (i64 through the normal path) | **5.38** |
| `struct<i32>` | 5.37 |

Within 0.3% on both blocks. The i64 container costs nothing once bit-packed, because FOR
plus bit-packing stores the width of the *range*, not of the declared type.

**So the entire 2.72×–2.95× is available without touching the coordinate dtype.**
`geo.point<f64>` would simply compress properly, with no divergence from GeoArrow and
nothing for a caller to opt into. The integer-dtype proposal above should be read as the
fallback, not the ask.

### The search is the interesting part

Find `(a, b)` such that `fl(round((v - b) / a) * a + b) == v` for every value. The round trip
must **reproduce** the original multiply-add, not undo it — run 23 established that undoing
it is impossible, because the addition's rounding is not invertible. A workable heuristic:
`b` from the sample minimum, `a` from the gcd of the differences (the quantum, for quantised
data), verify on the sample, fall back to today's behaviour otherwise. ALP already has that
shape — propose, verify, patch the exceptions.

**Do not try `b = sample_min` with the existing exponent search first** — that was proposed
here and then tested (`EVIDENCE.txt` run 25). It fails in both regimes: where the subtraction
is exact it recovers the reconstruction's rounding noise and compresses *worse*, and where
the values span zero it is not exact at all and the shift is lossy. Pre-shifting in float
space cannot work; the affine model has to be encoder-side over integers, verifying by
reproducing `fl(k * a + b)`.
