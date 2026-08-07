<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: give ALP an affine model

**Target:** `vortex-alp`
**Observed in:** 0.83.0
**State:** implemented in `vendor/vortex-alp`, all 178 upstream tests pass, measured on real
data with statistics. **One thing to finish first** — see "The pushdown regression, measured".

## The claim

ALP models a float column as `v = k · 10^(f−e)` — a decimal with no offset. That misses the
shape most quantised measurements actually have, which is an integer count, a scale, **and a
base**:

```
v = fl(fl(count · scale) + offset)
```

A LAS coordinate, a GPS timestamp, a fixed-point price, an instrument reading. When the
offset is large, no exponent represents the value and ALP falls back to storing something
close to raw doubles. Adding a base to the model makes those columns **5.2×–6.0×** smaller,
losslessly, and leaves columns ALP already handles **byte-identical**.

## The measurement

Whole columns through the real file writer, 2,000,000 values each. Every column is read back
through the file scan and compared bit-for-bit before its size is reported. Full table in
`prototypes/PROTOTYPE-vopc-vs-copc/EVIDENCE.txt`, run 26.

| column | affine | 0.83.0 | ratio |
| --- | --- | --- | --- |
| UTM easting, 0.1 mm | 2,011,476 | 11,978,276 | **5.95×** |
| UTM northing, 0.1 mm | 2,317,332 | 12,268,116 | **5.29×** |
| height, 0.1 mm, small offset | 2,365,452 | 12,325,332 | **5.21×** |
| GPS time, 1 µs, week-scale offset | 2,211,932 | 3,845,820 | **1.74×** |
| local grid, 1 cm, **zero offset** | 4,664,788 | 4,664,788 | **1.00×** |
| fixed-point price, **zero offset** | 2,949,324 | 2,949,324 | **1.00×** |

**The zero-offset rows are the same file, not merely a similar size.** Affine candidates are
offered to the existing size estimator and win only by being smaller, so a column 0.83.0
already handles well is provably undisturbed.

## Why a base alone is not enough

The producer's offset **cannot be recovered from the values**. `fl(count · scale + offset)`
rounds, and rounding is not invertible; subtracting any base derived from the data recovers
the perturbation, not the original. (Measured: subtracting the true header offset from a real
column and re-encoding made it *worse*, 15.41 B/pt against 14.58 — `EVIDENCE.txt` run 23.)

So the encoder takes its base from the data, and its own addition rounds a second time. The
round-trip rate against a data-derived base:

| smallest count in block | round-trip |
| --- | --- |
| 0 | 100.00% |
| 1 | 91.91% |
| 7 | 57.06% |
| 100 | 83.90% |
| 10000 | 100.00% |

Not monotone — it is 100% exactly when `fl(count_min · scale)` happens to land on the
offset's binary grid. A lottery, and unusable on its own.

**But the misses are all exactly one ulp**, and within a block they take exactly two values:

| block | exact | ulp error histogram |
| --- | --- | --- |
| counts from 7 | 57.19% | −1: 42.8%, 0: 57.2% |
| counts from 100 | 83.94% | 0: 83.9%, +1: 16.1% |
| counts from 2186875 | 50.90% | −1: 49.1%, 0: 50.9% |

One bit corrects it. That is the patch: not a cleverer base, a cheap remedy for the base
being unrecoverable in principle.

## The change

`Exponents` gains two fields:

```rust
pub struct Exponents {
    pub e: u8,
    pub f: u8,
    pub base: f64,      // affine offset; 0.0 is exactly today's model
    pub corr_bits: u8,  // low bits of the encoded integer holding an ulp correction
}
```

Decode reproduces the producer's operation order — multiply, round, add, round — because a
fused multiply-add would round once where the producer rounded twice and fail to reproduce
the value it is trying to reproduce.

**The correction rides in the low bits of the encoded integer**, not in a sibling column.
That is what keeps the change inside the encoding: no new child array, no new serialized
slot, nothing for `slice`, `take`, `filter`, `mask` or `cast` to thread through. It costs one
or two bits per value, which is what a separate bit-packed column would have cost anyway.

