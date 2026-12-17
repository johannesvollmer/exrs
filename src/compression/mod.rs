//! Contains the compression attribute definition
//! and methods to compress and decompress data.

// private modules make non-breaking changes easier
mod b44;
mod htj2k;

// public only for benchmarking
#[doc(hidden)]
pub mod dwa;

mod piz;
mod pxr24;
mod rle;
mod zip;

use std::convert::{TryFrom, TryInto};

use smallvec::SmallVec;

use crate::{
    error::{usize_to_i32, Error, Result, UnitResult},
    math::Vec2,
    meta::{
        attribute::{ChannelList, IntegerBounds, SampleType},
        header::Header,
    },
};

/// A byte vector.
pub type ByteVec = Vec<u8>;

/// A byte slice.
pub type Bytes<'s> = &'s [u8];

/// Specifies which compression method to use.
///
/// Use uncompressed data for fastest loading and writing speeds.
/// Use RLE compression for fast loading and writing with slight memory savings.
/// Use ZIP compression for slow processing with large memory savings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Compression {
    /// Store uncompressed values.
    /// Produces large files that can be read and written very quickly.
    /// Consider using RLE instead, as it provides some compression with almost
    /// equivalent speed.
    Uncompressed,

    /// Produces slightly smaller files
    /// that can still be read and written rather quickly.
    /// The compressed file size is usually between 60 and 75 percent of the
    /// uncompressed size. Works best for images with large flat areas, such
    /// as masks and abstract graphics. This compression method is lossless.
    RLE,

    /// Uses ZIP compression to compress each line. Slowly produces small images
    /// which can be read with moderate speed. This compression method is
    /// lossless. Might be slightly faster but larger than `ZIP16´.
    ZIP1, /* TODO ZIP { individual_lines: bool, compression_level: Option<u8> }  // TODO
           * specify zip compression level? */
    /// Uses ZIP compression to compress blocks of 16 lines. Slowly produces
    /// small images which can be read with moderate speed. This compression
    /// method is lossless. Might be slightly slower but smaller than
    /// `ZIP1´.
    ZIP16, // TODO collapse with ZIP1

    /// PIZ compression works well for noisy and natural images. Works better
    /// with larger tiles. Only supported for flat images, but not for deep
    /// data. This compression method is lossless.
    // A wavelet transform is applied to the pixel data, and the result is Huffman-
    // encoded. This scheme tends to provide the best compression ratio for the types of
    // images that are typically processed at Industrial Light & Magic. Files are
    // compressed and decompressed at roughly the same speed. For photographic
    // images with film grain, the files are reduced to between 35 and 55 percent of their
    // uncompressed size.
    // PIZ compression works well for scan-line based files, and also for tiled files with
    // large tiles, but small tiles do not shrink much. (PIZ-compressed data start with a
    // relatively long header; if the input to the compressor is short, adding the header
    // tends to offset any size reduction of the input.)
    PIZ,

    /// Like `ZIP1`, but reduces precision of `f32` images to `f24`.
    /// Therefore, this is lossless compression for `f16` and `u32` data, lossy
    /// compression for `f32` data. This compression method works well for
    /// depth buffers and similar images, where the possible range of values
    /// is very large, but where full 32-bit floating-point accuracy is not
    /// necessary. Rounding improves compression significantly by
    /// eliminating the pixels' 8 least significant bits, which tend to be
    /// very noisy, and therefore difficult to compress. This produces
    /// really small image files. Only supported for flat images, not for deep
    /// data.
    // After reducing 32-bit floating-point data to 24 bits by rounding (while leaving 16-bit
    // floating-point data unchanged), differences between horizontally adjacent pixels
    // are compressed with zlib, similar to ZIP. PXR24 compression preserves image
    // channels of type HALF and UINT exactly, but the relative error of FLOAT data
    // increases to about ???.
    PXR24, // TODO specify zip compression level?

    /// This is a lossy compression method for f16 images.
    /// It's the predecessor of the `B44A` compression,
    /// which has improved compression rates for uniformly colored areas.
    /// You should probably use `B44A` instead of the plain `B44`.
    ///
    /// Only supported for flat images, not for deep data.
    // lossy 4-by-4 pixel block compression,
    // flat fields are compressed more
    // Channels of type HALF are split into blocks of four by four pixels or 32 bytes. Each
    // block is then packed into 14 bytes, reducing the data to 44 percent of their
    // uncompressed size. When B44 compression is applied to RGB images in
    // combination with luminance/chroma encoding (see below), the size of the
    // compressed pixels is about 22 percent of the size of the original RGB data.
    // Channels of type UINT or FLOAT are not compressed.
    // Decoding is fast enough to allow real-time playback of B44-compressed OpenEXR
    // image sequences on commodity hardware.
    // The size of a B44-compressed file depends on the number of pixels in the image,
    // but not on the data in the pixels. All images with the same resolution and the same
    // set of channels have the same size. This can be advantageous for systems that
    // support real-time playback of image sequences; the predictable file size makes it
    // easier to allocate space on storage media efficiently.
    // B44 compression is only supported for flat images.
    B44, // TODO B44 { optimize_uniform_areas: bool }

    /// This is a lossy compression method for f16 images.
    /// All f32 and u32 channels will be stored without compression.
    /// All the f16 pixels are divided into 4x4 blocks.
    /// Each block is then compressed as a whole.
    ///
    /// The 32 bytes of a block will require only ~14 bytes after compression,
    /// independent of the actual pixel contents. With chroma subsampling,
    /// a block will be compressed to ~7 bytes.
    /// Uniformly colored blocks will be compressed to ~3 bytes.
    ///
    /// The 512 bytes of an f32 block will not be compressed at all.
    ///
    /// Should be fast enough for realtime playback.
    /// Only supported for flat images, not for deep data.
    B44A, // TODO collapse with B44

    /// Lossy DCT-based compression (DreamWorks Animation), 32 scanlines per
    /// block. Partial buffer access friendly.
    /// Decoding support is implemented. Encoding is not implemented and returns
    /// an error.
    DWAA(Option<f32>),

    /// Lossy DCT-based compression (DreamWorks Animation), 256 scanlines per
    /// block. Better compression ratio for full frames.
    /// Decoding support is implemented. Encoding is not implemented and returns
    /// an error.
    DWAB(Option<f32>),

    /// Lossless High-Throughput JPEG 2000 (HTJ2K), 32 scanlines per block.
    /// Introduced in OpenEXR 3.4. exrs writes, byte for byte, the chunks
    /// `OpenEXR` 3.5.4 and later write (`OpenJPH` 0.33.0); earlier 3.4 and
    /// 3.5 builds differ only in the `OpenJPH` version their comment names.
    /// Chunks that would not be smaller are stored uncompressed, as are all
    /// chunks of a layer with a channel whose y sampling is larger than the
    /// block height, which `OpenEXR` could not read back. Sampling that is
    /// not a power of two cannot be written.
    HTJ2K32,

    /// Lossless High-Throughput JPEG 2000 (HTJ2K), 256 scanlines per block.
    /// Introduced in OpenEXR 3.4. exrs writes, byte for byte, the chunks
    /// `OpenEXR` 3.5.4 and later write (`OpenJPH` 0.33.0); earlier 3.4 and
    /// 3.5 builds differ only in the `OpenJPH` version their comment names.
    /// Chunks that would not be smaller are stored uncompressed, as are all
    /// chunks of a layer with a channel whose y sampling is larger than the
    /// block height, which `OpenEXR` could not read back. Sampling that is
    /// not a power of two cannot be written.
    HTJ2K256,

    /// Lossy High-Throughput JPEG 2000 (`LJ2K`), 256 scanlines per block,
    /// with the quality level `OpenEXR` codes the chunks with, from 1 to 150.
    /// `None` means `OpenEXR`'s default quality, 110. Introduced in
    /// `OpenEXR` 3.5.
    ///
    /// Only an R, G and B triplet of HALF or FLOAT channels, not subsampled,
    /// is coded lossily, with the irreversible wavelet and colour transforms.
    /// Every other channel, and all channels of a layer without such a
    /// triplet, is coded losslessly, as with `HTJ2K256`.
    ///
    /// The quality is a setting of the writer, not part of the file: reading
    /// gives `None`. A quality that is not finite or not within 1 to 150 is
    /// an error when writing.
    ///
    /// The `LJ2K` files of every `OpenEXR` version are read: those of 3.5.2
    /// and later (tested with 3.5.5), and those of 3.5.0 and 3.5.1, which
    /// apply the transfer function outside the codestream and which are
    /// decoded as later versions of `OpenEXR` decode them (tested with
    /// 3.5.1). exrs writes the chunks of 3.5.2 and later, which 3.5.0 and
    /// 3.5.1 cannot read.
    LJ2K(Option<f32>),
}

