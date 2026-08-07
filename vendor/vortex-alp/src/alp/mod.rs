// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::fmt::Display;
use std::fmt::Formatter;
use std::mem::size_of;
use std::mem::transmute;
use std::mem::transmute_copy;

use itertools::Itertools;
use num_traits::CheckedSub;
use num_traits::Zero;
use num_traits::Float;
use num_traits::PrimInt;
use num_traits::ToPrimitive;

mod array;
mod compress;
pub(crate) mod compute;
mod decompress;
mod ops;
mod plugin;
mod rules;

pub(crate) use plugin::ALPPatchedPlugin;

#[cfg(test)]
mod tests {
    use prost::Message;
    use vortex_array::dtype::PType;
    use vortex_array::patches::PatchesMetadata;
    use vortex_array::test_harness::check_metadata;

    use crate::alp::ALPFloat;
    use crate::alp::Exponents;
    use crate::alp::array::ALPMetadata;

    // The allocation-free estimate must match a full encode + estimate for every candidate
    // exponent pair, so `find_best_exponents` picks the same exponents and compression is unchanged.
    fn check_estimate_matches<T: ALPFloat>(values: &[T]) {
        for e in 0..T::MAX_EXPONENT {
            for f in 0..e {
                let exp = Exponents::plain(e, f);
                let lightweight = T::estimate_encoded_size_for_exponents(values, exp);
                let (_, encoded, _, patches, _) = T::encode(values, Some(exp));
                let full = T::estimate_encoded_size(&encoded, &patches);
                assert_eq!(
                    lightweight,
                    full,
                    "mismatch at e={e}, f={f}, len={}",
                    values.len()
                );
            }
        }
    }

    #[test]
    fn estimate_for_exponents_matches_full_encode() {
        // Clean 2-decimal values (mostly kept), repeating decimals (many patches), large
        // magnitudes, constants, and a single element.
        let mut f64s: Vec<f64> = (0..200).map(|i| i as f64 / 100.0).collect();
        f64s.extend((0..60).map(|i| i as f64 / 7.0));
        f64s.extend([1e17, -1e17, 0.0, 123.0]);
        check_estimate_matches(&f64s);
        check_estimate_matches::<f64>(&[123.456; 5]);
        check_estimate_matches::<f64>(&[42.0]);
        // Every value patches at every exponent -> exercises the all-patched branch.
        check_estimate_matches::<f64>(&[1.0 / 3.0; 8]);

        let mut f32s: Vec<f32> = (0..200).map(|i| i as f32 / 100.0).collect();
        f32s.extend((0..60).map(|i| i as f32 / 7.0));
        f32s.extend([1e9, -1e9, 0.0, 123.0]);
        check_estimate_matches(&f32s);
        check_estimate_matches::<f32>(&[1.0 / 3.0; 8]);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_alp_metadata() {
        check_metadata(
            "alp.metadata",
            &ALPMetadata {
                patches: Some(PatchesMetadata::new(
                    usize::MAX,
                    usize::MAX,
                    PType::U64,
                    None,
                    None,
                    None,
                )),
                exp_e: u32::MAX,
                exp_f: u32::MAX,
                base: f64::MAX,
                corr_bits: u32::MAX,
            }
            .encode_to_vec(),
        );
    }
}

pub use array::*;
pub use compress::alp_encode;
pub use decompress::decompress_into_array;
use vortex_array::dtype::NativePType;
use vortex_array::scalar::PValue;
use vortex_buffer::Buffer;
use vortex_buffer::BufferMut;
use vortex_session::VortexSession;

const SAMPLE_SIZE: usize = 32;

/// Whether the affine model is offered to the exponent search.
///
/// GEOVORTEX PATCH. On by default; `VORTEX_ALP_AFFINE=0` restores upstream 0.83.0's search
/// exactly, so both encodings can be measured from one build.
fn affine_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("VORTEX_ALP_AFFINE").as_deref() != Ok("0"))
}

pub(crate) fn initialize(session: &VortexSession) {
    rules::initialize(session);
}

