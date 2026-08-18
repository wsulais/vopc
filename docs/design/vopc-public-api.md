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

file.info() -> &VopcInfo
```

`VopcInfo` answers what a consumer must know before it can plan: point count, `Bounds` (3-D),
the level range present, the CRS, the declared column names, and the encoding profile. All of it
comes from the declaration and the footer, so `open` is one range request and does not touch a
column. That property is worth stating in a test — `EVIDENCE.txt` run 38 priced the alternative
at twice the query time, because reading three `f64` from a column's metadata materialised every
column in the file.

Note what `VopcInfo` does *not* report: which coordinate representation the file uses.
`[[RFC-0001:C-SURFACE]]` 4 obliges one call site to serve both, so exposing the representation
in the obvious place is how consumers would end up branching on it anyway.

### The primitive is a batch

```rust
file.batches(&Query) -> impl Stream<Item = Result<PointBatch>>
```

A struct-of-arrays batch, and the only unit the API is built around. `[[RFC-0001:C-SURFACE]]`
1 and 3 oblige this much; why a batch rather than a point is the accompanying architecture
decision's subject, not this document's.

Asynchrony follows the host rather than being chosen: vortex's scan is async, so this is a
`Stream`. A blocking wrapper is a later addition if a consumer asks, and must not be built by
calling `block_on` inside the library — that faults under an async caller.

```rust
impl PointBatch {
    fn len(&self) -> usize;

    // escape hatches, so the wrapper is thin enough to abandon
    fn as_struct(&self) -> &StructArray;                  // vortex's API, zero cost
    fn to_record_batch(&self) -> Result<RecordBatch>;     // arrow's API

    // the one column vortex's own API cannot read correctly unaided
    fn coords(&self) -> Option<Coords<'_>>;
}
```

Everything except position is an ordinary typed column, so `as_struct()` plus vortex's or
arrow's own accessors is the whole story for twenty of the twenty-two. Position is the
exception, and it is where all three documented traps live: the stored width is not the declared
width, the decode is `fl(fl(raw * scale) + offset)` and not a fused multiply-add, and under one
representation there is a transform to apply and under the other there is not.

`coords()` returns `Option` because a batch from a projected scan need not carry position. Every
accessor over a projectable column has to admit that or lie about it.

### Coordinates, without leaking the representation

```rust
pub struct Coords<'a> { /* private */ }                  // opaque, like Cow
pub struct Axis<'a> { /* private enum inside */ }

