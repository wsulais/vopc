// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Can an encoder *discover* the affine model, or must the producer hand it over?
//!
//! An affine ALP would model a column as `v = fl(fl(k * a) + b)` for integer `k`, and would
//! have to find `(a, b)` from the values alone. `a` is easy — it is a power of ten and ALP
//! already searches those. `b` is the question this binary answers.
//!
//! The producer used `b = offset`, the LAS header's own value, and with that the model is
//! exact for every point by construction. An encoder does not have it. The obvious
//! substitute is a value drawn from the data, and whether that works is not a matter of
//! opinion: floating-point addition rounds `k * a` onto `b`'s exponent grid, so a `b` that
//! is itself already rounded may round a second time and land one ulp away.
//!
//! ALP tolerates that — non-conforming values become patches — so the question is
//! quantitative. What fraction of values round-trip under each candidate `b`? Above ~99%
//! the encoder can discover the model; near 50% it cannot, and the affine parameters have
//! to come from the schema.
//!
//! Runs on a real tile when one is available and on a synthetic column otherwise. The
//! synthetic column is not an approximation: a LAS reader computes exactly
//! `fl(fl(raw * scale) + offset)`, so reproducing that formula reproduces the data's
//! floating-point structure exactly, which is the only property under test here.

use vopc_bench::columns::Columns;
use vopc_bench::measure::Inputs;

/// `fl(fl(k * a) + b)` — the producer's operation sequence, reproduced exactly.
///
/// Written as two statements rather than one expression so that neither rustc nor the
/// target contracts it into a fused multiply-add: an FMA rounds once where LAS rounded
/// twice, and would silently answer a different question than the one being asked.
#[inline]
fn decode(k: i64, a: f64, b: f64) -> f64 {
    let scaled = k as f64 * a;
    scaled + b
}

/// The fraction of `values` that survive `v -> k -> v` under `(a, b)`, and the widest `k`.
fn agreement(values: &[f64], a: f64, b: f64) -> (usize, i64) {
    let mut kept = 0usize;
    let mut widest = 0i64;
    for v in values {
        let k = ((v - b) / a).round();
        if !k.is_finite() || k.abs() > 9.0e18 {
            continue;
        }
        let k = k as i64;
        if decode(k, a, b).to_bits() == v.to_bits() {
            kept += 1;
            widest = widest.max(k.abs());
        }
    }
    (kept, widest)
}

/// One axis of a LAS-shaped column: `raw` integers put through the reader's own arithmetic.
fn synthetic(scale: f64, offset: f64, span_raw: i64, n: usize) -> Vec<f64> {
    synthetic_from(scale, offset, 0, span_raw, n)
}

/// As [`synthetic`], with the raw values starting at `raw_lo` rather than at zero.
///
/// `raw_lo` is the variable that matters. A discovered base is some *value* from the data,
/// which is `fl(fl(raw_min * scale) + offset)` — and that equals the producer's `offset`
/// only when `raw_min` is zero. Everywhere else the base is the offset plus an already
/// rounded quantity, and the encoder's addition rounds a second time.
fn synthetic_from(scale: f64, offset: f64, raw_lo: i64, span_raw: i64, n: usize) -> Vec<f64> {
    // A deterministic walk rather than a uniform ramp: real scan lines advance by a few
    // counts at a time and occasionally jump, and a pure ramp would make every candidate
    // look better than it is.
    let mut out = Vec::with_capacity(n);
    let mut raw: i64 = 0;
    let mut state: u64 = 0x2545_F491_4F6C_DD1D;
    for _ in 0..n {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let step = ((state >> 33) % 97) as i64;
        raw = (raw + step) % span_raw.max(2);
        out.push(decode(raw_lo + raw, scale, offset));
    }
    out
}

fn probe(name: &str, values: &[f64], scale: f64, offset: f64) {
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    println!(
        "\n{name}: [{min:.4}, {max:.4}]  scale {scale} offset {offset}\n  \
         {:<36} {:>12} {:>9} {:>14}",
        "candidate b", "round-trip", "%", "widest |k|"
    );

    // The producer's own offset is the upper bound: anything an encoder discovers can only
    // match it, never beat it.
    let candidates: Vec<(&str, f64)> = vec![
        ("producer's own offset", offset),
        ("column minimum", min),
        ("minimum, floored to a multiple of a", (min / scale).floor() * scale),
        ("zero (plain ALP, for reference)", 0.0),
        (
            "minimum, low 20 mantissa bits cleared",
            f64::from_bits(min.to_bits() & !((1u64 << 20) - 1)),
        ),
        (
            "minimum, low 30 mantissa bits cleared",
            f64::from_bits(min.to_bits() & !((1u64 << 30) - 1)),
        ),
    ];

    for (label, b) in candidates {
        let (kept, widest) = agreement(values, scale, b);
        println!(
            "  {label:<36} {kept:>12} {:>8.2}% {widest:>14}",
            100.0 * kept as f64 / values.len() as f64
        );
    }
}

