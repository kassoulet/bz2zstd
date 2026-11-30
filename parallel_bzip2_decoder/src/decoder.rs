//! Parallel bzip2 decoder with streaming output.
//!
//! This module provides a high-performance decoder that processes bzip2 blocks in parallel
//! while maintaining correct output ordering. It implements the `Read` trait for seamless
//! integration with Rust's I/O ecosystem.
//!
//! # Architecture
//!
//! The decoder uses a three-stage pipeline:
//! 1. **Scanner thread**: Identifies block boundaries in the compressed data
//! 2. **Worker pool**: Decompresses blocks in parallel using Rayon
//! 3. **Reordering**: Ensures decompressed blocks are returned in the correct order
//!
//! # Performance
//!
//! - Parallel decompression scales with available CPU cores
//! - Memory-mapped I/O for efficient file access
//! - Bounded channels prevent excessive memory usage
//! - Zero-copy design where possible
//!
//! # Example
//!
//! ```no_run
//! use parallel_bzip2_decoder::Bz2Decoder;
//! use std::io::Read;
//!
//! let mut decoder = Bz2Decoder::open("file.bz2").unwrap();
//! let mut data = Vec::new();
//! decoder.read_to_end(&mut data).unwrap();
//! ```

use crossbeam_channel::{bounded, Receiver};
use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::Arc;

use crate::{decompress_block_into, scan_blocks_checked, Bz2Error, Result, Throttle};

/// Parallel bzip2 decoder implementing the `Read` trait.
///
/// This decoder processes bzip2 blocks in parallel while maintaining correct output
/// ordering. It uses a background thread pool for decompression and buffers results
/// to provide smooth streaming reads.
///
/// # Thread Safety
///
/// The decoder spawns background threads for scanning and decompression. These threads
/// are automatically cleaned up when the decoder is dropped (channels are closed).
///
/// # Memory Management
///
/// - Bounded channels limit memory usage even with fast decompression
/// - The `data` field keeps the source data alive for the lifetime of the decoder
/// - Pending blocks are buffered in a HashMap for reordering
pub struct Bz2Decoder {
    /// Source data kept alive for the decoder's lifetime.
    /// The `#[allow(dead_code)]` is intentional - this field ensures the data
    /// remains valid while background threads access it.
    #[allow(dead_code)]
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    /// Channel receiving decompressed blocks: (block_index, decompressed_data)
    receiver: Receiver<(usize, Result<Vec<u8>>)>,
    /// Current buffer being read from
    buffer: Vec<u8>,
    /// Position within the current buffer
    buffer_pos: usize,
    /// Index of the next block we expect to read
    next_block_idx: usize,
    /// Out-of-order blocks waiting to be read
    pending_blocks: HashMap<usize, Result<Vec<u8>>>,
    /// Keeps workers within a window of the reader so `pending_blocks` stays bounded.
    throttle: Arc<Throttle>,
}

