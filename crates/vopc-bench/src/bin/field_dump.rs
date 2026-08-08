// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Per-field compressed bytes of an existing Vortex artifact, in bytes per point.
//!
//! `field_sizes` answers the same question but rebuilds six arm variants to do it, which is
//! minutes on a tile and impractical on a survey. This reads the footer of a file that
//! already exists, so comparing two artifacts costs a footer read each.
//!
//! It exists to separate two explanations that run 39 conflated. VOPC costs 2.35x COPC on a
//! dense 40 m tile and 1.04x on a real survey, and that was attributed to density; thinning
//! the tile turned out to plateau near 1.5x and never reach parity, so density is not the
//! whole story. Whatever is left shows up as a per-field difference or it does not exist.
//!
//! ```text
//! field_dump <points> <file.vortex>...
//! ```

use std::collections::BTreeMap;

use anyhow::Context as _;
use vortex::file::OpenOptionsSessionExt;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let points: f64 = args
        .next()
        .context("usage: field_dump <points> <file.vortex>...")?
        .parse()
        .context("first argument is the point count")?;

    for path in args {
        let sizes = field_sizes(std::path::Path::new(&path))
            .with_context(|| format!("reading {path}"))?;
        let total: u64 = sizes.values().sum();
        println!("\n{path}");
        println!("{:<28}{:>14}{:>10}{:>9}", "field", "bytes", "B/pt", "share");
        println!("{}", "-".repeat(61));
        let mut ranked: Vec<_> = sizes.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1));
        for (field, bytes) in ranked {
            println!(
                "{field:<28}{bytes:>14}{:>10.3}{:>8.1}%",
                *bytes as f64 / points,
                *bytes as f64 / total as f64 * 100.0
            );
        }
        println!("{:<28}{total:>14}{:>10.3}", "TOTAL", total as f64 / points);
    }
    Ok(())
}

/// Compressed bytes per top-level field, from the footer's own accounting.
fn field_sizes(path: &std::path::Path) -> anyhow::Result<BTreeMap<String, u64>> {
    // The arm's session, not a bare one: it registers `io.geovortex.point.scaled` as well
    // as vortex-geo's types, and a file written by an integer-coordinate arm cannot have
    // its dtype read without it.
    let session = vopc_bench::arms::vortex::session();
    let bytes = std::fs::read(path)?;
    let file = session.open_options().open_buffer(
        vortex::buffer::Buffer::copy_from(bytes.as_slice()).into_byte_buffer(),
    )?;

    // `FIELD_DUMP_RAW` prints every leaf path, which is how a schema rule is checked:
    // `[[RFC-0002:C-ATTRS]]` 1a omits `flags.overlap` and `scan.channel` for the legacy
    // formats, and only the leaf list can show that they are absent rather than zero.
    if std::env::var("FIELD_DUMP_RAW").is_ok() {
        eprintln!("--- leaf paths ---");
        for (p, size) in file.footer().compressed_field_sizes()?.iter() {
            eprintln!("  {p:<44}{size:>12}");
        }
    }

    // The footer already carries a rollup entry at every interior path — `$.position` is
    // the sum of its three axes — so ONLY one-part paths may be summed. Adding the children
    // too would double-count every shredded column.
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    for (path, size) in file.footer().compressed_field_sizes()?.iter() {
        let parts = path.parts();
        if parts.len() == 1 {
            let name = format!("{}", parts[0]).trim_start_matches('$').to_owned();
            *out.entry(name).or_default() += size;
        }
    }
    Ok(out)
}
