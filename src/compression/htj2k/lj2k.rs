//! Lossy `LJ2K` quantisation, transfer function, NLT type 4 tables, padding
//! and legacy `OpenEXR` 3.5.0/3.5.1 decoding.
//!
//! Follows `chunk_max_linear_float`, `ht_padded_length` and `decode_line` in
//! `OpenEXR`'s `internal_ht.cpp`, and `tf_from_linear`, `tf_to_linear`,
//! `nlt_smag`, `build_nlt_lut_16`, `build_nlt_lut_32`, `legacy_int16_to_half`
//! and `legacy_int32_to_float` in `internal_ht_common.h`.

use std::{borrow::Cow, convert::TryFrom};

use ::htj2k::codestream::Encoder;

use super::{ChannelLayout, DECOMPOSITION_LEVELS};
use crate::{
    math::Vec2,
    meta::attribute::{ChannelList, SampleType},
};

/// How `LJ2K` codes the lossy R, G and B components of a chunk.
#[derive(Clone, Copy, Debug)]
pub(super) struct Lossy {
    /// From 1 to 150.
    pub(super) quality: f32,

    /// The largest magnitude the NLT table of FLOAT samples spans: half's
    /// largest, or more if the chunk's samples exceed it. See
    /// [`chunk_max_linear`].
    pub(super) max_linear: f64,
}

/// Whether `LJ2K` codes components 0, 1 and 2 lossily, as `ht_apply_impl`
/// decides: they must be an R, G and B triplet (see [`super::channel_map`]) of
/// HALF or FLOAT channels that are not subsampled. (`OpenEXR` also requires
/// their names to be those of colours, which a triplet's always are.)
pub(super) fn lossy_triplet(channels: &ChannelList, file_channels: &[usize], rgb: bool) -> bool {
    rgb && file_channels[..3].iter().all(|&file_channel| {
        let channel = &channels.list[file_channel];
        channel.sample_type != SampleType::U32 && channel.sampling == Vec2(1, 1)
    })
}

/// The quantisation of the lossy components for `quality`, as
/// `ht_apply_impl` sets it. Below 97 it is `OpenJPH`'s Qfactor, rounded to an
/// integer. From 97 to 150, which `OpenEXR` adds for its deeper samples, it
/// is an explicit step size for the luma component, and that step divided
/// by the colour transform's gain for each chroma component. For FLOAT
/// samples whose table spans more than half's range, the step is scaled so
/// that it means the same in the transfer function's domain.
// The casts and the arithmetic are `OpenEXR`'s, which this must reproduce
// bit for bit: a fused multiply-add or `exp2` would round differently.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::suboptimal_flops
)]
pub(super) fn set_quantisation(
    encoder: &mut Encoder,
    lossy: Lossy,
    sample_type: SampleType,
) -> ::htj2k::Result<()> {
    let quality = f64::from(lossy.quality);
    let qcd = encoder.access_qcd_mut()?;
    if quality < 97.0 {
        // `(ui8) std::lround (qfactor)`: halves away from zero
        qcd.set_qfactor(f32::from(quality.round() as u8))?;
    } else {
        let scaled = (quality - 97.0) / 53.0;
        let mut delta = 0.005 * 2_f64.powf(-28.478 * scaled) + 0.001 * 2_f64.powf(-10.534 * scaled);
        if sample_type == SampleType::F32 {
            delta *= tf_from_linear(HALF_MAX) / tf_from_linear(lossy.max_linear);
        }
        // luma, then the two chroma components, each in its own QCC marker
        qcd.set_irrev_quant(delta as f32);
        qcd.set_irrev_quant_comp(1, (delta / (3.2584_f64 / 3.0).sqrt()) as f32);
        qcd.set_irrev_quant_comp(2, (delta / (2.4756_f64 / 3.0).sqrt()) as f32);
    }
    Ok(())
}

/// `HALF_MAX`, the largest finite HALF value.
const HALF_MAX: f64 = 65504.0;

