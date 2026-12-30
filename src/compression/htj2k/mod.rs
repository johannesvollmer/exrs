//! High-Throughput JPEG 2000 (HTJ2K, ITU-T T.814 | ISO/IEC 15444-15), as
//! `OpenEXR` writes it for `HTJ2K32` and `HTJ2K256`, which are lossless, and
//! for `LJ2K`, which is lossy.
//!
//! Each chunk holds one HTJ2K codestream, which the `htj2k` crate encodes
//! and decodes, behind a short header that maps the codestream's components
//! to the channels of the chunk. This follows `ht_apply_impl` and
//! `ht_undo_impl` in `OpenEXR`'s `internal_ht.cpp`, and `make_channel_map`,
//! `write_header` and `read_header` in `internal_ht_common.cpp`, so that the
//! chunks exrs writes are byte for byte those `OpenEXR` 3.5.4 and later write
//! (`OpenJPH` 0.33.0); earlier 3.4 and 3.5 builds differ only in the
//! `OpenJPH` version that the codestream's first comment names.
//!
//! The chunk header, all fields big-endian:
//!
//! ```text
//! u16  magic                      "HT", or "HL" for LJ2K
//! u32  payload_size               bytes after this field, up to the codestream
//! u16  channel_count
//! u16  file_channel[channel_count]  channel index of each component
//! ..   (rest of the payload, ignored)
//! ..   codestream, from 6 + payload_size to the end of the chunk
//! ```
//!
//! OpenEXR codes HALF channels as signed 16-bit components and FLOAT and
//! UINT channels as 32-bit components, with NLT type 3 on the float ones so
//! that their bit patterns code as integers. The decoder undoes all of that,
//! so each sample comes out as the bits of the channel's sample type.
//!
//! The codestream lists R, G and B first when the channels include such a
//! triplet of one type and sampling, and then uses the reversible colour
//! transform on them, unless a channel is subsampled. Subsampled channels
//! make the codestream planar: each component is coded with its channel's
//! sampling, one after the other.
//!
//! `LJ2K` codes such an R, G and B triplet lossily when its channels are
//! HALF or FLOAT and not subsampled: with the irreversible 9/7 wavelet and
//! colour transforms, and NLT type 4 tables that map the bits of the
//! samples through a transfer function. The tables are in the codestream,
//! so the decoder needs nothing else. Its other channels are coded as
//! above. A lossy codestream not coded planar is padded to a size of 1
//! modulo 32 each way (see [`lj2k::padded_length`]), and the padding is
//! dropped when decoding.
//!
//! `OpenEXR` 3.5.0 and 3.5.1 wrote `LJ2K` chunks with the "HT" magic number,
//! and coded their lossy components without NLT tables: they mapped each
//! sample through the transfer function to a signed integer of the
//! component's depth before coding. Like `OpenEXR` 3.5.2 and later, the
//! decoder reads them and undoes that mapping on the lossy components
//! after decoding the codestream (see [`lj2k::write_legacy_samples`]). exrs
//! writes only the later form.

mod decode;
mod encode;
mod lj2k;

use smallvec::SmallVec;

pub(in crate::compression) use self::{decode::decompress, encode::compress};
use super::{mod_p, sampled_channel_dimensions};
use crate::{
    error::{usize_to_i32, Error, Result},
    math::Vec2,
    meta::attribute::{ChannelDescription, ChannelList, IntegerBounds},
};

/// "HT", the magic number of `HTJ2K32` and `HTJ2K256` chunks
/// (`HeaderMagic::V1` in `OpenEXR`). `OpenEXR` 3.5.0 and 3.5.1 also wrote it
/// on `LJ2K` chunks, which they coded with the transfer function outside the
/// codestream.
const MAGIC: u16 = u16::from_be_bytes(*b"HT");

/// "HL", the magic number of `LJ2K` chunks as `OpenEXR` writes them after
/// 3.5.1 (`HeaderMagic::V2`), with the transfer function in NLT type 4
/// tables of the codestream.
const MAGIC_LJ2K: u16 = u16::from_be_bytes(*b"HL");

/// Bytes of the chunk header before its payload: the magic number and the
/// payload size.
const PREFIX_SIZE: usize = 6;

/// The comment `OpenJPH` writes at the start of every codestream, which names
/// its version. It is informative only: no reader looks at it. exrs names
/// `OpenJPH` 0.33.0, the version the `htj2k` crate ports and that `OpenEXR`
/// 3.5.4 and later bundle, in the form `OpenJPH` writes it, so exrs's chunks
/// match `OpenEXR` 3.5.4 and later byte for byte. (The `htj2k` crate's own
/// default names the crate.) Earlier `OpenEXR` 3.4 and 3.5 builds linked with
/// an older `OpenJPH`, such as 0.32.0, name that one and differ only in these
/// bytes.
const OPENJPH_VERSION_COMMENT: &str = "OpenJPH Ver 0.33.0.";

