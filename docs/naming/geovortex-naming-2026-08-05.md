<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Naming Diagnosis: Vortex Point Cloud Profile

**Date:** 2026-08-05
**Project:** Spatial indexing, level of detail, and a point-cloud vocabulary for Vortex files
**State:** ✅ Decided — repository **GeoVortex**, format **VOPC**

Sister project to **Strider** (`docs/naming/pointcloud-naming-2026-07-29.md` in
that repository), which chose its name from the same four-layer framework.

---

## 1. Project Essence

| Dimension | Description |
| --- | --- |
| **Core innovation** | An octree/LOD hierarchy reconstructed from a `(level, morton)` sort order plus nested chunked layouts — the index is a consequence of ordering, not a stored structure |
| **Key property** | Level of detail *without duplication*: the pyramid partitions rather than resamples, so a vanilla `SELECT *` returns every point exactly once |
| **Host format** | Vortex — chosen for nested layouts, statistics-as-arrays, and ALP float compression |
| **Owned deliverable** | The strict LAS/LAZ attribute vocabulary and quantisation, which no Vortex artifact provides |
| **Upstream deliverable** | The indexing and LOD layer, contributed to `vortex-geo` |
| **Dimensionality** | 2D and 3D both; the mechanism generalises from points to lines and polygons by reinterpreting `level` as a size tier |
| **Audience** | Geospatial/lidar engineers, and database/format people |

---

## 2. Naming State: Two Successive Misdiagnoses

This was not a clean greenfield run. Recording both errors, because each was
caused by a wrong brief rather than wrong candidate generation.

**First brief (wrong): "distinctive standalone brand."** Produced a full
territory sweep of glacial-geomorphology and survey vocabulary, and landed on
**esker** — a sinuous ridge deposited by subglacial meltwater, i.e. structure as
the residue of a flow path, which maps precisely onto "the index falls out of the
sort order." Sound layer, meaning layer and sibling coherence with Strider all
scored well. Runner-up **varve** (an annual sediment layer — an ordered,
complete, non-duplicating sequence read to whatever depth you need) mapped even
more tightly onto level-major LOD, and lost only on the sound and functional
layers: `v…v` is awkward to say and "verve" is a live dictation typo.