/// The range the NLT table of lossy FLOAT components spans for a chunk
/// (`chunk_max_linear_float` in `OpenEXR`): the largest finite magnitude of
/// the FLOAT samples of components 0, 1 and 2, with a margin of 5 %, if
/// that exceeds half's largest value, and otherwise half's largest value.
pub(super) fn chunk_max_linear(
    channels: &ChannelList,
    file_channels: &[usize],
    layout: &[ChannelLayout],
    uncompressed: &[u8],
) -> f64 {
    let mut max = 0.0_f64;
    for &file_channel in &file_channels[..3.min(file_channels.len())] {
        if channels.list[file_channel].sample_type != SampleType::F32 {
            continue;
        }
        let channel_layout = &layout[file_channel];
        for &start in &channel_layout.lines {
            let line = &uncompressed[start..start + 4 * channel_layout.width];
            for bytes in line.chunks_exact(4) {
                let value = f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                if value.is_finite() {
                    max = max.max(f64::from(value).abs());
                }
            }
        }
    }
    if max > HALF_MAX {
        max * 1.05
    } else {
        HALF_MAX
    }
}

/// `OpenEXR`'s NLT type 4 table for lossy HALF components, built once.
pub(super) fn half_nlt_table() -> &'static [u32] {
    static TABLE: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| build_nlt_table_16(513))
}

/// `OpenEXR`'s NLT type 4 table for lossy FLOAT components within half's
/// range, which most chunks use, built once.
pub(super) fn float_nlt_table_half_range() -> &'static [u32] {
    static TABLE: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| build_nlt_table_32(FLOAT_NLT_POINTS, HALF_MAX))
}

/// The points of `OpenEXR`'s FLOAT tables.
const FLOAT_NLT_POINTS: u32 = 257;

/// The NLT type 4 table for lossy FLOAT components spanning `max_linear`:
/// the shared one within half's range, or one built for the chunk.
pub(super) fn float_nlt_table(max_linear: f64) -> Cow<'static, [u32]> {
    if max_linear > HALF_MAX {
        Cow::Owned(build_nlt_table_32(FLOAT_NLT_POINTS, max_linear))
    } else {
        Cow::Borrowed(float_nlt_table_half_range())
    }
}

/// `tf_from_linear` in `OpenEXR`: a power of 1 / 2.2 up to 1, logarithmic
/// above, odd. The C++ constants are `float` literals, so they are rounded
/// to `f32` before the arithmetic in `f64`.
fn tf_from_linear(x: f64) -> f64 {
    let sign = if x < 0.0 {
        -1.0
    } else {
        1.0
    };
    let v = x.abs();
    if v <= 1.0 {
        sign * v.powf(f64::from(1.0_f32 / 2.2_f32))
    } else {
        sign * (v.ln() / f64::from(2.2_f32) + 1.0)
    }
}

/// `tf_to_linear` in `OpenEXR`, the inverse of [`tf_from_linear`].
fn tf_to_linear(x: f64) -> f64 {
    let sign = if x < 0.0 {
        -1.0
    } else {
        1.0
    };
    let v = x.abs();
    if v <= 1.0 {
        sign * v.powf(f64::from(2.2_f32))
    } else {
        sign * (f64::from(2.2_f32) * (v - 1.0)).exp()
    }
}

/// `nlt_smag` in `OpenEXR`: the binary complement of NLT type 3, from the
/// bits of a sample as a signed integer to sign and magnitude.
const fn nlt_sign_magnitude(value: i64, bit_depth: u32) -> i64 {
    if value >= 0 {
        value
    } else {
        -value - ((1_i64 << (bit_depth - 1)) + 1)
    }
}