impl<'a> Axis<'a> {
    fn decode_into(&self, out: &mut [f64]);              // THE primitive. Bulk.
    fn as_f64(&self) -> Option<&'a [f64]>;               // Some iff already f64
    fn stored(&self) -> Option<(Stored<'a>, Transform)>; // Some iff an integer representation
}
```

`Axis` is opaque over a private representation enum, so no caller matches on how the file stores
coordinates — `[[RFC-0001:C-SURFACE]]` 4's obligation, discharged by construction rather than by
discipline. The fast paths stay reachable as `Option` probes: `as_f64` is the zero-copy case,
`stored` is what a converter writing LAS back out wants. That is `Cow`'s shape — one type,
uniform operations, and a way to ask which case you got when it matters.

**`decode_into` is the primitive and `Axis` deliberately has no `get(i) -> f64`.** A per-element
accessor would match on the private enum once per element, putting a branch back inside the row
loop — the same defect as a per-point iterator, one level down. Bulk decode matches once per
batch, then runs a monomorphic loop, and per-batch dispatch is free: DataFusion boxes its batch
stream for exactly that reason.

### Rows, within a batch only

```rust
batch.rows() -> impl Iterator<Item = PointRef<'_>>       // borrows the columns, no transpose
batch.row(i) -> Option<PointRef<'_>>
```

Row iteration exists, and it exists *inside* one batch. There is no interface that iterates rows
across batches, because that is the one that owns a per-row state machine over IO.

A consumer wanting the COPC shape writes the two-level loop:

```rust
let mut batches = file.batches(&query.level_at_most(3).within(bbox));
while let Some(batch) = batches.try_next().await? {
    for p in batch.rows() { /* ... */ }
}
```

`PointRef` borrows into the columns rather than materialising a record, so a consumer reading two
fields reads two fields. `PointRef::to_point() -> las::Point` materialises when something
genuinely needs an owned LAS record.

### What is deliberately absent

### What is deliberately absent

- **No `points()` across batches.** `copc-rs`'s `points(LodSelection, BoundsSelection)`
  vocabulary survives as a *conformance test* — the same point set as `CopcReader` over the same
  source — and not as a surface. "Swap a constructor" is therefore not literally true, and the
  migration note says so: a consumer writes the two-level loop above. That is the cost of not
  making the slow path the discoverable one.
- **No `Axis::get(i)`.** See above; it is not an omission.
- **No octree API.** VOPC has no hierarchy to walk — the ordering plus zone statistics do the
  pruning, which is the whole thesis. Exposing a fake node tree would invite consumers to
  reimplement traversal against a file that does not have one.
- **No writer, yet.** `WI-2026-08-17-002` owns conversion. The read API must not be shaped
  around a writer that does not exist.
- **No CRS-free `Bounds`.** See below; the harness's bare `(f64, f64, f64, f64)` does not
  survive into the API.

## Bounds carry a frame, or say they are not carrying one

```rust
pub struct Bounds { /* private */ }

impl Bounds {
    fn in_crs(crs: Crs, min: [f64; 3], max: [f64; 3]) -> Self;   // checked
    fn in_file_crs(min: [f64; 3], max: [f64; 3]) -> Self;        // caller asserts the frame
}
// deliberately no Default, and no public fields
```

The harness type is `pub type Bounds = (f64, f64, f64, f64)`, and the first draft of this
document called it "always metres". That is wrong under a geographic CRS, where coordinates are
degrees, and the failure is silent: degrees against a projected file returns an empty window that
looks like a legitimately empty window.

`[[RFC-0001:C-SURFACE]]` 5 now obliges the frame, and two things about it are deliberate.

**The CRS is optional, and comparison is by identity only.** Two identifiers can denote the same
system — an authority code, a URI and a serialised definition can all mean one thing — and
deciding that needs a reference database this library will not carry. So `in_crs` compares
identifiers and refuses on difference, naming both. It is wrong only in the safe direction: it
declines a query it could have served rather than serving one in the wrong frame. A caller who
knows two systems agree uses `in_file_crs`, which puts the assertion at the call site.

**Neither constructor is the default, because `None` must be spelled.** If `Bounds::new` existed
and left the CRS unset, the unchecked path is what every caller would get by accident and the
clause would buy nothing.

**Axis order is x/y/z, the position column's own field order** — which for a geographic CRS means
longitude before latitude, contradicting EPSG's declared order for such systems. Stated rather
than assumed, because a `Bounds` whose meaning depends on the file's CRS is ambiguous at every
call site, which is the ambiguity the type exists to remove.

## The Arrow surface

```rust
file.arrow_batches(&Query) -> impl Stream<Item = Result<RecordBatch>>
batch.to_record_batch()     -> Result<RecordBatch>
```

For a consumer that wants Arrow and nothing else — Strider's reader is the case — this is the
whole API, and it deliberately does not mention `PointBatch`.

**Position exports as one Arrow type whatever the file stores**: the recognised geometry
encoding, one `f64` per axis, CRS on the column. `[[RFC-0001:C-SURFACE]]` 6 obliges that much;
the comparative case is the accompanying architecture decision's.

The reason is measured rather than aesthetic, and it was not the expected one. The host resolves
an extension-typed column through registered Arrow exporter plugins and fails without one —
which is exactly why this project's retired coordinate extension type could not cross the
boundary at all, and why `bin/vortex_diff_rows` still excludes `position`. Decimals need no
plugin, but the host maps *every* decimal to Arrow's 128-bit decimal regardless of precision;
the narrower arms exist in `vortex-arrow/src/dtype.rs` and are commented out pending support
elsewhere. So a nine-digit decimal stored in four bytes becomes sixteen at the boundary:

| position, in an Arrow batch | bytes/point |
| --- | --- |
| geometry `f64`, three axes | 24 |
| `Decimal(9, 4)` → `Decimal128`, three axes | 48 |

The representation that is 13.4% smaller on disk (run 62) is twice the size in an Arrow batch.
Both numbers are real and describe different places. Normalising the export resolves it in the
direction that also removes the schema branch.

What that costs: the stored integers are not reachable through Arrow. `Axis::stored()` is where
they live, and a converter writing LAS back out is both the case that wants them and the case
least likely to want Arrow. Nothing is lost in precision — the exported `f64` is exactly
`raw * scale + offset`, which `a_decimal_position_column_converts_to_geoarrow_f64_and_back`
already asserts bit-for-bit in both directions.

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

**The API hides the choice from every consumer**, which `[[RFC-0001:C-SURFACE]]` 4 now
requires: `Axis` is opaque, so `within()` and `coords()` behave identically under both and no
signature mentions a representation. A caller writing its own `Expression` against `position`
still needs the axis path, which differs — `stored_axis` is the helper that already does this in
the benchmark and it belongs in the library, as a function rather than as a fact about the file
that `info()` volunteers.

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
2. `level_at_most`, `within`, `column` and `batches()`, checked against the benchmark's existing
   predicates so the library and the corpus cannot disagree. `bytes_read`'s counting reader is
   the instrument `[[RFC-0001:C-SURFACE]]` 1 and 2 ask for, and it already exists.
3. `PointBatch` with `as_struct`, `to_record_batch` and `coords`, then `rows()`.
4. The COPC point-set equality check, over the same source. This is the test that would have
   caught `copc-rs`'s own silent-empty-iterator defect, which
   `docs/upstream/copc-rs-hierarchy-paging.md` records.
5. `[[RFC-0001:C-SURFACE]]` 4's recompilation test: one consumer source, two files differing
   only in coordinate representation, same coordinates out.
