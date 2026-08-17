// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Rewrite a Vortex file with a paged layout, streaming, to lift the table-limit ceiling.
//!
//! The artifact this exists for writes successfully at 2.71 G points and then fails to open under
//! its own reader's default verifier limit. Rewriting it rather than re-ingesting the LAZ isolates
//! the layout change: same data, same block size, same encodings, only the layout tree differs.
//!
//! **This needs two processes.** Opening the *input* requires `VORTEX_MAX_LAYOUT_TABLES` raised
//! above its 1,000,000 default, and `vortex-layout`'s verifier options are a `LazyLock` read once
//! per process. So the output must be opened by a separate process, with no override at all, for
//! that open to prove anything. Use `layout_info` for the second half.
//!
//! ```text
//! VORTEX_MAX_LAYOUT_TABLES=1300000 VOPC_BLOCK_ROWS=49152 VOPC_PAGE_SIZE=128 \
//!   repage in.vortex out.vortex
//! layout_info out.vortex     # no override: must succeed
//! ```

use std::path::PathBuf;

use anyhow::Context as _;
use vopc_bench::arms::vortex::Encodings;
use vopc_bench::arms::vortex::page_size;
use vopc_bench::arms::vortex::runtime;
use vopc_bench::arms::vortex::session;
use vopc_bench::arms::vortex::write_options_with;
use vortex::file::OpenOptionsSessionExt;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(
        args.next()
            .context("usage: repage <in.vortex> <out.vortex>")?,
    );
    let output = PathBuf::from(
        args.next()
            .context("usage: repage <in.vortex> <out.vortex>")?,
    );

    let max_rows: Option<u64> = match args.next() {
        Some(limit) => Some(limit.parse().context("<max_rows> must be a row count")?),
        None => None,
    };

    let started = std::time::Instant::now();
    eprintln!(
        "repage {} -> {} (page_size={:?}, block_rows={:?})",
        input.display(),
        output.display(),
        page_size(),
        vopc_bench::arms::vortex::block_row_cap(),
    );

    let session = session();
    let rt = runtime()?;
    rt.block_on(async {
        let file = session
            .open_options()
            .open_path(&input)
            .await
            .with_context(|| {
                format!(
                    "opening {} (raise VORTEX_MAX_LAYOUT_TABLES if this is the failure \
                     being worked around)",
                    input.display()
                )
            })?;
        let rows = file.row_count();
        eprintln!("input: {rows} rows, dtype {}", file.dtype());

        // Streamed, not slurped: the artifact is 15.8 GB.
        let mut scan = file.scan()?;
        // An optional row cap, so an inline-versus-paged comparison can be run on a prefix
        // rather than on all 2.7 G points.
        if let Some(limit) = max_rows {
            eprintln!("limiting to first {limit} rows");
            scan = scan.with_row_range(0..limit.min(rows));
        }
        let stream = scan.into_array_stream()?;
        let sink = tokio::fs::File::create(&output)
            .await
            .with_context(|| format!("creating {}", output.display()))?;

        let summary = write_options_with(&session, Encodings::Pco)
            .write(sink, stream)
            .await
            .context("writing paged output")?;

        eprintln!(
            "wrote {} rows in {:.1?}, {} segments",
            summary.footer().layout().row_count(),
            started.elapsed(),
            summary.footer().segment_map().len(),
        );
        anyhow::Ok(())
    })?;

    Ok(())
}
