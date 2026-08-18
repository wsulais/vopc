<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# A public read API for VOPC

Proposal for `crates/vopc`, the library a third party depends on instead of `copc-rs`.
Tracks `WI-2026-08-17-001`. Nothing here is implemented yet.

Two audiences, and they want opposite things:

- **A point consumer** — Strider's source adapter, a converter, a viewer — wants points, one
  at a time, filtered by level and bounds. `copc-rs` already fixed that vocabulary and there
  is no reason to invent another.
- **An analytics consumer** wants columns, pushdown and no per-point overhead. Vortex already
  has that API and reimplementing it would hide projection pushdown behind a worse one.

So the library offers both surfaces over one file, and owns only what is genuinely VOPC's:
the translation from *level and bounds* to *predicates over the declared columns*.

## Surface

```rust
// ---- open ----

let file = VopcFile::open("survey.vopc").await?;         // or ::open_reader(r) for object stores

file.info() -> &VopcInfo                                 // footer only; reads no column
```

`VopcInfo` answers what a consumer must know before it can plan: point count, `Bounds` (3-D),
the level range present, the coordinate representation, the CRS, the declared column names,
and the encoding profile. All of it comes from the declaration and the footer, so `open` is
one range request and does not touch a column. That property is worth stating in a test —
`EVIDENCE.txt` run 38 priced the alternative at twice the query time, because reading three
`f64` from a column's metadata materialised every column in the file.

```rust
// ---- the columnar surface: a pre-wired vortex ScanBuilder ----

file.scan()                        -> ScanBuilder        // vortex's own, projection & filter intact
file.scan_query(&Query)            -> ScanBuilder        // the same, with VOPC's predicates applied

// what VOPC owns, exposed so a caller can compose rather than being boxed in
file.level_at_most(k)              -> Expression
file.within(bounds: Bounds)        -> Expression         // axis ranges, in stored units
file.column(Column::Classification) -> Expression        // declared name -> path
```

Returning vortex's `ScanBuilder` rather than a bespoke batch type is the deliberate half of
this design. A caller keeps `with_projection`, `with_filter`, row-range selection and every
future upstream improvement, and VOPC keeps only the part that needs to know the format.

```rust
// ---- the point surface: copc-rs's vocabulary, deliberately ----

file.points(LodSelection, BoundsSelection) -> impl Iterator<Item = Result<Point>>

pub enum LodSelection { All, Level(u8), LevelMinMax(u8, u8), Resolution(f64) }
pub enum BoundsSelection { All, Within(Bounds) }
```

Same three names and the same semantics as `copc-rs`, so a consumer swaps one for the other by
changing a constructor. `Resolution(f64)` maps through the declared root spacing exactly as COPC
defines it. `Point` is `las::Point`-shaped, so a caller already handling LAS points needs no new
type.

The iterator is a thin adapter over `scan_query`: it pushes the level and bounds predicates,
projects only the columns the point format needs, and decodes batch-at-a-time. Per-point cost
is a decode, not an IO.

### What is deliberately absent

- **No octree API.** VOPC has no hierarchy to walk — the ordering plus zone statistics do the
  pruning, which is the whole thesis. Exposing a fake node tree would invite consumers to
  reimplement traversal against a file that does not have one.
- **No writer, yet.** `WI-2026-08-17-002` owns conversion. The read API must not be shaped
  around a writer that does not exist.
- **No `Bounds`-in-metres/counts ambiguity in public types.** `Bounds` is always metres. The
  translation to stored units is internal, and it is the one place a representation change is
  visible.

## Coordinates, and the two representations

The default representation stays `vortex.geo.point` over `f64`, per `RFC-0001:C-COLUMNS` 3 and
`ADR-0004`. Decimals are an opt-in high-density alternative. `EVIDENCE.txt` run 62 prices the
difference at matched blocking on 8,452,432 points:

| | geo `f64` | decimal | delta |
| --- | --- | --- | --- |
| file bytes | 124,893,096 | 117,972,236 | −5.5% |
| position, all 3 axes | 51,543,220 | 44,658,000 | −13.4% |
| position.z only | 16,490,492 | 13,162,424 | −20.2% |
| position, windowed filter | 9,777,056 | 8,771,732 | −10.3% |
| `ST_Intersects(box)` | 10,677,400 | unavailable | — |

