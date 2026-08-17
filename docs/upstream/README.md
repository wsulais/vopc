<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream

Things this project intends to propose to [`vortex`](https://github.com/vortex-data/vortex)
rather than keep. Each candidate gets its own file, and each file has to answer
the same three questions before it is worth anyone's time:

1. **What does upstream gain?** Not what *we* gain. A change that only helps this
   profile is not an upstream contribution, it is a fork request.
2. **What is the evidence?** A source citation for the current behaviour, and a
   measurement for the claimed improvement. "This would be faster" is not
   evidence.
3. **What is the smallest version?** The proposal that touches the least surface
   and still delivers the gain.

## Status

| Candidate | What it is | Blocking evidence | State |
| --- | --- | --- | --- |
| [extension-struct-shredding.md](extension-struct-shredding.md) | Shred extension columns whose storage is a struct, so geometry columns get per-axis projection | Benchmark arm 4a measured twice — `vortex.geo.point` against three bare `f64` columns | Evidence not yet gathered |
| [index-metadata-key.md](index-metadata-key.md) | Register a metadata key and payload schema declaring a spatial ordering and level-of-detail index | The benchmark showing the ordering is worth declaring at all | Evidence not yet gathered |
| [vortex-layout-table-limit.md](vortex-layout-table-limit.md) | Have the writer refuse, or warn, rather than emit a file the reader rejects under its own default verifier limit | Measured: 2.71 G points at the default block size writes 15.8 GB successfully and will not open | Evidence gathered, not proposed |
| [vortex-layout-hierarchical-pages.md](vortex-layout-hierarchical-pages.md) | A `vortex.paged` layout holding its subtree in a segment, so the verifier's table limit applies per page rather than per file | Measured: 1,215,246 tables against a 1,000,000 limit on the real file; 252x fewer in the paged sweep, splits unchanged | Implemented and measured; two questions open |
| [copc-rs-hierarchy-paging.md](copc-rs-hierarchy-paging.md) | `copc-rs` reads multi-page hierarchies from the wrong offsets, so every query on a real-world COPC silently returns zero points | Patched and verified against a multi-page COPC | Ready to send |
| [geoarrow-integer-coordinates.md](geoarrow-integer-coordinates.md) | Allow integer coordinate storage with a declared transform, rather than GeoArrow's `f64` mandate | Measured: 2.7-3x on the position column of real survey data | Measured; the corpus decision it implies is still open |
| [alp-affine-model.md](alp-affine-model.md) | Give ALP an affine model, so `integer * scale + offset` columns stop compressing as raw doubles | Measured: 5.2x-6.0x smaller on affected columns, byte-identical elsewhere | Implemented and measured; one pushdown regression to finish |

## Ground rules

- **Do not frame anything as replacing or subsuming `vortex-geo`.** It is already
  GeoArrow-for-Vortex and was done properly; see
  [../findings/vortex-geo-0.83-audit.md](../findings/vortex-geo-0.83-audit.md).
  Everything here composes on top.
- **Do not claim the `vortex-*` crate namespace or a `vortex.*` metadata key**
  before a conversation with maintainers. That is a discussion to have, not a
  registration to win — the reasoning is in
  [../naming/geovortex-naming-2026-08-05.md](../naming/geovortex-naming-2026-08-05.md) §6.
- **Cite source, with file and line.** Every claim about current upstream
  behaviour in these documents is checkable against a specific version, and
  should say which — the premise that started this project was a plausible
  assumption about upstream that turned out to be false.
- **Send the measurement, not the adjective.** These proposals are competing for
  maintainer attention against people who have profiled their changes.
- **Keep the status table above complete.** Every `*.md` in this directory gets a row. It
  went stale once, with three of seven candidates listed only as prose below it.
