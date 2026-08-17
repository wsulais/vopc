// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Open a Vortex file and report what its layout tree costs to parse.
//!
//! Run this with **no** `VORTEX_MAX_LAYOUT_TABLES` set. The whole point of a paged layout is that
//! opening succeeds at the default limit, and since the verifier options are a `LazyLock` read once
//! per process, an override anywhere in the process invalidates the result.

use std::path::PathBuf;

use anyhow::Context as _;
use vopc_bench::arms::vortex::runtime;
use vopc_bench::arms::vortex::session;
use vortex::file::OpenOptionsSessionExt;
use vortex::layout::DynLayout;

/// Count nodes by encoding, and the deepest inline nesting.
fn walk(layout: &dyn DynLayout, depth: usize, counts: &mut Vec<(String, usize)>, max: &mut usize) {
    *max = (*max).max(depth);
    let id = layout.encoding_id().as_ref().to_string();
    match counts.iter_mut().find(|(name, _)| *name == id) {
        Some((_, n)) => *n += 1,
        None => counts.push((id, 1)),
    }
    for child in layout.children().unwrap_or_default() {
        walk(child.as_ref(), depth + 1, counts, max);
    }
}

fn main() -> anyhow::Result<()> {
    let path = PathBuf::from(
        std::env::args()
            .nth(1)
            .context("usage: layout_info <file.vortex>")?,
    );

    if let Ok(limit) = std::env::var("VORTEX_MAX_LAYOUT_TABLES") {
        eprintln!(
            "warning: VORTEX_MAX_LAYOUT_TABLES={limit} is set, so a successful open here \
             proves nothing about the default limit"
        );
    }

    let session = session();
    let rt = runtime()?;
    rt.block_on(async {
        let started = std::time::Instant::now();
        let file = session
            .open_options()
            .open_path(&path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        let open = started.elapsed();

        let footer = file.footer();
        let mut counts = vec![];
        let mut max_depth = 0;
        walk(footer.layout().as_ref(), 1, &mut counts, &mut max_depth);
        counts.sort_by(|a, b| b.1.cmp(&a.1));

        println!("{}", path.display());
        println!("  opened in       {open:.1?}");
        println!("  rows            {}", file.row_count());
        println!("  segments        {}", footer.segment_map().len());
        println!("  footer bytes    {:?}", footer.approx_byte_size());
        println!("  max inline depth {max_depth}");
        println!("  inline nodes by encoding:");
        for (id, n) in &counts {
            println!("    {n:>9}  {id}");
        }
        println!(
            "  inline nodes    {}",
            counts.iter().map(|(_, n)| n).sum::<usize>()
        );
        anyhow::Ok(())
    })?;

    Ok(())
}