impl Bz2Decoder {
    /// Opens a bzip2 file and creates a decoder using memory-mapped I/O.
    ///
    /// This is the recommended way to create a decoder for files, as it provides
    /// efficient access to the compressed data without loading it entirely into memory.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the bzip2 file
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The file cannot be opened
    /// - Memory mapping fails (e.g., insufficient address space)
    ///
    /// # Safety
    ///
    /// Uses `unsafe` for memory mapping, but this is safe because:
    /// - The file is opened read-only
    /// - The mmap is kept alive via Arc for the decoder's lifetime
    /// - No concurrent modifications to the file are expected
    pub fn open<P: AsRef<std::path::Path>>(path: P) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        // SAFETY: This is safe because:
        // 1. The file is opened read-only
        // 2. The mmap is kept alive via Arc for the decoder's lifetime
        // 3. No concurrent modifications to the file are expected
        // 4. The file handle ensures the file exists for the duration of the mmap
        let mmap =
            unsafe { memmap2::MmapOptions::new().map(&file) }.map_err(Bz2Error::MmapFailed)?;
        Ok(Self::new(Arc::new(mmap)))
    }

    /// Creates a new decoder from any data source.
    ///
    /// This constructor spawns background threads for scanning and decompression,
    /// then immediately returns. The decoder will stream decompressed data as it
    /// becomes available.
    ///
    /// # Architecture
    ///
    /// The constructor sets up a three-stage pipeline:
    ///
    /// 1. **Driver thread**: Coordinates scanning and decompression
    ///    - Calls `scan_blocks_checked()` to get block boundaries
    ///    - Feeds blocks to the worker pool via `par_bridge()`
    ///
    /// 2. **Scanner thread** (inside `scan_blocks_checked()`):
    ///    - Scans data in parallel chunks
    ///    - Sends block boundaries to the driver
    ///
    /// 3. **Worker pool** (Rayon global pool):
    ///    - Decompresses blocks in parallel
    ///    - Sends results with block indices for reordering
    ///
    /// # Channel Sizing
    ///
    /// The result channel is sized at `num_threads * 2` to:
    /// - Prevent blocking workers when decompression is faster than reading
    /// - Limit memory usage (each block can be several MB decompressed)
    /// - Maintain good throughput without excessive buffering
    ///
    /// # Arguments
    ///
    /// * `data` - Arc-wrapped data source (e.g., Vec, mmap, etc.)
    ///
    /// # Type Parameters
    ///
    /// * `T` - Any type that can be converted to a byte slice and is thread-safe
    pub fn new<T>(data: Arc<T>) -> Self
    where
        T: AsRef<[u8]> + Send + Sync + 'static,
    {
        // Channel for sending decompressed blocks back to the reader
        // Sized at 2x thread count to allow some buffering without excessive memory use
        let (result_sender, result_receiver) = bounded(rayon::current_num_threads() * 2);
        let data_ref = data;
        let data_clone = data_ref.clone();
        let throttle = Arc::new(Throttle::new(rayon::current_num_threads() * 4));
        let worker_throttle = throttle.clone();

        // Spawn the driver thread that coordinates scanning and decompression
        std::thread::spawn(move || {
            let slice = data_clone.as_ref().as_ref();
            // Get block boundaries from the scanner
            // Validated scan: header, combined stream CRC, and end-of-stream markers are
            // checked, and a structural problem arrives as an `Err` item after the blocks.
            let task_receiver = scan_blocks_checked(data_clone.clone());

            // Parallel decompression using Rayon
            // par_bridge() allows us to process an iterator in parallel
            use rayon::prelude::*;
            let _ = task_receiver
                .into_iter()
                .enumerate() // Add block index for reordering
                .par_bridge() // Convert to parallel iterator
                .try_for_each_init(
                    Vec::new, // Thread-local scratch buffer (avoids allocations)
                    |scratch, (idx, item)| -> Result<()> {
                        let mut decomp_buf = Vec::new();
                        // Decompress this block (or forward the scanner's error)
                        let res = item
                            .and_then(|(start_bit, end_bit)| {
                                decompress_block_into(
                                    slice,
                                    start_bit,
                                    end_bit,
                                    &mut decomp_buf,
                                    scratch,
                                )
                            })
                            .map(|()| decomp_buf);
                        let failed = res.is_err();
                        worker_throttle.wait(idx);
                        // Send result (or error) with index for reordering, so the
                        // reader yields every block before a failure, then the error.
                        // We use map_err to stop the parallel worker pool gracefully
                        // if the receiver has been dropped.
                        result_sender.send((idx, res)).map_err(|_| {
                            Bz2Error::Io(io::Error::new(io::ErrorKind::Other, "Receiver dropped"))
                        })?;
                        // Stop scheduling new blocks after a failure; blocks already
                        // started (all lower indices) still complete and are sent.
                        if failed {
                            return Err(Bz2Error::InvalidFormat("block failed".into()));
                        }
                        Ok(())
                    },
                );
        });

        Self {
            data: data_ref,
            receiver: result_receiver,
            buffer: Vec::new(),
            buffer_pos: 0,
            next_block_idx: 0,
            pending_blocks: HashMap::new(),
            throttle,
        }
    }

    /// Marks the current block as consumed and wakes workers waiting on backpressure.
    fn advance(&mut self) {
        self.next_block_idx += 1;
        self.throttle.set_next(self.next_block_idx);
    }
}

