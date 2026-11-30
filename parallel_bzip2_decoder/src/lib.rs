//! High-performance parallel bzip2 decompression library.
//!
//! This library provides efficient parallel decompression of bzip2 files by processing
//! multiple blocks concurrently. It achieves significant speedups on multi-core systems
//! compared to sequential decompression.
//!
//! # Features
//!
//! - **Parallel block decompression**: Utilizes all available CPU cores
//! - **Streaming API**: Implements `std::io::Read` for easy integration
//! - **Memory-efficient**: Uses bounded channels to limit memory usage
//! - **Zero-copy where possible**: Memory-mapped I/O for file access
//! - **Full bzip2 format support**: Handles both single-stream and multi-stream bzip2 files
//! - **Error handling**: Comprehensive error reporting with `anyhow` integration
//!
//! # Architecture
//!
//! The library uses a multi-stage pipeline:
//!
//! 1. **Scanning**: Identifies block boundaries using parallel pattern matching
//! 2. **Decompression**: Processes blocks in parallel using Rayon
//! 3. **Reordering**: Ensures output maintains correct block order
//!
//! # Quick Start
//!
//! The easiest way to use this library is through the `Bz2Decoder`:
//!
//! ```no_run
//! use parallel_bzip2_decoder::Bz2Decoder;
//! use std::io::Read;
//!
//! let mut decoder = Bz2Decoder::open("file.bz2").unwrap();
//! let mut data = Vec::new();
//! decoder.read_to_end(&mut data).unwrap();
//! ```
//!
//! # Advanced Usage
//!
//! For more control, you can use the lower-level functions:
//!
//! ```no_run
//! use parallel_bzip2_decoder::{scan_blocks, decompress_block};
//!
//! let compressed_data = std::fs::read("file.bz2").unwrap();
//! let block_receiver = scan_blocks(std::sync::Arc::new(compressed_data.clone()));
//!
//! for (start_bit, end_bit) in block_receiver {
//!     let decompressed = decompress_block(&compressed_data, start_bit, end_bit).unwrap();
//!     // Process decompressed block...
//! }
//! ```
//!
//! # Performance
//!
//! Performance scales nearly linearly with the number of CPU cores. On an 8-core system,
//! expect 6-7x speedup compared to single-threaded bzip2 decompression.
//!
//! # Thread Safety
//!
//! All public types are thread-safe. The library uses Rayon's global thread pool by default,
//! but creates dedicated pools where needed to avoid deadlocks.
//!
//! # Error Handling
//!
//! This crate uses `anyhow` for comprehensive error handling. Most functions return
//! `Result<T, anyhow::Error>` for easy error propagation using the `?` operator.
//!
//! # Memory Usage
//!
//! The library is designed with memory efficiency in mind:
//! - Memory-mapped I/O for large files
//! - Bounded channels to prevent unbounded memory growth
//! - Buffer reuse in block processing
//!
//! # Benchmarks
//!
//! Run benchmarks with `cargo bench` to measure performance on your system.
//! Various benchmark suites test different aspects of performance:
//! - Decode benchmarks with various file sizes
//! - Scanner performance
//! - End-to-end pipeline performance

pub mod decoder;
pub mod error;
pub mod scanner;
pub mod throttle;

pub use decoder::Bz2Decoder;
pub use error::{Bz2Error, Result};
pub use scanner::{extract_bits, MarkerType, Scanner};
pub use throttle::Throttle;

/// Maximum allowed uncompressed size for a single bzip2 block (2MB).
/// This protects against decompression bomb attacks.
pub const MAX_BLOCK_SIZE: usize = 2 * 1024 * 1024;

/// Maximum allowed compressed size for a single bzip2 block (4MB).
/// This protects against resource exhaustion from maliciously large compressed blocks.
pub const MAX_COMPRESSED_BLOCK_SIZE: usize = 4 * 1024 * 1024;

use bzip2::read::BzDecoder;
use crossbeam_channel::bounded;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

