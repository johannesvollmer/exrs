//! Encoding of `HTJ2K32`, `HTJ2K256` and `LJ2K` chunks.
//!
//! Follows `ht_apply_impl` in `OpenEXR`'s `internal_ht.cpp` and `write_header`
//! in `internal_ht_common.cpp`.

use std::{convert::TryFrom, io::Write};

use ::htj2k::{codestream::Encoder, params::nonlinearity, types::Point};

use super::{
    channel_map, chunk_layout, encoder_error, is_planar, lj2k, BLOCK_SIZE, DECOMPOSITION_LEVELS,
    MAGIC, MAGIC_LJ2K, OPENJPH_VERSION_COMMENT,
};
use crate::{
    compression::ByteVec,
    error::{Error, Result, UnitResult},
    math::Vec2,
    meta::attribute::{ChannelList, IntegerBounds, SampleType},
};

/// Compresses one chunk of native-endian samples, in the usual layout (see
/// [`decompress`](super::decompress)), into little-endian bytes: the chunk
/// header and an HTJ2K codestream, coded as `OpenEXR`'s `ht_apply_impl` codes
/// it.
///
/// The result may be larger than the samples; the caller stores the
/// samples instead then, as `OpenEXR` does. `None` asks the caller to store
/// them in any case: see [`must_store_raw`].
///
/// `chunk_lines` is the height of a full chunk: 32 for `HTJ2K32` and 256
/// for `HTJ2K256` and `LJ2K`, or the tile height. `lj2k_quality` is the
/// quality of `LJ2K`, and `None` for `HTJ2K32` and `HTJ2K256`.
///
/// Refuses channel sampling that is not a power of two, as `OpenEXR` fails
/// on it: the encoder cannot subsample by other factors with RPCL.
pub(in crate::compression) fn compress(
    channels: &ChannelList,
    uncompressed: &[u8],
    rectangle: IntegerBounds,
    chunk_lines: usize,
    lj2k_quality: Option<f32>,
) -> Result<Option<ByteVec>> {
    for channel in &channels.list {
        let Vec2(x, y) = channel.sampling;
        if !x.is_power_of_two() || !y.is_power_of_two() {
            return Err(Error::unsupported(format!(
                "HTJ2K compression of channel {} sampled {}x{}: HTJ2K, as OpenEXR \
                 writes it, needs sampling factors that are powers of two",
                channel.name, x, y
            )));
        }
    }
    if must_store_raw(channels, chunk_lines) {
        return Ok(None);
    }

    let (layout, byte_size) = chunk_layout(channels, rectangle)?;
    if byte_size != uncompressed.len() {
        return Err(Error::invalid("uncompressed chunk size"));
    }

    let width = rectangle.size.width();
    let height = rectangle.size.height();

    // The codestream gives a component ceil(height / sampling) lines, as
    // the image offset is 0, which must be the lines of its channel. With
    // the sampling dividing the chunk height, they differ only if the data
    // window does not start on a multiple of the sampling, which is invalid.
    for (channel, channel_layout) in channels.list.iter().zip(&layout) {
        if channel_layout.lines.len() != height.div_ceil(channel.sampling.y()) {
            return Err(Error::invalid("data window not aligned to the channel sampling"));
        }
    }

    let (rgb, file_channels) = channel_map(channels);
    let planar = is_planar(channels);
    let lossy = lj2k_quality.and_then(|quality| {
        lj2k::lossy_triplet(channels, &file_channels, rgb).then(|| lj2k::Lossy {
            quality,
            max_linear: lj2k::chunk_max_linear(channels, &file_channels, &layout, uncompressed),
        })
    });

    // A lossy chunk is padded to 1 modulo 32 each way, unless planar or too
    // large to pad, as `ht_apply_impl` does
    let (coded_width, coded_height) = match lossy {
        Some(_) if !planar => lj2k::padded_length(width, DECOMPOSITION_LEVELS)
            .zip(lj2k::padded_length(height, DECOMPOSITION_LEVELS))
            .unwrap_or((width, height)),
        _ => (width, height),
    };
    let padded = (coded_width, coded_height) != (width, height);
    let image_size = Point::new(
        u32::try_from(coded_width).map_err(|_| Error::unsupported("HTJ2K chunk width"))?,
        u32::try_from(coded_height).map_err(|_| Error::unsupported("HTJ2K chunk height"))?,
    );

    let mut compressed = Vec::with_capacity(uncompressed.len());
    let magic = if lj2k_quality.is_some() {
        MAGIC_LJ2K
    } else {
        MAGIC
    };
    write_chunk_header(&mut compressed, magic, &file_channels)?;

    let mut encoder = new_encoder(channels, &file_channels, rgb, planar, image_size, lossy)
        .map_err(encoder_error)?;

    // A padded codestream says so in a comment, so that it describes itself
    // when taken out of the file. No decoder needs it. The text is made
    // without allocating: the padding is at most 31 each way.
    let padding_comment = if padded {
        let mut text = [0_u8; 64];
        let rows = coded_height - height;
        let cols = coded_width - width;
        let mut cursor = &mut text[..];
        write!(cursor, "OpenEXR LJ2K padding: rows={rows} cols={cols}")
            .map_err(|_| Error::invalid("LJ2K padding comment"))?;
        let length = 64 - cursor.len();
        let text = std::str::from_utf8(&text[..length])
            .map_err(|_| Error::invalid("LJ2K padding comment"))?;
        let mut comment = ::htj2k::params::CommentExchange::new();
        comment.set_string(text).map_err(encoder_error)?;
        Some(comment)
    } else {
        None
    };
    encoder.write_headers(&mut compressed, padding_comment.as_slice()).map_err(encoder_error)?;

    // The encoder asks for the lines in the order it codes them: planar,
    // all the lines of one component after the other, or else one line of
    // each component in turn. The lines of padding repeat the last line of
    // the chunk, and the samples of padding the last sample of their line.
    let mut next_line = vec![0_usize; file_channels.len()];
    while let Some((component, line)) = encoder.exchange().map_err(encoder_error)? {
        let component = component as usize;
        let file_channel = file_channels[component];
        let sample_type = channels.list[file_channel].sample_type;
        let channel_layout = &layout[file_channel];

        let index = next_line[component];
        next_line[component] += 1;
        let index = if padded {
            index.min(channel_layout.lines.len().saturating_sub(1))
        } else {
            index
        };
        let start = channel_layout
            .lines
            .get(index)
            .copied()
            .ok_or_else(|| Error::invalid("HTJ2K encoder asked for too many lines"))?;

        let line_width = if padded {
            coded_width
        } else {
            channel_layout.width
        };
        if line.len() != line_width {
            return Err(Error::invalid("HTJ2K encoder line size"));
        }
        let (samples, padding) = line.split_at_mut(channel_layout.width);
        let size = sample_type.bytes_per_sample() * channel_layout.width;
        read_samples(samples, &uncompressed[start..start + size], sample_type);
        if let Some(&last) = samples.last() {
            padding.fill(last);
        }
    }
    encoder.flush(&mut compressed).map_err(encoder_error)?;

    Ok(Some(compressed))
}

