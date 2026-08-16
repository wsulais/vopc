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

- [copc-rs reads multi-page hierarchies from the wrong offsets](copc-rs-hierarchy-paging.md)
  — every query on a real-world COPC returns zero points, silently. Patched, verified,
  ready to send.

- [Allow integer coordinate storage with a declared transform](geoarrow-integer-coordinates.md)
  — GeoArrow's `f64` coordinate mandate costs 2.7-3x on the position column of real survey
  data. Measured; the corpus decision it implies is still open.

- [Give ALP an affine model](alp-affine-model.md)
  — ALP models `k * 10^(f-e)` with no offset, so a column produced as `integer * scale +
  offset` compresses as raw doubles. Adding a base and a one-bit ulp correction makes those
  columns 5.2x-6.0x smaller and leaves every other column byte-identical. Implemented,
  measured, ready to send.
