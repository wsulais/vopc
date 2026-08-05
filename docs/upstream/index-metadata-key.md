<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: a registered key declaring a spatial ordering and LOD index

**Target:** `vortex-geo`, or a Vortex conventions registry if one exists
**Observed in:** 0.83.0
**State:** evidence not yet gathered — this should not be proposed before the
benchmark says the ordering is worth declaring

## The gain, stated for upstream

A Vortex file whose rows happen to be sorted by a space-filling curve prunes
spatial range predicates far better than one in arrival order, using only the
per-zone minima and maxima that already exist. No reader change, no new statistic,
no format extension — the improvement is entirely a property of write-time row
order.

The problem is that nothing in the file says so. A consumer cannot distinguish a
spatially ordered file from an unordered one without scanning, and cannot tell
what a level-of-detail selection would cost it. So the optimisation exists but is
not addressable: every consumer must either assume or measure.

What is proposed is a **convention, not a mechanism** — an agreed key name and a
payload schema, so that a file can declare an ordering it already has.

## Why this needs no format change

Vortex already carries user-defined file metadata, on both sides, as public API:

- **Write** — `VortexWriteOptions::with_metadata_segment(key, bytes)`, "a
  user-defined metadata segment (keyed, opaque bytes); a repeated key replaces the"
  previous (`vortex-file-0.83.0/src/writer.rs:136-148`).
- **Read** — `Footer::metadata_segment(key)` and `Footer::metadata_segments()`
  (`vortex-file-0.83.0/src/footer/mod.rs:173-185`).

Limits are 16 segments and 64-byte keys (`footer/mod.rs:42-51`), and upstream's own
justification for the key budget cites `org.apache.spark.sql.parquet.row.metadata`
— so the facility was sized deliberately for exactly this
engine-declares-a-profile use. Values live in their own segments, located from the
postscript, so a declaration costs one small read taken only by a reader that
wants it and nothing at all on the scan path.

This is the same shape as GeoParquet's `geo` key, and the ask is the same: agree a
name and a schema.

## What the declaration carries

The full specification is `[[RFC-0001:C-DECLARE]]`. In outline:

```json
{
  "version": 1,
  "curve": "morton",
  "axes": [
    {"name": "x", "bits": 21, "min": 0.0, "max": 32.0},
    {"name": "y", "bits": 21, "min": 0.0, "max": 32.0},
    {"name": "z", "bits": 10, "min": 0.01, "max": 1.83}
  ],
  "position_column": "position",
  "level_column": "level",
  "morton_column": "morton",
  "levels": [
    {"level": 0, "rows": 12403, "bbox": [0.0, 0.0, 0.01, 32.0, 32.0, 1.83]}
  ],
  "aligned": null
}
```

Two properties worth defending to a maintainer:

- **The per-level table is measured, not derived.** A client picking a
  level-of-detail depth needs rows-per-area, and deriving that from a node
  capacity and a root extent breaks as soon as the curve is scaled per axis or is
  degenerate in one axis — both of which real lidar wants, since a 32 × 32 × 1.8 m
  tile is not a cube. Measured figures also make the declaration falsifiable: a
  reader can check declared row counts against the level column's own zone
  statistics, which it cannot do for a declared spacing.
- **No coordinate reference system.** It is already carried by the geometry
  column's `GeoMetadata` (`vortex-geo-0.83.0/src/extension/mod.rs:291-337`), and
  restating it would create a second source of truth that goes stale on the first
  reprojection.

## Interaction with existing `vortex-geo` machinery

None required, and that is the point. The ordering is expressed as two ordinary
columns, so:

- `level <= k AND x BETWEEN ? AND ?` falsifies against default min/max zone
  aggregates with no new statistic;
- `GeometryAabb` and the `GeoIntersectsPrune` / `GeoDistancePrune` rules
  (`vortex-geo/src/lib.rs:74-80`) continue to work unchanged and do the spatial
  half of the pruning;
- a reader that ignores the key reads the file correctly and completely, just
  without the level-of-detail semantics.

## Open questions before this is sent

- **The key name.** Currently `io.geovortex.index`, deliberately under our own
  domain rather than claiming `vortex.*`; see
  [../naming/geovortex-naming-2026-08-05.md](../naming/geovortex-naming-2026-08-05.md) §6.
  Adoption would rename it, which is a soft failure — `[[RFC-0001:C-VERIFY]]` 4
  requires a reader that finds no recognised declaration to read the file as
  ordinary Vortex rather than reject it.
- **Is a registry the right home?** If Vortex has no conventions registry, this
  may want to be a `vortex-geo` feature with a documented key instead, or simply
  a documented convention with a reference implementation.
- **Curve kinds.** Only Morton is specified. Hilbert has better locality and a
  maintainer may reasonably ask why it is not the default; the honest answer is
  that Morton's prefix property makes level boundaries trivially computable and
  Hilbert's does not, and that nobody has measured the difference here.

## What would make this sendable

The benchmark result. If the ordering does not materially beat arrival-order
Vortex on window queries, there is nothing to declare and this proposal should be
dropped. If it does, the numbers are the argument.
