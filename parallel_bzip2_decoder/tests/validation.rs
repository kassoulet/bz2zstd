//! Stream-level validation: header, combined stream CRC, end-of-stream marker,
//! and rejection of forged empty blocks.

use bzip2::{write::BzEncoder, Compression};
use parallel_bzip2_decoder::{decompress_block_into, Bz2Decoder};
use std::io::{Read, Write};
use std::sync::Arc;

fn sample(n: usize) -> Vec<u8> {
    let mut x = 987_654_321u32;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 24) as u8 & 0x1f
        })
        .collect()
}

fn compress(data: &[u8], level: u32) -> Vec<u8> {
    let mut enc = BzEncoder::new(Vec::new(), Compression::new(level));
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn decode(data: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    Bz2Decoder::new(Arc::new(data)).read_to_end(&mut out)?;
    Ok(out)
}

#[test]
fn valid_multi_block_stream_round_trips() {
    let original = sample(500_000);
    let out = decode(compress(&original, 1)).unwrap();
    assert_eq!(out, original);
}

#[test]
fn valid_multi_stream_round_trips() {
    let a = sample(250_000);
    let b = sample(120_000);
    let mut data = compress(&a, 1);
    data.extend(compress(&b, 2));
    let out = decode(data).unwrap();
    assert_eq!([a, b].concat(), out);
}

#[test]
fn valid_empty_stream_is_accepted() {
    // "BZh9" + end-of-stream magic + combined CRC 0: a legitimate empty file.
    let data = vec![
        b'B', b'Z', b'h', b'9', 0x17, 0x72, 0x45, 0x38, 0x50, 0x90, 0, 0, 0, 0,
    ];
    assert!(decode(data).unwrap().is_empty());
}

#[test]
fn non_bzip2_input_is_rejected() {
    let err = decode(b"this is definitely not a bzip2 file".to_vec()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let err = decode(Vec::new()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn header_only_input_is_rejected() {
    // Valid header but no blocks and no end-of-stream marker.
    let err = decode(b"BZh9".to_vec()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn missing_footer_is_rejected() {
    let original = sample(300_000);
    let mut data = compress(&original, 1);
    // The footer (end-of-stream magic + CRC) is the last 10 bytes plus <=7 padding bits.
    data.truncate(data.len() - 10);
    let mut out = Vec::new();
    let err = Bz2Decoder::new(Arc::new(data))
        .read_to_end(&mut out)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(out, original[..out.len()], "valid prefix must be intact");
}

#[test]
fn corrupt_stream_crc_is_rejected() {
    let original = sample(300_000);
    let mut data = compress(&original, 1);
    // The stored combined CRC occupies the last 32 bits (before <=7 padding bits).
    let n = data.len();
    data[n - 3] ^= 0x01;
    let mut out = Vec::new();
    let err = Bz2Decoder::new(Arc::new(data))
        .read_to_end(&mut out)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    // Every block decoded fine; only the stream-level check fails, after all data.
    assert_eq!(out, original);
}

#[test]
fn forged_empty_block_is_rejected() {
    // Block magic + CRC 0 + no body: CRC of empty output is 0, so it would otherwise pass.
    let mut data = vec![0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0, 0, 0, 0];
    data.extend([0u8; 8]);
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    assert!(decompress_block_into(&data, 0, 80, &mut out, &mut scratch).is_err());
}
