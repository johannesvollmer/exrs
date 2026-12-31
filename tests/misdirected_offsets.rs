//! Offset tables that point at a chunk of another part, or at a tile of another
//! mip level, must be rejected. See https://github.com/johannesvollmer/exrs/issues/319.

use std::io::Cursor;

use exr::{error::Error, prelude::*};

fn scanline_part(
    name: &str,
    width: usize,
    height: usize,
    channel_names: &[&str],
    value: f32,
) -> Layer<AnyChannels<FlatSamples>> {
    let samples = FlatSamples::F32(vec![value; width * height]);
    let list =
        channel_names.iter().map(|&channel_name| AnyChannel::new(channel_name, samples.clone()));
    Layer::new(
        (width, height),
        LayerAttributes::named(name),
        Encoding::UNCOMPRESSED,
        AnyChannels::sort(list.collect()),
    )
}

fn write_image(image: Image<Layers<AnyChannels<FlatSamples>>>) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image.write().non_parallel().to_buffered(&mut out).unwrap();
    out.into_inner()
}

fn write_two_part_file(second_width: usize, second_channels: &[&str]) -> Vec<u8> {
    let attributes = ImageAttributes::new(IntegerBounds::from_dimensions(Vec2(2, 2)));
    let parts = vec![
        scanline_part("first", 2, 2, &["R", "G", "B"], 1.0),
        scanline_part("second", second_width, 2, second_channels, 9.0),
    ];
    write_image(Image::from_layers(attributes, parts))
}

fn offset_table_start(bytes: &[u8], entry_count: usize) -> usize {
    let table_bytes = entry_count * 8;
    (0..bytes.len() - 8)
        .find(|&at| bytes[at..at + 8] == ((at + table_bytes) as u64).to_le_bytes())
        .expect("offset table")
}

fn copy_offset_entry(bytes: &mut [u8], table: usize, from_entry: usize, to_entry: usize) {
    let from = table + from_entry * 8;
    let to = table + to_entry * 8;
    bytes.copy_within(from..from + 8, to);
}

fn read_first_layer(
    bytes: &[u8],
    pedantic: bool,
) -> exr::error::Result<Image<Layer<AnyChannels<FlatSamples>>>> {
    let reader = read()
        .no_deep_data()
        .largest_resolution_level()
        .all_channels()
        .first_valid_layer()
        .all_attributes()
        .non_parallel();
    let reader = if pedantic {
        reader.pedantic()
    } else {
        reader
    };
    reader.from_buffered(Cursor::new(bytes))
}

fn assert_invalid_offset_table(result: exr::error::Result<Image<Layer<AnyChannels<FlatSamples>>>>) {
    match result {
        Err(Error::Invalid(message)) => {
            assert!(
                message.contains("chunk offset table"),
                "expected chunk offset table error, got invalid: {}",
                message
            );
        }
        Err(other) => panic!("expected Error::Invalid, got {:?}", other),
        Ok(_) => panic!("damaged offset table was accepted"),
    }
}

fn first_channel_f32(image: &Image<Layer<AnyChannels<FlatSamples>>>) -> Vec<f32> {
    image.layer_data.channel_data.list[0].sample_data.values_as_f32().collect()
}

fn assert_two_part_damage_is_rejected(second_width: usize, second_channels: &[&str]) {
    let mut bytes = write_two_part_file(second_width, second_channels);

    let undamaged = read_first_layer(&bytes, false).expect("undamaged two-part file");
    assert_eq!(first_channel_f32(&undamaged), vec![1.0; 4]);

    // Each 2-pixel-tall uncompressed part has two chunks. Point the first
    // entry of the first part at the first chunk of the second part.
    let table = offset_table_start(&bytes, 4);
    copy_offset_entry(&mut bytes, table, 2, 0);

    assert_invalid_offset_table(read_first_layer(&bytes, false));
    assert_invalid_offset_table(read_first_layer(&bytes, true));
}

#[test]
fn two_part_second_width_2_misdirected_offset_is_invalid() {
    assert_two_part_damage_is_rejected(2, &["R", "G", "B"]);
}

#[test]
fn two_part_second_width_8_misdirected_offset_is_invalid() {
    assert_two_part_damage_is_rejected(8, &["R", "G", "B"]);
}

#[test]
fn two_part_single_channel_misdirected_offset_is_invalid() {
    assert_two_part_damage_is_rejected(2, &["R"]);
}

fn mip_level_samples(size: Vec2<usize>, value: f32) -> FlatSamples {
    FlatSamples::F32(vec![value; size.area()])
}

fn write_mip_file() -> Vec<u8> {
    let full_size = Vec2(4, 4);
    let rounding = exr::math::RoundingMode::Down;
    let level_sizes: Vec<Vec2<usize>> =
        exr::meta::mip_map_levels(rounding, full_size).map(|(_, size)| size).collect();

    // Distinct values per level so a misread smaller tile would be visible.
    let level_values = [1.0_f32, 0.5, 0.25];
    let channels = AnyChannels::sort(
        ["R", "G", "B"]
            .iter()
            .copied()
            .map(|name| {
                AnyChannel::new(
                    name,
                    Levels::Mip {
                        rounding_mode: rounding,
                        level_data: level_sizes
                            .iter()
                            .zip(level_values)
                            .map(|(&size, value)| mip_level_samples(size, value))
                            .collect(),
                    },
                )
            })
            .collect(),
    );

    let layer = Layer::new(
        full_size,
        LayerAttributes::named("mip"),
        Encoding {
            compression: Compression::Uncompressed,
            blocks: Blocks::Tiles(Vec2(2, 2)),
            line_order: LineOrder::Increasing,
        },
        channels,
    );

    let mut out = Cursor::new(Vec::new());
    Image::from_layer(layer).write().non_parallel().to_buffered(&mut out).unwrap();
    out.into_inner()
}

