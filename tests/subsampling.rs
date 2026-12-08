extern crate exr;

use std::{
    ffi::OsStr,
    io::Cursor,
    path::{Path, PathBuf},
};

use exr::{
    block::{chunk::Chunk, reader::ChunksReader, writer::ChunksWriter, UncompressedBlock},
    error::Error,
    meta::{
        attribute::{
            ChannelDescription, ChannelList, Compression, IntegerBounds, LineOrder, SampleType,
            Text,
        },
        header::Header,
        BlockDescription,
    },
    prelude::*,
};
use smallvec::smallvec;

fn valid_exr_files() -> Vec<PathBuf> {
    walkdir::WalkDir::new("tests/images/valid")
        .into_iter()
        .map(std::result::Result::unwrap)
        .filter(|entry| entry.path().is_file())
        .filter(|entry| entry.path().extension() == Some(OsStr::new("exr")))
        .map(walkdir::DirEntry::into_path)
        .collect()
}

fn has_subsampling(header: &Header) -> bool {
    header.channels.list.iter().any(|c| c.sampling != Vec2(1, 1))
}

fn read_all_blocks(bytes: &[u8], pedantic: bool) -> Result<(MetaData, Vec<UncompressedBlock>)> {
    let reader = exr::block::read(Cursor::new(bytes), pedantic)?;
    let meta = reader.meta_data().clone();
    let mut blocks = Vec::new();
    reader.all_chunks(pedantic)?.decompress_sequential(pedantic, |_meta, block| {
        blocks.push(block);
        Ok(())
    })?;
    Ok((meta, blocks))
}

#[test]
fn read_openexr_subsampled_files_via_block_reader() {
    let mut subsampled_count = 0;

    for path in valid_exr_files() {
        let meta = match MetaData::read_from_file(&path, false) {
            Ok(meta) => meta,
            Err(Error::NotSupported(_)) => continue,
            Err(err) => panic!("failed reading metadata for {:?}: {}", path, err),
        };

        if !meta.headers.iter().any(has_subsampling) {
            continue;
        }

        // High-level image API must still report NotSupported cleanly.
        let high_level = read_all_data_from_file(&path);
        assert!(
            matches!(high_level, Err(Error::NotSupported(_))),
            "expected NotSupported from high-level reader for {:?}, got {:?}",
            path,
            high_level.err()
        );

        let bytes = std::fs::read(&path).expect("failed to read test file");
        let (meta, blocks) = read_all_blocks(&bytes, false)
            .unwrap_or_else(|err| panic!("block reader failed on {:?}: {}", path, err));

        let mut rows_per_layer_channel: Vec<Vec<usize>> =
            meta.headers.iter().map(|h| vec![0usize; h.channels.list.len()]).collect();

        for block in &blocks {
            let header = &meta.headers[block.index.layer];
            let mut visited_bytes = 0usize;

            for line in block.lines(&header.channels) {
                let channel = &header.channels.list[line.location.channel];
                assert_eq!(
                    line.location.position.y() % channel.sampling.y(),
                    0,
                    "row not aligned to y sampling in {:?}",
                    path
                );
                assert_eq!(
                    line.location.sample_count,
                    block.index.pixel_size.width() / channel.sampling.x(),
                    "unexpected sample count in {:?}",
                    path
                );
                assert_eq!(
                    line.value.len(),
                    line.location.sample_count * channel.sample_type.bytes_per_sample(),
                    "unexpected line byte length in {:?}",
                    path
                );

                visited_bytes += line.value.len();
                rows_per_layer_channel[block.index.layer][line.location.channel] += 1;
            }

            assert_eq!(
                visited_bytes,
                block.data.len(),
                "line bytes did not cover full block in {:?}",
                path
            );
        }

        for (layer_idx, header) in meta.headers.iter().enumerate() {
            for (chan_idx, channel) in header.channels.list.iter().enumerate() {
                assert_eq!(
                    rows_per_layer_channel[layer_idx][chan_idx],
                    header.layer_size.height() / channel.sampling.y(),
                    "wrong total rows for layer {} channel {} in {:?}",
                    layer_idx,
                    channel.name,
                    path
                );
            }
        }

        subsampled_count += 1;
    }

    assert!(
        subsampled_count >= 5,
        "expected at least 5 subsampled OpenEXR test files, found {}",
        subsampled_count
    );
}