/// `build_nlt_lut_16` in `OpenEXR`: the HALF bits of `points` values of the
/// transfer function, evenly spaced over the 16-bit range, mapped to
/// unsigned table entries.
// The casts and the arithmetic are `OpenEXR`'s, which this must reproduce
// bit for bit: a fused multiply-add or `exp2` would round differently.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::suboptimal_flops
)]
fn build_nlt_table_16(points: u32) -> Vec<u32> {
    const LIMIT: f64 = 65536.0;
    let factor = 32767.0 / tf_from_linear(HALF_MAX);
    let delta = 2.0 * 32767.0 / f64::from(points - 1);
    (0..points)
        .map(|index| {
            let linear = tf_to_linear((-32767.0 + f64::from(index) * delta) / factor);
            let bits = i64::from(half::f16::from_f32(linear as f32).to_bits() as i16);
            let z = nlt_sign_magnitude(bits, 16) as f64 / LIMIT + 0.5;
            // `llround`, then truncated to the table's 16 bits
            u32::from((z * (LIMIT - 1.0)).round() as i64 as u16)
        })
        .collect()
}

/// `build_nlt_lut_32` in `OpenEXR`: as [`build_nlt_table_16`] for FLOAT
/// bits, spanning up to `max_linear`.
// The casts and the arithmetic are `OpenEXR`'s, which this must reproduce
// bit for bit: a fused multiply-add or `exp2` would round differently.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::suboptimal_flops
)]
fn build_nlt_table_32(points: u32, max_linear: f64) -> Vec<u32> {
    const LIMIT: f64 = 4_294_967_296.0;
    let range = f64::from(i32::MAX);
    let factor = range / tf_from_linear(max_linear);
    let delta = 2.0 * range / f64::from(points - 1);
    (0..points)
        .map(|index| {
            let linear = tf_to_linear((-range + f64::from(index) * delta) / factor);
            let bits = i64::from((linear as f32).to_bits() as i32);
            let z = nlt_sign_magnitude(bits, 32) as f64 / LIMIT + 0.5;
            (z * (LIMIT - 1.0)).round() as i64 as u32
        })
        .collect()
}

/// Stores the decoded samples of a lossy component of a legacy `LJ2K` chunk
/// (`OpenEXR` 3.5.0 or 3.5.1) as native-endian samples of `sample_type`,
/// undoing the transfer function those versions applied before coding, as
/// `decode_line` in `OpenEXR`'s `internal_ht.cpp` does: HALF samples with
/// [`legacy_half_bits`], any other type, as FLOAT, with
/// [`legacy_float_bits`]. (Those versions never coded a UINT channel
/// lossily, so only a damaged chunk gets here with one.)
pub(super) fn write_legacy_samples(target: &mut [u8], samples: &[i32], sample_type: SampleType) {
    match sample_type {
        SampleType::F16 => {
            for (bytes, &sample) in target.chunks_exact_mut(2).zip(samples) {
                bytes.copy_from_slice(&legacy_half_bits(sample).to_ne_bytes());
            }
        }
        SampleType::F32 | SampleType::U32 => {
            for (bytes, &sample) in target.chunks_exact_mut(4).zip(samples) {
                bytes.copy_from_slice(&legacy_float_bits(sample).to_ne_bytes());
            }
        }
    }
}

/// `LEGACY_INT16_HALF_FACTOR` in `OpenEXR`: 32767 / `tf_from_linear(HALF_MAX)`,
/// the scale from the transfer function's domain to legacy 16-bit samples.
const LEGACY_HALF_FACTOR: f64 = 5_424.238_088_666_29;

/// `LEGACY_INT32_FLOAT_FACTOR` in `OpenEXR`: `i32::MAX` /
/// `tf_from_linear(f32::MAX)`, as [`LEGACY_HALF_FACTOR`] for 32 bits.
const LEGACY_FLOAT_FACTOR: f64 = 51_961_246.180_338;

/// `legacy_int16_to_half` in `OpenEXR`: a decoded 16-bit sample of a legacy
/// lossy component, clamped to ±32767, scaled back to the transfer
/// function's domain and taken to linear, as the bits of a HALF value.
///
/// `OpenEXR` returns the `f64` as an Imath `half`, which converts it to
/// `f32` first and that to HALF, rounding twice, to nearest even each time.
fn legacy_half_bits(sample: i32) -> u16 {
    let sample = sample.clamp(-32767, 32767);
    // the rounding of the C++ conversions, which this must reproduce
    #[allow(clippy::cast_possible_truncation)]
    let linear = tf_to_linear(f64::from(sample) / LEGACY_HALF_FACTOR) as f32;
    half::f16::from_f32(linear).to_bits()
}

