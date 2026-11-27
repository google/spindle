// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Blocked GNU Zip Format (BGZF) random-access reader with virtual offset seeking.

use crate::gcs_io::{CachedRandomAccessFile, IoStats};
use byteorder::{ByteOrder, LittleEndian};
use flate2::{Decompress, FlushDecompress, Status};
use std::collections::HashMap;
use std::io::{self, Read};

/// Maximum uncompressed payload size of a single BGZF block per the SAMv1 specification (64 KiB).
const MAX_BGZF_UNCOMPRESSED_SIZE: usize = 65_536;

/// Splits a 64-bit BGZF virtual offset into `(compressed_block_offset, uncompressed_byte_offset)`.
#[inline]
pub fn split_virtual_offset(vo: u64) -> (u64, usize) {
    (vo >> 16, (vo & 0xFFFF) as usize)
}

/// Combines `(compressed_block_offset, uncompressed_byte_offset)` into a 64-bit BGZF virtual
/// offset.
#[inline]
pub fn make_virtual_offset(block_offset: u64, uncompressed_offset: usize) -> u64 {
    (block_offset << 16) | ((uncompressed_offset as u64) & 0xFFFF)
}

/// Reads and decompresses a single BGZF block starting at `block_offset`.
/// Returns `(uncompressed_bytes, next_block_offset)`.
pub fn read_bgzf_block_at(
    file: &mut CachedRandomAccessFile,
    decompressor: &mut Decompress,
    block_offset: u64,
) -> io::Result<(Vec<u8>, u64)> {
    if block_offset >= file.file_size() {
        return Ok((Vec::new(), block_offset));
    }

    // Read the first 36 bytes on the stack to inspect the GZIP + FEXTRA header and discover
    // BSIZE.
    let mut header_probe = [0u8; 36];
    let probe_n = file.read_at(block_offset, &mut header_probe)?;
    if probe_n == 0 {
        return Ok((Vec::new(), block_offset));
    }
    if probe_n < 18 || header_probe[0] != 31 || header_probe[1] != 139 || header_probe[2] != 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid BGZF magic at byte offset {block_offset}"),
        ));
    }

    let flg = header_probe[3];
    if (flg & 4) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("GZIP block at {block_offset} missing FEXTRA (not BGZF)"),
        ));
    }

    let xlen = LittleEndian::read_u16(&header_probe[10..12]) as usize;
    let full_header_len = 12 + xlen;
    let extra_header_buf: Vec<u8>;
    let header_bytes: &[u8] = if full_header_len <= probe_n {
        &header_probe[..full_header_len]
    } else {
        extra_header_buf = file.read_range(block_offset, full_header_len)?;
        &extra_header_buf
    };

    // Find the BC (66, 67) extra subfield containing BSIZE (uint16_t = total block size - 1).
    let mut pos = 12usize;
    let mut bsize_opt: Option<usize> = None;
    while pos + 4 <= full_header_len && pos + 4 <= header_bytes.len() {
        let si1 = header_bytes[pos];
        let si2 = header_bytes[pos + 1];
        let slen = LittleEndian::read_u16(&header_bytes[pos + 2..pos + 4]) as usize;
        pos += 4;
        if si1 == b'B' && si2 == b'C' && slen == 2 && pos + 2 <= header_bytes.len() {
            let bsize = LittleEndian::read_u16(&header_bytes[pos..pos + 2]) as usize;
            bsize_opt = Some(bsize);
            break;
        }
        pos += slen;
    }

    let bsize = bsize_opt.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("BGZF block at {block_offset} missing BC extra subfield"),
        )
    })?;
    let total_block_size = bsize + 1;
    if total_block_size < full_header_len + 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid BGZF BSIZE {bsize} at {block_offset}"),
        ));
    }

    let block_bytes = file.read_range(block_offset, total_block_size)?;
    if block_bytes.len() < total_block_size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("Truncated BGZF block at {block_offset}"),
        ));
    }

    let raw_isize = LittleEndian::read_u32(&block_bytes[total_block_size - 4..total_block_size]);
    if raw_isize > MAX_BGZF_UNCOMPRESSED_SIZE as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid BGZF ISIZE {raw_isize} at {block_offset} (exceeds {MAX_BGZF_UNCOMPRESSED_SIZE})"
            ),
        ));
    }
    let isize = raw_isize as usize;
    let deflate_slice = &block_bytes[full_header_len..total_block_size - 8];

    let mut uncompressed = vec![0u8; isize];
    if isize > 0 {
        decompressor.reset(false);
        let status = decompressor
            .decompress(deflate_slice, &mut uncompressed, FlushDecompress::Finish)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("BGZF inflate error at {block_offset}: {e}"),
                )
            })?;
        if status != Status::StreamEnd {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "BGZF block at {block_offset} did not reach end of deflate stream (status {status:?}, declared ISIZE {isize})"
                ),
            ));
        }
        let actual_out = decompressor.total_out() as usize;
        if actual_out != isize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "BGZF block at {block_offset} inflated to {actual_out} bytes, expected ISIZE {isize}"
                ),
            ));
        }
    }

    let next_block_offset = block_offset + (total_block_size as u64);
    Ok((uncompressed, next_block_offset))
}

#[derive(Debug, Clone)]
struct DecompressedBlock {
    next_block_offset: u64,
    data: Vec<u8>,
}

const MAX_CACHED_BGZF_BLOCKS: usize = 256;

/// Random-access BGZF reader that supports seeking to 64-bit BGZF virtual offsets
/// and caches decompressed 64 KiB blocks in memory.
pub struct BgzfReader {
    inner: CachedRandomAccessFile,
    block_offset: u64,
    uncompressed_offset: usize,
    blocks: HashMap<u64, DecompressedBlock>,
    decompressor: Decompress,
}

