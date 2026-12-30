//! Decoding of `HTJ2K32`, `HTJ2K256` and `LJ2K` chunks, including legacy
//! `OpenEXR` 3.5.0 and 3.5.1 `LJ2K` chunks.
//!
//! Follows `ht_undo_impl` and `decode_line` in `OpenEXR`'s `internal_ht.cpp`
//! and `read_header` in `internal_ht_common.cpp`.

use std::convert::TryFrom;

use super::{chunk_layout, codestream_error, is_planar, lj2k, MAGIC, MAGIC_LJ2K, PREFIX_SIZE};
use crate::{
    compression::ByteVec,
    error::{Error, Result, UnitResult},
    math::Vec2,
    meta::attribute::{ChannelList, IntegerBounds, SampleType},
};

/// Bounds what the codestream decoder may allocate for one channel, besides
/// [`MEMORY_PER_CHANNEL_COLUMN`] for each pixel of the chunk's width.
///
/// For each component the decoder holds one row of code blocks per
/// subband, each sized to the tallest row of blocks in its subband, plus a
/// few lines per resolution. So it grows with the chunk width and with the
/// smaller of the chunk height and the nominal block height. With 64-bit
/// samples (FLOAT and UINT channels) and 5 decomposition levels, a 32-line
/// chunk needs about 350 bytes per pixel of width whatever the block size,
/// and a 256-line chunk about 0.8 KiB with OpenEXR's 128x32 blocks and up to
/// 2.2 KiB with blocks 256 high. 32-bit samples (HALF) need about half.
///
/// The limit covers every block size for the chunk heights exrs and OpenEXR
/// use, while stopping a damaged codestream from claiming far more memory
/// than the chunk could need. Only blocks 256 or more high in chunks of 512
/// lines or more, which no OpenEXR compression method produces, may be
/// refused in wide chunks.
const MEMORY_PER_CHANNEL: u64 = 4 << 20;

/// See [`MEMORY_PER_CHANNEL`].
const MEMORY_PER_CHANNEL_COLUMN: u64 = 4 << 10;

/// Decompresses one chunk into a new buffer of native-endian samples, in the
/// usual layout: line by line, and within each line the channels in order.
///
/// `lj2k` tells `LJ2K` chunks from `HTJ2K32` and `HTJ2K256` ones, which
/// differ in their magic number.
pub(in crate::compression) fn decompress(
    channels: &ChannelList,
    compressed: ByteVec,
    rectangle: IntegerBounds,
    expected_byte_size: usize,
    lj2k: bool,
) -> Result<ByteVec> {
    let mut decompressed = vec![0_u8; expected_byte_size];
    decompress_into(channels, &compressed, rectangle, &mut decompressed, lj2k)?;
    Ok(decompressed)
}

/// Decompresses one chunk into `decompressed`, which must be exactly the
/// size of the chunk's samples. See [`decompress`].
fn decompress_into(
    channels: &ChannelList,
    compressed: &[u8],
    rectangle: IntegerBounds,
    decompressed: &mut [u8],
    lj2k: bool,
) -> UnitResult {
    let channel_count = channels.list.len();
    let width = rectangle.size.width();
    let height = rectangle.size.height();

    let (magic, file_channels, codestream) = read_chunk_header(compressed, channel_count)?;
    // An LJ2K chunk with the "HT" magic number is one of OpenEXR 3.5.0 or
    // 3.5.1, whose lossy components hold samples mapped through the legacy
    // transfer function (see `lj2k::write_legacy_samples`)
    let legacy = match (magic, lj2k) {
        (MAGIC, false) | (MAGIC_LJ2K, true) => false,
        (MAGIC, true) => true,
        _ => return Err(Error::invalid("HTJ2K chunk header magic number")),
    };

    let (layout, byte_size) = chunk_layout(channels, rectangle)?;
    if byte_size != decompressed.len() {
        return Err(Error::invalid("decompressed chunk size"));
    }
    if decompressed.is_empty() {
        return Ok(());
    }

    let mut decoder = ::htj2k::codestream::Codestream::new();
    let memory_limit = (width as u64)
        .saturating_mul(MEMORY_PER_CHANNEL_COLUMN)
        .saturating_add(MEMORY_PER_CHANNEL)
        .saturating_mul(channel_count as u64);
    decoder.set_memory_limit(memory_limit);
    decoder.read_headers(codestream).map_err(codestream_error)?;

    // The codestream is either exactly the chunk, or, coded lossily, the
    // chunk padded to the size `padded_length` gives (see there).
    let siz = decoder.access_siz();
    let extent = siz.get_image_extent();
    let offset = siz.get_image_offset();
    let image_size = extent.x.checked_sub(offset.x).zip(extent.y.checked_sub(offset.y));
    let Some((image_width, image_height)) = image_size.map(|(w, h)| (w as usize, h as usize))
    else {
        return Err(Error::invalid("HTJ2K image size does not match the chunk"));
    };
    if siz.get_num_components() as usize != channel_count {
        return Err(Error::invalid("HTJ2K component count does not match the channels"));
    }

    let planar = is_planar(channels);
    let padded = (image_width, image_height) != (width, height);
    if padded {
        // As `ht_undo_impl`: only an irreversible codestream may be padded,
        // with no more decomposition levels than OpenEXR codes, which bounds
        // the padding, and never with subsampled channels.
        let cod = decoder.access_cod();
        let levels = cod.get_num_decompositions();
        if cod.is_reversible()
            || planar
            || Some(image_width) != lj2k::padded_length(width, levels)
            || Some(image_height) != lj2k::padded_length(height, levels)
        {
            return Err(Error::invalid("HTJ2K image size does not match the chunk"));
        }
    }

    // Each component must have the sampling and the size of its channel.
    // OpenEXR codes a chunk at image offset 0, so a component has
    // ceil(size / sampling) samples each way, which is the size of the
    // channel when the chunk starts on a multiple of its sampling. In a
    // padded codestream no channel is subsampled, and every component has
    // the padded size.
    for (component, &file_channel) in (0_u32..).zip(&file_channels) {
        let sampling = siz.get_downsampling(component);
        let channel_layout = &layout[file_channel];
        let (component_width, component_height) = if padded {
            (image_width, image_height)
        } else {
            (channel_layout.width, channel_layout.lines.len())
        };
        if Vec2(sampling.x as usize, sampling.y as usize) != channels.list[file_channel].sampling
            || siz.get_recon_width(component) as usize != component_width
            || siz.get_recon_height(component) as usize != component_height
        {
            return Err(Error::invalid("HTJ2K component size does not match the chunk"));
        }
    }

    // OpenEXR codes subsampled channels one after the other, and otherwise
    // one line of each component in turn, which is one line of the chunk.
    decoder.set_planar(planar);
    decoder.create().map_err(codestream_error)?;

    // `line` is `None` for the lines of padding, which are dropped.
    let mut pull_line = |component: usize, line: Option<usize>| -> UnitResult {
        // as `ht_undo_impl`: by the coding of the component, whatever its
        // channel (`read_chunk_header` bounds the components to u16)
        let legacy_lossy = legacy
            && !decoder
                .access_cod()
                .is_reversible_comp(u32::try_from(component).unwrap_or(u32::MAX));
        let (pulled, samples) = decoder
            .pull()
            .map_err(codestream_error)?
            .ok_or_else(|| Error::invalid("HTJ2K codestream ended early"))?;
        if pulled as usize != component || !samples.is_i32() {
            return Err(Error::invalid("HTJ2K line order"));
        }
        let Some(line) = line else {
            return Ok(());
        };

        let file_channel = file_channels[component];
        let channel_layout = &layout[file_channel];
        let samples = samples
            .i32()
            .get(..channel_layout.width)
            .ok_or_else(|| Error::invalid("HTJ2K line size"))?;

        let sample_type = channels.list[file_channel].sample_type;
        let start = channel_layout.lines[line];
        let size = sample_type.bytes_per_sample() * channel_layout.width;
        let target = &mut decompressed[start..start + size];
        write_samples(target, samples, sample_type, legacy_lossy);
        Ok(())
    };

    if planar {
        for (component, &file_channel) in file_channels.iter().enumerate() {
            for line in 0..layout[file_channel].lines.len() {
                pull_line(component, Some(line))?;
            }
        }
    } else {
        for line in 0..image_height {
            let line = (line < height).then_some(line);
            for component in 0..channel_count {
                pull_line(component, line)?;
            }
        }
    }

    Ok(())
}

