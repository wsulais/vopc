<!--
SPDX-License-Identifier: Apache-2.0 OR MIT
SPDX-FileCopyrightText: Copyright the GeoVortex contributors
-->

# Upstream candidate: refuse to write a file the default reader cannot open

**Target:** `vortex-file` (writer), with `vortex-layout` for the constant
**Observed in:** 0.83.0
**State:** not implemented here. The reader side needs no change — the knob already exists.

## What is NOT being proposed

The layout flatbuffer's verifier limit is **already configurable**. `vortex-layout` parses
it with explicit options rather than the flatbuffers default:

```rust
// vortex-layout/src/flatbuffers.rs
static LAYOUT_VERIFIER: LazyLock<VerifierOptions> = LazyLock::new(|| VerifierOptions {
    max_tables: env::var("VORTEX_MAX_LAYOUT_TABLES")
        .ok().and_then(|l| l.parse::<usize>().ok()).unwrap_or(1_000_000),
    max_depth: env::var("VORTEX_MAX_LAYOUT_DEPTH")
        .ok().and_then(|l| l.parse::<usize>().ok()).unwrap_or(64),
    ..
});

let fb_layout = root_with_opts::<layout::Layout>(&LAYOUT_VERIFIER, &flatbuffer)?;
```

A reader that needs more sets `VORTEX_MAX_LAYOUT_TABLES`. That is the fix for anyone hitting
this today, and no API is missing.

## The claim

**A writer can produce a file that the reader will reject under its own default
configuration, and it reports success.** The limit is a reader-side guard against malicious
input; nothing on the write path knows it exists.

Writing 2,714,867,981 points at the default 49,152-row data block produced 55,234 blocks and
a 15.8 GB file, in 53 minutes, with no warning. Opening it:

```text
Flat buffers error: Too many tables.
```

The file is not corrupt and the guard is not wrong. The two halves simply do not agree about
what is writable, and only the reader has an opinion.

## The evidence

Same build, same reader, one file, only `VORTEX_MAX_LAYOUT_TABLES` changed — so the error is
that constant and nothing else:

| `VORTEX_MAX_LAYOUT_TABLES` | 17.65 M-point file, 359 blocks |
| --- | --- |
| unset (1,000,000) | opens, 8.302 B/pt reported |
| `100` | `Flat buffers error: Too many tables.` |

And across sizes at the default block, with the limit left alone:

| points | data blocks | opens |
| --- | --- | --- |
| 1,133,871,909 | 23,069 | yes |
| 2,714,867,981 | 55,234 | **no** |

Rebuilding the same 2.71 G points at 131,072 rows a block gives 20,713 blocks and opens
normally, which is the workaround we used to get a measurement.

## What upstream gains

A scale ceiling that is currently discovered by hitting it. At the default block size it
lands somewhere between 1.1 G and 2.7 G points, it moves whenever the block size or the
column count changes, and nothing documents it. Every writer of large files finds it the
same way: after the write finishes.

## The smallest version

In order of preference, and the first is nearly free:

1. **Estimate at write time and refuse, or warn, with the remedy in the message.** The
   writer knows its block and column counts before it seals the footer, so it can compare an
   estimated table count against `LAYOUT_VERIFIER.max_tables` and say
   `this file needs VORTEX_MAX_LAYOUT_TABLES >= N to open` rather than leaving it to be
   discovered. Cheap, no format change, and it turns a mystery into an instruction.
2. **Scale the default with the file.** `max_tables` guards against hostile input, which is
   a property of *untrusted* input rather than of size; a default derived from the declared
   block count would keep the guard and remove the ceiling.
3. **Document it.** Failing both, say in the writer's docs that a file past roughly two
   billion points at the default block size needs a reader-side environment variable.

Only (1) is being proposed. (2) has a security argument to answer that we have not made, and
(3) is the fallback if neither is wanted.

## Caveats

- Measured on one corpus, LAS point format 7 through this profile's column model. The exact
  point at which the ceiling lands depends on column count and block size, so the two
  boundary figures above are this schema's, not the format's.
- We did not re-verify that raising `VORTEX_MAX_LAYOUT_TABLES` opens the 2.71 G-point file
  specifically: that artifact was overwritten by the 131,072-row rebuild before the knob was
  found. What is verified is that the constant produces and cures this exact error on a file
  we still have, and that the block counts either side of the boundary behave as the
  arithmetic predicts.
- The proposal is about the writer's silence, not about the limit. A reader guard that a
  caller can raise is a reasonable design and we are not asking for it to be removed.