impl Compression {
    /// The quality `OpenEXR` codes `LJ2K` with when none is given.
    pub const DEFAULT_LJ2K_QUALITY: f32 = 110.0;
    /// The highest quality level of `LJ2K`.
    pub const MAX_LJ2K_QUALITY: f32 = 150.0;
    /// The lowest quality level of `LJ2K`.
    pub const MIN_LJ2K_QUALITY: f32 = 1.0;

    /// The quality `LJ2K` chunks are written with, if this is `LJ2K`: the one
    /// given, or the default. An error if the one given is not finite or not
    /// within 1 to 150, as `OpenEXR` refuses it.
    pub(crate) fn lj2k_quality(self) -> Result<Option<f32>> {
        match self {
            Self::LJ2K(quality) => {
                let quality = quality.unwrap_or(Self::DEFAULT_LJ2K_QUALITY);
                if quality.is_finite()
                    && (Self::MIN_LJ2K_QUALITY..=Self::MAX_LJ2K_QUALITY).contains(&quality)
                {
                    Ok(Some(quality))
                } else {
                    Err(Error::invalid(format!(
                        "LJ2K quality {quality}: must be within {} and {}",
                        Self::MIN_LJ2K_QUALITY,
                        Self::MAX_LJ2K_QUALITY
                    )))
                }
            }
            _ => Ok(None),
        }
    }
}

impl std::fmt::Display for Compression {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} compression",
            match self {
                Self::Uncompressed => "no",
                Self::RLE => "rle",
                Self::ZIP1 => "zip line",
                Self::ZIP16 => "zip block",
                Self::B44 => "b44",
                Self::B44A => "b44a",
                Self::DWAA(_) => "dwaa",
                Self::DWAB(_) => "dwab",
                Self::PIZ => "piz",
                Self::PXR24 => "pxr24",
                Self::HTJ2K32 => "ht j2k 32",
                Self::HTJ2K256 => "ht j2k 256",
                Self::LJ2K(_) => "lj2k",
            }
        )
    }
}

impl Compression {
    /// Compress the image section, converting from native endian into with
    /// little-endian format.
    pub fn compress_image_section_to_le(
        self,
        header: &Header,
        uncompressed_native_endian: ByteVec,
        pixel_section: IntegerBounds,
    ) -> Result<ByteVec> {
        let max_tile_size = header.max_block_pixel_size();

        assert!(
            pixel_section.validate(Some(max_tile_size)).is_ok(),
            "decompress tile coordinate bug"
        );
        if header.deep {
            assert!(self.supports_deep_data());
        }

        use self::Compression::*;
        let compressed_little_endian = match self {
            Uncompressed => {
                return convert_current_to_little_endian(
                    uncompressed_native_endian,
                    &header.channels,
                    pixel_section,
                );
            }

            // we need to clone here, because we might have to fallback to the
            // uncompressed data later (when compressed data is larger than raw
            // data)
            ZIP16 => zip::compress_bytes(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
            ),
            ZIP1 => zip::compress_bytes(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
            ),
            RLE => rle::compress_bytes(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
            ),
            PIZ => {
                piz::compress(&header.channels, uncompressed_native_endian.clone(), pixel_section)
            }
            PXR24 => {
                pxr24::compress(&header.channels, uncompressed_native_endian.clone(), pixel_section)
            }
            B44 => b44::compress(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
                false,
            ),
            B44A => b44::compress(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
                true,
            ),
            DWAA(level) | DWAB(level) => dwa::compress(
                &header.channels,
                uncompressed_native_endian.clone(),
                pixel_section,
                level,
            ),
            // the error is returned as it is, as its message tells the user
            // what cannot be compressed
            HTJ2K32 | HTJ2K256 | LJ2K(_) => match htj2k::compress(
                &header.channels,
                &uncompressed_native_endian,
                pixel_section,
                max_tile_size.height(),
                self.lj2k_quality()?,
            )? {
                Some(compressed) => Ok(compressed),
                // `None` means `must_store_raw` (OpenEXR could not read the
                // chunk back), not a size check; the "smaller than raw" check
                // is the shared one below.
                None => {
                    return convert_current_to_little_endian(
                        uncompressed_native_endian,
                        &header.channels,
                        pixel_section,
                    )
                }
            },
        };

        let compressed_little_endian = compressed_little_endian
            .map_err(|_| Error::invalid(format!("pixels cannot be compressed ({self})")))?;

        if self == Uncompressed || compressed_little_endian.len() < uncompressed_native_endian.len()
        {
            // only write compressed if it actually is smaller than raw
            Ok(compressed_little_endian)
        } else {
            // if we do not use compression, manually convert uncompressed data
            convert_current_to_little_endian(
                uncompressed_native_endian,
                &header.channels,
                pixel_section,
            )
        }
    }