Rejected on availability or signal: `moraine` (crates.io name held by a DuckLake
catalog updated the day before the audit — a collision *inside the category*),
`cairn`, `plumb`, `sonde`, `skein`, `scree`, `transect` (N3, an existing generic
term), `facies` (pronunciation unrecoverable from spelling; "faeces" adjacency),
`kame` (homophone of "came"), `outcrop` (its metaphor — visible part of a hidden
bulk — is already Iceberg's, in this exact category).

**Why it was wrong:** distinctiveness is the wrong objective for an upstream
contribution. The name's job here is *affiliation legibility*. A distinctive
brand actively harms the goal.

**Second brief (also wrong): "be what GeoArrow is to Arrow — subsume
`vortex-geo`."** This justified `GeoVortex` on the strength of the `Geo<Host>`
convention (GeoParquet, GeoArrow, GeoTIFF, GeoJSON, GeoPackage, GeoZarr), and on
the observation that GeoArrow is *not* part of Arrow and GeoParquet is *not* part
of Parquet — both are separate community specs that became canonical for their
host, and neither is host-prefixed.

**Why it was wrong:** the source audit
([../findings/vortex-geo-0.83-audit.md](../findings/vortex-geo-0.83-audit.md))
showed `vortex-geo` is *already* GeoArrow-for-Vortex, done properly. There is
nothing to subsume. The subsumption premise that justified the name evaporated.

---

## 3. Layer Requirements (final brief)

### Sound Layer

Largely inert here, and that is the finding. Category names in this space are
short concrete nouns — parquet, arrow, iceberg, delta, lance, vortex, zarr — but
*extension* names in this space are not names at all, they are compounds:
GeoParquet, GeoArrow, `vortex-geo`. Sound distinctiveness is not being purchased.

### Meaning Layer

Must communicate two things a reader checks in order: **which host format**, and
**which payload**. Anything requiring explanation of a metaphor fails, however
apt the metaphor is.

### Cultural Layer

| Context | Convention | Implication |
| --- | --- | --- |
| Geo format extensions | `Geo` + host (GeoParquet, GeoArrow, GeoTIFF) | Standing outside the host project is normal, not presumptuous |
| Vortex's own crates | `vortex-array`, `vortex-layout`, `vortex-file`, `vortex-geo` | The `vortex-*` prefix is the LF project's namespace; claiming more of it before a conversation is poor form |
| Cloud-optimised formats | COG → COPC | A `*OPC` name lands as a peer and invites the head-to-head comparison |

### Functional Layer

Registry checks run 2026-08-05:

| Candidate | crates.io | PyPI | npm |
| --- | --- | --- | --- |
| `geovortex` | ✅ free | ✅ free | ✅ free |
| `vopc` | ✅ free | ✅ free | ✅ free |
| `vortex-geo` | ❌ **official, `vortex-admin`, v0.83.0** | — | — |
| `vortex-pointcloud`, `vortex-points`, `vortex-copc`, `vortex-spatial`, `vortex-lidar`, `vortex-las`, `vortex-pc`, `vortex-cloud` | ✅ all free | — | — |

---

## 4. Candidate Evaluation

| Candidate | Verdict |
| --- | --- |
| **`geovortex`** | Follows the strongest convention in geospatial formats. Signals host + domain in one token. Two non-software collisions, neither blocking |
| **VOPC** | Reads as a *format*, peer of COPC, frames the benchmark as a like-for-like comparison. Awkward spoken; fine written |
| `vortex-spatial` | ❌ **Rejected.** Parses identically to `vortex-geo` — two crates both meaning "spatial data for Vortex", with nothing distinguishing geometry encodings from the point-cloud profile. N4 wrong signals, and worst against exactly the audience that must read it: upstream maintainers who own the other name |
| `vortex-pointcloud` | Legible, prefix-consistent, but claims LF namespace pre-conversation, and carries no promotable format identity |
| `vortex-copc` | Most legible of all to a lidar engineer, but implies COPC file compatibility, which this is not. Readers would expect it to open `.copc.laz` |
| `vortex-las` | Honest about the owned deliverable (the LAS vocabulary), same false-compatibility problem |
| `vortex-lidar` | Forecloses bathymetry, photogrammetry, and the 2D feature case |
| `vortex-cloud` | ❌ "cloud" reads as cloud *computing* |
| `vortex-pc` | ❌ "pc" reads as personal computer |
| `esker`, `varve` | ❌ Wrong brief — see §2 |

### Collisions accepted on `GeoVortex`

- [GeoVortex Solutions](https://geovortexsolutions.com/) — oil & gas services
- A fringe personal brand (Johnny Tesone, *"Secrets of the Winds — Discovery
  Chronicles of Earth's Galactic Odyssey"*)

Neither is a format or a library. The second is an unfortunate top-of-search
neighbour and is the one real cost of this name.

**Category precedent for tolerating collision:** every incumbent name in this
space collides with something larger — Arrow, Delta, Iceberg, Parquet, Lance, and
Vortex itself. This category qualifies rather than renames.

---

## 5. Decision

**Repository and umbrella: `geovortex`. Format and profile: `VOPC` — Vortex
Optimized Point Cloud.**

Two identities, because the project has two audiences. `geovortex` is where the
work lives and what a Rust dependency would be called. VOPC is what gets
promoted, what a spec is titled, and what appears in a benchmark table next to
COPC.

Chosen *after* the audit invalidated the subsumption argument, so it rests on the
`Geo<Host>` convention alone rather than on a claim about replacing
`vortex-geo` — a claim the README now explicitly disavows.

### Known weakness of the decision

`GeoVortex` no longer has the subsumption rationale that originally justified it,
and its relationship to the official `vortex-geo` is "composes on top of", which
the name does not convey. `vortex-copc` conveys the payload better and was the
instinct behind the working session's name. This was retained by explicit
direction; the honest reading is that it is the second-best name kept for
continuity, and it should be revisited if the project is ever actually proposed
upstream.

---

## 6. Name System

```
geovortex          — repository, umbrella crate
VOPC               — the point-cloud profile (spec name)
vortex-geo         — UPSTREAM, unchanged; a dependency, not a target
```

### Addendum, same day: a third identity, and the metadata key

Two things emerged after §5 was written.

**The corpus split in two.** `RFC-0001` turned out to be geometry-agnostic — an
ordering and level-of-detail layer that mentions no LAS field and works for
polygons — while the point-cloud vocabulary is a profile on top of it. So there
are three things, not two: the repository (`geovortex`), the general index layer
(`RFC-0001`, currently unnamed), and the point-cloud profile (`VOPC`). The
general layer has no name and does not obviously need one; if it is ever proposed
upstream it will be named by that conversation, not this document.

**The upstream ask shrank.** The layout audit
([../findings/vortex-layout-0.83-audit.md](../findings/vortex-layout-0.83-audit.md))
found that Vortex already has user-defined file metadata segments, so the
contribution is no longer "add a mechanism" but "register a key name and a payload
schema". That makes the *key* the thing upstream would adopt, and therefore the
only naming decision blocking implementation.

**Decided: `io.geovortex.index`.** Reverse-DNS under our own domain. This applies
§6's existing principle — claiming a Linux Foundation project's namespace is a
conversation, not a race — to metadata keys as well as crate names, so `vortex.*`
was not considered. The alternative was a neutral, descriptive key designed to be
adopted verbatim (GeoParquet's key is simply `geo`, not `io.geoparquet.geo`);
that was rejected because a generic key is one another project could reasonably
claim first, leaving us no standing to object.

The rename cost at adoption is real but soft: `[[RFC-0001:C-VERIFY]]` 4 requires a
reader that finds no recognised declaration to read the file as ordinary Vortex
rather than reject it, so a key rename degrades files to undeclared instead of
corrupting them.

Crate names deliberately **not** registered: nothing under `vortex-*`. Claiming
namespace on a Linux Foundation project's prefix is a conversation to have with
maintainers, not a `cargo publish` to win a race.

## 7. Next Steps

- [x] Verify `geovortex` and `vopc` free on crates.io, PyPI, npm
- [x] Audit `vortex-geo` before asserting anything about it
- [ ] Reserve `vopc` on crates.io if the format name is going to be used publicly
- [ ] Revisit `geovortex` versus `vortex-copc` before any upstream proposal
- [ ] Verify `vortex-layout`'s `chunked` nesting before design claims enter a clause

---

_Four-layer diagnostic framework, per the `naming` skill. Two misdiagnoses
recorded in §2 because both were brief errors rather than generation errors, and
the same mistake is easy to repeat. Decision made 2026-08-05._