`ST_Intersects` on a decimal column refuses at plan time: "operand `{x=decimal(9,4), ...}` is not
a native geometry type". On the geo arm it reads *more* than the per-axis range predicate for the
same rows — +9.2% projecting position, +55% projecting only `classification`, because it
reconstitutes all three axes where a range predicate reads two. So what the geometry type buys is
the *expression*, not pruning power, and it matters for predicates a box cannot express:
polygon containment, distance. Nothing here measures those.

**The API hides the choice from a point consumer and exposes it to a columnar one.**
`points()` and `within()` behave identically under both. `info().coords()` reports which, because
a caller writing its own `Expression` against `position` needs to know whether the axis is under
an `ext_storage` or directly on a struct — `stored_axis` is the helper that already does this in
the benchmark and it belongs in the library.

`Decimal → f64` conversion is checked, not asserted:
`a_decimal_position_column_converts_to_geoarrow_f64_and_back` compares against exactly what a
`vortex.geo.point` stores, bit-for-bit, on real tile values, in both directions. That is what
makes "a consumer converts at its IO boundary" a guarantee rather than a hope. The forward
direction has a precondition — every coordinate must be exactly `raw * scale + offset` for an
integer `raw` — and a coordinate off the scale grid is not representable in LAS either.

## Two open specification questions this API cannot decide for itself

### 1. Column-level metadata does not exist for a plain struct in Vortex 0.83

The intended home for a decimal column's `(scale, offset)` and CRS was column-level metadata,
following GeoArrow and `vortex-geo`. **That mechanism is not available.** `StructFields` carries
`names` and `dtypes` and nothing else, and `FieldDType` has no metadata either — in Vortex the
only column-level metadata is an extension dtype's, which is the thing a decimal column is
dropping.

Three ways forward, and this proposal does not pick one:

- **A file metadata segment**, which is what the benchmark does today under
  `io.geovortex.position.transform`. It is a footer read, costs nothing at scan time, and a
  consumer must know one key. Cheapest, and available now.
- **Upstream per-field metadata** on `StructFields`. It is the right shape, it would serve
  GeoArrow-over-Vortex generally rather than only this profile, and it is therefore a real
  upstream candidate under `docs/upstream/`'s own test. It does not exist today.
- **The declaration**, which `C-DECLARE` already governs and which already carries axis ranges
  and column names. Requires inverting `C-COLUMNS` 3's "MUST NOT be restated in the
  declaration", whose stated reason — it can go stale against the column — stops applying once
  the column carries nothing to go stale against.

### 2. A representation choice is not a profile axis

`RFC-0002:C-PROFILES` 7 says, normatively: "Coordinate representation MUST NOT be selected by
profile", because `C-ATTRS` fixes it and "measurement gives no trade to make". Making decimals a
`fast`/`compact` profile variant is the one shape the specification explicitly rules out.

The precedent to follow instead is immediately below it. `C-PROFILES` 8 excludes the ordering
curve on the grounds that it is "a deployment question rather than an encoding one" and lets
`RFC-0001:C-ORDER` govern it, declared per file. Coordinate representation is the same kind of
question, so:

- `C-COLUMNS` 3 and `C-ATTRS` gain a second permitted representation rather than a profile flag.
- `C-DECLARE` gains a declared representation, so a reader knows before it plans.
- `C-PROFILES` 7 is amended only to say the choice is declared elsewhere, not that it is free.

That keeps the profile axis meaning exactly what it means today, and it keeps a conforming
reader obliged to read both.

## Dependency shape

`crates/vopc` depends on `vortex`, `vortex-geo` and `las` — nothing else. Specifically not
`criterion`, `parquet`, or `copc-rs`: the point API mirrors `copc-rs`'s vocabulary without
depending on it, so a consumer swapping VOPC in can drop `copc-rs` entirely rather than
carrying both. `vopc-bench` then depends on `crates/vopc` and keeps only harness code.

## What to build first, and how it is checked

1. `VopcFile::open` + `info()`, with a test that opening issues no column read.
2. `level_at_most`, `within`, `column` and `scan_query`, checked against the benchmark's
   existing predicates so the library and the corpus cannot disagree.
3. `points()`, checked against `CopcReader::points` over the same source for equality of the
   point set — the acceptance criterion already written on `WI-2026-08-17-001`. This is the
   test that would have caught `copc-rs`'s own silent-empty-iterator defect, which
   `docs/upstream/copc-rs-hierarchy-paging.md` records.
4. The decimal representation behind `info().coords()`, with the conversion round trip already
   pinned.