/// Reads the chunk header. Returns its magic number, the file channel of
/// each codestream component and the codestream.
pub(super) fn read_chunk_header(
    compressed: &[u8],
    channel_count: usize,
) -> Result<(u16, Vec<usize>, &[u8])> {
    let mut remaining = compressed;
    let mut take = |count: usize| {
        if remaining.len() < count {
            return Err(Error::invalid("HTJ2K chunk header"));
        }
        let (taken, rest) = remaining.split_at(count);
        remaining = rest;
        Ok(taken)
    };
    let read_u16 = |bytes: &[u8]| u16::from_be_bytes([bytes[0], bytes[1]]);

    let magic = read_u16(take(2)?);
    if magic != MAGIC && magic != MAGIC_LJ2K {
        return Err(Error::invalid("HTJ2K chunk header magic number"));
    }
    let payload = take(4)?;
    let payload_size = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let codestream_start = (payload_size as usize)
        .checked_add(PREFIX_SIZE)
        .filter(|&start| start <= compressed.len())
        .ok_or_else(|| Error::invalid("HTJ2K chunk header size"))?;

    let count = usize::from(read_u16(take(2)?));
    if count != channel_count {
        return Err(Error::invalid("HTJ2K channel count does not match the header"));
    }

    // a permutation of the channels
    let mut file_channels = Vec::with_capacity(count);
    let mut seen = vec![false; count];
    for _ in 0..count {
        let index = usize::from(read_u16(take(2)?));
        if index >= count || seen[index] {
            return Err(Error::invalid("HTJ2K channel map"));
        }
        seen[index] = true;
        file_channels.push(index);
    }

    let codestream = &compressed[codestream_start..];
    if codestream.is_empty() {
        return Err(Error::invalid("HTJ2K codestream missing"));
    }
    Ok((magic, file_channels, codestream))
}

/// Stores decoded samples as native-endian samples of `sample_type`. The
/// decoder returns the bits of each sample in an `i32`; a HALF sample is in
/// its low 16 bits. `legacy_lossy` says the samples are those of a lossy
/// component of a legacy `LJ2K` chunk instead: see
/// [`lj2k::write_legacy_samples`].
fn write_samples(target: &mut [u8], samples: &[i32], sample_type: SampleType, legacy_lossy: bool) {
    if legacy_lossy {
        return lj2k::write_legacy_samples(target, samples, sample_type);
    }
    match sample_type {
        SampleType::F16 => {
            for (bytes, &sample) in target.chunks_exact_mut(2).zip(samples) {
                bytes.copy_from_slice(&(sample as u16).to_ne_bytes());
            }
        }
        SampleType::F32 | SampleType::U32 => {
            for (bytes, &sample) in target.chunks_exact_mut(4).zip(samples) {
                bytes.copy_from_slice(&(sample as u32).to_ne_bytes());
            }
        }
    }
}