/// The model a column is encoded against: `v = fl(fl(k * 10^(f-e)) + base)`, with an
/// optional per-value correction of a few ulps carried in the low bits of `k`.
///
/// GEOVORTEX PATCH (affine ALP). Upstream 0.83.0 has only `(e, f)` and so models
/// `v = k * 10^(f-e)` — a decimal with no offset. That misses the shape every quantised
/// measurement actually has: an integer count, a scale, and a base. A LAS coordinate is
/// `fl(fl(raw * 0.0001) + 357987.787454567)`, and with `base = 0` no exponent can represent
/// it, so ALP falls back to storing something close to raw doubles.
///
/// `base` alone is not enough, because the producer's addition ROUNDS. Re-deriving the
/// base from the data gets one that is itself already rounded, and the encoder's own
/// addition then rounds a second time, landing one ulp away for roughly half the column.
/// `corr_bits` is the answer to that: the misses are always ±1 ulp — never more — so a
/// couple of low bits on the encoded integer correct them exactly, and no value has to be
/// patched. Carrying the correction inside `k` rather than in a sibling column is what
/// keeps this change to the encoding and out of the array layout.
#[derive(Debug, Copy, Clone)]
pub struct Exponents {
    pub e: u8,
    pub f: u8,
    /// GEOVORTEX PATCH: the affine base. Zero reproduces upstream 0.83.0 exactly.
    pub base: f64,
    /// GEOVORTEX PATCH: how many low bits of the encoded integer hold the ulp correction.
    /// Zero means the encoded integer is `k` itself, as upstream.
    pub corr_bits: u8,
}

impl Exponents {
    /// The upstream model: a decimal exponent pair with no base and no correction.
    #[inline]
    pub const fn plain(e: u8, f: u8) -> Self {
        Self { e, f, base: 0.0, corr_bits: 0 }
    }

    /// Whether this model needs anything upstream 0.83.0 could not express.
    ///
    /// Kernels that reason about encoded values directly — predicate pushdown, mostly —
    /// consult this and decline rather than risk being subtly wrong by an ulp.
    #[inline]
    pub fn is_affine(&self) -> bool {
        self.base != 0.0 || self.corr_bits > 0
    }

    /// The multiplier separating `k` from its correction in the encoded integer.
    #[inline]
    pub(crate) fn correction_unit(&self) -> i64 {
        1i64 << self.corr_bits
    }

    /// The value added to a correction so it can be stored unsigned in the low bits.
    #[inline]
    pub(crate) fn correction_bias(&self) -> i64 {
        if self.corr_bits == 0 { 0 } else { 1i64 << (self.corr_bits - 1) }
    }
}

// `base` is compared and hashed by bit pattern: two models that differ only in the sign of
// a zero base encode identically, and `NaN != NaN` would make a model unequal to itself and
// break every cache keyed on it.
impl PartialEq for Exponents {
    fn eq(&self, other: &Self) -> bool {
        self.e == other.e
            && self.f == other.f
            && self.corr_bits == other.corr_bits
            && self.base.to_bits() == other.base.to_bits()
    }
}

impl Eq for Exponents {}

impl std::hash::Hash for Exponents {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.e.hash(state);
        self.f.hash(state);
        self.corr_bits.hash(state);
        self.base.to_bits().hash(state);
    }
}

impl Display for Exponents {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "e: {}, f: {}", self.e, self.f)?;
        if self.base != 0.0 {
            write!(f, ", base: {}", self.base)?;
        }
        if self.corr_bits > 0 {
            write!(f, ", corr_bits: {}", self.corr_bits)?;
        }
        Ok(())
    }
}

mod private {
    pub trait Sealed {}

    impl Sealed for f32 {}
    impl Sealed for f64 {}
}

/// Widen a running `(min, max)` bound to include `value`, seeding it on the first value.
fn update_bounds<I: Ord + Copy>(bounds: &mut Option<(I, I)>, value: I) {
    *bounds = Some(bounds.map_or((value, value), |(min, max)| {
        (min.min(value), max.max(value))
    }));
}

pub trait ALPFloat: private::Sealed + Float + Display + NativePType {
    type ALPInt: PrimInt + Display + ToPrimitive + Copy + NativePType + Into<PValue>;

    const FRACTIONAL_BITS: u8;
    const MAX_EXPONENT: u8;
    const SWEET: Self;
    const F10: &'static [Self];
    const IF10: &'static [Self];

    /// Round to the nearest floating integer by shifting in and out of the low precision range.
    #[inline]
    fn fast_round(self) -> Self {
        (self + Self::SWEET) - Self::SWEET
    }

