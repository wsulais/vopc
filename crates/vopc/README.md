<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# vopc

Reading VOPC files. First cut — enough for a consumer to build against, and honest about
what is missing.

## Consuming this from another workspace

**Replicate this repository's `[patch.crates-io]` entries in your own workspace root.**
`[patch]` applies only from the workspace being built, so a path dependency on this crate links
stock `vortex-layout` 0.83 — which cannot read a position column written with extension-struct
shredding, and fails with `Expected struct dtype` on every case, including an unfiltered scan.

```toml
[patch.crates-io]
vortex-layout = { path = ".../geovortex/vendor/vortex-layout" }
vortex-file   = { path = ".../geovortex/vendor/vortex-file" }
vortex-alp    = { path = ".../geovortex/vendor/vortex-alp" }
copc-rs       = { path = ".../geovortex/vendor/copc-rs" }
```

A fixed-point file is a plain struct and needs none of this; only the geometry representation
does. `EVIDENCE.txt` run 63.

## Usage

```rust
use futures::StreamExt as _;
use vopc::{Bounds, Query, VopcFile};

let session = vopc::session();

// `open` refuses a file with no `io.geovortex.index` declaration, because a reader may not
// present a non-conforming file as conforming. The benchmark corpus predates the declaration,
// so it needs the opt-out — which is spelled, not defaulted.
let file = VopcFile::open_undeclared(path, &session).await?;

println!("{} points, {:?}", file.info().points, file.info().representation);

let query = Query::new()
    .level_at_most(3)
    .within(Bounds::in_file_crs([xmin, ymin, zmin], [xmax, ymax, zmax]));

let mut batches = file.batches(&query)?;
while let Some(batch) = batches.next().await {
    let batch = batch?;
    let coords = batch.coords()?.expect("position projected");

    // A renderer takes the integers: already relative to the file's own offset, so they upload
    // to a vertex buffer as they are. Narrowing a decoded f64 to f32 loses centimetres at
    // survey magnitudes.
    if let Some((stored, transform)) = coords.x.stored() {
        upload(stored, transform);
    } else {
        let mut xs = vec![0.0; batch.len()];
        coords.x.decode_into(&mut xs);
    }
}
```

## What it does

- **Batches, not points.** There is no interface that iterates points across batches; per-point
  external iteration puts the loop in the consumer, so every step re-tests a batch boundary and
  transposes a row out of column buffers.
- **One call site for both coordinate representations.** `Axis` is opaque over a private enum,
  and the tests pass unchanged against a geometry file and a fixed-point one. `as_f64` and
  `stored` are probes for the fast paths, not a branch a consumer has to write.
- **Bulk decode is the primitive.** `decode_into` resolves the representation once per batch.
  There is deliberately no `get(i)`, which would resolve it per element.
- **Bounds carry a frame.** `in_crs` is compared by identity and refuses on difference, naming
  both; `in_file_crs` is how a caller asserts equivalence. Neither is the default, so the
  unchecked path has to be spelled.
- **Thin enough to abandon.** `as_struct()` hands back the host's array; a consumer that outgrows
  this crate keeps its data.

## What it does not do yet

- No `arrow_batches()` stream. `to_record_batch` works per batch, and only under the geometry
  representation — a fixed-point column **refuses** rather than exporting a schema that depends
  on storage, because the host maps every decimal to Arrow's 128-bit decimal whatever its
  precision, which would be 48 bytes per point against 24 for three `f64`.
- No `rows()` or `PointRef`.
- `VopcInfo` reports points, representation, CRS and column names — not bounds or level range,
  which need the declaration parsed rather than merely present.
- No distinct unordered delivery path. `delivery_in_force` therefore reports `Ordered` always,
  which is conformant — ordered satisfies an unordered request — and it is reported rather than
  assumed.

Design and rationale: `docs/design/vopc-public-api.md`.