/// Scans bzip2 data for block boundaries and returns them via a channel.
///
/// This function spawns background threads to scan the data in parallel and identify
/// block start and end positions. The results are sent through a channel as
/// (start_bit, end_bit) tuples representing block boundaries.
///
/// # Architecture
///
/// The function creates a two-stage pipeline:
/// 1. **Scanner thread**: Performs parallel chunk-based scanning
/// 2. **Reordering thread**: Collects chunks and converts markers to block boundaries
///
/// This low-level scan does **not** validate the stream (header, stream CRC, missing
/// end-of-stream marker); use [`scan_blocks_checked`] when the input is untrusted.
///
/// # Arguments
///
/// * `data` - The bzip2 compressed data to scan
///
/// # Returns
///
/// A receiver that yields (start_bit, end_bit) tuples for each block found.
/// The receiver will be closed when all blocks have been identified.
///
/// # Performance
///
/// - **Channel buffer**: Sized at 100 to balance memory usage and throughput
/// - **Chunk buffer**: Limited to 4 chunks to prevent excessive memory usage
/// - **Thread safety**: Creates its own thread pool to avoid deadlock
///
/// # Examples
///
/// ```no_run
/// use parallel_bzip2_decoder::scan_blocks;
///
/// let data = std::fs::read("file.bz2").unwrap();
/// let blocks = scan_blocks(std::sync::Arc::new(data.clone()));
///
/// for (start, end) in blocks {
///     println!("Block from bit {} to bit {}", start, end);
/// }
/// ```
pub fn scan_blocks<T>(data: Arc<T>) -> crossbeam_channel::Receiver<(u64, u64)>
where
    T: AsRef<[u8]> + Send + Sync + 'static + ?Sized,
{
    // Channel for sending block boundaries to the caller
    // Buffer size of 100 allows good throughput without excessive memory use
    let (task_sender, task_receiver) = bounded(100);
    run_scan(data, false, move |item| match item {
        Ok(range) => task_sender.send(range).is_ok(),
        Err(_) => false, // unreachable without validation
    });
    task_receiver
}

/// Like [`scan_blocks`], but also validates the stream structure.
///
/// Items are `Ok((start_bit, end_bit))` for each block. A structural problem is reported
/// as a single trailing `Err` (after every block that precedes it), and the channel then
/// closes. The checks are:
///
/// - the data starts with a `BZh1`..`BZh9` stream header;
/// - every stream's stored combined CRC matches its blocks' CRCs;
/// - every stream ends with an end-of-stream marker (a file cut at a block boundary,
///   or with its footer removed, is an error), and at least one stream is present.
///
/// Per-block integrity (block CRC, size limits) is checked when each block is decoded.
pub fn scan_blocks_checked<T>(data: Arc<T>) -> crossbeam_channel::Receiver<Result<(u64, u64)>>
where
    T: AsRef<[u8]> + Send + Sync + 'static + ?Sized,
{
    let (task_sender, task_receiver) = bounded(100);
    run_scan(data, true, move |item| task_sender.send(item).is_ok());
    task_receiver
}

/// Shared scanner driver. `emit` returns `false` when the consumer is gone.
/// With `validate`, structural errors are emitted as `Err` and scanning stops.
fn run_scan<T, F>(data: Arc<T>, validate: bool, emit: F)
where
    T: AsRef<[u8]> + Send + Sync + 'static + ?Sized,
    F: Fn(Result<(u64, u64)>) -> bool + Send + 'static,
{
    std::thread::spawn(move || {
        let bytes: &[u8] = data.as_ref().as_ref();
        if validate {
            if let Err(e) = check_stream_header(bytes) {
                emit(Err(e));
                return;
            }
        }

        let scanner = Scanner::new();
        // Small buffer for chunks to prevent scanning too far ahead
        // This maintains cache locality and limits memory usage
        let (chunk_tx, chunk_rx) = bounded(4);

        // Spawn the actual scanning in a background thread
        let scan_data = data.clone();
        let _scan_handle = std::thread::spawn(move || {
            scanner.scan_stream(scan_data.as_ref().as_ref(), 0, chunk_tx);
        });

        // Reorder chunks and convert markers to block boundaries
        let mut chunk_buffer: HashMap<usize, Vec<(u64, MarkerType)>> = HashMap::new();
        let mut next_chunk_idx = 0;
        let mut current_block_start: Option<u64> = None;
        let mut validator = StreamValidator::new(bytes);

        for (idx, markers) in chunk_rx {
            chunk_buffer.insert(idx, markers);

            // Process chunks in order
            while let Some(markers) = chunk_buffer.remove(&next_chunk_idx) {
                for (marker_pos, mtype) in markers {
                    match mtype {
                        MarkerType::Block => {
                            // Block marker: end previous block (if any) and start new one
                            if let Some(start) = current_block_start {
                                if !emit(Ok((start, marker_pos))) {
                                    return; // Receiver dropped, stop scanning
                                }
                            }
                            if validate {
                                if let Err(e) = validator.on_block(marker_pos) {
                                    emit(Err(e));
                                    return;
                                }
                            }
                            current_block_start = Some(marker_pos);
                        }
                        MarkerType::Eos => {
                            // End-of-stream marker: end current block
                            if let Some(start) = current_block_start {
                                if !emit(Ok((start, marker_pos))) {
                                    return;
                                }
                                current_block_start = None;
                            }
                            if validate {
                                if let Err(e) = validator.on_eos(marker_pos) {
                                    emit(Err(e));
                                    return;
                                }
                            }
                        }
                    }
                }
                next_chunk_idx += 1;
            }
        }

        if validate {
            // A block with no end-of-stream marker (truncated file), or no stream at all.
            if let Err(e) = validator.finish() {
                emit(Err(e));
            }
        } else if let Some(start) = current_block_start {
            // Unvalidated mode: hand the unterminated block to the decoder as-is.
            let _ = emit(Ok((start, (bytes.len() as u64) * 8)));
        }
    });
}