    /// Decompress the image section from bytes of little-endian format,
    /// returning native-endian format.
    pub fn decompress_image_section_from_le(
        self,
        header: &Header,
        compressed_le: ByteVec,
        pixel_section: IntegerBounds,
        pedantic: bool,
    ) -> Result<ByteVec> {
        let max_tile_size = header.max_block_pixel_size();

        assert!(
            pixel_section.validate(Some(max_tile_size)).is_ok(),
            "decompress tile coordinate bug"
        );
        if header.deep {
            assert!(self.supports_deep_data());
        }

        let expected_byte_size = uncompressed_byte_size(&header.channels, pixel_section)?;

        // note: always true where self == Uncompressed
        if compressed_le.len() == expected_byte_size {
            // the compressed data was larger than the raw data, so the small
            // raw data has been written
            convert_little_endian_to_current(compressed_le, &header.channels, pixel_section)
        } else {
            use self::Compression::*;
            let bytes_ne = match self {
                Uncompressed => {
                    convert_little_endian_to_current(compressed_le, &header.channels, pixel_section)
                }
                ZIP16 => zip::decompress_bytes(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                ZIP1 => zip::decompress_bytes(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                RLE => rle::decompress_bytes(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                PIZ => piz::decompress(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                PXR24 => pxr24::decompress(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                B44 | B44A => b44::decompress(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                DWAA(_) | DWAB(_) => dwa::decompress(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    pedantic,
                ),
                HTJ2K32 | HTJ2K256 | LJ2K(_) => htj2k::decompress(
                    &header.channels,
                    compressed_le,
                    pixel_section,
                    expected_byte_size,
                    matches!(self, LJ2K(_)),
                ),
            };

            // map all errors to compression errors
            let bytes_ne = bytes_ne.map_err(|decompression_error| match decompression_error {
                Error::NotSupported(message) => Error::unsupported(format!(
                    "yet unimplemented compression special case ({message})"
                )),

                error => Error::invalid(format!("compressed {self:?} data ({error})")),
            })?;

            if bytes_ne.len() == expected_byte_size {
                Ok(bytes_ne)
            } else {
                Err(Error::invalid("decompressed data"))
            }
        }
    }

    /// For scan line images and deep scan line images, one or more scan lines
    /// may be stored together as a scan line block. The number of scan
    /// lines per block depends on how the pixel data are compressed.
    pub const fn scan_lines_per_block(self) -> usize {
        use self::Compression::*;
        match self {
            Uncompressed | RLE | ZIP1 => 1,
            ZIP16 | PXR24 => 16,
            PIZ | B44 | B44A | DWAA(_) | HTJ2K32 => 32,
            DWAB(_) | HTJ2K256 | LJ2K(_) => 256,
        }
    }

    /// Deep data can only be compressed using RLE or ZIP compression.
    pub const fn supports_deep_data(self) -> bool {
        use self::Compression::*;
        match self {
            Uncompressed | RLE | ZIP1 => true,

            ZIP16 | PXR24 | PIZ | B44 | B44A | DWAA(_) | DWAB(_) | HTJ2K256 | HTJ2K32 | LJ2K(_) => {
                false
            }
        }
    }

    /// Most compression methods will reconstruct the exact pixel bytes,
    /// but some might throw away unimportant data for specific types of
    /// samples.
    ///
    /// `LJ2K` is lossless for UINT samples only: it codes HALF and FLOAT
    /// channels lossily when they form an R, G and B triplet, and never
    /// codes UINT channels so.
    pub fn is_lossless_for(self, sample_type: SampleType) -> bool {
        use self::Compression::*;
        match self {
            PXR24 => sample_type != SampleType::F32, // pxr reduces f32 to f24
            // B44 only compresses f16 values; other sample types are left
            // uncompressed.
            B44 | B44A => sample_type != SampleType::F16,
            Uncompressed | RLE | ZIP1 | ZIP16 | PIZ | HTJ2K32 | HTJ2K256 => true,
            // LJ2K codes UINT channels losslessly, and HALF and FLOAT channels
            // lossily when they are an R, G and B triplet
            LJ2K(_) => sample_type == SampleType::U32,
            DWAB(_) | DWAA(_) => false,
        }
    }

    /// Whether each channel in `channels` is coded losslessly by this
    /// compression method, returning one flag per channel in list order.
    ///
    /// For `LJ2K`, which channels are coded lossily is the writer's choice,
    /// not part of the file format. This function describes how exrs writes,
    /// following `OpenEXR` 3.5's `make_channel_map`: only the first matching
    /// R, G and B triplet of HALF or FLOAT channels with 1x1 sampling is
    /// coded lossily, and every other channel is coded losslessly. This holds
    /// for files written under the same rules; a file from another writer may
    /// differ, and only its chunk data shows which components are irreversible.
    /// `OpenEXR` itself only has a per-method `exr_compression_is_lossy`
    /// query.
    ///
    /// For `DWAA` and `DWAB`, this returns `false` conservatively (matching
    /// [`is_lossless_for`](Self::is_lossless_for)), because DWA chunks can
    /// carry custom per-chunk channel classification rules. For every other
    /// method, each flag matches `self.is_lossless_for(channel.sample_type)`.
    #[must_use]
    pub fn is_lossless_for_channels(self, channels: &ChannelList) -> SmallVec<[bool; 5]> {
        match self {
            Self::LJ2K(_) => htj2k::lossless_channels(channels),
            _ => channels
                .list
                .iter()
                .map(|channel| self.is_lossless_for(channel.sample_type))
                .collect(),
        }
    }

    /// Most compression methods will reconstruct the exact pixel bytes,
    /// but some might throw away unimportant data in some cases.
    pub fn may_loose_data(self) -> bool {
        use self::Compression::*;
        match self {
            Uncompressed | RLE | ZIP1 | ZIP16 | PIZ | HTJ2K32 | HTJ2K256 => false,
            PXR24 | B44 | B44A | DWAB(_) | DWAA(_) | LJ2K(_) => true,
        }
    }

    /// Most compression methods will reconstruct the exact pixel bytes,
    /// but some might replace NaN with zeroes.
    /// This might also depend on the sample type of the pixels.
    /// Even a compression method that supports NaN might change the bit
    /// patterns of those NaNs.
    pub fn supports_nan(self) -> bool {
        use self::Compression::*;
        match self {
            B44A | DWAB(_) | DWAA(_) | LJ2K(_) => false,
            Uncompressed | PXR24 | RLE | ZIP1 | ZIP16 | PIZ | B44 | HTJ2K32 | HTJ2K256 => true,
        }
    }

    /// Most compression methods will reconstruct the exact pixel and NaN bits,
    /// but some might replace NaN bits with other NaN bits.
    /// This might also depend on the sample type of the pixels.
    pub fn preserves_nan_bits(self) -> bool {
        use self::Compression::*;
        match self {
            B44A | PXR24 | DWAB(_) | DWAA(_) | LJ2K(_) => false,
            B44 | Uncompressed | RLE | ZIP1 | ZIP16 | PIZ | HTJ2K32 | HTJ2K256 => true,
        }
    }
}

/// The samples per line and number of lines a channel with `sampling` has in
/// `section`, validated against the section's bounds without allocating.
///
/// Both sampling factors must be non-zero, x sampling must divide both the
/// section's x position and width, and the section's y range must fit in
/// `i32`. Lines are counted where `mod_p(y, sampling.y()) == 0`, matching
/// `OpenEXR`'s `numSamples`, in O(1) time.
fn sampled_channel_dimensions(
    sampling: Vec2<usize>,
    section: IntegerBounds,
) -> Result<(usize, usize)> {
    if sampling.x() == 0 || sampling.y() == 0 {
        return Err(Error::invalid("zero channel sampling"));
    }

    let sampling_x = usize_to_i32(sampling.x(), "sampling")?;
    let sampling_y = usize_to_i32(sampling.y(), "sampling")?;

    if section.size.width() % sampling.x() != 0 || mod_p(section.position.x(), sampling_x) != 0 {
        return Err(Error::invalid("channel sampling does not divide the chunk"));
    }
    let samples_per_line = section.size.width() / sampling.x();

    let height = usize_to_i32(section.size.height(), "section height")?;
    let y_start = section.position.y();
    let y_end = y_start.checked_add(height).ok_or_else(|| Error::invalid("section y range"))?;

    let lines = if height == 0 {
        0
    } else {
        // OpenEXR's `numSamples(s, a, b)` for the inclusive range a..=b:
        // div_p(b, s) - div_p(a, s) + (mod_p(a, s) == 0 ? 1 : 0)
        let y_last = y_end - 1;
        let first = i64::from(div_p(y_start, sampling_y));
        let last = i64::from(div_p(y_last, sampling_y));
        let count = last - first + i64::from(mod_p(y_start, sampling_y) == 0);
        usize::try_from(count).map_err(|_| Error::invalid("section line count"))?
    };

    Ok((samples_per_line, lines))
}

/// The size in bytes of the uncompressed samples of a section. A channel
/// subsampled vertically has a line only where y is a multiple of its
/// sampling, and a channel subsampled horizontally has fewer samples per
/// line.
fn uncompressed_byte_size(channels: &ChannelList, section: IntegerBounds) -> Result<usize> {
    if channels.list.iter().all(|channel| channel.sampling == Vec2(1, 1)) {
        return section
            .size
            .width()
            .checked_mul(section.size.height())
            .and_then(|area| area.checked_mul(channels.bytes_per_pixel))
            .ok_or_else(|| Error::invalid("chunk size"));
    }

    let mut byte_size = 0_usize;
    for channel in &channels.list {
        let (samples_per_line, lines) = sampled_channel_dimensions(channel.sampling, section)?;
        let channel_bytes = lines
            .checked_mul(samples_per_line)
            .and_then(|samples| samples.checked_mul(channel.sample_type.bytes_per_sample()))
            .ok_or_else(|| Error::invalid("chunk size"))?;
        byte_size =
            byte_size.checked_add(channel_bytes).ok_or_else(|| Error::invalid("chunk size"))?;
    }
    Ok(byte_size)
}

// see https://github.com/AcademySoftwareFoundation/openexr/blob/6a9f8af6e89547bcd370ae3cec2b12849eee0b54/OpenEXR/IlmImf/ImfMisc.cpp#L1456-L1541

#[allow(unused)] // allows the extra parameters to be unused
fn convert_current_to_little_endian(
    mut bytes: ByteVec,
    channels: &ChannelList,
    rectangle: IntegerBounds,
) -> Result<ByteVec> {
    #[cfg(target_endian = "big")]
    reverse_block_endianness(&mut bytes, channels, rectangle)?;

    Ok(bytes)
}

#[allow(unused)] // allows the extra parameters to be unused
fn convert_little_endian_to_current(
    mut bytes: ByteVec,
    channels: &ChannelList,
    rectangle: IntegerBounds,
) -> Result<ByteVec> {
    #[cfg(target_endian = "big")]
    reverse_block_endianness(&mut bytes, channels, rectangle)?;

    Ok(bytes)
}

#[allow(unused)] // unused when on little endian system
fn reverse_block_endianness(
    bytes: &mut [u8],
    channels: &ChannelList,
    rectangle: IntegerBounds,
) -> UnitResult {
    let mut remaining_bytes: &mut [u8] = bytes;

    if channels.list.is_empty() {
        debug_assert!(remaining_bytes.is_empty(), "not all bytes were converted to little endian");
        return Ok(());
    }
    for channel in &channels.list {
        sampled_channel_dimensions(channel.sampling, rectangle)?;
    }

    for y in rectangle.position.y()..rectangle.end().y() {
        for channel in &channels.list {
            let line_is_subsampled = mod_p(y, usize_to_i32(channel.sampling.y(), "sampling")?) != 0;
            if line_is_subsampled {
                continue;
            }

            let sample_count = rectangle.size.width() / channel.sampling.x();

            match channel.sample_type {
                SampleType::F16 => {
                    remaining_bytes =
                        convert_byte_chunks(reverse_2_bytes, 2, remaining_bytes, sample_count);
                }

                SampleType::F32 => {
                    remaining_bytes =
                        convert_byte_chunks(reverse_4_bytes, 4, remaining_bytes, sample_count);
                }

                SampleType::U32 => {
                    remaining_bytes =
                        convert_byte_chunks(reverse_4_bytes, 4, remaining_bytes, sample_count);
                }
            }
        }
    }

    // Converts groups of bytes (e.g. 2 bytes), as many groups as specified.
    // Returns a slice of the remaining bytes.
    #[inline]
    fn convert_byte_chunks(
        convert_single_value: fn(&mut [u8]),
        batch_size: usize,
        bytes: &mut [u8],
        batch_count: usize,
    ) -> &mut [u8] {
        let (line_bytes, rest) = bytes.split_at_mut(batch_count * batch_size);
        let value_byte_chunks = line_bytes.chunks_exact_mut(batch_size);

        for value_bytes in value_byte_chunks {
            convert_single_value(value_bytes);
        }

        rest
    }

    debug_assert!(remaining_bytes.is_empty(), "not all bytes were converted to little endian");
    Ok(())
}

#[inline]
fn reverse_2_bytes(bytes: &mut [u8]) {
    // this code seems like it could be optimized easily by the compiler
    let two_bytes: [u8; 2] = bytes.try_into().expect("invalid byte count");
    bytes.copy_from_slice(&[two_bytes[1], two_bytes[0]]);
}

#[inline]
fn reverse_4_bytes(bytes: &mut [u8]) {
    let four_bytes: [u8; 4] = bytes.try_into().expect("invalid byte count");
    bytes.copy_from_slice(&[four_bytes[3], four_bytes[2], four_bytes[1], four_bytes[0]]);
}

#[inline]
const fn div_p(x: i32, y: i32) -> i32 {
    if y > 0 {
        x.div_euclid(y)
    } else if x >= 0 {
        -(x / -y)
    } else {
        (-y - 1 - x) / -y
    }
}

#[inline]
const fn mod_p(x: i32, y: i32) -> i32 {
    if y > 0 {
        x.rem_euclid(y)
    } else {
        x - y * div_p(x, y)
    }
}

/// A collection of functions used to prepare data for compression.
mod optimize_bytes {
    /// Integrate over all differences to the previous value in order to
    /// reconstruct sample values.
    pub fn differences_to_samples(buffer: &mut [u8]) {
        // The naive implementation is very simple:
        //
        // for index in 1..buffer.len() {
        //    buffer[index] = (buffer[index - 1] as i32 + buffer[index] as i32 -
        // 128) as u8; }
        //
        // But we process elements in pairs to take advantage of
        // instruction-level parallelism. When computations within a
        // pair do not depend on each other, they can be processed in
        // parallel. Since this function is responsible for a very large
        // chunk of execution time, this tweak alone improves decoding
        // performance of RLE images by 20%.
        if let Some(first) = buffer.first() {
            let mut previous = i16::from(*first);
            for chunk in &mut buffer[1..].chunks_exact_mut(2) {
                // no bounds checks here due to indices and chunk size being
                // constant
                let diff0 = i16::from(chunk[0]);
                let diff1 = i16::from(chunk[1]);
                // these two computations do not depend on each other, unlike in
                // the naive version, so they can be executed by
                // the CPU in parallel via instruction-level
                // parallelism
                let sample0 = (previous + diff0 - 128) as u8;
                let sample1 = (previous + diff0 + diff1 - 128 * 2) as u8;
                chunk[0] = sample0;
                chunk[1] = sample1;
                previous = i16::from(sample1);
            }
            // handle the remaining element at the end not processed by the loop
            // over pairs, if present
            for elem in &mut buffer[1..].chunks_exact_mut(2).into_remainder().iter_mut() {
                let sample = (previous + i16::from(*elem) - 128) as u8;
                *elem = sample;
                previous = i16::from(sample);
            }
        }
    }

    /// Derive over all values in order to produce differences to the previous
    /// value.
    pub fn samples_to_differences(buffer: &mut [u8]) {
        // naive version:
        // for index in (1..buffer.len()).rev() {
        //     buffer[index] = (buffer[index] as i32 - buffer[index - 1] as i32
        // + 128) as u8; }
        //
        // But we process elements in batches to take advantage of
        // autovectorization. If the target platform has no vector
        // instructions (e.g. 32-bit ARM without `-C target-cpu=native`)
        // this will instead take advantage of instruction-level
        // parallelism.
        if let Some(first) = buffer.first() {
            let mut previous = i16::from(*first);
            // Chunk size is 16 because we process bytes (8 bits),
            // and 8*16 = 128 bits is the size of a typical SIMD register.
            // Even WASM has 128-bit SIMD registers.
            for chunk in &mut buffer[1..].chunks_exact_mut(16) {
                // no bounds checks here due to indices and chunk size being
                // constant
                let sample0 = i16::from(chunk[0]);
                let sample1 = i16::from(chunk[1]);
                let sample2 = i16::from(chunk[2]);
                let sample3 = i16::from(chunk[3]);
                let sample4 = i16::from(chunk[4]);
                let sample5 = i16::from(chunk[5]);
                let sample6 = i16::from(chunk[6]);
                let sample7 = i16::from(chunk[7]);
                let sample8 = i16::from(chunk[8]);
                let sample9 = i16::from(chunk[9]);
                let sample10 = i16::from(chunk[10]);
                let sample11 = i16::from(chunk[11]);
                let sample12 = i16::from(chunk[12]);
                let sample13 = i16::from(chunk[13]);
                let sample14 = i16::from(chunk[14]);
                let sample15 = i16::from(chunk[15]);
                // Unlike in decoding, computations in here are truly
                // independent from each other, which enables
                // the compiler to vectorize this loop.
                // Even if the target platform has no vector instructions,
                // so using more parallelism doesn't imply doing more work,
                // and we're not really limited in how wide we can go.
                chunk[0] = (sample0 - previous + 128) as u8;
                chunk[1] = (sample1 - sample0 + 128) as u8;
                chunk[2] = (sample2 - sample1 + 128) as u8;
                chunk[3] = (sample3 - sample2 + 128) as u8;
                chunk[4] = (sample4 - sample3 + 128) as u8;
                chunk[5] = (sample5 - sample4 + 128) as u8;
                chunk[6] = (sample6 - sample5 + 128) as u8;
                chunk[7] = (sample7 - sample6 + 128) as u8;
                chunk[8] = (sample8 - sample7 + 128) as u8;
                chunk[9] = (sample9 - sample8 + 128) as u8;
                chunk[10] = (sample10 - sample9 + 128) as u8;
                chunk[11] = (sample11 - sample10 + 128) as u8;
                chunk[12] = (sample12 - sample11 + 128) as u8;
                chunk[13] = (sample13 - sample12 + 128) as u8;
                chunk[14] = (sample14 - sample13 + 128) as u8;
                chunk[15] = (sample15 - sample14 + 128) as u8;
                previous = sample15;
            }
            // Handle the remaining element at the end not processed by the loop
            // over batches, if present This is what the
            // iterator-based version of this function would look
            // like without vectorization
            for elem in &mut buffer[1..].chunks_exact_mut(16).into_remainder().iter_mut() {
                let diff = (i16::from(*elem) - previous + 128) as u8;
                previous = i16::from(*elem);
                *elem = diff;
            }
        }
    }

    use std::cell::Cell;
    thread_local! {
        // A buffer for reusing between invocations of interleaving and deinterleaving.
        // Allocating memory is cheap, but zeroing or otherwise initializing it is not.
        // Doing it hundreds of times (once per block) would be expensive.
        // This optimization brings down the time spent in interleaving from 15% to 5%.
        static SCRATCH_SPACE: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
    }

    fn with_reused_buffer<F>(length: usize, mut func: F)
    where
        F: FnMut(&mut [u8]),
    {
        SCRATCH_SPACE.with(|scratch_space| {
            // reuse a buffer if we've already initialized one
            let mut buffer = scratch_space.take();
            if buffer.len() < length {
                // Efficiently create a zeroed Vec by requesting zeroed memory
                // from the OS. This is slightly faster than a
                // `memcpy()` plus `memset()` that would happen
                // otherwise, but is not a big deal either way since it's not a
                // hot codepath.
                buffer = vec![0u8; length];
            }

            // call the function
            func(&mut buffer[..length]);

            // save the internal buffer for reuse
            scratch_space.set(buffer);
        });
    }

    /// Interleave the bytes such that the second half of the array is every
    /// other byte.
    pub fn interleave_byte_blocks(separated: &mut [u8]) {
        with_reused_buffer(separated.len(), |interleaved| {
            // Split the two halves that we are going to interleave.
            let (first_half, second_half) = separated.split_at((separated.len() + 1) / 2);
            // The first half can be 1 byte longer than the second if the length
            // of the input is odd, but the loop below only
            // processes numbers in pairs. To handle it, preserve
            // the last element of the first slice, to be handled
            // after the loop.
            let first_half_last = first_half.last();
            // Truncate the first half to match the lenght of the second one;
            // more optimizer-friendly
            let first_half_iter = &first_half[..second_half.len()];

            // Main loop that performs the interleaving
            for ((first, second), interleaved) in
                first_half_iter.iter().zip(second_half.iter()).zip(interleaved.chunks_exact_mut(2))
            {
                // The length of each chunk is known to be 2 at compile time,
                // and each index is also a constant.
                // This allows the compiler to remove the bounds checks.
                interleaved[0] = *first;
                interleaved[1] = *second;
            }

            // If the length of the slice was odd, restore the last element of
            // the first half that we saved
            if interleaved.len() % 2 == 1 {
                if let Some(value) = first_half_last {
                    // we can unwrap() here because we just checked that the
                    // lenght is non-zero: `% 2 == 1` will
                    // fail for zero
                    *interleaved.last_mut().unwrap() = *value;
                }
            }

            // write out the results
            separated.copy_from_slice(interleaved);
        });
    }

    /// Separate the bytes such that the second half contains every other byte.
    /// This performs deinterleaving - the inverse of interleaving.
    pub fn separate_bytes_fragments(source: &mut [u8]) {
        with_reused_buffer(source.len(), |separated| {
            // Split the two halves that we are going to interleave.
            let (first_half, second_half) = separated.split_at_mut((source.len() + 1) / 2);
            // The first half can be 1 byte longer than the second if the length
            // of the input is odd, but the loop below only
            // processes numbers in pairs. To handle it, preserve
            // the last element of the input, to be handled after the
            // loop.
            let last = source.last();
            let first_half_iter = &mut first_half[..second_half.len()];

            // Main loop that performs the deinterleaving
            for ((first, second), interleaved) in
                first_half_iter.iter_mut().zip(second_half.iter_mut()).zip(source.chunks_exact(2))
            {
                // The length of each chunk is known to be 2 at compile time,
                // and each index is also a constant.
                // This allows the compiler to remove the bounds checks.
                *first = interleaved[0];
                *second = interleaved[1];
            }

            // If the length of the slice was odd, restore the last element of
            // the input that we saved
            if source.len() % 2 == 1 {
                if let Some(value) = last {
                    // we can unwrap() here because we just checked that the
                    // lenght is non-zero: `% 2 == 1` will
                    // fail for zero
                    *first_half.last_mut().unwrap() = *value;
                }
            }

            // write out the results
            source.copy_from_slice(separated);
        });
    }

    #[cfg(test)]
    pub mod test {
        #[test]
        fn roundtrip_interleave() {
            let source = vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            let mut modified = source.clone();

            super::separate_bytes_fragments(&mut modified);
            super::interleave_byte_blocks(&mut modified);

            assert_eq!(source, modified);
        }

        #[test]
        fn roundtrip_derive() {
            let source = vec![0, 1, 2, 7, 4, 5, 6, 7, 13, 9, 10];
            let mut modified = source.clone();

            super::samples_to_differences(&mut modified);
            super::differences_to_samples(&mut modified);

            assert_eq!(source, modified);
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{block::samples::IntoNativeSample, meta::attribute::ChannelDescription};

    #[test]
    fn roundtrip_endianness_mixed_channels() {
        let a32 = ChannelDescription::new("A", SampleType::F32, true);
        let y16 = ChannelDescription::new("Y", SampleType::F16, true);
        let channels = ChannelList::new(smallvec![a32, y16]);

        let data = vec![
            (23582740683_f32).to_ne_bytes().as_slice(),
            (35827420683_f32).to_ne_bytes().as_slice(),
            (27406832358_f32).to_f16().to_ne_bytes().as_slice(),
            (74062358283_f32).to_f16().to_ne_bytes().as_slice(),
            (52582740683_f32).to_ne_bytes().as_slice(),
            (45827420683_f32).to_ne_bytes().as_slice(),
            (15406832358_f32).to_f16().to_ne_bytes().as_slice(),
            (65062358283_f32).to_f16().to_ne_bytes().as_slice(),
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect();

        roundtrip_convert_endianness(data, &channels, IntegerBounds::from_dimensions((2, 2)));
    }

    fn roundtrip_convert_endianness(
        current_endian: ByteVec,
        channels: &ChannelList,
        rectangle: IntegerBounds,
    ) {
        let little_endian =
            convert_current_to_little_endian(current_endian.clone(), channels, rectangle).unwrap();

        let current_endian_decoded =
            convert_little_endian_to_current(little_endian, channels, rectangle).unwrap();

        assert_eq!(current_endian, current_endian_decoded, "endianness conversion failed");
    }

    #[test]
    fn lj2k_is_compression_twelve() {
        for quality in [None, Some(1.0), Some(110.0)] {
            let mut bytes = Vec::new();
            Compression::LJ2K(quality).write(&mut bytes).unwrap();
            assert_eq!(bytes, [12]);
            // the quality is not stored
            let read = Compression::read(&mut bytes.as_slice()).unwrap();
            assert_eq!(read, Compression::LJ2K(None));
        }
        assert_eq!(Compression::LJ2K(None).scan_lines_per_block(), 256);
        assert_eq!(Compression::LJ2K(Some(3.0)).to_string(), "lj2k compression");
    }

    #[test]
    fn lj2k_is_lossy_but_for_uint() {
        let lj2k = Compression::LJ2K(None);
        assert!(lj2k.may_loose_data());
        assert!(!lj2k.is_lossless_for(SampleType::F16));
        assert!(!lj2k.is_lossless_for(SampleType::F32));
        assert!(lj2k.is_lossless_for(SampleType::U32));
        assert!(!lj2k.supports_deep_data());
    }

    #[test]
    fn lj2k_quality_must_be_valid() {
        let quality = |value| Compression::LJ2K(value).lj2k_quality();
        assert_eq!(quality(None).unwrap(), Some(110.0));
        assert_eq!(quality(Some(1.0)).unwrap(), Some(1.0));
        assert_eq!(quality(Some(96.5)).unwrap(), Some(96.5));
        assert_eq!(quality(Some(150.0)).unwrap(), Some(150.0));
        for bad in [0.0, 0.999, 150.001, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(matches!(quality(Some(bad)), Err(Error::Invalid(_))), "{}", bad);
        }
        assert_eq!(Compression::HTJ2K256.lj2k_quality().unwrap(), None);
    }

    #[test]
    fn sampled_channel_dimensions_valid() {
        // 1x1 and subsampled sections starting at (0, 0)
        let section = IntegerBounds::from_dimensions((16, 10));
        assert_eq!(sampled_channel_dimensions(Vec2(1, 1), section).unwrap(), (16, 10));
        assert_eq!(sampled_channel_dimensions(Vec2(2, 2), section).unwrap(), (8, 5));
        assert_eq!(sampled_channel_dimensions(Vec2(4, 3), section).unwrap(), (4, 4));
        assert_eq!(sampled_channel_dimensions(Vec2(2, 64), section).unwrap(), (8, 1));

        // empty section
        let empty = IntegerBounds::new((4, 5), (0, 0));
        assert_eq!(sampled_channel_dimensions(Vec2(2, 2), empty).unwrap(), (0, 0));
        let zero_height = IntegerBounds::new((4, 3), (8, 0));
        assert_eq!(sampled_channel_dimensions(Vec2(2, 2), zero_height).unwrap(), (4, 0));

        // non-zero positive and negative positions: compare against iterating
        // mod_p
        for start_y in -9_i32..=9 {
            for height in 0_i32..=11 {
                for sampling_y in [1_i32, 2, 3, 4, 8] {
                    let section = IntegerBounds::new(
                        (sampling_y * -2, start_y),
                        (16, usize::try_from(height).unwrap()),
                    );
                    let (samples, lines) = sampled_channel_dimensions(
                        Vec2(2, usize::try_from(sampling_y).unwrap()),
                        section,
                    )
                    .unwrap();
                    let expected_lines =
                        (start_y..start_y + height).filter(|&y| mod_p(y, sampling_y) == 0).count();
                    assert_eq!(samples, 8);
                    assert_eq!(
                        lines, expected_lines,
                        "start_y={start_y}, height={height}, sampling_y={sampling_y}"
                    );
                }
            }
        }

        // section with y sampling larger than chunk height where no line hits a
        // multiple
        let skipped = IntegerBounds::new((0, 32), (8, 32));
        assert_eq!(sampled_channel_dimensions(Vec2(1, 64), skipped).unwrap(), (8, 0));
    }

    #[test]
    fn sampled_channel_dimensions_invalid() {
        let section = IntegerBounds::new((0, 0), (10, 10));

        // sampling of 0 in either axis
        assert!(matches!(sampled_channel_dimensions(Vec2(0, 1), section), Err(Error::Invalid(_))));
        assert!(matches!(sampled_channel_dimensions(Vec2(1, 0), section), Err(Error::Invalid(_))));
        assert!(matches!(sampled_channel_dimensions(Vec2(0, 0), section), Err(Error::Invalid(_))));

        // width not divisible by x sampling
        assert!(matches!(sampled_channel_dimensions(Vec2(4, 1), section), Err(Error::Invalid(_))));

        // x position not divisible by x sampling (positive and negative)
        let unaligned_pos = IntegerBounds::new((2, 0), (12, 8));
        assert!(matches!(
            sampled_channel_dimensions(Vec2(4, 1), unaligned_pos),
            Err(Error::Invalid(_))
        ));
        let unaligned_neg = IntegerBounds::new((-3, 0), (12, 8));
        assert!(matches!(
            sampled_channel_dimensions(Vec2(2, 1), unaligned_neg),
            Err(Error::Invalid(_))
        ));

        // y range overflow
        let overflow_y = IntegerBounds::new((0, i32::MAX), (4, 1));
        assert!(matches!(
            sampled_channel_dimensions(Vec2(1, 1), overflow_y),
            Err(Error::Invalid(_))
        ));

        // uncompressed_byte_size propagates validation errors and agrees with
        // subsampling
        let y_chan = ChannelDescription::new("Y", SampleType::F16, false);
        let mut ry_chan = ChannelDescription::new("RY", SampleType::F16, false);
        ry_chan.sampling = Vec2(2, 2);
        let subsampled = ChannelList::new(smallvec![y_chan, ry_chan]);
        // 8x5 at y=1..6: Y has 5*8*2 = 80 bytes; RY hits y=2,4 (2 lines) * 4 *
        // 2 = 16 bytes
        assert_eq!(
            uncompressed_byte_size(&subsampled, IntegerBounds::new((0, 1), (8, 5))).unwrap(),
            96
        );
        assert!(matches!(
            uncompressed_byte_size(&subsampled, IntegerBounds::new((0, 0), (7, 4))),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn reverse_block_endianness_subsampled() {
        let mut y_chan = ChannelDescription::new("Y", SampleType::F16, false);
        y_chan.sampling = Vec2(1, 1);
        let mut ry_chan = ChannelDescription::new("RY", SampleType::F32, false);
        ry_chan.sampling = Vec2(2, 2);
        let channels = ChannelList::new(smallvec![y_chan, ry_chan]);
        let section = IntegerBounds::new((0, 1), (4, 2)); // y=1 (Y only), y=2
                                                          // (Y + RY)

        // y=1: 4*2 = 8 bytes; y=2: 4*2 + 2*4 = 16 bytes -> total 24 bytes
        let original: Vec<u8> = (0_u8..24).collect();
        let mut bytes = original.clone();
        reverse_block_endianness(&mut bytes, &channels, section).unwrap();
        assert_ne!(bytes, original);
        reverse_block_endianness(&mut bytes, &channels, section).unwrap();
        assert_eq!(bytes, original);
    }

    #[test]
    fn is_lossless_for_channels_lj2k_and_other_methods() {
        let make_channels = |specs: &[(&str, SampleType, (usize, usize))]| {
            let list = specs
                .iter()
                .map(|&(name, sample_type, (sx, sy))| ChannelDescription {
                    name: name.into(),
                    sample_type,
                    quantize_linearly: false,
                    sampling: Vec2(sx, sy),
                })
                .collect();
            ChannelList::new(list)
        };

        let lj2k = Compression::LJ2K(None);
        let h = SampleType::F16;
        let f = SampleType::F32;
        let u = SampleType::U32;

        // Empty list
        assert!(lj2k.is_lossless_for_channels(&ChannelList::new(smallvec![])).is_empty());

        // RGB half and float: all three coded lossily
        let rgb_half = make_channels(&[("B", h, (1, 1)), ("G", h, (1, 1)), ("R", h, (1, 1))]);
        assert_eq!(lj2k.is_lossless_for_channels(&rgb_half).as_slice(), &[false, false, false]);
        let rgb_float = make_channels(&[("B", f, (1, 1)), ("G", f, (1, 1)), ("R", f, (1, 1))]);
        assert_eq!(lj2k.is_lossless_for_channels(&rgb_float).as_slice(), &[false, false, false]);

        // RGBA: R, G, B lossy; A lossless
        let rgba = make_channels(&[
            ("A", h, (1, 1)),
            ("B", h, (1, 1)),
            ("G", h, (1, 1)),
            ("R", h, (1, 1)),
        ]);
        assert_eq!(lj2k.is_lossless_for_channels(&rgba).as_slice(), &[true, false, false, false]);

        // diffuse.{red,green,blue} next to R,G,B: encoder picks R,G,B as the
        // sole lossy triplet, leaving diffuse.{red,green,blue} lossless
        let two_triplets = make_channels(&[
            ("B", h, (1, 1)),
            ("G", h, (1, 1)),
            ("R", h, (1, 1)),
            ("diffuse.blue", h, (1, 1)),
            ("diffuse.green", h, (1, 1)),
            ("diffuse.red", h, (1, 1)),
        ]);
        assert_eq!(
            lj2k.is_lossless_for_channels(&two_triplets).as_slice(),
            &[false, false, false, true, true, true]
        );
        // Without R,G,B, diffuse.{red,green,blue} is the lossy triplet
        let diffuse_only = make_channels(&[
            ("diffuse.blue", h, (1, 1)),
            ("diffuse.green", h, (1, 1)),
            ("diffuse.red", h, (1, 1)),
        ]);
        assert_eq!(lj2k.is_lossless_for_channels(&diffuse_only).as_slice(), &[false, false, false]);

        // Mixed types: no triplet
        let mixed_types = make_channels(&[("B", h, (1, 1)), ("G", f, (1, 1)), ("R", h, (1, 1))]);
        assert_eq!(lj2k.is_lossless_for_channels(&mixed_types).as_slice(), &[true, true, true]);

        // Subsampled: no lossy triplet (neither all-subsampled nor partially
        // subsampled)
        let all_subsampled = make_channels(&[("B", h, (2, 2)), ("G", h, (2, 2)), ("R", h, (2, 2))]);
        assert_eq!(lj2k.is_lossless_for_channels(&all_subsampled).as_slice(), &[true, true, true]);
        let one_subsampled = make_channels(&[("B", h, (2, 1)), ("G", h, (1, 1)), ("R", h, (1, 1))]);
        assert_eq!(lj2k.is_lossless_for_channels(&one_subsampled).as_slice(), &[true, true, true]);

        // UINT: always lossless (even as R,G,B, and even next to half
        // diffuse.{red,green,blue} since the encoder's first triplet slot is
        // claimed by R,G,B)
        let rgb_uint = make_channels(&[("B", u, (1, 1)), ("G", u, (1, 1)), ("R", u, (1, 1))]);
        assert_eq!(lj2k.is_lossless_for_channels(&rgb_uint).as_slice(), &[true, true, true]);
        let uint_and_diffuse = make_channels(&[
            ("B", u, (1, 1)),
            ("G", u, (1, 1)),
            ("R", u, (1, 1)),
            ("diffuse.blue", h, (1, 1)),
            ("diffuse.green", h, (1, 1)),
            ("diffuse.red", h, (1, 1)),
        ]);
        assert_eq!(
            lj2k.is_lossless_for_channels(&uint_and_diffuse).as_slice(),
            &[true, true, true, true, true, true]
        );

        // Non-LJ2K methods match is_lossless_for per channel
        let mixed = make_channels(&[("A", h, (1, 1)), ("B", f, (1, 1)), ("ID", u, (1, 1))]);
        for method in [
            Compression::Uncompressed,
            Compression::RLE,
            Compression::ZIP1,
            Compression::ZIP16,
            Compression::PIZ,
            Compression::HTJ2K32,
            Compression::HTJ2K256,
        ] {
            assert_eq!(method.is_lossless_for_channels(&mixed).as_slice(), &[true, true, true]);
        }
        assert_eq!(
            Compression::PXR24.is_lossless_for_channels(&mixed).as_slice(),
            &[true, false, true]
        );
        for method in [Compression::B44, Compression::B44A] {
            assert_eq!(method.is_lossless_for_channels(&mixed).as_slice(), &[false, true, true]);
        }
        for method in [Compression::DWAA(None), Compression::DWAB(Some(45.0))] {
            assert_eq!(method.is_lossless_for_channels(&mixed).as_slice(), &[false, false, false]);
        }
    }
}