    /// Equivalent to calling `as` to cast the primitive float to the target integer type.
    fn as_int(self) -> Self::ALPInt;

    /// Convert from the integer type back to the float type using `as`.
    fn from_int(n: Self::ALPInt) -> Self;

    fn find_best_exponents(values: &[Self]) -> Exponents {
        let mut best_exp = Exponents::plain(0, 0);
        let mut best_nbytes: usize = usize::MAX;

        let sample = (values.len() > SAMPLE_SIZE).then(|| {
            values
                .iter()
                .step_by(values.len() / SAMPLE_SIZE)
                .cloned()
                .collect_vec()
        });
        let sample = sample.as_deref().unwrap_or(values);

        for e in (0..Self::MAX_EXPONENT).rev() {
            for f in 0..e {
                let exp = Exponents::plain(e, f);
                let size = Self::estimate_encoded_size_for_exponents(sample, exp);
                if size < best_nbytes {
                    best_nbytes = size;
                    best_exp = exp;
                } else if size == best_nbytes && e - f < best_exp.e - best_exp.f {
                    best_exp = exp;
                }
            }
        }

        // GEOVORTEX PATCH: try the affine models too, and keep whichever is smaller.
        //
        // Ordered after the plain search and compared on the same estimate, so a column
        // upstream already handles well is never disturbed: the affine candidates have to
        // win on measured size, not on being tried last.
        if let Some(affine) = Self::find_best_affine(sample, best_nbytes) {
            best_exp = affine;
        }

        best_exp
    }

    /// The best affine model for `sample`, if any beats `budget` bytes.
    ///
    /// GEOVORTEX PATCH. The base is taken from the data — the sample minimum — because the
    /// producer's own offset is not recoverable: it was consumed by the rounding in
    /// `fl(raw * scale + offset)`, and no arrangement of the values brings it back. What a
    /// data-derived base leaves behind is a residual of at most a few ulps, which is what
    /// `corr_bits` exists to absorb.
    ///
    /// One correction bit is tried before two: within a block the residual takes exactly
    /// two values, so one bit is usually enough and the second would be a wasted bit on
    /// every value in the column.
    fn find_best_affine(sample: &[Self], budget: usize) -> Option<Exponents> {
        // An escape hatch for measurement, not a feature: it lets one build produce both
        // encodings so a size comparison is not also a comparison of two builds.
        if !affine_enabled() {
            return None;
        }
        let base = sample
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(Self::infinity(), |a, b| if b < a { b } else { a });
        if !base.is_finite() || base == Self::zero() {
            // A zero base is the model upstream already searched, and a column with no
            // finite values has nothing to model.
            return None;
        }

        let mut best: Option<(usize, Exponents)> = None;
        for e in (0..Self::MAX_EXPONENT).rev() {
            for f in 0..e {
                // One bit covers the common case — within a block the residual takes two
                // values — but the bias is symmetric, so a block whose residuals run the
                // other way needs two, and a coarser quantum can need three. Beyond that
                // the correction costs more than it saves and the estimator says so.
                for corr_bits in [0u8, 1, 2, 3] {
                    let exp = Exponents { e, f, base: base.to_f64().unwrap_or(0.0), corr_bits };
                    let size = Self::estimate_encoded_size_for_exponents(sample, exp);
                    if best.is_none_or(|(b, _)| size < b) {
                        best = Some((size, exp));
                    }
                }
            }
        }

        best.filter(|(size, _)| *size < budget).map(|(_, exp)| exp)
    }