/// Checks that `data` starts with a bzip2 stream header (`BZh` + level `1`..`9`).
pub fn check_stream_header(data: &[u8]) -> Result<()> {
    match data.get(..4) {
        Some([b'B', b'Z', b'h', b'1'..=b'9']) => Ok(()),
        _ => Err(Bz2Error::InvalidFormat(
            "not a bzip2 file: missing 'BZh1'..'BZh9' stream header".into(),
        )),
    }
}

/// Validates stream structure while block/end-of-stream markers are seen in file order.
///
/// Block CRCs are verified when blocks are decoded; this adds the checks that need the
/// whole stream: the combined CRC in each stream footer, and that every stream is
/// terminated. Feed it every marker in order, then call [`finish`](Self::finish).
#[derive(Debug)]
pub struct StreamValidator<'a> {
    data: &'a [u8],
    combined: u32,
    open: bool,
    streams: u64,
}

impl<'a> StreamValidator<'a> {
    /// Creates a validator over the complete input.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            combined: 0,
            open: false,
            streams: 0,
        }
    }

    /// Number of complete (terminated and CRC-checked) streams seen so far.
    pub fn streams(&self) -> u64 {
        self.streams
    }

    /// Records a block marker at `start_bit`, folding its stored CRC into the stream CRC.
    pub fn on_block(&mut self, start_bit: u64) -> Result<()> {
        let crc = read_u32_bits(self.data, start_bit + 48).ok_or_else(|| {
            Bz2Error::InvalidFormat(format!("block at bit offset {} is truncated", start_bit))
        })?;
        self.open = true;
        self.combined = self.combined.rotate_left(1) ^ crc;
        Ok(())
    }

    /// Records an end-of-stream marker at `eos_bit` and checks the stored combined CRC.
    pub fn on_eos(&mut self, eos_bit: u64) -> Result<()> {
        let expected = read_u32_bits(self.data, eos_bit + 48).ok_or_else(|| {
            Bz2Error::InvalidFormat(format!(
                "stream footer at bit offset {} is truncated",
                eos_bit
            ))
        })?;
        let actual = self.combined;
        self.combined = 0;
        self.open = false;
        if expected != actual {
            return Err(Bz2Error::StreamCrcMismatch {
                offset: eos_bit,
                expected,
                actual,
            });
        }
        self.streams += 1;
        Ok(())
    }

    /// Call after the last marker: errors if a stream was left unterminated or none exists.
    pub fn finish(&self) -> Result<()> {
        if self.open {
            return Err(Bz2Error::InvalidFormat(
                "truncated bzip2 stream: missing end-of-stream marker".into(),
            ));
        }
        if self.streams == 0 {
            return Err(Bz2Error::InvalidFormat(
                "no complete bzip2 stream found (missing end-of-stream marker)".into(),
            ));
        }
        Ok(())
    }
}