/// Whether the chunks must be stored uncompressed because a channel's y
/// sampling is larger than the chunk height or does not divide it.
///
/// `OpenEXR` codes such chunks, but its encoder and decoder disagree on
/// their size: the codestream gives a channel ceil(height / sampling) lines
/// where the chunk may have none, and the decoder refuses a channel with
/// fewer than height / sampling lines, rounded down. So `OpenEXR` writes them
/// without error and then cannot read them, and some hold wrong samples.
/// Uncompressed chunks stay readable by every reader. With power-of-two
/// sampling, this is a y sampling of 64 or more with `HTJ2K32`, or 512 or
/// more with `HTJ2K256` and `LJ2K`.
fn must_store_raw(channels: &ChannelList, chunk_lines: usize) -> bool {
    channels.list.iter().any(|channel| {
        let sampling = channel.sampling.y();
        sampling > chunk_lines || chunk_lines % sampling != 0
    })
}

/// An encoder set up for one chunk with `ht_apply_impl`'s calls, in the
/// same order: 128x32 code blocks, 5 decomposition levels, RPCL, a TLM
/// marker and tile parts at each resolution, at image offset 0, and either
/// lossless (reversible, NLT type 3 on HALF and FLOAT channels) or, with
/// `lossy`, irreversible on components 0, 1 and 2 (NLT type 4) and
/// reversible on the others.
fn new_encoder(
    channels: &ChannelList,
    file_channels: &[usize],
    rgb: bool,
    planar: bool,
    image_size: Point,
    lossy: Option<lj2k::Lossy>,
) -> ::htj2k::Result<Encoder> {
    let mut encoder = Encoder::new();
    encoder.set_version_comment(Some(OPENJPH_VERSION_COMMENT))?;

    // at most 65535 components, which `write_chunk_header` checks
    let component_count = u32::try_from(file_channels.len()).unwrap_or(u32::MAX);
    encoder.access_siz_mut()?.set_num_components(component_count);
    encoder.set_planar(planar)?;
    encoder.request_tlm_marker(true)?;
    encoder.set_tilepart_divisions(true, false)?;

    let cod = encoder.access_cod_mut()?;
    cod.set_color_transform(rgb && !planar);
    cod.set_block_dims(BLOCK_SIZE.0, BLOCK_SIZE.1)?;
    cod.set_num_decomposition(DECOMPOSITION_LEVELS)?;
    cod.set_progression_order("RPCL")?;

    let siz = encoder.access_siz_mut()?;
    siz.set_image_offset(Point::new(0, 0));
    siz.set_image_extent(image_size);

    let float_table = if let Some(lossy) = lossy {
        encoder.access_cod_mut()?.set_reversible(false);
        lj2k::set_quantisation(&mut encoder, lossy, channels.list[file_channels[0]].sample_type)?;
        let cod = encoder.access_cod_mut()?;
        for component in 3..component_count {
            cod.set_reversible_comp(component, true);
        }
        Some(lj2k::float_nlt_table(lossy.max_linear))
    } else {
        encoder.access_cod_mut()?.set_reversible(true);
        None
    };

    for (component, &file_channel) in (0_u32..).zip(file_channels) {
        let channel = &channels.list[file_channel];
        let is_float = channel.sample_type != SampleType::U32;
        if is_float && encoder.access_cod().is_reversible_comp(component) {
            encoder
                .access_nlt_mut()?
                .set_nonlinear_transform(component, nonlinearity::OJPH_NLT_BINARY_COMPLEMENT_NLT)?;
        } else if is_float {
            // the transfer function as a table: OpenEXR's 16-bit table for
            // HALF, and its 32-bit table for the chunk's range for FLOAT
            let (bits, table): (u8, &[u32]) = match channel.sample_type {
                SampleType::F16 => (16, lj2k::half_nlt_table()),
                _ => (
                    32,
                    float_table.as_deref().unwrap_or_else(|| lj2k::float_nlt_table_half_range()),
                ),
            };
            encoder.access_nlt_mut()?.set_nonlinear_transform_lut(
                component,
                bits,
                true,
                0,
                u32::MAX,
                bits,
                // the tables have 513 and 257 points
                u16::try_from(table.len()).unwrap_or(u16::MAX),
                table,
                nonlinearity::OJPH_NLT_BINARY_COMPLEMENT_PLUS_LUT,
                false,
                0,
            )?;
        }

        // sampling above u32::MAX becomes 0, which the encoder refuses
        let sampling = Point::new(
            u32::try_from(channel.sampling.x()).unwrap_or(0),
            u32::try_from(channel.sampling.y()).unwrap_or(0),
        );
        let bit_depth = if channel.sample_type == SampleType::F16 {
            16
        } else {
            32
        };
        encoder.access_siz_mut()?.set_component(component, sampling, bit_depth, is_float)?;
    }

    Ok(encoder)
}