    /// Size estimate for `values` under `exponents` matching a full [`Self::encode`] plus
    /// [`Self::estimate_encoded_size`], but without the per-candidate allocations.
    fn estimate_encoded_size_for_exponents(values: &[Self], exponents: Exponents) -> usize {
        // `kept` is the (min, max) over values that round-trip exactly (kept inline by `encode`);
        // `all` is the (min, max) over every encoded value. `encode` fills patched slots in-range,
        // so its emitted range is `kept`, except with all values patched (no fill) where `all` wins.
        let mut kept: Option<(Self::ALPInt, Self::ALPInt)> = None;
        let mut all: Option<(Self::ALPInt, Self::ALPInt)> = None;
        let mut patch_count = 0usize;

        for &value in values {
            let encoded = Self::encode_single_unchecked(value, exponents);
            update_bounds(&mut all, encoded);
            if Self::decode_single(encoded, exponents).is_eq(value) {
                update_bounds(&mut kept, encoded);
            } else {
                patch_count += 1;
            }
        }

        let range = if patch_count == values.len() {
            all
        } else {
            kept
        };

        let bits_per_encoded = range
            .and_then(|(min, max)| max.checked_sub(&min))
            .and_then(|range_size| range_size.to_u64())
            .and_then(|range_size| {
                range_size
                    .checked_ilog2()
                    .map(|bits| (bits + 1) as usize)
                    .or(Some(0))
            })
            .unwrap_or(size_of::<Self::ALPInt>() * 8);

        // GEOVORTEX PATCH: `bits_per_encoded` already covers the correction, because the
        // correction lives in the low bits of the encoded value whose range was measured.
        let encoded_bytes = (values.len() * bits_per_encoded).div_ceil(8);
        // each patch is a value + a position
        // in practice, patch positions are in [0, u16::MAX] because of how we chunk
        let patch_bytes = patch_count * (size_of::<Self>() + size_of::<u16>());

        encoded_bytes + patch_bytes
    }

    #[inline]
    fn estimate_encoded_size(encoded: &[Self::ALPInt], patches: &[Self]) -> usize {
        let bits_per_encoded = encoded
            .iter()
            .minmax()
            .into_option()
            // estimating bits per encoded value assuming frame-of-reference + bitpacking-without-patches
            .and_then(|(min, max)| max.checked_sub(min))
            .and_then(|range_size: <Self as ALPFloat>::ALPInt| range_size.to_u64())
            .and_then(|range_size| {
                range_size
                    .checked_ilog2()
                    .map(|bits| (bits + 1) as usize)
                    .or(Some(0))
            })
            .unwrap_or(size_of::<Self::ALPInt>() * 8);

        let encoded_bytes = (encoded.len() * bits_per_encoded).div_ceil(8);
        // each patch is a value + a position
        // in practice, patch positions are in [0, u16::MAX] because of how we chunk
        let patch_bytes = patches.len() * (size_of::<Self>() + size_of::<u16>());

        encoded_bytes + patch_bytes
    }