/// `legacy_int32_to_float` in `OpenEXR`: as [`legacy_half_bits`] for a 32-bit
/// sample, without clamping it, to the bits of a FLOAT value clamped to
/// ±`f32::MAX`.
fn legacy_float_bits(sample: i32) -> u32 {
    let linear = tf_to_linear(f64::from(sample) / LEGACY_FLOAT_FACTOR);
    let max = f64::from(f32::MAX);
    let value = if linear > max {
        f32::MAX
    } else if linear < -max {
        -f32::MAX
    } else {
        // to nearest, as the C++ cast
        #[allow(clippy::cast_possible_truncation)]
        let value = linear as f32;
        value
    };
    value.to_bits()
}

/// The length a chunk dimension of `length` samples is padded to when coded
/// lossily with `levels` decomposition levels (`ht_padded_length` in
/// `OpenEXR`): the smallest length of at least `length` that is 1 modulo
/// 2^`levels`. `None` above [`DECOMPOSITION_LEVELS`] levels, which bounds
/// the padding, or if the padded length does not fit in an `i32`.
///
/// With the image at offset 0, the symmetric extension of the wavelet then
/// folds on a low-pass sample at every level, so that the quantisation
/// error does not show as a step along the bottom and right edges of each
/// chunk. `OpenEXR` repeats the last line and column of the chunk up to that
/// size, and drops them when decoding.
pub(super) fn padded_length(length: usize, levels: u32) -> Option<usize> {
    if levels > DECOMPOSITION_LEVELS {
        return None;
    }
    let modulus = 1_usize << levels;
    let padded = length.checked_add((modulus + 1 - length % modulus) % modulus)?;
    i32::try_from(padded).is_ok().then_some(padded)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn legacy_transfer_function() {
        // zero, odd symmetry, and the clamp of 16-bit samples
        assert_eq!(legacy_half_bits(0), 0);
        assert_eq!(legacy_float_bits(0), 0);
        for sample in [1, 77, 5424, 20000, 32767] {
            assert_eq!(legacy_half_bits(-sample), legacy_half_bits(sample) | 0x8000);
        }
        assert_eq!(legacy_half_bits(40000), legacy_half_bits(32767));
        assert_eq!(legacy_half_bits(i32::MIN), legacy_half_bits(-32767));

        // the factors map the largest samples to the largest values: HALF's
        // and, clamped, FLOAT's (values from OpenEXR 3.5.3's functions)
        assert_eq!(legacy_half_bits(32767), 0x7BFF);
        assert_eq!(legacy_half_bits(5424), 0x3C00);
        assert_eq!(legacy_float_bits(i32::MAX), 0x7F7F_FFFF);
        assert_eq!(legacy_float_bits(i32::MIN), 0xFF7F_FFFF);
        assert_eq!(legacy_float_bits(1), 0x2343_9FFF);
        assert_eq!(legacy_float_bits(-1), 0xA343_9FFF);
    }

    #[test]
    fn padded_lengths() {
        // 1 modulo 32, as `ht_padded_length` gives
        assert_eq!(padded_length(0, 5), Some(1));
        assert_eq!(padded_length(1, 5), Some(1));
        assert_eq!(padded_length(2, 5), Some(33));
        assert_eq!(padded_length(32, 5), Some(33));
        assert_eq!(padded_length(33, 5), Some(33));
        assert_eq!(padded_length(256, 5), Some(257));
        assert_eq!(padded_length(256, 0), Some(256));
        assert_eq!(padded_length(256, 1), Some(257));
        assert_eq!(padded_length(256, 6), None);
        let max = i32::MAX as usize;
        assert_eq!(padded_length(max - 31, 5), Some(max - 30));
        assert_eq!(padded_length(max - 30, 5), Some(max - 30));
        assert_eq!(padded_length(max - 29, 5), None);
    }
}