fn roundtrip_subsampled_blocks(
    size: Vec2<usize>,
    layer_position: Vec2<i32>,
    channels: ChannelList,
    compression: Compression,
) {
    let header = Header::new(Text::from("subsampled"), size, channels.list.clone())
        .with_position(layer_position)
        .with_display_window(IntegerBounds::new(layer_position, size))
        .with_encoding(compression, BlockDescription::ScanLines, LineOrder::Increasing);

    let pattern_byte = |chan: usize, y: usize, i: usize| -> u8 {
        ((chan.wrapping_mul(37) ^ y.wrapping_mul(13) ^ i.wrapping_mul(7)) & 0xFF) as u8
    };

    let fill_line =
        |chan: usize, y: usize, sample_type: SampleType, sample_count: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(sample_count * sample_type.bytes_per_sample());
            for x in 0..sample_count {
                match sample_type {
                    SampleType::F16 => {
                        let v = f16::from_f32(((chan * 17 + y * 3 + x) % 64) as f32 * 0.015625);
                        out.extend_from_slice(&v.to_ne_bytes());
                    }
                    SampleType::F32 => {
                        let v = ((chan * 17 + y * 3 + x) % 64) as f32 * 0.25;
                        out.extend_from_slice(&v.to_ne_bytes());
                    }
                    SampleType::U32 => {
                        let v = u32::from_ne_bytes([
                            pattern_byte(chan, y, x * 4),
                            pattern_byte(chan, y, x * 4 + 1),
                            pattern_byte(chan, y, x * 4 + 2),
                            pattern_byte(chan, y, x * 4 + 3),
                        ]);
                        out.extend_from_slice(&v.to_ne_bytes());
                    }
                }
            }
            out
        };

    let mut written_bytes = Vec::new();
    exr::block::write(
        Cursor::new(&mut written_bytes),
        smallvec![header.clone()],
        true,
        |meta, chunk_writer| {
            let blocks = meta.collect_ordered_blocks(|block_index| {
                UncompressedBlock::from_lines(
                    &meta.headers[block_index.layer].channels,
                    block_index,
                    |line| {
                        let channel =
                            &meta.headers[block_index.layer].channels.list[line.location.channel];
                        let expected = fill_line(
                            line.location.channel,
                            line.location.position.y(),
                            channel.sample_type,
                            line.location.sample_count,
                        );
                        line.value.copy_from_slice(&expected);
                    },
                )
            });

            let mut compressor = chunk_writer.sequential_blocks_compressor(&meta);
            for (index, block) in blocks {
                compressor.compress_block(index, block)?;
            }
            Ok(())
        },
    )
    .unwrap_or_else(|err| panic!("block write failed for {:?} {:?}: {}", compression, size, err));

    let (read_meta, read_blocks) = read_all_blocks(&written_bytes, true).unwrap_or_else(|err| {
        panic!("block read failed for {:?} {:?}: {}", compression, size, err)
    });

    let read_header = &read_meta.headers[0];
    let mut rows_seen = vec![0usize; channels.list.len()];

    for block in &read_blocks {
        let mut bytes_seen = 0usize;
        for line in block.lines(&read_header.channels) {
            let channel = &read_header.channels.list[line.location.channel];
            let expected = fill_line(
                line.location.channel,
                line.location.position.y(),
                channel.sample_type,
                line.location.sample_count,
            );
            assert_eq!(line.value.len(), expected.len());
            if compression.is_lossless_for(channel.sample_type) {
                assert_eq!(
                    line.value,
                    expected.as_slice(),
                    "lossless mismatch for {:?} channel {} y={}",
                    compression,
                    channel.name,
                    line.location.position.y()
                );
            }
            bytes_seen += line.value.len();
            rows_seen[line.location.channel] += 1;
        }
        assert_eq!(bytes_seen, block.data.len());
    }

    for (idx, channel) in channels.list.iter().enumerate() {
        assert_eq!(rows_seen[idx], size.height() / channel.sampling.y());
    }
}

