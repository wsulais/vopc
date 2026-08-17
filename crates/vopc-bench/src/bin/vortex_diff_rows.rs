// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Compare a row range between two Vortex files, column by column, as Arrow.
//!
//! Written for the paging experiment: showing that a paged file *opens* proves nothing about
//! whether it holds the same points. Comparing through Arrow rather than through Vortex arrays
//! compares decoded values, so a difference in physical encoding between the two files cannot
//! make equal data look unequal.
//!
//! Batches are compared pairwise rather than concatenated, which is sound here because paging
//! does not change a scan's split boundaries — the batch counts are asserted equal, so a change
//! in that property shows up as a failure rather than being silently papered over.
//!
//! A fifth argument excludes top-level fields, for columns whose extension type has no Arrow
//! plugin and therefore cannot be compared this way at all.
//!
//! ```text
//! vortex_diff_rows a.vortex b.vortex 50000000 8192 position
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::bail;
use futures::TryStreamExt;
use vopc_bench::arms::vortex::runtime;
use vopc_bench::arms::vortex::session;
use vortex::array::dtype::FieldName;
use vortex::array::dtype::FieldNames;
use vortex::array::expr::root;
use vortex::array::expr::select_exclude;
use vortex::arrow::ArrowSessionExt;
use vortex::file::OpenOptionsSessionExt;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: vortex_diff_rows <a.vortex> <b.vortex> [start] [len]";
    let left = PathBuf::from(args.next().context(usage)?);
    let right = PathBuf::from(args.next().context(usage)?);
    let start: u64 = args.next().unwrap_or_else(|| "0".into()).parse()?;
    let len: u64 = args.next().unwrap_or_else(|| "8192".into()).parse()?;
    let exclude: Vec<String> = args
        .next()
        .filter(|v| !v.is_empty())
        .map(|v| v.split(',').map(str::to_string).collect())
        .unwrap_or_default();

    let session = session();
    let rt = runtime()?;
    let exclude = Arc::new(exclude);

    rt.block_on(async {
        let read = |path: PathBuf| {
            let session = session.clone();
            let exclude = Arc::clone(&exclude);
            async move {
                let file = session
                    .open_options()
                    .open_path(&path)
                    .await
                    .with_context(|| format!("opening {}", path.display()))?;
                let rows = file.row_count();
                let projection = if exclude.is_empty() {
                    None
                } else {
                    let names: Vec<FieldName> =
                        exclude.iter().map(|f| FieldName::from(f.as_str())).collect();
                    Some(select_exclude(FieldNames::from(names), root()))
                };
                let dtype = match &projection {
                    Some(p) => p.return_dtype(file.dtype())?,
                    None => file.dtype().clone(),
                };
                // Plugin-aware, so registered extension types resolve rather than erroring.
                let schema = Arc::new(session.arrow().to_arrow_schema(&dtype)?);
                let mut scan = file.scan()?.with_row_range(start..(start + len).min(rows));
                if let Some(p) = projection {
                    scan = scan.with_projection(p);
                }
                let batches = scan
                    .into_record_batch_stream(schema)?
                    .try_collect::<Vec<_>>()
                    .await?;
                anyhow::Ok((rows, batches))
            }
        };

        let (left_rows, left_batches) = read(left.clone()).await?;
        let (right_rows, right_batches) = read(right.clone()).await?;

        if left_rows != right_rows {
            bail!("row counts differ: {left_rows} != {right_rows}");
        }
        if left_batches.len() != right_batches.len() {
            bail!(
                "batch counts differ: {} != {} — paging changed the split boundaries",
                left_batches.len(),
                right_batches.len()
            );
        }
        if left_batches.is_empty() {
            bail!("no batches returned over rows {start}..{}", start + len);
        }

        let mut compared = 0usize;
        let mut columns = 0usize;
        for (idx, (l, r)) in left_batches.iter().zip(right_batches.iter()).enumerate() {
            if l.num_rows() != r.num_rows() {
                bail!(
                    "batch {idx} row counts differ: {} != {}",
                    l.num_rows(),
                    r.num_rows()
                );
            }
            let mut mismatches = vec![];
            for (col, field) in l.schema().fields().iter().enumerate() {
                if l.column(col) != r.column(col) {
                    mismatches.push(field.name().clone());
                }
            }
            if !mismatches.is_empty() {
                bail!("batch {idx} differs in columns: {}", mismatches.join(", "));
            }
            compared += l.num_rows();
            columns = l.num_columns();
        }

        println!(
            "IDENTICAL  {compared} rows from {start} across {columns} columns, \
             {} batches, {left_rows} rows in each file{}",
            left_batches.len(),
            if exclude.is_empty() {
                String::new()
            } else {
                format!("  (excluded: {})", exclude.join(", "))
            }
        );
        anyhow::Ok(())
    })?;

    Ok(())
}