/// The wavelet decomposition levels `OpenEXR` codes (`HT_NUM_DECOMPS`).
const DECOMPOSITION_LEVELS: u32 = 5;

/// The code-block size `OpenEXR` codes, width and height.
const BLOCK_SIZE: (u32, u32) = (128, 32);

/// Whether `LJ2K` codes each channel in `channels` losslessly, in list order.
///
/// Reuses [`channel_map`] and [`lj2k::lossy_triplet`] directly so this stays in
/// lockstep with [`compress`].
pub(in crate::compression) fn lossless_channels(channels: &ChannelList) -> SmallVec<[bool; 5]> {
    let mut lossless = smallvec![true; channels.list.len()];
    let (rgb, file_channels) = channel_map(channels);
    if lj2k::lossy_triplet(channels, &file_channels, rgb) {
        for &file_channel in &file_channels[..3] {
            lossless[file_channel] = false;
        }
    }
    lossless
}

/// The codestream component order, `make_channel_map` in `OpenEXR`: the file
/// channel of each component, and whether components 0, 1 and 2 are an R, G
/// and B triplet, which the colour transform can then decorrelate.
///
/// A triplet is "R", "G" and "B", or "red", "green" and "blue", in any case
/// and file order, either as whole names or after the last "." of names
/// with one prefix, and of one sample type and sampling. Without one, the
/// components are the channels in file order.
fn channel_map(channels: &ChannelList) -> (bool, Vec<usize>) {
    struct Triplet<'n> {
        names: [&'static [u8]; 3],
        channels: [Option<usize>; 3],
        prefix: Option<&'n [u8]>,
    }

    let mut triplets = [
        Triplet {
            names: [b"r", b"g", b"b"],
            channels: [None; 3],
            prefix: None,
        },
        Triplet {
            names: [b"red", b"green", b"blue"],
            channels: [None; 3],
            prefix: None,
        },
    ];

    // Each channel goes to the first triplet whose prefix it shares (any,
    // until the triplet has a channel) and that still lacks its colour.
    for (index, channel) in channels.list.iter().enumerate() {
        let name = channel.name.bytes();
        let (prefix, suffix) = name
            .iter()
            .rposition(|&byte| byte == b'.')
            .map_or((&name[..0], name), |dot| (&name[..dot], &name[dot + 1..]));

        for triplet in &mut triplets {
            if triplet.prefix.is_some_and(|triplet_prefix| triplet_prefix != prefix) {
                continue;
            }
            let colour = (0..3).find(|&colour| {
                triplet.channels[colour].is_none()
                    && suffix.eq_ignore_ascii_case(triplet.names[colour])
            });
            if let Some(colour) = colour {
                triplet.channels[colour] = Some(index);
                triplet.prefix = Some(prefix);
                break;
            }
        }
    }

    let rgb = triplets.iter().find_map(|triplet| match triplet.channels {
        [Some(r), Some(g), Some(b)] => {
            let [r_channel, g_channel, b_channel] = [r, g, b].map(|index| &channels.list[index]);
            let alike = |other: &ChannelDescription| {
                other.sample_type == r_channel.sample_type && other.sampling == r_channel.sampling
            };
            (alike(g_channel) && alike(b_channel)).then_some([r, g, b])
        }
        _ => None,
    });

    let all = 0..channels.list.len();
    rgb.map_or_else(
        || (false, all.clone().collect()),
        |rgb| {
            let others = all.clone().filter(|index| !rgb.contains(index));
            (true, rgb.iter().copied().chain(others).collect())
        },
    )
}

/// Where the samples of one channel are in an uncompressed chunk.
struct ChannelLayout {
    /// Samples per line.
    width: usize,

    /// The byte offset of each line of the channel, top to bottom.
    lines: Vec<usize>,
}

/// Where the samples of each channel are in an uncompressed chunk, and the
/// size of the chunk in bytes. The chunk holds its lines top to bottom, and
/// each line the channels in order; a channel subsampled vertically has a
/// line only where y is a multiple of its sampling.
fn chunk_layout(
    channels: &ChannelList,
    rectangle: IntegerBounds,
) -> Result<(Vec<ChannelLayout>, usize)> {
    let mut layout = Vec::with_capacity(channels.list.len());
    for channel in &channels.list {
        let (width, line_count) = sampled_channel_dimensions(channel.sampling, rectangle)?;
        layout.push(ChannelLayout {
            width,
            lines: Vec::with_capacity(line_count),
        });
    }

    let mut byte_size = 0_usize;
    if !channels.list.is_empty() {
        for y in rectangle.position.y()..rectangle.end().y() {
            for (channel, channel_layout) in channels.list.iter().zip(&mut layout) {
                if mod_p(y, usize_to_i32(channel.sampling.y(), "sampling")?) != 0 {
                    continue;
                }
                channel_layout.lines.push(byte_size);
                byte_size = channel
                    .sample_type
                    .bytes_per_sample()
                    .checked_mul(channel_layout.width)
                    .and_then(|size| byte_size.checked_add(size))
                    .ok_or_else(|| Error::invalid("chunk size"))?;
            }
        }
    }

    Ok((layout, byte_size))
}