/// Appends the chunk header (see the module documentation) for components
/// coding `file_channels`.
pub(super) fn write_chunk_header(
    target: &mut ByteVec,
    magic: u16,
    file_channels: &[usize],
) -> UnitResult {
    let too_many = || Error::unsupported("HTJ2K compression of more than 65535 channels");
    let count = u16::try_from(file_channels.len()).map_err(|_| too_many())?;

    let payload_size = 2 + 2 * u32::from(count);
    target.extend_from_slice(&magic.to_be_bytes());
    target.extend_from_slice(&payload_size.to_be_bytes());
    target.extend_from_slice(&count.to_be_bytes());
    for &file_channel in file_channels {
        let index = u16::try_from(file_channel).map_err(|_| too_many())?;
        target.extend_from_slice(&index.to_be_bytes());
    }
    Ok(())
}

/// Loads native-endian samples of `sample_type` for the encoder: the bits
/// of each sample in an `i32`, a HALF sample sign-extended from 16 bits.
fn read_samples(target: &mut [i32], source: &[u8], sample_type: SampleType) {
    match sample_type {
        SampleType::F16 => {
            for (sample, bytes) in target.iter_mut().zip(source.chunks_exact(2)) {
                *sample = i32::from(i16::from_ne_bytes([bytes[0], bytes[1]]));
            }
        }
        SampleType::F32 | SampleType::U32 => {
            for (sample, bytes) in target.iter_mut().zip(source.chunks_exact(4)) {
                *sample = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
        }
    }
}