Metadata gains `base` (prost `double`, tag 4) and `corr_bits` (`uint32`, tag 5). Both are
zero — and therefore absent from the wire — for every model 0.83.0 could produce, so existing
files read unchanged with no version check.

`find_best_affine` offers affine candidates to the same estimator as the plain search, after
it, and keeps one only if it is smaller.

## What is deliberately left out

**Predicate pushdown is declined for affine columns.** `between` and `compare` translate
bounds into the encoded domain; under this model an encoded integer's low bits are a
correction rather than magnitude, so encoded order is not value order at that granularity.
Both kernels check `Exponents::is_affine` and return `None`, running the filter on decoded
values instead.

Recovering pushdown looks tractable — the correction is monotone within a value, so a bound
can be translated with a one-unit slack — but a filter that is quietly off by one row is a
worse thing to ship than one that is merely slower.

### The pushdown regression, measured

`EVIDENCE.txt` run 28. Criterion, idle machine, ten samples, against a saved baseline of the
unpatched encoder; the reported figure is the change with its p-value.

| case | `3-vortex` | `4a-ordering-only` |
| --- | --- | --- |
| `full_scan` | **−28.1%** (p=0.00) | **−31.8%** (p=0.00) |
| `window_lod` | +17.8% (p=0.00) | +6.4% (p=0.00) |
| `height_band_z` | +21.5% (p=0.00) | +17.1% (p=0.00) |
| `lod_refine` | +9.6% (p=0.00) | +0.1% (p=0.66, no change) |

The control holds: LAZ and COPC, which never see ALP, come back at p = 0.32 — indistinguishable
from baseline — and Parquet moves 0.9% over a forty-minute run.

**Full scans get 13–36% faster** because there is less file to read; nothing about decoding
got cheaper. **Filter-shaped work on an affine `f64` column costs 6–22%**, and all of it is
this switch. Arms whose coordinates are integers rather than `f64` never enter the affine
path for the columns they filter on, and improve or hold on every case.

So: restore pushdown before proposing this as a default. Sent as it stands, the honest
framing is "large size win, measurable pushdown regression, here is the fix we have not
written yet" — which is still worth sending, but it should say so.

## Does this make integer dtypes unnecessary?

Largely, yes — which matters because the alternative proposal on the table was to change
GeoArrow's coordinate dtype (`geoarrow-integer-coordinates.md`).

| column | affine `f64` | `i32` | ratio |
| --- | --- | --- | --- |
| UTM easting | 2,011,476 | 1,695,260 | 1.19× |
| UTM northing | 2,317,332 | 1,695,260 | 1.37× |
| height | 2,365,452 | 1,695,284 | 1.40× |
| **zero-offset control (plain ALP)** | 4,664,788 | 1,695,244 | **2.75×** |

An affine `f64` lands within 1.19×–1.40× of storing raw integers. The control row is what
puts that in proportion: on a column this model never touches, plain ALP is 2.75× larger than
the same integers. Affine `f64` is therefore *closer* to integer storage than ALP manages on
a column it already handles well — and it keeps the dtype, the interchange format, and the
geometry statistics that ride on it.

## Confirmed on real data

The figures above are generated columns. `EVIDENCE.txt` run 27 repeats the measurement on
17.6 M and 42.1 M points extracted from real LAS survey blocks, and the control is exact:
`VORTEX_ALP_AFFINE=0` reproduces the pre-patch files **byte for byte**, so the comparison is
the encoding and nothing else.

| position column, Morton order | 0.83.0 | affine | ratio |
| --- | --- | --- | --- |
| block1, 17.6 M points | 14.58 B/pt | 6.16 | **2.37×** |
| block2, 42.1 M points | 13.47 B/pt | 5.19 | **2.59×** |

Lower than the generated columns' 5.2×–6.0× because real scan lines are less smooth than the
generated walk — the generated figure flatters the *encoded* side, not the baseline. The
affine `f64` column is within **1.15×** of storing raw integers, against 2.7×–2.95× before.

One result worth reporting alongside: a Hilbert curve ordering, which under upstream ALP was
worth +0.2%/−0.3% on these columns, becomes worth −5.1%/−4.6% once the model is affine. A
space-filling curve only pays where the encoding delta-codes something, and this patch is
what gives it something to delta-code.