#[test]
fn block_roundtrip_subsampled_all_compressions() {
    let yc_channels = ChannelList::new(smallvec![
        ChannelDescription {
            name: Text::from("BY"),
            sample_type: SampleType::F16,
            quantize_linearly: true,
            sampling: Vec2(2, 2),
        },
        ChannelDescription {
            name: Text::from("RY"),
            sample_type: SampleType::F16,
            quantize_linearly: true,
            sampling: Vec2(2, 2),
        },
        ChannelDescription {
            name: Text::from("Y"),
            sample_type: SampleType::F16,
            quantize_linearly: false,
            sampling: Vec2(1, 1),
        },
    ]);

    let mixed_channels = ChannelList::new(smallvec![
        ChannelDescription {
            name: Text::from("A"),
            sample_type: SampleType::F32,
            quantize_linearly: false,
            sampling: Vec2(2, 2),
        },
        ChannelDescription {
            name: Text::from("ID"),
            sample_type: SampleType::U32,
            quantize_linearly: false,
            sampling: Vec2(2, 2),
        },
        ChannelDescription {
            name: Text::from("Y"),
            sample_type: SampleType::F16,
            quantize_linearly: false,
            sampling: Vec2(1, 1),
        },
    ]);

    let odd_sampling_channels = ChannelList::new(smallvec![
        ChannelDescription {
            name: Text::from("C"),
            sample_type: SampleType::F16,
            quantize_linearly: true,
            sampling: Vec2(3, 3),
        },
        ChannelDescription {
            name: Text::from("F"),
            sample_type: SampleType::F32,
            quantize_linearly: false,
            sampling: Vec2(3, 3),
        },
        ChannelDescription {
            name: Text::from("Y"),
            sample_type: SampleType::F16,
            quantize_linearly: false,
            sampling: Vec2(1, 1),
        },
    ]);

    let compressions = [
        Compression::Uncompressed,
        Compression::RLE,
        Compression::ZIP1,
        Compression::ZIP16,
        Compression::PIZ,
        Compression::PXR24,
        Compression::B44,
        Compression::B44A,
        Compression::DWAA(None),
        Compression::DWAB(None),
    ];

    for compression in compressions {
        // 4:2:0 luminance/chroma with partial last block (height 34 = 32 + 2)
        roundtrip_subsampled_blocks(Vec2(18, 34), Vec2(0, 0), yc_channels.clone(), compression);
        // Mixed F16/F32/U32 with negative data window origin
        roundtrip_subsampled_blocks(
            Vec2(16, 20),
            Vec2(-4, -8),
            mixed_channels.clone(),
            compression,
        );
        // 3x3 sampling across 32-line block boundary (33 = 32 + 1: 11 rows in
        // block 0, 0 rows in block 1)
        roundtrip_subsampled_blocks(
            Vec2(15, 33),
            Vec2(-6, -6),
            odd_sampling_channels.clone(),
            compression,
        );
    }
}

#[test]
fn tiled_or_deep_subsampling_rejected_even_when_non_pedantic() {
    let channel = ChannelDescription {
        name: Text::from("BY"),
        sample_type: SampleType::F16,
        quantize_linearly: true,
        sampling: Vec2(2, 2),
    };
    let bounds = IntegerBounds::from_dimensions(Vec2(16, 16));
    assert!(matches!(channel.validate(false, bounds, false), Err(Error::Invalid(_))));
    assert!(channel.validate(true, bounds, false).is_ok());
}

#[test]
fn high_level_image_write_rejects_subsampling() {
    let image = Image::from_channels(
        (4, 4),
        AnyChannels::sort(smallvec![
            AnyChannel {
                name: Text::from("Y"),
                sample_data: FlatSamples::F16(vec![f16::ZERO; 16]),
                quantize_linearly: false,
                sampling: Vec2(1, 1),
            },
            AnyChannel {
                name: Text::from("RY"),
                sample_data: FlatSamples::F16(vec![f16::ZERO; 4]),
                quantize_linearly: true,
                sampling: Vec2(2, 2),
            },
        ]),
    );

    let mut out = Vec::new();
    let res = image.write().non_parallel().to_buffered(Cursor::new(&mut out));
    assert!(matches!(res, Err(Error::NotSupported(_))));
}

#[test]
fn b44_subsampled_reference_file_reads_cleanly() {
    let path = Path::new("tests/images/valid/openexr/IlmfmlmflmTest/comp_b44.exr");
    let bytes = std::fs::read(path).expect("missing comp_b44.exr");
    let (meta, blocks) = read_all_blocks(&bytes, true).expect("failed to decode comp_b44.exr");
    assert!(!blocks.is_empty());
    assert!(meta.headers.iter().any(has_subsampling));
    // Re-compressing every decoded block must succeed without size mismatch.
    for block in blocks {
        let _chunk: Chunk = block.compress_to_chunk(&meta.headers).expect("recompress failed");
    }
}