impl BgzfReader {
    pub fn new(inner: CachedRandomAccessFile) -> Self {
        Self {
            inner,
            block_offset: 0,
            uncompressed_offset: 0,
            blocks: HashMap::new(),
            decompressor: Decompress::new(false),
        }
    }

    pub fn open(uri: &str) -> io::Result<Self> {
        let file = CachedRandomAccessFile::open(uri)?;
        Ok(Self::new(file))
    }

    pub fn stats(&self) -> &IoStats {
        self.inner.stats()
    }

    pub fn take_stats(&mut self) -> IoStats {
        self.inner.take_stats()
    }

    pub fn file_size(&self) -> u64 {
        self.inner.file_size()
    }

    /// Returns the current 64-bit BGZF virtual offset.
    pub fn virtual_offset(&self) -> u64 {
        make_virtual_offset(self.block_offset, self.uncompressed_offset)
    }

    /// Seeks to an exact 64-bit BGZF virtual offset `(block_offset << 16) | uncompressed_offset`.
    pub fn seek_virtual(&mut self, vo: u64) -> io::Result<()> {
        let (block_off, u_off) = split_virtual_offset(vo);
        self.block_offset = block_off;
        self.uncompressed_offset = u_off;
        Ok(())
    }

    /// Loads the compressed bytes `[block_offset, block_offset + len)` into the file's page
    /// cache ahead of the block reads that will walk them.
    pub fn prefetch_compressed(&mut self, block_offset: u64, len: u64) -> io::Result<()> {
        self.inner.prefetch(block_offset, len)
    }

    /// Seeks to a raw compressed byte offset at the start of a BGZF block (`uncompressed_offset =
    /// 0`).
    pub fn seek_raw_block(&mut self, block_offset: u64) {
        self.block_offset = block_offset;
        self.uncompressed_offset = 0;
    }

    /// Fast slice-based line reader across BGZF blocks (avoids 1-byte-at-a-time `read` calls).
    pub fn read_line_bytes(&mut self, out: &mut Vec<u8>) -> io::Result<usize> {
        let mut total_read = 0usize;
        loop {
            if self.block_offset >= self.inner.file_size() {
                break;
            }
            self.ensure_block_loaded(self.block_offset)?;
            let block = self.blocks.get(&self.block_offset).unwrap();
            if block.data.is_empty() {
                if block.next_block_offset > self.block_offset
                    && block.next_block_offset < self.inner.file_size()
                {
                    self.block_offset = block.next_block_offset;
                    self.uncompressed_offset = 0;
                    continue;
                }
                break;
            }
            if self.uncompressed_offset >= block.data.len() {
                self.block_offset = block.next_block_offset;
                self.uncompressed_offset = 0;
                continue;
            }
            let rem = &block.data[self.uncompressed_offset..];
            if let Some(nl_idx) = rem.iter().position(|&b| b == b'\n') {
                let slice = &rem[..nl_idx];
                let trimmed = slice.strip_suffix(b"\r").unwrap_or(slice);
                out.extend_from_slice(trimmed);
                self.uncompressed_offset += nl_idx + 1;
                total_read += nl_idx + 1;
                if self.uncompressed_offset >= block.data.len() {
                    self.block_offset = block.next_block_offset;
                    self.uncompressed_offset = 0;
                }
                break;
            } else {
                out.extend_from_slice(rem);
                total_read += rem.len();
                self.block_offset = block.next_block_offset;
                self.uncompressed_offset = 0;
            }
        }
        Ok(total_read)
    }

    fn ensure_block_loaded(&mut self, block_offset: u64) -> io::Result<()> {
        if self.blocks.contains_key(&block_offset) {
            return Ok(());
        }
        let (uncompressed, next_block_offset) =
            read_bgzf_block_at(&mut self.inner, &mut self.decompressor, block_offset)?;

        if self.blocks.len() >= MAX_CACHED_BGZF_BLOCKS {
            let active = self.block_offset;
            let mut keep_toggle = false;
            self.blocks.retain(|&off, _| {
                if off == 0 || off == active {
                    return true;
                }
                keep_toggle = !keep_toggle;
                keep_toggle
            });
        }

        self.blocks
            .insert(block_offset, DecompressedBlock { next_block_offset, data: uncompressed });
        Ok(())
    }
}

impl Read for BgzfReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut total_copied = 0usize;
        while total_copied < buf.len() {
            if self.block_offset >= self.inner.file_size() {
                break;
            }
            self.ensure_block_loaded(self.block_offset)?;
            let block = self.blocks.get(&self.block_offset).unwrap();
            if block.data.is_empty() {
                // Reached BGZF EOF marker block or end of file.
                if block.next_block_offset > self.block_offset
                    && block.next_block_offset < self.inner.file_size()
                {
                    self.block_offset = block.next_block_offset;
                    self.uncompressed_offset = 0;
                    continue;
                }
                break;
            }
            if self.uncompressed_offset >= block.data.len() {
                self.block_offset = block.next_block_offset;
                self.uncompressed_offset = 0;
                continue;
            }
            let avail = block.data.len() - self.uncompressed_offset;
            let to_copy = (buf.len() - total_copied).min(avail);
            buf[total_copied..total_copied + to_copy].copy_from_slice(
                &block.data[self.uncompressed_offset..self.uncompressed_offset + to_copy],
            );
            self.uncompressed_offset += to_copy;
            total_copied += to_copy;
            if self.uncompressed_offset >= block.data.len() {
                self.block_offset = block.next_block_offset;
                self.uncompressed_offset = 0;
            }
        }
        Ok(total_copied)
    }
}