    #[expect(
        clippy::type_complexity,
        reason = "tuple return type is appropriate for multiple encoding outputs"
    )]
    fn encode(
        values: &[Self],
        exponents: Option<Exponents>,
    ) -> (
        Exponents,
        Buffer<Self::ALPInt>,
        Buffer<u64>,
        Buffer<Self>,
        BufferMut<u64>,
    ) {
        let exp = exponents.unwrap_or_else(|| Self::find_best_exponents(values));

        let mut encoded_output = BufferMut::<Self::ALPInt>::with_capacity(values.len());

        // Estimate capacity to be one patch per 32 values.
        let mut patch_indices = BufferMut::<u64>::with_capacity(values.len() / 32);
        let mut patch_values = BufferMut::<Self>::with_capacity(values.len() / 32);

        // There's exactly one offset per 1024 chunk.
        let mut chunk_offsets = BufferMut::<u64>::with_capacity(values.len().div_ceil(1024));
        let mut fill_value: Option<Self::ALPInt> = None;

        for chunk in values.chunks(1024) {
            chunk_offsets.push(patch_indices.len() as u64);
            encode_chunk_unchecked(
                chunk,
                exp,
                &mut encoded_output,
                &mut patch_indices,
                &mut patch_values,
                &mut fill_value,
            );
        }

        (
            exp,
            encoded_output.freeze(),
            patch_indices.freeze(),
            patch_values.freeze(),
            chunk_offsets,
        )
    }

    #[inline]
    fn encode_single(value: Self, exponents: Exponents) -> Option<Self::ALPInt> {
        let encoded = Self::encode_single_unchecked(value, exponents);
        let decoded = Self::decode_single(encoded, exponents);
        if decoded.is_eq(value) {
            return Some(encoded);
        }
        None
    }

    fn encode_above(value: Self, exponents: Exponents) -> Self::ALPInt {
        (value * Self::F10[exponents.e as usize] * Self::IF10[exponents.f as usize])
            .ceil()
            .as_int()
    }

    fn encode_below(value: Self, exponents: Exponents) -> Self::ALPInt {
        (value * Self::F10[exponents.e as usize] * Self::IF10[exponents.f as usize])
            .floor()
            .as_int()
    }

    fn decode(encoded: &[Self::ALPInt], exponents: Exponents) -> Vec<Self> {
        let mut values = Vec::with_capacity(encoded.len());
        for encoded in encoded {
            values.push(Self::decode_single(*encoded, exponents));
        }
        values
    }

    fn decode_buffer(encoded: BufferMut<Self::ALPInt>, exponents: Exponents) -> BufferMut<Self> {
        encoded.map_each_in_place(move |encoded| Self::decode_single(encoded, exponents))
    }

    fn decode_into(encoded: &[Self::ALPInt], exponents: Exponents, output: &mut [Self]) {
        assert_eq!(encoded.len(), output.len());

        for i in 0..encoded.len() {
            output[i] = Self::decode_single(encoded[i], exponents)
        }
    }

    fn decode_slice_inplace(encoded: &mut [Self::ALPInt], exponents: Exponents) {
        let decoded: &mut [Self] = unsafe { transmute(encoded) };
        decoded.iter_mut().for_each(|v| {
            *v = Self::decode_single(
                unsafe { transmute_copy::<Self, Self::ALPInt>(v) },
                exponents,
            )
        })
    }

    /// The value `encoded` stands for, reproducing the producer's operation order exactly.
    ///
    /// GEOVORTEX PATCH: the base is added as a separate rounded step rather than folded
    /// into the multiply, because that is what a producer computing `raw * scale + offset`
    /// does. A fused multiply-add here would round once where the producer rounded twice
    /// and would fail to reproduce the value it is trying to reproduce.
    #[inline(always)]
    fn decode_single(encoded: Self::ALPInt, exponents: Exponents) -> Self {
        if exponents.corr_bits == 0 {
            return Self::apply_base(Self::decode_scaled(encoded, exponents), exponents);
        }
        let (k, correction) = Self::split_correction(encoded, exponents);
        let approx = Self::apply_base(Self::decode_scaled(k, exponents), exponents);
        Self::shift_ulps(approx, correction)
    }

    /// `k * 10^(f-e)`, without the base.
    #[inline(always)]
    fn decode_scaled(k: Self::ALPInt, exponents: Exponents) -> Self {
        Self::from_int(k) * Self::F10[exponents.f as usize] * Self::IF10[exponents.e as usize]
    }

    /// Add the base, skipping the addition entirely when there is none.
    ///
    /// The skip is not an optimisation. `x + 0.0` turns `-0.0` into `+0.0`, so an
    /// unconditional add would silently change the sign of negative zero and break the
    /// round trip for a value upstream handles correctly.
    #[inline(always)]
    fn apply_base(scaled: Self, exponents: Exponents) -> Self {
        if exponents.base == 0.0 {
            scaled
        } else {
            scaled + Self::base_as(exponents.base)
        }
    }

    /// Split an encoded integer into its value index and its ulp correction.
    ///
    /// Euclidean division, so a negative index keeps a non-negative remainder and the
    /// correction stays where the encoder put it.
    #[inline(always)]
    fn split_correction(encoded: Self::ALPInt, exponents: Exponents) -> (Self::ALPInt, i64) {
        let packed = encoded.to_i64().unwrap_or(0);
        let unit = exponents.correction_unit();
        let k = packed.div_euclid(unit);
        let correction = packed.rem_euclid(unit) - exponents.correction_bias();
        (Self::int_from_i64(k), correction)
    }

    /// Move `value` by `ulps` steps of its own representation.
    fn shift_ulps(value: Self, ulps: i64) -> Self;

    /// Widen an `f64` model parameter to this float type.
    fn base_as(value: f64) -> Self;

    /// Narrow an `i64` back to the encoded integer type.
    fn int_from_i64(value: i64) -> Self::ALPInt;

    /// Encode single float value. The returned value might decode to a different value than passed in.
    /// Consider using [`Self::encode_single`] if you want the checked version of this function.
    #[inline(always)]
    fn encode_single_unchecked(value: Self, exponents: Exponents) -> Self::ALPInt {
        let residual = if exponents.base == 0.0 {
            value
        } else {
            value - Self::base_as(exponents.base)
        };
        let k = (residual * Self::F10[exponents.e as usize] * Self::IF10[exponents.f as usize])
            .fast_round()
            .as_int();
        if exponents.corr_bits == 0 {
            return k;
        }
        // GEOVORTEX PATCH: pack the ulp correction into the low bits. A correction outside
        // the range those bits can hold saturates, which makes `decode_single` disagree and
        // sends the value down the ordinary patch path — the same fate it would have met
        // under upstream, and never a silently wrong value.
        let approx = Self::apply_base(Self::decode_scaled(k, exponents), exponents);
        let correction = Self::ulp_distance(approx, value);
        let bias = exponents.correction_bias();
        let unit = exponents.correction_unit();
        let slot = correction + bias;
        let slot = if (0..unit).contains(&slot) { slot } else { 0 };
        Self::int_from_i64(
            k.to_i64()
                .unwrap_or(0)
                .saturating_mul(unit)
                .saturating_add(slot),
        )
    }

    /// How many representation steps separate `from` from `to`, or a value far outside any
    /// correction range when the two are not comparable that way.
    #[inline(always)]
    fn ulp_distance(from: Self, to: Self) -> i64;
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "intentional truncation for ALP encoding"
)]
fn encode_chunk_unchecked<T: ALPFloat>(
    chunk: &[T],
    exp: Exponents,
    encoded_output: &mut BufferMut<T::ALPInt>,
    patch_indices: &mut BufferMut<u64>,
    patch_values: &mut BufferMut<T>,
    fill_value: &mut Option<T::ALPInt>,
) {
    let num_prev_encoded = encoded_output.len();
    let num_prev_patches = patch_indices.len();
    assert_eq!(patch_indices.len(), patch_values.len());
    let has_filled = fill_value.is_some();

    // encode the chunk, counting the number of patches
    let mut chunk_patch_count = 0;
    encoded_output.extend_trusted(chunk.iter().map(|&v| {
        let encoded = T::encode_single_unchecked(v, exp);
        let decoded = T::decode_single(encoded, exp);
        let neq = !decoded.is_eq(v) as usize;
        chunk_patch_count += neq;
        encoded
    }));
    let chunk_patch_count = chunk_patch_count; // immutable hereafter
    assert_eq!(encoded_output.len(), num_prev_encoded + chunk.len());

    if chunk_patch_count > 0 {
        // we need to gather the patches for this chunk
        // preallocate space for the patches (plus one because our loop may attempt to write one past the end)
        patch_indices.reserve(chunk_patch_count + 1);
        patch_values.reserve(chunk_patch_count + 1);

        // record the patches in this chunk
        let patch_indices_mut = patch_indices.spare_capacity_mut();
        let patch_values_mut = patch_values.spare_capacity_mut();
        let mut chunk_patch_index = 0;
        for i in num_prev_encoded..encoded_output.len() {
            let decoded = T::decode_single(encoded_output[i], exp);
            // write() is only safe to call more than once because the values are primitive (i.e., Drop is a no-op)
            patch_indices_mut[chunk_patch_index].write(i as u64);
            patch_values_mut[chunk_patch_index].write(chunk[i - num_prev_encoded]);
            chunk_patch_index += !decoded.is_eq(chunk[i - num_prev_encoded]) as usize;
        }
        assert_eq!(chunk_patch_index, chunk_patch_count);
        unsafe {
            patch_indices.set_len(num_prev_patches + chunk_patch_count);
            patch_values.set_len(num_prev_patches + chunk_patch_count);
        }
    }

    // find the first successfully encoded value (i.e., not patched)
    // this is our fill value for missing values
    if fill_value.is_none() && (num_prev_encoded + chunk_patch_count < encoded_output.len()) {
        assert_eq!(num_prev_encoded, num_prev_patches);
        for i in num_prev_encoded..encoded_output.len() {
            if i >= patch_indices.len() || patch_indices[i] != i as u64 {
                *fill_value = Some(encoded_output[i]);
                break;
            }
        }
    }

    // replace the patched values in the encoded array with the fill value
    // for better downstream compression
    if let Some(fill_value) = fill_value {
        // handle the edge case where the first N >= 1 chunks are all patches
        let start_patch = if !has_filled { 0 } else { num_prev_patches };
        for patch_idx in &patch_indices[start_patch..] {
            encoded_output[*patch_idx as usize] = *fill_value;
        }
    }
}

