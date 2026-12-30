//! Decodes the LJ2K files in `tests/images/valid/custom/htj2k` and compares
//! every sample with OpenEXR's own decoding of each, `<name>_decoded.exr`
//! (see `generate.py` there). OpenEXR 3.5.5 wrote and decoded the
//! `<name>_lj2k_q<Q>.exr` files, and 3.5.1 wrote the legacy
//! `<name>_lj2k351_q<Q>.exr` ones, whose lossy components carry the transfer
//! function outside the codestream (decoded by 3.5.3, matching 3.5.1).
//!
//! OpenEXR's OpenJPH picks AVX2 kernels at run time that round some
//! irreversible float conversions differently from its generic code (which the
//! `htj2k` crate follows), giving some lossy HALF samples 1 ULP above or below
//! exrs's. So reversible channels are compared with
//! `ValidationOptions::exact_bits()` and lossy ones with
//! `ValidationOptions::within_ulps(1)` (bit-identical or same sign, both
//! finite, within 1 ULP).
//! Also checks which magic numbers mark which chunks, and that damaged
//! chunks of either kind never make exrs panic.

use std::{
    io::Cursor,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
};

use exr::{
    block::chunk::{Chunk, CompressedBlock},
    image::{
        validate_results::{ValidateResult, ValidationOptions},
        write::channels::WritableChannels,
    },
    io::PeekRead,
    meta::MetaData,
    prelude::*,
};
use rand::{rngs::StdRng, Rng, SeedableRng};

fn dir() -> &'static Path {
    Path::new("tests/images/valid/custom/htj2k")
}

/// Every LJ2K fixture, in name order.
fn lj2k_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            (name.contains("_lj2k_q") || name.contains("_lj2k351_q"))
                && !name.ends_with("_decoded.exr")
        })
        .collect();
    files.sort();
    assert!(files.len() >= 18 + 14, "LJ2K fixtures missing: {:?}", files);
    files
}

/// Whether OpenEXR 3.5.0 or 3.5.1 wrote an LJ2K fixture.
fn is_legacy(path: &Path) -> bool {
    path.file_name().unwrap().to_str().unwrap().contains("_lj2k351_q")
}

fn decoded_file(lj2k_file: &Path) -> PathBuf {
    lj2k_file
        .with_file_name(format!("{}_decoded.exr", lj2k_file.file_stem().unwrap().to_str().unwrap()))
}

fn read_bytes(bytes: &[u8], pedantic: bool) -> Result<FlatImage> {
    let reader = read()
        .no_deep_data()
        .largest_resolution_level()
        .all_channels()
        .all_layers()
        .all_attributes();
    if pedantic {
        reader.pedantic().from_buffered(Cursor::new(bytes))
    } else {
        reader.from_buffered(Cursor::new(bytes))
    }
}

fn read_file(path: &Path) -> FlatImage {
    let bytes = std::fs::read(path).unwrap();
    read_bytes(&bytes, true).unwrap_or_else(|error| panic!("{}: {}", path.display(), error))
}