#[test]
fn mip_level_misdirected_offset_is_invalid() {
    let mut bytes = write_mip_file();

    let undamaged = read_first_layer(&bytes, false).expect("undamaged mip file");
    assert_eq!(first_channel_f32(&undamaged), vec![1.0; 16]);

    // 4x4 image with 2x2 tiles: four tiles on the largest level, then one
    // tile on each smaller mip level. Point the first largest-level entry at
    // the first tile of the next level.
    let table = offset_table_start(&bytes, 6);
    copy_offset_entry(&mut bytes, table, 4, 0);

    assert_invalid_offset_table(read_first_layer(&bytes, false));
    assert_invalid_offset_table(read_first_layer(&bytes, true));
}

#[test]
fn undamaged_multi_part_file_reads_both_layers() {
    let bytes = write_two_part_file(8, &["R", "G", "B"]);
    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .all_channels()
        .all_layers()
        .all_attributes()
        .non_parallel()
        .from_buffered(Cursor::new(&bytes))
        .unwrap();

    assert_eq!(image.layer_data.len(), 2);
    assert_eq!(
        image.layer_data[0].channel_data.list[0].sample_data.values_as_f32().collect::<Vec<_>>(),
        vec![1.0; 4]
    );
    assert_eq!(
        image.layer_data[1].channel_data.list[0].sample_data.values_as_f32().collect::<Vec<_>>(),
        vec![9.0; 16]
    );
}

#[test]
fn undamaged_multi_resolution_file_reads_largest_level() {
    let bytes = write_mip_file();
    let image = read()
        .no_deep_data()
        .all_resolution_levels()
        .all_channels()
        .first_valid_layer()
        .all_attributes()
        .non_parallel()
        .from_buffered(Cursor::new(&bytes))
        .unwrap();

    match &image.layer_data.channel_data.list[0].sample_data {
        Levels::Mip {
            level_data,
            ..
        } => {
            assert_eq!(level_data.len(), 3);
            assert_eq!(level_data[0].values_as_f32().collect::<Vec<_>>(), vec![1.0; 16]);
            assert_eq!(level_data[1].values_as_f32().collect::<Vec<_>>(), vec![0.5; 4]);
            assert_eq!(level_data[2].values_as_f32().collect::<Vec<_>>(), vec![0.25; 1]);
        }
        other => panic!("expected mip levels, got {:?}", other),
    }
}

#[test]
fn decreasing_line_order_tiles_read() {
    // The valid-file suite has decreasing scan-line files, but no decreasing
    // tiled file. Offset tables stay in increasing-y order either way.
    let samples = FlatSamples::F32(vec![1.0; 16]);
    let layer = Layer::new(
        (4, 4),
        LayerAttributes::named("decreasing tiles"),
        Encoding {
            compression: Compression::Uncompressed,
            blocks: Blocks::Tiles(Vec2(2, 2)),
            line_order: LineOrder::Decreasing,
        },
        AnyChannels::sort(std::iter::once(AnyChannel::new("R", samples)).collect()),
    );

    let mut out = Cursor::new(Vec::new());
    Image::from_layer(layer).write().non_parallel().to_buffered(&mut out).unwrap();
    let bytes = out.into_inner();

    let image = read_first_layer(&bytes, false).expect("decreasing tiled file");
    assert_eq!(first_channel_f32(&image), vec![1.0; 16]);
}

#[test]
fn swapped_offsets_inside_same_part_are_invalid() {
    // A 2 by 2 uncompressed image has two scan-line chunks. Swapping their
    // offsets keeps both chunks in the same part, but each entry then names
    // the other scan line, so the file is invalid.
    let samples = FlatSamples::F32(vec![1.0; 4]);
    let layer = Layer::new(
        (2, 2),
        LayerAttributes::named("swap"),
        Encoding::UNCOMPRESSED,
        AnyChannels::sort(std::iter::once(AnyChannel::new("R", samples)).collect()),
    );

    let mut out = Cursor::new(Vec::new());
    Image::from_layer(layer).write().non_parallel().to_buffered(&mut out).unwrap();
    let mut bytes = out.into_inner();

    let undamaged = read_first_layer(&bytes, false).expect("undamaged single-part file");
    assert_eq!(first_channel_f32(&undamaged), vec![1.0; 4]);

    let table = offset_table_start(&bytes, 2);
    let first = bytes[table..table + 8].to_vec();
    bytes.copy_within(table + 8..table + 16, table);
    bytes[table + 8..table + 16].copy_from_slice(&first);

    assert_invalid_offset_table(read_first_layer(&bytes, false));
    assert_invalid_offset_table(read_first_layer(&bytes, true));
}

#[test]
fn all_layers_parallel_misdirected_offset_is_invalid() {
    let mut bytes = write_two_part_file(2, &["R", "G", "B"]);
    let table = offset_table_start(&bytes, 4);
    copy_offset_entry(&mut bytes, table, 2, 0);

    // Default reader is parallel when the rayon feature is enabled.
    let result = read()
        .no_deep_data()
        .largest_resolution_level()
        .all_channels()
        .all_layers()
        .all_attributes()
        .from_buffered(Cursor::new(&bytes));

    match result {
        Err(Error::Invalid(message)) => {
            assert!(
                message.contains("chunk offset table"),
                "expected chunk offset table error, got invalid: {}",
                message
            );
        }
        Err(other) => panic!("expected Error::Invalid, got {:?}", other),
        Ok(_) => panic!("damaged offset table was accepted"),
    }
}