impl ALPFloat for f32 {
    type ALPInt = i32;
    const FRACTIONAL_BITS: u8 = 23;
    const MAX_EXPONENT: u8 = 10;
    const SWEET: Self =
        (1 << Self::FRACTIONAL_BITS) as Self + (1 << (Self::FRACTIONAL_BITS - 1)) as Self;

    const F10: &'static [Self] = &[
        1.0,
        10.0,
        100.0,
        1000.0,
        10000.0,
        100000.0,
        1000000.0,
        10000000.0,
        100000000.0,
        1000000000.0,
        10000000000.0, // 10^10
    ];
    const IF10: &'static [Self] = &[
        1.0,
        0.1,
        0.01,
        0.001,
        0.0001,
        0.00001,
        0.000001,
        0.0000001,
        0.00000001,
        0.000000001,
        0.0000000001, // 10^-10
    ];

    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "intentional float to int truncation for ALP encoding"
    )]
    fn as_int(self) -> Self::ALPInt {
        self as _
    }

    #[inline(always)]
    fn from_int(n: Self::ALPInt) -> Self {
        n as _
    }

    #[inline(always)]
    fn base_as(value: f64) -> Self {
        value as Self
    }

    #[inline(always)]
    fn int_from_i64(value: i64) -> Self::ALPInt {
        value as Self::ALPInt
    }

    #[inline(always)]
    fn shift_ulps(value: Self, ulps: i64) -> Self {
        Self::from_bits((value.to_bits() as i64).wrapping_add(ulps) as u32)
    }

    #[inline(always)]
    fn ulp_distance(from: Self, to: Self) -> i64 {
        if !from.is_finite() || !to.is_finite() {
            return i64::MAX;
        }
        to.to_bits() as i64 - from.to_bits() as i64
    }
}