impl Bz2Decoder {
    /// Releases any workers blocked on backpressure so they can finish and exit.
    fn release_workers(&self) {
        self.throttle.release();
    }

    /// Converts a block error for the caller, letting workers drain (no more reads of data).
    fn fail(&self, e: Bz2Error) -> io::Error {
        self.release_workers();
        to_io_error(e)
    }
}

impl Drop for Bz2Decoder {
    fn drop(&mut self) {
        self.release_workers();
    }
}

fn to_io_error(e: Bz2Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

impl std::fmt::Debug for Bz2Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bz2Decoder")
            .field("buffer_len", &self.buffer.len())
            .field("buffer_pos", &self.buffer_pos)
            .field("next_block_idx", &self.next_block_idx)
            .field("pending_blocks_count", &self.pending_blocks.len())
            .finish_non_exhaustive()
    }
}

impl Read for Bz2Decoder {
    /// Reads decompressed data into the provided buffer.
    ///
    /// This implementation handles the complexity of parallel decompression while
    /// maintaining correct block ordering. Blocks may arrive out of order from the
    /// worker pool, so we buffer them until we can return them sequentially.
    ///
    /// # Algorithm
    ///
    /// 1. If we have buffered data, return it immediately
    /// 2. Otherwise, try to get the next expected block from pending blocks
    /// 3. If not available, receive blocks from the channel until we get the right one
    /// 4. Buffer out-of-order blocks for later
    /// 5. Recursively call read() to actually copy data to the caller's buffer
    ///
    /// # Returns
    ///
    /// - `Ok(n)` where n > 0: Successfully read n bytes
    /// - `Ok(0)`: End of stream (all blocks decompressed)
    /// - `Err(e)`: a block failed to decompress (corrupt input, `InvalidData`).
    ///   All blocks before the failing one are returned first.
    ///
    /// # Performance
    ///
    /// The recursive call at the end is optimized away by the compiler (tail call).
    /// The HashMap lookup for pending blocks is O(1) average case.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Fast path: return buffered data if available
        if self.buffer_pos < self.buffer.len() {
            let len = std::cmp::min(buf.len(), self.buffer.len() - self.buffer_pos);
            buf[..len].copy_from_slice(&self.buffer[self.buffer_pos..self.buffer_pos + len]);
            self.buffer_pos += len;
            return Ok(len);
        }

        // Buffer empty, need to get the next block
        loop {
            // Check if we have the next expected block in pending blocks
            if let Some(block) = self.pending_blocks.remove(&self.next_block_idx) {
                self.buffer = block.map_err(|e| self.fail(e))?;
                self.buffer_pos = 0;
                self.advance();
                // Tail recursion: actually copy data to caller's buffer
                return self.read(buf);
            }

            // Receive blocks from the channel
            match self.receiver.recv() {
                Ok((idx, block)) => {
                    if idx == self.next_block_idx {
                        // This is the block we're waiting for
                        self.buffer = block.map_err(|e| self.fail(e))?;
                        self.buffer_pos = 0;
                        self.advance();
                        return self.read(buf);
                    } else {
                        // Out-of-order block, buffer it for later
                        self.pending_blocks.insert(idx, block);
                    }
                }
                Err(_) => {
                    // Channel closed, all blocks have been processed
                    return Ok(0);
                }
            }
        }
    }
}