/// Whether `OpenEXR` codes the components one after the other, which it does
/// when any channel is subsampled.
fn is_planar(channels: &ChannelList) -> bool {
    channels.list.iter().any(|channel| channel.sampling != Vec2(1, 1))
}

#[allow(clippy::needless_pass_by_value)] // for `map_err`
fn encoder_error(error: ::htj2k::Error) -> Error {
    Error::unsupported(format!("HTJ2K encoder: {}", error.message()))
}

#[allow(clippy::needless_pass_by_value)] // for `map_err`
fn codestream_error(error: ::htj2k::Error) -> Error {
    Error::invalid(format!("HTJ2K codestream: {}", error.message()))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::meta::attribute::SampleType;

    const H: SampleType = SampleType::F16;
    const F: SampleType = SampleType::F32;
    const U: SampleType = SampleType::U32;

    fn map(list: &[(&str, SampleType, usize)]) -> (bool, Vec<usize>) {
        let channels = list
            .iter()
            .map(|&(name, sample_type, sampling)| ChannelDescription {
                name: name.into(),
                sample_type,
                quantize_linearly: false,
                sampling: Vec2(sampling, sampling),
            })
            .collect();
        channel_map(&ChannelList::new(channels))
    }

    #[test]
    fn rgb_goes_first() {
        let abgr = [("A", H, 1), ("B", H, 1), ("G", H, 1), ("R", H, 1)];
        assert_eq!(map(&abgr), (true, vec![3, 2, 1, 0]));
        let lower = [("b", F, 1), ("g", F, 1), ("r", F, 1), ("z", F, 1)];
        assert_eq!(map(&lower), (true, vec![2, 1, 0, 3]));
        let words = [("Blue", U, 1), ("GREEN", U, 1), ("id", U, 1), ("red", U, 1)];
        assert_eq!(map(&words), (true, vec![3, 1, 0, 2]));
    }

    #[test]
    fn rgb_must_match() {
        // types differ, sampling differs
        assert_eq!(map(&[("B", H, 1), ("G", F, 1), ("R", H, 1)]), (false, vec![0, 1, 2]));
        assert_eq!(map(&[("B", H, 2), ("G", H, 1), ("R", H, 1)]), (false, vec![0, 1, 2]));
        // no blue, and luminance and chroma are no triplet
        assert_eq!(map(&[("G", H, 1), ("R", H, 1)]), (false, vec![0, 1]));
        assert_eq!(map(&[("BY", H, 2), ("RY", H, 2), ("Y", H, 1)]), (false, vec![0, 1, 2]));
        // a colour is a whole name or the suffix after the last "."
        let joined = [("MainB", H, 1), ("MainG", H, 1), ("MainR", H, 1)];
        assert_eq!(map(&joined), (false, vec![0, 1, 2]));
    }

    #[test]
    fn rgb_shares_a_prefix() {
        let layers = [("diffuse.B", H, 1), ("diffuse.G", H, 1), ("diffuse.R", H, 1), ("x.R", H, 1)];
        assert_eq!(map(&layers), (true, vec![2, 1, 0, 3]));
        // the first prefix to match a colour claims the triplet
        let mixed = [("a.B", H, 1), ("b.G", H, 1), ("b.R", H, 1), ("c.B", H, 1)];
        assert_eq!(map(&mixed), (false, vec![0, 1, 2, 3]));
        // the second triplet counts when the first is incomplete
        let words = [("R", H, 1), ("x.blue", F, 1), ("x.green", F, 1), ("x.red", F, 1)];
        assert_eq!(map(&words), (true, vec![3, 2, 1, 0]));
    }

    #[test]
    fn chunk_header_round_trip() {
        let mut chunk = Vec::new();
        encode::write_chunk_header(&mut chunk, MAGIC, &[3, 2, 1, 0]).unwrap();
        assert_eq!(chunk, [b'H', b'T', 0, 0, 0, 10, 0, 4, 0, 3, 0, 2, 0, 1, 0, 0]);
        chunk.extend_from_slice(&[0xFF, 0x4F]);
        let (magic, file_channels, codestream) = decode::read_chunk_header(&chunk, 4).unwrap();
        assert_eq!(magic, MAGIC);
        assert_eq!(file_channels, [3, 2, 1, 0]);
        assert_eq!(codestream, [0xFF, 0x4F]);
    }
}