/// Decompresses a single bzip2 block and returns the decompressed data.
///
/// This is a convenience wrapper around `decompress_block_into` that allocates
/// the output buffer for you. For better performance when decompressing multiple
/// blocks, use `decompress_block_into` with reused buffers.
///
/// # Arguments
///
/// * `data` - The complete bzip2 file data
/// * `start_bit` - Bit offset where the block starts
/// * `end_bit` - Bit offset where the block ends
///
/// # Returns
///
/// The decompressed block data
///
/// # Errors
///
/// Returns an error if the block is corrupted or cannot be decompressed.
///
/// # Examples
///
/// ```no_run
/// use parallel_bzip2_decoder::{scan_blocks, decompress_block};
///
/// let data = std::fs::read("file.bz2").unwrap();
/// let blocks = scan_blocks(std::sync::Arc::new(data.clone()));
///
/// if let Some((start, end)) = blocks.iter().next() {
///     let decompressed = decompress_block(&data, start, end).unwrap();
///     println!("Decompressed {} bytes", decompressed.len());
/// }
/// ```
pub fn decompress_block(data: &[u8], start_bit: u64, end_bit: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    decompress_block_into(data, start_bit, end_bit, &mut out, &mut scratch)?;
    Ok(out)
}

/// Decompresses a single bzip2 block into provided buffers (zero-allocation).
///
/// This function is optimized for decompressing multiple blocks by reusing buffers.
/// It's used internally by the parallel decoder for maximum performance.
///
/// # Arguments
///
/// * `data` - The complete bzip2 file data
/// * `start_bit` - Bit offset where the block starts
/// * `end_bit` - Bit offset where the block ends
/// * `out` - Output buffer for decompressed data (will be cleared)
/// * `scratch` - Scratch buffer for compressed data with header (will be cleared)
///
/// # Performance
///
/// By reusing `scratch` across multiple calls, this function avoids allocating
/// a new buffer for each block. This is especially important in parallel scenarios
/// where thousands of blocks may be processed.
///
/// # Errors
///
/// Returns an error if the block is corrupted or cannot be decompressed.
///
/// # Examples
///
/// ```no_run
/// use parallel_bzip2_decoder::{scan_blocks, decompress_block_into};
///
/// let data = std::fs::read("file.bz2").unwrap();
/// let blocks = scan_blocks(std::sync::Arc::new(data.clone()));
///
/// let mut out = Vec::new();
/// let mut scratch = Vec::new();
///
/// for (start, end) in blocks {
///     decompress_block_into(&data, start, end, &mut out, &mut scratch).unwrap();
///     // Process `out`...
/// }
/// ```
pub fn decompress_block_into(
    data: &[u8],
    start_bit: u64,
    end_bit: u64,
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> Result<()> {
    let bit_len = end_bit.saturating_sub(start_bit);
    let compressed_byte_len = ((bit_len + 7) / 8) as usize;

    if compressed_byte_len > MAX_COMPRESSED_BLOCK_SIZE {
        return Err(Bz2Error::CompressedBlockLimitExceeded {
            offset: start_bit,
            limit: MAX_COMPRESSED_BLOCK_SIZE,
        });
    }

    // Validate the range: extract_bits indexes `data` directly and must not be handed
    // positions past the end (this is a public API, callers may pass arbitrary values).
    if start_bit >= end_bit || end_bit > (data.len() as u64).saturating_mul(8) {
        return Err(Bz2Error::InvalidFormat(format!(
            "invalid block range {}..{} for {} bytes of data",
            start_bit,
            end_bit,
            data.len()
        )));
    }

    scratch.clear();
    // Add minimal bzip2 header (BZh9 = highest compression level)
    scratch.extend_from_slice(b"BZh9");
    // Extract the block bits and append to scratch buffer
    extract_bits(data, start_bit, end_bit, scratch);

    // Decompress using the bzip2 crate.
    // Each block is extracted without its stream footer, so the decoder normally ends
    // with UnexpectedEof; the block CRC check below is what detects truncation/corruption.
    out.clear();
    // We take MAX_BLOCK_SIZE + 1 to detect if the limit was exceeded
    let mut decoder = BzDecoder::new(&scratch[..]).take((MAX_BLOCK_SIZE + 1) as u64);
    match decoder.read_to_end(out) {
        Ok(_) if out.len() > MAX_BLOCK_SIZE => {
            return Err(Bz2Error::DecompressionLimitExceeded {
                offset: start_bit,
                limit: MAX_BLOCK_SIZE,
            })
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => {
            return Err(Bz2Error::DecompressionFailed {
                offset: start_bit,
                source: e,
            })
        }
    }

    // A real bzip2 block always holds at least one byte. A block that decodes to nothing
    // is a truncated/forged block (its CRC would be 0 and could otherwise match).
    if out.is_empty() {
        return Err(Bz2Error::InvalidFormat(format!(
            "block at bit offset {} decodes to no data (truncated or corrupt)",
            start_bit
        )));
    }

    // Verify the block CRC: 32 bits right after the 48-bit block magic.
    let expected = read_u32_bits(data, start_bit + 48).ok_or_else(|| {
        Bz2Error::InvalidFormat(format!("block at bit offset {} is truncated", start_bit))
    })?;
    let actual = bzip2_crc(out);
    if expected != actual {
        return Err(Bz2Error::CrcMismatch {
            offset: start_bit,
            expected,
            actual,
        });
    }
    Ok(())
}

/// Reads 32 bits (MSB first) starting at an arbitrary bit position.
fn read_u32_bits(data: &[u8], bit: u64) -> Option<u32> {
    let byte = usize::try_from(bit / 8).ok()?;
    let shift = bit % 8;
    // A byte-aligned value spans 4 bytes; otherwise it straddles a 5th.
    let need = if shift == 0 { 4 } else { 5 };
    let b = data.get(byte..byte.checked_add(need)?)?;
    let mut w = [0u8; 8];
    w[3..3 + need].copy_from_slice(b);
    Some((u64::from_be_bytes(w) >> (8 - shift)) as u32)
}

const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04c1_1db7
            } else {
                c << 1
            };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// bzip2's CRC-32 (poly 0x04c11db7, MSB-first, not reflected).
fn bzip2_crc(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| {
        (c << 8) ^ CRC_TABLE[((c >> 24) as u8 ^ b) as usize]
    })
}