impl ALPFloat for f64 {
    type ALPInt = i64;
    const FRACTIONAL_BITS: u8 = 52;
    const MAX_EXPONENT: u8 = 18; // 10^18 is the maximum i64
    const SWEET: Self =
        (1u64 << Self::FRACTIONAL_BITS) as Self + (1u64 << (Self::FRACTIONAL_BITS - 1)) as Self;
    const F10: &'static [Self] = &[
        1.0,
        10.0,
        100.0,
        1000.0,
        10000.0,
        100000.0,
        1000000.0,
        10000000.0,
        100000000.0,
        1000000000.0,
        10000000000.0,
        100000000000.0,
        1000000000000.0,
        10000000000000.0,
        100000000000000.0,
        1000000000000000.0,
        10000000000000000.0,
        100000000000000000.0,
        1000000000000000000.0,
        10000000000000000000.0,
        100000000000000000000.0,
        1000000000000000000000.0,
        10000000000000000000000.0,
        100000000000000000000000.0, // 10^23
    ];

    const IF10: &'static [Self] = &[
        1.0,
        0.1,
        0.01,
        0.001,
        0.0001,
        0.00001,
        0.000001,
        0.0000001,
        0.00000001,
        0.000000001,
        0.0000000001,
        0.00000000001,
        0.000000000001,
        0.0000000000001,
        0.00000000000001,
        0.000000000000001,
        0.0000000000000001,
        0.00000000000000001,
        0.000000000000000001,
        0.0000000000000000001,
        0.00000000000000000001,
        0.000000000000000000001,
        0.0000000000000000000001,
        0.00000000000000000000001, // 10^-23
    ];

    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "intentional float to int truncation for ALP encoding"
    )]
    fn as_int(self) -> Self::ALPInt {
        self as _
    }

    #[inline(always)]
    fn from_int(n: Self::ALPInt) -> Self {
        n as _
    }

    #[inline(always)]
    fn base_as(value: f64) -> Self {
        value
    }

    #[inline(always)]
    fn int_from_i64(value: i64) -> Self::ALPInt {
        value
    }

    #[inline(always)]
    fn shift_ulps(value: Self, ulps: i64) -> Self {
        Self::from_bits((value.to_bits() as i64).wrapping_add(ulps) as u64)
    }

    #[inline(always)]
    fn ulp_distance(from: Self, to: Self) -> i64 {
        if !from.is_finite() || !to.is_finite() {
            return i64::MAX;
        }
        (to.to_bits() as i64).wrapping_sub(from.to_bits() as i64)
    }
}