fn main() -> anyhow::Result<()> {
    match Inputs::discover() {
        Ok(inputs) => {
            let c = Columns::from_las(&inputs.tile)?;
            println!("{} — {} points", inputs.tile.display(), c.len());
            for (axis, name) in [(0usize, "x"), (1, "y"), (2, "z")] {
                let values = [&c.x, &c.y, &c.z][axis];
                let (scale, offset) = c.transforms[axis];
                probe(name, values, scale, offset);
            }
        }
        Err(e) => {
            println!("no tile available ({e}); probing a synthetic LAS column instead");
            // block1's own header values, and its own raw span: 294.7 m at 0.1 mm.
            let n = 2_000_000;
            probe(
                "synthetic x (block1 parameters)",
                &synthetic(0.0001, 357987.787454567, 2_947_000, n),
                0.0001,
                357987.787454567,
            );
            // The aerial tile's parameters, where ALP already does well.
            probe(
                "synthetic x (aerial-tile parameters)",
                &synthetic(0.01, 0.0, 3_200, n),
                0.01,
                0.0,
            );
        }
    }

    // ALP encodes in 1024-value chunks and the bit-packer works per block, so the encoder
    // never sees a whole column. After spatial sorting a chunk covers a small patch of
    // ground, which puts `b` much closer to every value in it — and closeness is exactly
    // what decides whether the double rounding agrees. Whole-column agreement is therefore
    // a lower bound on what the real encoder achieves, and possibly a loose one.
    // The variable that actually decides it. A discovered base is a data value, and a data
    // value equals the producer's offset only when the smallest raw integer in the block is
    // zero. Sweep where the block sits and the illusion of "91% agreement" disappears.
    println!("\n=== agreement against how far the block sits from the offset ===");
    println!(
        "  {:<20} {:>14} {:>12}",
        "smallest raw in block", "metres from o", "round-trip"
    );
    for raw_lo in [0i64, 1, 2, 7, 100, 10_000, 1_000_000] {
        let values = synthetic_from(0.0001, 357987.787454567, raw_lo, 10_000, 100_000);
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        let (kept, _) = agreement(&values, 0.0001, min);
        println!(
            "  {raw_lo:<20} {:>14.4} {:>11.2}%",
            raw_lo as f64 * 0.0001,
            100.0 * kept as f64 / values.len() as f64
        );
    }

    println!("\n=== agreement within a chunk, by how much ground the chunk covers ===");
    println!(
        "  {:<18} {:>12} {:>10} {:>9}",
        "raw span in chunk", "metres", "chunk size", "round-trip"
    );
    for span_raw in [10i64, 100, 1_000, 10_000, 100_000, 1_000_000, 2_947_000] {
        for chunk in [1024usize] {
            let values = synthetic(0.0001, 357987.787454567, span_raw.max(2), chunk);
            let min = values.iter().copied().fold(f64::INFINITY, f64::min);
            let (kept, _) = agreement(&values, 0.0001, min);
            println!(
                "  {span_raw:<18} {:>12.3} {chunk:>10} {:>8.2}%",
                span_raw as f64 * 0.0001,
                100.0 * kept as f64 / values.len() as f64
            );
        }
    }

    // The agreement figures above swing between 52% and 100% on an accident — whether
    // `fl(raw_min * a)` happens to land exactly on the offset's binary grid. Before
    // concluding that discovery is unusable, ask HOW WRONG the misses are. ALP's remedy for
    // a miss is a patch, which costs a whole f64 and an index; if every miss is off by a
    // fixed, tiny number of ulps then a far cheaper remedy exists.
    println!("\n=== when the model misses, by how much? (in ulps of the decoded value) ===");
    println!("  {:<22} {:>10} {:>12} {:>22}", "block", "values", "exact", "ulp error histogram");
    for (label, raw_lo, span) in [
        ("raw from 7", 7i64, 10_000i64),
        ("raw from 100", 100, 10_000),
        ("raw from 123457", 123_457, 100_000),
        ("raw from 2186875", 2_186_875, 2_947_000),
    ] {
        let values = synthetic_from(0.0001, 357987.787454567, raw_lo, span, 200_000);
        let b = values.iter().copied().fold(f64::INFINITY, f64::min);
        let mut hist: std::collections::BTreeMap<i64, usize> = Default::default();
        for v in &values {
            let k = ((v - b) / 0.0001).round() as i64;
            let d = decode(k, 0.0001, b);
            // Same sign and binade throughout, so a bit-pattern difference is an ulp count.
            let err = d.to_bits() as i64 - v.to_bits() as i64;
            *hist.entry(err).or_default() += 1;
        }
        let exact = hist.get(&0).copied().unwrap_or(0);
        let shown: Vec<String> = hist
            .iter()
            .map(|(e, n)| format!("{e}:{:.1}%", 100.0 * *n as f64 / values.len() as f64))
            .collect();
        println!(
            "  {label:<22} {:>10} {:>11.2}%  {}",
            values.len(),
            100.0 * exact as f64 / values.len() as f64,
            shown.join("  ")
        );
    }

    println!(
        "\nA candidate is usable only if it round-trips nearly everything: every miss is a\n\
         patch, and a patch costs a whole f64 plus an index — unless the misses are small\n\
         and bounded, in which case a correction is far cheaper than a patch."
    );
    Ok(())
}