/// Gate: exrs decodes OpenEXR's LJ2K files, of 3.5.5 and of 3.5.1, as
/// OpenEXR does: reversible channels bit for bit, lossy ones within one unit
/// in the last place (bit-identical or same sign, both finite). (OpenEXR 3.5.1
/// decodes the legacy files to the same bits as 3.5.3: `generate.py` checks.)
#[test]
fn decodes_samples_as_openexr() {
    let mut failures = Vec::new();
    for path in lj2k_files() {
        let decoded = read_file(&path);
        let expected = read_file(&decoded_file(&path));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(decoded.layer_data.len(), expected.layer_data.len(), "{name}");

        for (decoded, expected) in decoded.layer_data.iter().zip(&expected.layer_data) {
            assert_eq!(decoded.encoding.compression, Compression::LJ2K(None), "{name}");
            assert_eq!(decoded.size, expected.size, "{name}");
            assert_eq!(
                decoded.attributes.layer_position, expected.attributes.layer_position,
                "{name}"
            );
            let channels = &decoded.channel_data.list;
            let expected_channels = &expected.channel_data.list;
            assert_eq!(channels.len(), expected_channels.len(), "{name}");

            let lossless = decoded
                .encoding
                .compression
                .is_lossless_for_channels(&decoded.channel_data.infer_channel_list());
            for ((channel, expected), lossless) in
                channels.iter().zip(expected_channels).zip(lossless)
            {
                assert_eq!(channel.name, expected.name, "{name}");
                let options = if lossless {
                    ValidationOptions::exact_bits()
                } else {
                    ValidationOptions::within_ulps(1)
                };
                if let Err(error) = expected.validate_result(channel, options, || {
                    format!("{name} channel `{}`", channel.name)
                }) {
                    failures.push(error);
                }
            }
        }
    }

    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The payload of every chunk of a single-part file: its start and size.
fn chunk_payloads(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut cursor = Cursor::new(bytes);
    let meta = MetaData::read_from_buffered(&mut cursor, true).unwrap();
    assert_eq!(meta.headers.len(), 1);
    let offsets =
        MetaData::read_offset_tables(&mut PeekRead::new(&mut cursor), &meta.headers).unwrap();
    offsets[0]
        .iter()
        .map(|&offset| {
            cursor.set_position(offset);
            let size = match Chunk::read(&mut cursor, &meta).unwrap().compressed_block {
                CompressedBlock::ScanLine(block) => block.compressed_pixels_le.len(),
                CompressedBlock::Tile(block) => block.compressed_pixels_le.len(),
                other => panic!("unexpected block: {:?}", other),
            };
            let end = cursor.position() as usize;
            (end - size, size)
        })
        .collect()
}

/// OpenEXR 3.5.1 marks its LJ2K chunks with "HT", and 3.5.5 with "HL";
/// exrs undoes the legacy transfer function only on the former. Marking a
/// legacy file's chunks "HL" makes exrs decode the codestream's integers
/// as the bits of the samples, which changes the lossy channels and only
/// them.
#[test]
fn ht_magic_marks_legacy_lj2k() {
    for path in lj2k_files() {
        let bytes = std::fs::read(&path).unwrap();
        let magic = if is_legacy(&path) {
            b"HT"
        } else {
            b"HL"
        };
        let coded = chunk_payloads(&bytes)
            .into_iter()
            .filter(|&(start, _)| &bytes[start..start + 2] == magic)
            .count();
        assert!(coded > 0 || path.ends_with("rgb_half_lj2k_q150.exr"), "{}", path.display());
    }

    let name = "rgb_float_specials_lj2k351_q110.exr";
    let mut bytes = std::fs::read(dir().join(name)).unwrap();
    let legacy = read_bytes(&bytes, true).unwrap();
    for (start, _) in chunk_payloads(&bytes) {
        assert_eq!(&bytes[start..start + 2], b"HT");
        bytes[start + 1] = b'L';
    }
    let plain = read_bytes(&bytes, true).unwrap();
    let channels = &legacy.layer_data[0].channel_data.list;
    let plain_channels = &plain.layer_data[0].channel_data.list;
    for (channel, plain_channel) in channels.iter().zip(plain_channels) {
        let lossy = ["R", "G", "B"].contains(&channel.name.to_string().as_str());
        let same = channel
            .sample_data
            .validate_result(
                &plain_channel.sample_data,
                ValidationOptions::exact_bits(),
                String::new,
            )
            .is_ok();
        assert_eq!(same, !lossy, "{name} {}", channel.name);
    }
}

/// HTJ2K chunks must carry "HT", and "HL" in them is damage.
#[test]
fn hl_magic_htj2k_is_invalid() {
    let mut bytes = std::fs::read(dir().join("y_half_htj2k256.exr")).unwrap();
    for (start, _) in chunk_payloads(&bytes) {
        assert_eq!(&bytes[start..start + 2], b"HT");
        bytes[start + 1] = b'L';
    }
    match read_bytes(&bytes, true) {
        Err(Error::Invalid(message)) => assert!(message.contains("magic"), "{}", message),
        other => panic!("{:?}", other.map(|_| ())),
    }
}

/// Damages the LJ2K chunks of each file, legacy ones included, and reads it.
/// Any outcome but a panic passes: the damage may go unnoticed, or be reported
/// as an error.
#[test]
fn damaged_chunks_do_not_panic() {
    let mut rng = StdRng::seed_from_u64(0x4C4A_324B);
    let mut failures = Vec::new();

    for path in lj2k_files() {
        let original = std::fs::read(&path).unwrap();
        // damage only coded chunks, past the header and offset table
        let coded: Vec<(usize, usize)> = chunk_payloads(&original)
            .into_iter()
            .filter(|&(start, _)| {
                let magic = &original[start..start + 2];
                magic == b"HL" || (is_legacy(&path) && magic == b"HT")
            })
            .collect();
        if coded.is_empty() {
            continue;
        }

        for round in 0..32 {
            let mut bytes = original.clone();
            let (start, size) = coded[rng.gen_range(0..coded.len())];
            let end = start + size;
            match round % 4 {
                0 => {
                    // cut the file inside the chunk
                    bytes.truncate(rng.gen_range(start..end));
                }
                1 => {
                    for _ in 0..rng.gen_range(1..8) {
                        let index = rng.gen_range(start..end);
                        bytes[index] = rng.gen();
                    }
                }
                2 => {
                    for _ in 0..rng.gen_range(1..4) {
                        let index = rng.gen_range(start..end);
                        bytes[index] ^= 1 << rng.gen_range(0..8);
                    }
                }
                _ => {
                    // shorten the chunk's codestream but not the file: the
                    // size field before the payload says fewer bytes
                    let new_size = rng.gen_range(1..size) as i32;
                    bytes[start - 4..start].copy_from_slice(&new_size.to_le_bytes());
                }
            }

            let pedantic = round % 2 == 0;
            let result = catch_unwind(AssertUnwindSafe(|| read_bytes(&bytes, pedantic)));
            if result.is_err() {
                failures.push(format!("{} round {}", path.display(), round));
            }
        }
    }

    assert!(failures.is_empty(), "panicked:\n{}", failures.join("\n"));
}
