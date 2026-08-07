<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: copc-rs reads multi-page hierarchies from the wrong offsets

**Target:** `copc-rs`
**Observed in:** 0.5.0
**State:** patched locally in `vendor/copc-rs`, verified against three files. Ready to send.

## Symptom

Every query against a real-world COPC returns **zero points**, while the file looks healthy:

```
/tank/pointcloud/aams/block1.copc.laz
  points   1133871909
  entries  1318            <- non-zero, so nothing looks wrong
  All                size_hint=0            first5=0
  Level(0)           size_hint=0            first5=0
  LevelMinMax(0,4)   size_hint=0            first5=0
```

There is no error. `CopcReader::new` succeeds, `num_entries()` reports a plausible
number, and `points()` yields an empty iterator. Reproduced on three independent files
(1.13 G, 2.26 G and 2.71 G points) written by a third-party writer.

## Cause

Two offset errors in `CopcReader::new`, both in the same expression of the same idea: the
COPC hierarchy's page offsets are **absolute file offsets**, and turning one into an index
into the buffered EVLR payload requires the payload's own file offset.

**1. The root page is assumed to be at the start of the EVLR payload.**

```rust
let mut read_vlr = Cursor::new(vlr.data.as_slice());
// read the root hierarchy page
let mut page = HierarchyPage::read_from(&mut read_vlr, copc_info.root_hier_size)?.entries;
```

`copc_info.root_hier_offset` is never consulted. That holds only when the root page is the
first thing in the hierarchy EVLR — which is how copc-rs writes its own files, and is not
required by the specification. On the three files above the root page sits after several
child pages, so this parses child-page bytes as the root page.

**2. Sub-pages are read from the file rather than from the payload.**

```rust
if entry.point_count == -1 {
    read.seek(SeekFrom::Start(entry.offset - copc_info.root_hier_offset))?;
    page.extend(HierarchyPage::read_from(&mut read, entry.byte_size as u64)?.entries);
}
```

`entry.offset - root_hier_offset` is an offset *within the EVLR payload*, but it is applied
to `read`, the file. The seek lands on unrelated bytes and whatever is there is parsed as a
hierarchy page.

Both faults are invisible on single-page hierarchies — every file copc-rs writes itself —
and fatal on any file large enough to need a second page.

The failure is silent because `load_octree_for_query` treats a missing key as an empty
subtree:

```rust
let entry = match self.hierarchy_entries.get(&current_node.entry.key) {
    None => continue,   // prunes the whole subtree
    Some(e) => e,
};
```

The walk starts at the root key, misses, and returns no nodes.

## Fix

Record each EVLR's payload offset while reading EVLRs, then translate absolute page offsets
into payload offsets against that base — for the root page and sub-pages alike:

```rust
let in_payload = |absolute: u64| absolute.saturating_sub(ept_hierarchy_base);
read_vlr.seek(SeekFrom::Start(in_payload(copc_info.root_hier_offset)))?;
let mut page = HierarchyPage::read_from(&mut read_vlr, copc_info.root_hier_size)?.entries;

while let Some(entry) = page.pop() {
    if entry.point_count == -1 {
        read_vlr.seek(SeekFrom::Start(in_payload(entry.offset)))?;
        page.extend(HierarchyPage::read_from(&mut read_vlr, entry.byte_size as u64)?.entries);
    } else {
        hierarchy_entries.insert(entry.key.clone(), entry);
    }
}
```

The EVLR header is 60 bytes (`reserved` 2, `user_id` 16, `record_id` 2,
`record_length_after_header` 8, `description` 32), so a payload offset is
`evlr_header_offset + 60`.

## Verification

After the fix, `block1.copc.laz` resolves completely:

```
  entries  47852
    level   0:      1 nodes,          20153 points
    level   1:      4 nodes,          26007 points
    level   2:     13 nodes,         140789 points
    level   3:     38 nodes,         638093 points
    level   4:    128 nodes,        3014090 points
    level   5:    418 nodes,       13242693 points
    level   6:   1842 nodes,       57558174 points
    level   7:   3108 nodes,      140249894 points
    level   8:  12212 nodes,      365078566 points
    level   9:  29762 nodes,      549892274 points
    level  10:    326 nodes,        4011176 points
  All                size_hint=1133871909   first5=5
```

47,852 entries against 1,318, levels 0 through 10 against 4 through 9, and the point counts
sum to **exactly** the header's 1,133,871,909. Bounded and level-bounded queries return
points. The same holds for the other two files.

A regression test would be any COPC whose hierarchy needs more than one page; the cheapest
construction is a synthetic cloud large enough to exceed the writer's page size.

## Related, not fixed here

`CopcWriter` loses a handful of points nondeterministically — 2, 12 and 13 on three
consecutive builds of the same 17,650,197-point input, and 5, 0 and 4 on a 5.6 M-point one.
Node sizing does not affect it (observed at automatic, 5,000, 20,000 and 50,000). The
header records the *input* count while fewer points are retrievable, so the header cannot
detect it; counting by iteration can. Reported separately in
`prototypes/PROTOTYPE-vopc-vs-copc/EVIDENCE.txt`, run 5.