/// Decompresses an entire bzip2 file into memory.
///
/// This is a convenience function that combines scanning and decompression.
/// It's primarily used for testing but can be useful for simple use cases.
///
/// For more control or streaming decompression, use [`Bz2Decoder`] instead.
///
/// # Arguments
///
/// * `path` - Path to the bzip2 file
///
/// # Returns
///
/// The complete decompressed file contents
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be opened
/// - The file is not a valid bzip2 file
/// - Decompression fails
///
/// # Examples
///
/// ```no_run
/// use parallel_bzip2_decoder::decompress_file;
///
/// let data = decompress_file("file.bz2").unwrap();
/// println!("Decompressed {} bytes", data.len());
/// ```
pub fn decompress_file<P: AsRef<std::path::Path>>(path: P) -> Result<Vec<u8>> {
    let mut decoder = Bz2Decoder::open(path)?;
    let mut data = Vec::new();
    decoder.read_to_end(&mut data)?;
    Ok(data)
}

/// Decompresses an entire bzip2 file and returns the decompressed data.
///
/// # Deprecated
///
/// This function has been renamed to [`decompress_file`] for clarity.
/// The name "cat" is Unix jargon that may not be immediately clear to all users.
///
/// # Examples
///
/// ```no_run
/// use parallel_bzip2_decoder::decompress_file;
///
/// let data = decompress_file("file.bz2").unwrap();
/// println!("Decompressed {} bytes", data.len());
/// ```
#[deprecated(
    since = "0.2.0",
    note = "Use `decompress_file` instead for clearer naming"
)]
pub fn parallel_bzip2_cat<P: AsRef<std::path::Path>>(path: P) -> Result<Vec<u8>> {
    decompress_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compressed_block_limit() {
        let data = vec![0u8; 1024];
        let mut out = Vec::new();
        let mut scratch = Vec::new();

        // 5MB limit exceeded (MAX_COMPRESSED_BLOCK_SIZE is 4MB)
        let start_bit = 0;
        let end_bit = 5 * 1024 * 1024 * 8;

        let result = decompress_block_into(&data, start_bit, end_bit, &mut out, &mut scratch);
        match result {
            Err(Bz2Error::CompressedBlockLimitExceeded { offset, limit }) => {
                assert_eq!(offset, 0);
                assert_eq!(limit, MAX_COMPRESSED_BLOCK_SIZE);
            }
            _ => panic!("Expected CompressedBlockLimitExceeded error"),
        }
    }
}
