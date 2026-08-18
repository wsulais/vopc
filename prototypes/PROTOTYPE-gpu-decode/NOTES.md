<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# PROTOTYPE: GPU decode for VOPC

**Status:** answered — 2026-08-19. Delete this crate once the finding is folded into
`docs/findings/` and the workspace member is removed.

**Question it had to answer:** can VOPC decode on the GPU by piggybacking on Vortex's
GPU support, and would that be a competitive advantage in viewers and rendering?

Run: `cargo run --release -p prototype-gpu-decode [-- --coord geo|scaled|decimal]`
Output: `EVIDENCE.txt`.

## What upstream actually ships (0.83.0, from crates.io, audited)

| | |
| --- | --- |
| `BufferHandle::Device` + `pub trait DeviceBuffer` | present, public, **unsealed** |
| `BtrBlocksCompressorBuilder::only_cuda_compatible()` | present — a *writer-side* scheme filter |
| `vortex-array` `cudarc` feature | present; entire footprint is `unsafe impl DeviceRepr for i256` |
| any `impl DeviceBuffer` | **absent** |
| any CUDA decode kernel | **absent** |
| `ArrowDeviceArray` export | **absent**, in `vortex-arrow` *and* in `arrow-rs` 58 |

Every CPU path in 0.83 calls `BufferHandle::unwrap_host()`. Device buffers are carried
through the type system and computed on nowhere. The interoperability paragraph in the
Vortex docs — device arrays exported as Arrow `DeviceArray`, cuDF handoff — describes work
that is not in any published `vortex-*` crate. **"Piggyback on their decoder" is not
available today.** Only the format decision is.

## The format decision, priced

`only_cuda_compatible()` removes `Delta`, `IntRLE`, `ALPRD`, `Sparse`, `Pco` and the dict
schemes. A file written under it is what a CUDA decoder can read with no host fallback.
The cost is measurable on the CPU with no toolkit, so it was.

Block003 `t13_12`, 5,627,177 points, 8192-row chunks, `ArrayRef::nbytes()`:

| coord repr | default | cuda | vs default | render payload | payload vs default |
| --- | ---: | ---: | ---: | ---: | ---: |
| `scaled` | 99,419,132 | 110,580,745 | **+11%** | 43,577,496 → 44,301,461 | **+2%** |
| `geo` | 100,431,812 | 111,499,614 | +11% | 44,590,176 → 45,220,330 | +1% |
| `decimal` | 99,078,715 | 110,389,595 | +11% | 43,237,079 → 44,110,311 | +2% |

**Render payload** — `position`, `color`, `classification`, `intensity`, the columns a
viewer binds — is the number that matters for the rendering claim, and it is ~2%. The 11%
is paid by columns a renderer does not project.

### The cost is two missing kernels, not a format problem

Restoring `Delta` and `ALPRD` to the CUDA set recovers **96–97%** of the restriction's cost
across all three representations. Nothing else the restriction removes matters on this
profile.

| column | default cascade | cuda cascade | column cost |
| --- | --- | --- | ---: |
| `morton` | `delta(primitive,bitpacked)` 621/687 chunks | `for(bitpacked)` | **+59%** |
| `Planarity` | `alprd(bitpacked,bitpacked,…)` | `alp(for(bitpacked),…)` | +16% |
| `Verticality` | `alprd(…)` | `alp(for(bitpacked),…)` | +9% |
| `level` | `constant` 677/687 | `constant` | 0% |
| `color.*`, `intensity` | `bitpacked` / `primitive` | unchanged | 0% |

`level` is free — `RunEnd` survives the restriction, and the column is constant per chunk
anyway. `morton` is the casualty, and it is *the* VOPC column: sorted ascending within a
level is the entire premise of the ordering, so delta is exactly what it wants.

Upstream's stated reason for excluding Delta is that "its prefix-sum decode is inherently
sequential". That is a CPU-shaped claim. A prefix sum is the canonical GPU scan primitive.
**VOPC is the strongest possible argument for a Delta kernel**, because no other Vortex
workload has a column whose sortedness is the format's defining property.

## Competitive advantage — qualified yes, and not where it looks

The analytics handoff (device array → Arrow `DeviceArray` → cuDF/RAPIDS) is not the
rendering path. A viewer needs the decoded points to land in a buffer the graphics API can
bind, which means CUDA↔Vulkan/GL external-memory interop. Neither Vortex nor Arrow provides
that, and the direction is constrained: a CUDA allocation cannot generally be imported by
Vulkan — the graphics API allocates exportable memory and CUDA imports it.

So the decoder must write into a *graphics-owned* allocation. `DeviceBuffer` is a public,
unsealed trait and `BufferHandle::new_device` is public, which means an implementation over
a `VK_KHR_external_memory` / `GL_EXT_memory_object` allocation is the seam — and it is
open. **That is the actual piggyback point, and it is a trait impl, not a fork.**

Where this does *not* help: potree, Cesium, anything WebGL/WebGPU. CUDA buys nothing in a
browser. The advantage is native desktop and server-side viewers, and GPU analytics over
point clouds — not the web tile-pyramid incumbents.

## What follows

1. **A conformance level, not a default.** "CUDA-decodable" is a writer profile costing 11%
   overall and 2% on the render payload — the same shape as `[[RFC-0001:C-ALIGN]]`. It
   belongs as an optional level, not in the base profile.
2. **The upstream contribution is the Delta kernel**, and this prototype is the argument
   for it. Same file, same repo, same posture as the indexing/LOD contribution.
3. **`impl DeviceBuffer` over Vulkan external memory** is the piece nobody else can hand us,
   and the piece that makes the rendering claim real rather than analytic.

Order matters: (1) is a spec change and costs nothing to state; (2) is worthless until a
decoder exists; (3) is worthless until (2). None of this is on the critical path for the
format itself.
