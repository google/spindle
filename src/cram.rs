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

//! CRAM v2.1 / v3.0 (`.cram`) and CRAI index (`.crai`) reader with reference-based sequence
//! reconstruction, rANS / gzip / bzip2 / zstd block decompression, and conversion into
//! `BamRegionResult`.

use crate::bam::{
    accumulate_base_mod_in_coverage, coalesce_reference_spans, decode_base_modifications,
    pack_reads_into_rows, parse_aux_tags_filtered, spatially_downsample_reads, AlignedSpan,
    ApproxCoverageBin, BamContig, BamHeader, BamReadRecord, BamRegionResult, BaseCoverageBin,
    ReadDeletion, ReadInsertion, ReadMismatch, ReadRefSkip, SpliceJunction,
};
use crate::gcs_io::{read_entire_file, CachedRandomAccessFile, IoStats};
use byteorder::{ByteOrder, LittleEndian};
use flate2::read::GzDecoder;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Cursor, Read};

/// A single entry in a `.crai` index file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CraiEntry {
    pub seq_id: i32,
    /// 1-based alignment start.
    pub alignment_start: u64,
    pub alignment_span: u64,
    /// Byte offset of the CRAM container header from the start of the `.cram` file.
    pub container_offset: u64,
    /// Relative byte offset of the slice header from the end of the container header.
    pub slice_offset: u64,
    /// Size of the slice in bytes.
    pub slice_bytes: u64,
}

/// Parsed `.crai` index for random-access CRAM container lookup.
#[derive(Debug, Clone, Default)]
pub struct CraiIndex {
    pub entries: Vec<CraiEntry>,
}

impl CraiIndex {
    /// Loads a `.crai` index for `cram_path` (trying `<cram_path>.crai` then stripping `.cram` +
    /// `.crai`).
    pub fn load_for_cram(cram_path: &str) -> io::Result<(Self, IoStats)> {
        let candidates = if let Some(stem) = cram_path.strip_suffix(".cram") {
            vec![format!("{cram_path}.crai"), format!("{stem}.crai")]
        } else {
            vec![format!("{cram_path}.crai")]
        };
        let mut last_err = None;
        for cand in candidates {
            match read_entire_file(&cand) {
                Ok((bytes, stats)) => {
                    let idx = Self::parse(&bytes)?;
                    return Ok((idx, stats));
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "CRAI index not found")))
    }

    /// Parses a gzipped or plain-text `.crai` index byte buffer.
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
        let text = if is_gzip {
            let mut gz = GzDecoder::new(Cursor::new(bytes));
            let mut s = String::new();
            gz.read_to_string(&mut s)?;
            s
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        };

        let mut entries = Vec::new();
        for line in BufReader::new(Cursor::new(text.as_bytes())).lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() < 6 {
                continue;
            }
            let Ok(seq_id) = cols[0].parse::<i32>() else {
                continue;
            };
            let Ok(alignment_start) = cols[1].parse::<u64>() else {
                continue;
            };
            let Ok(alignment_span) = cols[2].parse::<u64>() else {
                continue;
            };
            let Ok(container_offset) = cols[3].parse::<u64>() else {
                continue;
            };
            let Ok(slice_offset) = cols[4].parse::<u64>() else {
                continue;
            };
            let Ok(slice_bytes) = cols[5].parse::<u64>() else {
                continue;
            };
            entries.push(CraiEntry {
                seq_id,
                alignment_start,
                alignment_span,
                container_offset,
                slice_offset,
                slice_bytes,
            });
        }
        Ok(Self { entries })
    }

    /// Returns unique container byte offsets overlapping `ref_id` and 0-based `[start, end)`.
    pub fn query_container_offsets(&self, ref_id: usize, start: u64, end: u64) -> Vec<u64> {
        let target_seq = ref_id as i32;
        let start_1 = start + 1;
        let end_1 = end;
        let mut offsets = Vec::new();
        for e in &self.entries {
            // Multi-reference containers have seq_id == -2
            if e.seq_id == -2 {
                offsets.push(e.container_offset);
                continue;
            }
            if e.seq_id != target_seq {
                continue;
            }
            let c_start = e.alignment_start;
            let c_end = e.alignment_start.saturating_add(e.alignment_span.max(1)) - 1;
            if c_end >= start_1 && c_start <= end_1 {
                offsets.push(e.container_offset);
            }
        }
        offsets.sort_unstable();
        offsets.dedup();
        offsets
    }

    /// Returns `(min_start_0, max_end_0)` covering all slices overlapping `ref_id:start-end`.
    pub fn overlapping_alignment_bounds(&self, ref_id: usize, start: u64, end: u64) -> (u64, u64) {
        let target_seq = ref_id as i32;
        let start_1 = start + 1;
        let end_1 = end;
        let mut min_start_0 = start;
        let mut max_end_0 = end;
        for e in &self.entries {
            if e.seq_id != target_seq {
                continue;
            }
            let c_start = e.alignment_start;
            let c_end = e.alignment_start.saturating_add(e.alignment_span.max(1)) - 1;
            if c_end >= start_1 && c_start <= end_1 {
                min_start_0 = min_start_0.min(c_start.saturating_sub(1));
                max_end_0 = max_end_0.max(c_end);
            }
        }
        (min_start_0, max_end_0.min(min_start_0 + 250_000))
    }

    /// Approximates regional coverage (`ApproxCoverageBin`s) over 0-based `[start, end)` on
    /// `ref_id` directly from the `.crai` slice entries (`alignment_start`, `alignment_span`, and
    /// `slice_bytes`), performing zero additional file or network I/O.
    pub fn estimate_region_coverage(
        &self,
        ref_id: usize,
        contig_length: u64,
        start: u64,
        end: u64,
        max_bins: usize,
    ) -> Vec<ApproxCoverageBin> {
        let contig_len = contig_length.max(end).max(1);
        let total_tiles = ((contig_len + 16_383) / 16_384) as usize;
        if total_tiles == 0 {
            return Vec::new();
        }
        let target_seq = ref_id as i32;
        let mut tile_bytes = vec![0.0f64; total_tiles];
        for e in &self.entries {
            if e.seq_id != target_seq || e.slice_bytes == 0 {
                continue;
            }
            let s0 = e.alignment_start.saturating_sub(1);
            let span = e.alignment_span.max(1);
            let e0 = (s0 + span).min(contig_len).max(s0 + 1);
            let first_t = (s0 / 16_384) as usize;
            let last_t = ((e0.saturating_sub(1)) / 16_384).min((total_tiles - 1) as u64) as usize;
            for t in first_t..=last_t {
                let ts = (t as u64) * 16_384;
                let te = ((t as u64 + 1) * 16_384).min(contig_len);
                let ov_start = s0.max(ts);
                let ov_end = e0.min(te);
                if ov_end > ov_start {
                    let frac = (ov_end - ov_start) as f64 / (e0 - s0).max(1) as f64;
                    tile_bytes[t] += (e.slice_bytes as f64) * frac;
                }
            }
        }

        // CRAM typically uses ~0.22 compressed bytes per 1x reference base of aligned sequence.
        let cram_bytes_per_bp = 0.22f64;
        let start_clamped = start.min(contig_len.saturating_sub(1));
        let end_clamped = end.max(start_clamped + 1).min(contig_len);
        let first_tile = (start_clamped / 16_384) as usize;
        let last_tile =
            ((end_clamped.saturating_sub(1)) / 16_384).min((total_tiles - 1) as u64) as usize;
        if first_tile > last_tile {
            return Vec::new();
        }
        let vis_tiles = last_tile - first_tile + 1;
        let target_bins = max_bins.max(8);
        let tiles_per_bin = (vis_tiles + target_bins - 1) / target_bins;

        let mut out = Vec::with_capacity(vis_tiles.min(target_bins + 2));
        let mut t_idx = first_tile;
        while t_idx <= last_tile {
            let group_end_tile = (t_idx + tiles_per_bin).min(last_tile + 1);
            let bin_start_bp = (t_idx as u64 * 16_384).max(start_clamped);
            let bin_end_bp =
                ((group_end_tile as u64) * 16_384).min(end_clamped).max(bin_start_bp + 1);
            let mut sum_bytes = 0.0f64;
            let mut sum_bp = 0.0f64;
            for tile in t_idx..group_end_tile {
                let ts = (tile as u64) * 16_384;
                let te = ((tile as u64 + 1) * 16_384).min(contig_len);
                sum_bytes += tile_bytes[tile];
                sum_bp += te.saturating_sub(ts).max(1) as f64;
            }
            let raw_depth = (sum_bytes / (cram_bytes_per_bp * sum_bp.max(1.0))).max(0.0);
            let depth = ((raw_depth * 10.0).round() / 10.0) as f32;
            out.push(ApproxCoverageBin { start: bin_start_bp, end: bin_end_bp, depth });
            t_idx = group_end_tile;
        }
        out
    }
}

/// Decodes a CRAM ITF-8 (32-bit signed integer) from `buf` at `*pos`.
pub fn read_itf8(buf: &[u8], pos: &mut usize) -> io::Result<i32> {
    if *pos >= buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading ITF-8"));
    }
    let b0 = buf[*pos] as u32;
    if (b0 & 0x80) == 0 {
        *pos += 1;
        Ok(b0 as i32)
    } else if (b0 & 0xC0) == 0x80 {
        if *pos + 2 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading 2-byte ITF-8"));
        }
        let v = ((b0 & 0x3F) << 8) | (buf[*pos + 1] as u32);
        *pos += 2;
        Ok(v as i32)
    } else if (b0 & 0xE0) == 0xC0 {
        if *pos + 3 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading 3-byte ITF-8"));
        }
        let v = ((b0 & 0x1F) << 16) | ((buf[*pos + 1] as u32) << 8) | (buf[*pos + 2] as u32);
        *pos += 3;
        Ok(v as i32)
    } else if (b0 & 0xF0) == 0xE0 {
        if *pos + 4 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading 4-byte ITF-8"));
        }
        let v = ((b0 & 0x0F) << 24)
            | ((buf[*pos + 1] as u32) << 16)
            | ((buf[*pos + 2] as u32) << 8)
            | (buf[*pos + 3] as u32);
        *pos += 4;
        Ok(v as i32)
    } else {
        if *pos + 5 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading 5-byte ITF-8"));
        }
        let v = ((b0 & 0x0F) << 28)
            | ((buf[*pos + 1] as u32) << 20)
            | ((buf[*pos + 2] as u32) << 12)
            | ((buf[*pos + 3] as u32) << 4)
            | ((buf[*pos + 4] as u32) & 0x0F);
        *pos += 5;
        Ok(v as i32)
    }
}

/// Decodes a CRAM LTF-8 (64-bit signed integer) from `buf` at `*pos`.
pub fn read_ltf8(buf: &[u8], pos: &mut usize) -> io::Result<i64> {
    if *pos >= buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading LTF-8"));
    }
    let b0 = buf[*pos];
    let leading_ones = b0.leading_ones() as usize;
    let total_bytes = (leading_ones + 1).min(9);
    if *pos + total_bytes > buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading LTF-8 payload"));
    }
    let mut val = if leading_ones < 8 { (b0 & (0xFF >> (leading_ones + 1))) as u64 } else { 0u64 };
    for i in 1..total_bytes {
        val = (val << 8) | (buf[*pos + i] as u64);
    }
    *pos += total_bytes;
    Ok(val as i64)
}

#[derive(Debug, Clone)]
struct CramContainerHeader {
    length: usize,
    ref_seq_id: i32,
    alignment_start: i32,
    alignment_span: i32,
    num_records: i32,
    num_blocks: usize,
    landmarks: Vec<usize>,
    header_bytes_len: usize,
}

fn parse_container_header(buf: &[u8], major_version: u8) -> io::Result<CramContainerHeader> {
    if buf.len() < 12 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Buffer too short for CRAM container header",
        ));
    }
    let length = LittleEndian::read_i32(&buf[0..4]).max(0) as usize;
    let mut pos = 4usize;
    let ref_seq_id = read_itf8(buf, &mut pos)?;
    let alignment_start = read_itf8(buf, &mut pos)?;
    let alignment_span = read_itf8(buf, &mut pos)?;
    let num_records = read_itf8(buf, &mut pos)?;
    if major_version >= 3 {
        let _record_counter = read_ltf8(buf, &mut pos)?;
    } else {
        let _record_counter = read_itf8(buf, &mut pos)?;
    }
    let _bases = read_ltf8(buf, &mut pos)?;
    let num_blocks = read_itf8(buf, &mut pos)?.max(0) as usize;
    let num_landmarks = read_itf8(buf, &mut pos)?.max(0) as usize;
    let mut landmarks = Vec::with_capacity(num_landmarks.min(1024));
    for _ in 0..num_landmarks {
        landmarks.push(read_itf8(buf, &mut pos)?.max(0) as usize);
    }
    if major_version >= 3 {
        if pos + 4 > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading CRAM v3 container CRC32",
            ));
        }
        pos += 4;
    }
    Ok(CramContainerHeader {
        length,
        ref_seq_id,
        alignment_start,
        alignment_span,
        num_records,
        num_blocks,
        landmarks,
        header_bytes_len: pos,
    })
}

#[derive(Debug, Clone)]
struct CramBlock {
    content_type: u8,
    content_id: i32,
    data: Vec<u8>,
}

fn read_cram_block(buf: &[u8], pos: &mut usize, major_version: u8) -> io::Result<CramBlock> {
    if *pos + 2 > buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading CRAM block header"));
    }
    let method = buf[*pos];
    let content_type = buf[*pos + 1];
    *pos += 2;
    let content_id = read_itf8(buf, pos)?;
    let comp_size = read_itf8(buf, pos)?.max(0) as usize;
    let uncomp_size = read_itf8(buf, pos)?.max(0) as usize;
    if *pos + comp_size > buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading CRAM block payload"));
    }
    let comp_slice = &buf[*pos..*pos + comp_size];
    *pos += comp_size;
    if major_version >= 3 {
        if *pos + 4 <= buf.len() {
            *pos += 4; // CRC32
        }
    }

    let data = decompress_cram_block(method, comp_slice, uncomp_size)?;
    Ok(CramBlock { content_type, content_id, data })
}

fn decompress_cram_block(method: u8, comp_slice: &[u8], uncomp_size: usize) -> io::Result<Vec<u8>> {
    match method {
        0 => Ok(comp_slice.to_vec()),
        1 => {
            // gzip
            let mut dec = GzDecoder::new(Cursor::new(comp_slice));
            let mut out = Vec::with_capacity(uncomp_size);
            dec.read_to_end(&mut out)?;
            Ok(out)
        }
        2 => {
            // bzip2
            #[cfg(feature = "native_backends")]
            {
                let mut dec = bzip2::read::BzDecoder::new(Cursor::new(comp_slice));
                let mut out = Vec::with_capacity(uncomp_size);
                dec.read_to_end(&mut out)?;
                Ok(out)
            }
            #[cfg(not(feature = "native_backends"))]
            {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "bzip2 CRAM block compression is not supported in WebAssembly build",
                ))
            }
        }
        4 => {
            // rANS 4x8 (CRAM v3.0 standard rANS order-0 / order-1)
            rans_decode_4x8(comp_slice, uncomp_size)
        }
        6 => {
            // zstd
            #[cfg(feature = "native_backends")]
            {
                zstd::stream::decode_all(Cursor::new(comp_slice))
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            #[cfg(not(feature = "native_backends"))]
            {
                let mut dec = ruzstd::decoding::StreamingDecoder::new(comp_slice)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
                let mut out = Vec::with_capacity(uncomp_size);
                dec.read_to_end(&mut out)?;
                Ok(out)
            }
        }
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Unsupported CRAM block compression method {other}"),
        )),
    }
}

/// Decodes CRAM 4-way interleaved 8-bit rANS (`method == 4`, order 0 and order 1).
fn rans_decode_4x8(src: &[u8], expected_uncomp: usize) -> io::Result<Vec<u8>> {
    if src.len() < 9 {
        return Ok(Vec::new());
    }
    let order = src[0];
    let _comp_len = LittleEndian::read_u32(&src[1..5]) as usize;
    let raw_len = LittleEndian::read_u32(&src[5..9]) as usize;
    let out_len = if raw_len > 0 { raw_len } else { expected_uncomp };
    if out_len == 0 {
        return Ok(Vec::new());
    }
    let mut pos = 9usize;

    if order == 0 {
        let (freqs, cum, sym_lookup) = read_rans_order0_table(src, &mut pos)?;
        if pos + 16 > src.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading rANS initial state",
            ));
        }
        let mut r = [
            LittleEndian::read_u32(&src[pos..pos + 4]),
            LittleEndian::read_u32(&src[pos + 4..pos + 8]),
            LittleEndian::read_u32(&src[pos + 8..pos + 12]),
            LittleEndian::read_u32(&src[pos + 12..pos + 16]),
        ];
        pos += 16;

        let mut out = vec![0u8; out_len];
        for (i, slot) in out.iter_mut().enumerate() {
            let lane = i & 3;
            let f_val = (r[lane] & 0xFFF) as usize;
            let s = sym_lookup[f_val];
            *slot = s;
            let freq = freqs[s as usize] as u32;
            let c = cum[s as usize] as u32;
            r[lane] =
                freq.wrapping_mul(r[lane] >> 12).wrapping_add(r[lane] & 0xFFF).wrapping_sub(c);
            while r[lane] < (1 << 23) && pos < src.len() {
                r[lane] = (r[lane] << 8) | (src[pos] as u32);
                pos += 1;
            }
        }
        Ok(out)
    } else if order == 1 {
        let mut freqs = vec![[0u16; 256]; 256];
        let mut cum = vec![[0u16; 256]; 256];
        let mut lookup = vec![[0u8; 4096]; 256];

        if pos >= src.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading rANS O1 table"));
        }
        let mut rle_i = 0usize;
        let mut sym = src[pos] as usize;
        pos += 1;
        loop {
            let (f, c, l) = read_rans_order0_table(src, &mut pos)?;
            if sym < 256 {
                freqs[sym] = f;
                cum[sym] = c;
                lookup[sym] = l;
            }
            if rle_i == 0 && pos < src.len() && sym + 1 == (src[pos] as usize) {
                sym = src[pos] as usize;
                pos += 1;
                if pos >= src.len() {
                    break;
                }
                rle_i = src[pos] as usize;
                pos += 1;
            } else if rle_i > 0 {
                rle_i -= 1;
                sym += 1;
                if sym > 255 {
                    break;
                }
            } else {
                if pos >= src.len() {
                    break;
                }
                sym = src[pos] as usize;
                pos += 1;
            }
            if sym == 0 {
                break;
            }
        }

        if pos + 16 > src.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading rANS O1 initial state",
            ));
        }
        let mut r = [
            LittleEndian::read_u32(&src[pos..pos + 4]),
            LittleEndian::read_u32(&src[pos + 4..pos + 8]),
            LittleEndian::read_u32(&src[pos + 8..pos + 12]),
            LittleEndian::read_u32(&src[pos + 12..pos + 16]),
        ];
        pos += 16;

        let quarter = out_len / 4;
        let mut out = vec![0u8; out_len];
        let mut last = [0usize; 4];
        for i in 0..quarter {
            for lane in 0..4 {
                let ctx = last[lane];
                let f_val = (r[lane] & 0xFFF) as usize;
                let s = lookup[ctx][f_val];
                out[lane * quarter + i] = s;
                let freq = freqs[ctx][s as usize] as u32;
                let c = cum[ctx][s as usize] as u32;
                r[lane] =
                    freq.wrapping_mul(r[lane] >> 12).wrapping_add(r[lane] & 0xFFF).wrapping_sub(c);
                while r[lane] < (1 << 23) && pos < src.len() {
                    r[lane] = (r[lane] << 8) | (src[pos] as u32);
                    pos += 1;
                }
                last[lane] = s as usize;
            }
        }
        for i in (quarter * 4)..out_len {
            let ctx = last[3];
            let f_val = (r[3] & 0xFFF) as usize;
            let s = lookup[ctx][f_val];
            out[i] = s;
            let freq = freqs[ctx][s as usize] as u32;
            let c = cum[ctx][s as usize] as u32;
            r[3] = freq.wrapping_mul(r[3] >> 12).wrapping_add(r[3] & 0xFFF).wrapping_sub(c);
            while r[3] < (1 << 23) && pos < src.len() {
                r[3] = (r[3] << 8) | (src[pos] as u32);
                pos += 1;
            }
            last[3] = s as usize;
        }
        Ok(out)
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, format!("Unsupported rANS order {order}")))
    }
}

fn read_rans_order0_table(
    src: &[u8],
    pos: &mut usize,
) -> io::Result<([u16; 256], [u16; 256], [u8; 4096])> {
    let mut freqs = [0u16; 256];
    let mut cum = [0u16; 256];
    let mut lookup = [0u8; 4096];

    if *pos >= src.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading rANS table"));
    }
    let mut rle = 0usize;
    let mut x = 0u16;
    let mut j = src[*pos] as usize;
    *pos += 1;
    loop {
        let mut f = read_rans_freq(src, pos)?;
        if f == 0 {
            f = 4096;
        }
        if j < 256 {
            freqs[j] = f;
            cum[j] = x;
            let end_x = x.saturating_add(f).min(4096);
            for slot in &mut lookup[x as usize..end_x as usize] {
                *slot = j as u8;
            }
            x = x.saturating_add(f);
        }

        if rle == 0 && *pos < src.len() && j + 1 == (src[*pos] as usize) {
            j = src[*pos] as usize;
            *pos += 1;
            if *pos >= src.len() {
                break;
            }
            rle = src[*pos] as usize;
            *pos += 1;
        } else if rle > 0 {
            rle -= 1;
            j += 1;
            if j > 255 {
                break;
            }
        } else {
            if *pos >= src.len() {
                break;
            }
            j = src[*pos] as usize;
            *pos += 1;
        }
        if j == 0 {
            break;
        }
    }
    if x > 0 && x < 4096 {
        let fill_sym = lookup[(x - 1) as usize];
        for slot in &mut lookup[x as usize..4096] {
            *slot = fill_sym;
        }
    }
    Ok((freqs, cum, lookup))
}

fn read_rans_freq(src: &[u8], pos: &mut usize) -> io::Result<u16> {
    if *pos >= src.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading rANS freq"));
    }
    let b0 = src[*pos] as u16;
    *pos += 1;
    if (b0 & 0x80) != 0 {
        if *pos >= src.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading rANS freq 2"));
        }
        let b1 = src[*pos] as u16;
        *pos += 1;
        Ok(((b0 & 0x7F) << 8) | b1)
    } else {
        Ok(b0)
    }
}

/// Reads the CRAM file definition and SAM header container from the start of a `.cram` file.
pub fn read_cram_header(file: &mut CachedRandomAccessFile) -> io::Result<(BamHeader, u8)> {
    // Read initial 256 KiB chunk containing the 26-byte file definition and first container.
    let file_sz = file.file_size();
    let initial_read = file_sz.min(512 * 1024) as usize;
    let buf = file.read_range(0, initial_read)?;
    if buf.len() < 26 || &buf[0..4] != b"CRAM" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid CRAM magic (expected 'CRAM')",
        ));
    }
    let major = buf[4];
    let _minor = buf[5];

    let container_hdr = parse_container_header(&buf[26..], major)?;
    let block_start = 26 + container_hdr.header_bytes_len;
    let total_needed = block_start + container_hdr.length;
    let full_buf = if total_needed > buf.len() { file.read_range(0, total_needed)? } else { buf };

    let mut pos = block_start;
    let first_block = read_cram_block(&full_buf, &mut pos, major)?;
    if first_block.data.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "CRAM SAM header block is shorter than 4 bytes",
        ));
    }
    let sam_len = LittleEndian::read_i32(&first_block.data[0..4]).max(0) as usize;
    let end_idx = (4 + sam_len).min(first_block.data.len());
    let header_text = String::from_utf8_lossy(&first_block.data[4..end_idx]).to_string();

    let contigs = parse_sam_sq_lines(&header_text);
    let sample_name = BamHeader::extract_sample_from_header_text(&header_text);
    Ok((BamHeader { contigs, header_text, sample_name, first_record_virtual_offset: 0 }, major))
}

fn parse_sam_sq_lines(header_text: &str) -> Vec<BamContig> {
    let mut contigs = Vec::new();
    for line in header_text.lines() {
        if !line.starts_with("@SQ\t") && !line.starts_with("@SQ ") {
            continue;
        }
        let mut name = None;
        let mut length = None;
        for field in line.split('\t').skip(1) {
            if let Some(sn) = field.strip_prefix("SN:") {
                name = Some(sn.trim().to_string());
            } else if let Some(ln) = field.strip_prefix("LN:") {
                length = ln.trim().parse::<u64>().ok();
            }
        }
        if let (Some(n), Some(l)) = (name, length) {
            let ref_id = contigs.len();
            contigs.push(BamContig { ref_id, name: n, length: l });
        }
    }
    contigs
}

#[derive(Debug, Clone)]
enum CramCodec {
    Null,
    External { block_content_id: i32 },
    Huffman { alphabet: Vec<i32>, bit_lens: Vec<i32>, table: Vec<(i32, i32, i32)> },
    ByteArrayLen { len_codec: Box<CramCodec>, val_codec: Box<CramCodec> },
    ByteArrayStop { stop_byte: u8, block_content_id: i32 },
    Beta { offset: i32, num_bits: u32 },
    Subexp { offset: i32, k: u32 },
    Gamma { offset: i32 },
}

fn parse_cram_encoding(buf: &[u8], pos: &mut usize) -> io::Result<CramCodec> {
    let codec_id = read_itf8(buf, pos)?;
    let param_len = read_itf8(buf, pos)?.max(0) as usize;
    if *pos + param_len > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "EOF reading CRAM encoding parameters",
        ));
    }
    let param_end = *pos + param_len;
    let mut p = *pos;
    *pos = param_end;

    match codec_id {
        0 => Ok(CramCodec::Null),
        1 => {
            let block_content_id = read_itf8(buf, &mut p)?;
            Ok(CramCodec::External { block_content_id })
        }
        4 => {
            let n_sym = read_itf8(buf, &mut p)?.max(0) as usize;
            let mut alphabet = Vec::with_capacity(n_sym.min(1024));
            for _ in 0..n_sym {
                alphabet.push(read_itf8(buf, &mut p)?);
            }
            let n_len = read_itf8(buf, &mut p)?.max(0) as usize;
            let mut bit_lens = Vec::with_capacity(n_len.min(1024));
            for _ in 0..n_len {
                bit_lens.push(read_itf8(buf, &mut p)?);
            }
            let mut table: Vec<(i32, i32, i32)> = Vec::new();
            if alphabet.len() > 1 && bit_lens.first() != Some(&0) {
                let mut pairs: Vec<(i32, i32)> =
                    alphabet.iter().copied().zip(bit_lens.iter().copied()).collect();
                pairs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                let mut code = 0i32;
                let mut prev_len = 0i32;
                table.reserve(pairs.len());
                for (sym, bl) in pairs {
                    if bl <= 0 {
                        continue;
                    }
                    code <<= bl - prev_len;
                    table.push((bl, code, sym));
                    code += 1;
                    prev_len = bl;
                }
            }
            Ok(CramCodec::Huffman { alphabet, bit_lens, table })
        }
        5 => {
            let len_codec = Box::new(parse_cram_encoding(buf, &mut p)?);
            let val_codec = Box::new(parse_cram_encoding(buf, &mut p)?);
            Ok(CramCodec::ByteArrayLen { len_codec, val_codec })
        }
        6 => {
            if p >= param_end {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in ByteArrayStop codec",
                ));
            }
            let stop_byte = buf[p];
            p += 1;
            let block_content_id = read_itf8(buf, &mut p)?;
            Ok(CramCodec::ByteArrayStop { stop_byte, block_content_id })
        }
        7 => {
            let offset = read_itf8(buf, &mut p)?;
            let num_bits = read_itf8(buf, &mut p)?.max(0) as u32;
            Ok(CramCodec::Beta { offset, num_bits })
        }
        8 => {
            let offset = read_itf8(buf, &mut p)?;
            let k = read_itf8(buf, &mut p)?.max(0) as u32;
            Ok(CramCodec::Subexp { offset, k })
        }
        9 => {
            let offset = read_itf8(buf, &mut p)?;
            Ok(CramCodec::Gamma { offset })
        }
        _ => Ok(CramCodec::Null),
    }
}

#[derive(Debug, Clone)]
struct CramCompressionHeader {
    read_names_included: bool,
    ap_data_series_delta: bool,
    ref_required: bool,
    substitution_matrix: [[u8; 4]; 5],
    tag_dictionary: Vec<Vec<[u8; 3]>>,
    data_series: HashMap<[u8; 2], CramCodec>,
    tag_codecs: HashMap<i32, CramCodec>,
}

impl Default for CramCompressionHeader {
    fn default() -> Self {
        Self {
            read_names_included: true,
            ap_data_series_delta: true,
            ref_required: true,
            substitution_matrix: [
                [b'C', b'G', b'T', b'N'], // A
                [b'A', b'G', b'T', b'N'], // C
                [b'A', b'C', b'T', b'N'], // G
                [b'A', b'C', b'G', b'N'], // T
                [b'A', b'C', b'G', b'T'], // N
            ],
            tag_dictionary: Vec::new(),
            data_series: HashMap::new(),
            tag_codecs: HashMap::new(),
        }
    }
}

fn parse_compression_header(buf: &[u8]) -> io::Result<CramCompressionHeader> {
    let mut hdr = CramCompressionHeader::default();
    let mut pos = 0usize;

    // 1. Preservation map
    let pmap_bytes = read_itf8(buf, &mut pos)?.max(0) as usize;
    let pmap_end = (pos + pmap_bytes).min(buf.len());
    let num_pmap = read_itf8(buf, &mut pos)?.max(0) as usize;
    for _ in 0..num_pmap {
        if pos + 2 > pmap_end {
            break;
        }
        let key = [buf[pos], buf[pos + 1]];
        pos += 2;
        match &key {
            b"RN" => {
                if pos < pmap_end {
                    hdr.read_names_included = buf[pos] != 0;
                    pos += 1;
                }
            }
            b"AP" => {
                if pos < pmap_end {
                    hdr.ap_data_series_delta = buf[pos] != 0;
                    pos += 1;
                }
            }
            b"RR" => {
                if pos < pmap_end {
                    hdr.ref_required = buf[pos] != 0;
                    pos += 1;
                }
            }
            b"SM" => {
                if pos + 5 <= pmap_end {
                    let bases_for = [
                        [b'C', b'G', b'T', b'N'],
                        [b'A', b'G', b'T', b'N'],
                        [b'A', b'C', b'T', b'N'],
                        [b'A', b'C', b'G', b'N'],
                        [b'A', b'C', b'G', b'T'],
                    ];
                    for r in 0..5 {
                        let byte = buf[pos + r];
                        for c in 0..4 {
                            let code = ((byte >> (6 - c * 2)) & 0x3) as usize;
                            hdr.substitution_matrix[r][code] = bases_for[r][c];
                        }
                    }
                    pos += 5;
                }
            }
            b"TD" => {
                let td_len = read_itf8(buf, &mut pos)?.max(0) as usize;
                let td_slice_end = (pos + td_len).min(pmap_end);
                let mut cur_entry = Vec::new();
                while pos < td_slice_end {
                    if buf[pos] == 0 {
                        hdr.tag_dictionary.push(std::mem::take(&mut cur_entry));
                        pos += 1;
                    } else if pos + 3 <= td_slice_end {
                        cur_entry.push([buf[pos], buf[pos + 1], buf[pos + 2]]);
                        pos += 3;
                    } else {
                        break;
                    }
                }
                pos = td_slice_end;
            }
            _ => break,
        }
    }
    pos = pmap_end;

    // 2. Data series encoding map
    if pos < buf.len() {
        let ds_bytes = read_itf8(buf, &mut pos)?.max(0) as usize;
        let ds_end = (pos + ds_bytes).min(buf.len());
        let num_ds = read_itf8(buf, &mut pos)?.max(0) as usize;
        for _ in 0..num_ds {
            if pos + 2 > ds_end {
                break;
            }
            let key = [buf[pos], buf[pos + 1]];
            pos += 2;
            if let Ok(codec) = parse_cram_encoding(buf, &mut pos) {
                hdr.data_series.insert(key, codec);
            } else {
                break;
            }
        }
        pos = ds_end;
    }

    // 3. Tag encoding map
    if pos < buf.len() {
        let te_bytes = read_itf8(buf, &mut pos)?.max(0) as usize;
        let te_end = (pos + te_bytes).min(buf.len());
        let num_te = read_itf8(buf, &mut pos)?.max(0) as usize;
        for _ in 0..num_te {
            if pos >= te_end {
                break;
            }
            let Ok(tag_key) = read_itf8(buf, &mut pos) else {
                break;
            };
            if let Ok(codec) = parse_cram_encoding(buf, &mut pos) {
                hdr.tag_codecs.insert(tag_key, codec);
            } else {
                break;
            }
        }
    }

    Ok(hdr)
}

struct SliceStreamState<'a> {
    core_data: &'a [u8],
    core_bit_pos: usize,
    external_blocks: HashMap<i32, (&'a [u8], usize)>,
}

impl<'a> SliceStreamState<'a> {
    fn read_core_bits(&mut self, n: u32) -> i32 {
        if n == 0 {
            return 0;
        }
        let mut val = 0u32;
        for _ in 0..n {
            let byte_idx = self.core_bit_pos / 8;
            let bit_idx = 7 - (self.core_bit_pos % 8);
            self.core_bit_pos += 1;
            let bit = if byte_idx < self.core_data.len() {
                ((self.core_data[byte_idx] >> bit_idx) & 1) as u32
            } else {
                0
            };
            val = (val << 1) | bit;
        }
        val as i32
    }

    fn decode_int(&mut self, codec: &CramCodec) -> io::Result<i32> {
        match codec {
            CramCodec::Null => Ok(0),
            CramCodec::External { block_content_id } => {
                let Some((slice, pos)) = self.external_blocks.get_mut(block_content_id) else {
                    return Ok(0);
                };
                if *pos >= slice.len() {
                    return Ok(0);
                }
                read_itf8(slice, pos)
            }
            CramCodec::Huffman { alphabet, bit_lens, table } => {
                if alphabet.is_empty() {
                    return Ok(0);
                }
                if alphabet.len() == 1 || bit_lens.first() == Some(&0) {
                    return Ok(alphabet[0]);
                }
                let mut acc = 0i32;
                for cur_len in 1..=31 {
                    acc = (acc << 1) | self.read_core_bits(1);
                    if let Some(&(_, _, sym)) =
                        table.iter().find(|&&(bl, c, _)| bl == cur_len && c == acc)
                    {
                        return Ok(sym);
                    }
                }
                Ok(alphabet[0])
            }
            CramCodec::Beta { offset, num_bits } => {
                Ok(self.read_core_bits(*num_bits).wrapping_sub(*offset))
            }
            CramCodec::Gamma { offset } => {
                let mut nz = 0u32;
                while self.read_core_bits(1) == 0 && nz < 31 {
                    nz += 1;
                }
                let v = (1i32 << nz) | self.read_core_bits(nz);
                Ok(v.wrapping_sub(*offset))
            }
            CramCodec::Subexp { offset, k } => {
                let mut u = 0u32;
                while self.read_core_bits(1) == 1 && u < 31 {
                    u += 1;
                }
                let v = if u == 0 {
                    self.read_core_bits(*k)
                } else {
                    let bits = u + k - 1;
                    (1i32 << bits) | self.read_core_bits(bits)
                };
                Ok(v.wrapping_sub(*offset))
            }
            _ => Ok(0),
        }
    }

    fn decode_byte(&mut self, codec: &CramCodec) -> io::Result<u8> {
        match codec {
            CramCodec::External { block_content_id } => {
                let Some((slice, pos)) = self.external_blocks.get_mut(block_content_id) else {
                    return Ok(0);
                };
                if *pos >= slice.len() {
                    return Ok(0);
                }
                let b = slice[*pos];
                *pos += 1;
                Ok(b)
            }
            other => Ok(self.decode_int(other)? as u8),
        }
    }

    fn decode_byte_array(&mut self, codec: &CramCodec) -> io::Result<Vec<u8>> {
        match codec {
            CramCodec::Null => Ok(Vec::new()),
            CramCodec::ByteArrayStop { stop_byte, block_content_id } => {
                let Some((slice, pos)) = self.external_blocks.get_mut(block_content_id) else {
                    return Ok(Vec::new());
                };
                let start = *pos;
                while *pos < slice.len() && slice[*pos] != *stop_byte {
                    *pos += 1;
                }
                let out = slice[start..*pos].to_vec();
                if *pos < slice.len() && slice[*pos] == *stop_byte {
                    *pos += 1;
                }
                Ok(out)
            }
            CramCodec::ByteArrayLen { len_codec, val_codec } => {
                let len = self.decode_int(len_codec)?.max(0) as usize;
                let cap = len.min(1024 * 1024);
                if let CramCodec::External { block_content_id } = **val_codec {
                    let Some((slice, pos)) = self.external_blocks.get_mut(&block_content_id) else {
                        return Ok(Vec::new());
                    };
                    let end = (*pos + cap).min(slice.len());
                    let out = slice[*pos..end].to_vec();
                    *pos = end;
                    Ok(out)
                } else {
                    let mut out = Vec::with_capacity(cap);
                    for _ in 0..cap {
                        out.push(self.decode_byte(val_codec)?);
                    }
                    Ok(out)
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    fn decode_ds_int(&mut self, hdr: &CramCompressionHeader, key: &[u8; 2]) -> io::Result<i32> {
        let Some(codec) = hdr.data_series.get(key) else {
            return Ok(0);
        };
        self.decode_int(codec)
    }

    fn decode_ds_byte(&mut self, hdr: &CramCompressionHeader, key: &[u8; 2]) -> io::Result<u8> {
        let Some(codec) = hdr.data_series.get(key) else {
            return Ok(0);
        };
        self.decode_byte(codec)
    }

    fn decode_ds_bytes(
        &mut self,
        hdr: &CramCompressionHeader,
        key: &[u8; 2],
    ) -> io::Result<Vec<u8>> {
        let Some(codec) = hdr.data_series.get(key) else {
            return Ok(Vec::new());
        };
        self.decode_byte_array(codec)
    }
}

fn ref_base_row(b: u8) -> usize {
    match b.to_ascii_uppercase() {
        b'A' => 0,
        b'C' => 1,
        b'G' => 2,
        b'T' => 3,
        _ => 4,
    }
}

/// Queries a CRAM file for all reads overlapping `ref_id:start-end` (0-based half-open `[start,
/// end)`), reconstructing sequences against `ref_seq` (which covers `[ref_seq_start_0,
/// ref_seq_start_0 + ref_seq.len())`).
#[allow(clippy::too_many_arguments)]
pub fn query_cram_region(
    file: &mut CachedRandomAccessFile,
    crai: &CraiIndex,
    major_version: u8,
    ref_id: usize,
    start: u64,
    end: u64,
    ref_seq_start_0: u64,
    ref_seq: &str,
    max_reads: usize,
) -> io::Result<BamRegionResult> {
    query_cram_region_with_depth_cap(
        file,
        crai,
        major_version,
        ref_id,
        start,
        end,
        ref_seq_start_0,
        ref_seq,
        max_reads,
        max_reads,
    )
}

pub fn query_cram_region_with_depth_cap(
    file: &mut CachedRandomAccessFile,
    crai: &CraiIndex,
    major_version: u8,
    ref_id: usize,
    start: u64,
    end: u64,
    ref_seq_start_0: u64,
    ref_seq: &str,
    max_reads: usize,
    per_base_depth_cap: usize,
) -> io::Result<BamRegionResult> {
    if start >= end {
        return Ok(BamRegionResult::default());
    }
    let window_len = (end - start) as usize;
    let include_per_base_seq = window_len <= crate::bam::MAX_PER_BASE_QUAL_BUFFER_BP;
    let ref_bytes_full = ref_seq.as_bytes();
    let get_ref_base_at = |r_pos_0: u64| -> u8 {
        if r_pos_0 >= ref_seq_start_0 {
            let idx = (r_pos_0 - ref_seq_start_0) as usize;
            ref_bytes_full.get(idx).copied().unwrap_or(b'N').to_ascii_uppercase()
        } else {
            b'N'
        }
    };

    let mut coverage: Vec<BaseCoverageBin> = (0..window_len)
        .map(|i| BaseCoverageBin { pos: start + i as u64, ..Default::default() })
        .collect();

    let container_offsets = crai.query_container_offsets(ref_id, start, end);
    let mut reads = Vec::new();
    let mut total_reads_in_region = 0usize;
    let mut junction_map: BTreeMap<(u64, u64), (u32, u32, u32, Option<char>)> = BTreeMap::new();
    let mut pileup_depth: Vec<u32> = vec![0u32; window_len];
    let mut accepted_templates: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut rejected_templates: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let eff_base_cap = per_base_depth_cap.clamp(10, max_reads.max(10));
    let depth_cap = eff_base_cap.max(10) as u32;
    let coverage_cap = eff_base_cap.max(10_000) as u32;
    let scan_cap = 250_000usize;

    'container_loop: for c_off in container_offsets {
        let probe = file.read_range(c_off, 256)?;
        if probe.len() < 16 {
            continue;
        }
        let Ok(c_hdr) = parse_container_header(&probe, major_version) else {
            continue;
        };
        if c_hdr.num_records <= 0 || c_hdr.num_blocks == 0 {
            continue;
        }
        let total_container_bytes = c_hdr.header_bytes_len + c_hdr.length;
        if total_container_bytes > 64 * 1024 * 1024 {
            continue;
        }
        let container_buf = file.read_range(c_off, total_container_bytes)?;
        let mut pos = c_hdr.header_bytes_len;

        // First block in a data container is the Compression Header block (content_type == 1)
        let Ok(comp_hdr_block) = read_cram_block(&container_buf, &mut pos, major_version) else {
            continue;
        };
        if comp_hdr_block.content_type != 1 {
            continue;
        }
        let Ok(comp_hdr) = parse_compression_header(&comp_hdr_block.data) else {
            continue;
        };

        // Remaining blocks form one or more Slices (starting with Slice Header block content_type
        // == 2)
        let slice_offsets: Vec<usize> = if !c_hdr.landmarks.is_empty() {
            c_hdr.landmarks.iter().map(|&lm| c_hdr.header_bytes_len + lm).collect()
        } else {
            vec![pos]
        };

        for s_off in slice_offsets {
            if s_off >= container_buf.len() {
                continue;
            }
            let mut spos = s_off;
            let Ok(slice_hdr_block) = read_cram_block(&container_buf, &mut spos, major_version)
            else {
                continue;
            };
            if slice_hdr_block.content_type != 2 {
                continue;
            }
            let mut sh_pos = 0usize;
            let s_hdr = &slice_hdr_block.data;
            let Ok(slice_ref_id) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            let Ok(slice_aln_start_1) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            let Ok(slice_aln_span) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            if slice_ref_id >= 0 && (slice_ref_id as usize) != ref_id {
                continue;
            }
            if slice_ref_id >= 0 && slice_aln_start_1 > 0 && slice_aln_span > 0 {
                let s_start_0 = (slice_aln_start_1 - 1) as u64;
                let s_end_0 = s_start_0 + slice_aln_span as u64;
                if s_end_0 <= start || s_start_0 >= end {
                    continue;
                }
            }
            let Ok(slice_num_records) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            if major_version >= 3 {
                let _ = read_ltf8(s_hdr, &mut sh_pos);
            } else {
                let _ = read_itf8(s_hdr, &mut sh_pos);
            }
            let Ok(slice_num_blocks) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            let Ok(num_content_ids) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };
            for _ in 0..num_content_ids.max(0) {
                let _ = read_itf8(s_hdr, &mut sh_pos);
            }
            let Ok(embedded_ref_cid) = read_itf8(s_hdr, &mut sh_pos) else {
                continue;
            };

            let mut core_block_data: Vec<u8> = Vec::new();
            let mut ext_blocks: HashMap<i32, Vec<u8>> = HashMap::new();
            for _ in 0..slice_num_blocks.max(0) {
                if let Ok(blk) = read_cram_block(&container_buf, &mut spos, major_version) {
                    if blk.content_type == 4 && core_block_data.is_empty() {
                        core_block_data = blk.data;
                    } else if blk.content_type == 5 {
                        ext_blocks.insert(blk.content_id, blk.data);
                    }
                } else {
                    break;
                }
            }

            let embedded_ref = if embedded_ref_cid >= 0 {
                ext_blocks.get(&embedded_ref_cid).map(|v| v.as_slice())
            } else {
                None
            };
            let slice_start_0 = (slice_aln_start_1.max(1) - 1) as u64;
            let _ = slice_aln_span;

            let mut ext_refs: HashMap<i32, (&[u8], usize)> = HashMap::new();
            for (&cid, vec) in &ext_blocks {
                ext_refs.insert(cid, (vec.as_slice(), 0usize));
            }
            let mut stream = SliceStreamState {
                core_data: &core_block_data,
                core_bit_pos: 0,
                external_blocks: ext_refs,
            };

            let mut cur_ap_1 = slice_aln_start_1;
            let n_recs = slice_num_records.max(0) as usize;
            let mut slice_assigned_names: HashMap<usize, String> = HashMap::new();
            let mut slice_nf_links: Vec<(usize, usize)> = Vec::new();
            let mut slice_rec_coords: HashMap<usize, (u64, u64, u16, bool, i32)> = HashMap::new();
            let mut slice_rec_to_read_idx: HashMap<usize, usize> = HashMap::new();

            for rec_idx in 0..n_recs {
                let Ok(bam_flag_i32) = stream.decode_ds_int(&comp_hdr, b"BF") else {
                    break;
                };
                let mut flag = (bam_flag_i32 & 0xFFFF) as u16;
                let cram_flag = stream.decode_ds_int(&comp_hdr, b"CF").unwrap_or(0);
                let rec_ref_id = if slice_ref_id == -2 {
                    stream.decode_ds_int(&comp_hdr, b"RI").unwrap_or(ref_id as i32)
                } else {
                    slice_ref_id
                };
                let read_len = stream.decode_ds_int(&comp_hdr, b"RL").unwrap_or(0).max(0) as usize;
                let ap_val = stream.decode_ds_int(&comp_hdr, b"AP").unwrap_or(0);
                if comp_hdr.ap_data_series_delta {
                    cur_ap_1 = cur_ap_1.saturating_add(ap_val);
                } else {
                    cur_ap_1 = ap_val;
                }
                let _rg_id = stream.decode_ds_int(&comp_hdr, b"RG").unwrap_or(-1);

                let mut read_name = if comp_hdr.read_names_included {
                    let bytes = stream.decode_ds_bytes(&comp_hdr, b"RN").unwrap_or_default();
                    if bytes.is_empty() {
                        slice_assigned_names
                            .remove(&rec_idx)
                            .unwrap_or_else(|| format!("cram_read_{}", rec_idx + 1))
                    } else {
                        String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string()
                    }
                } else {
                    slice_assigned_names
                        .remove(&rec_idx)
                        .unwrap_or_else(|| format!("cram_read_{}", rec_idx + 1))
                };

                // Mate info: if CF bit 2 (0x02 = detached) is set, decode MF/RN/NS/NP/TS;
                // if CF bit 4 (0x04 = mate downstream in same slice) is set, decode NF.
                let mut mate_pos_0 = None;
                let mut mate_ref_id = None;
                let mut tlen = 0i32;
                if (cram_flag & 0x02) != 0 {
                    let mf = stream.decode_ds_int(&comp_hdr, b"MF").unwrap_or(0);
                    if (mf & 0x01) != 0 {
                        flag |= 0x20;
                    }
                    if (mf & 0x02) != 0 {
                        flag |= 0x08;
                    }
                    if !comp_hdr.read_names_included {
                        let rn_bytes = stream.decode_ds_bytes(&comp_hdr, b"RN").unwrap_or_default();
                        if !rn_bytes.is_empty() {
                            read_name = String::from_utf8_lossy(&rn_bytes)
                                .trim_end_matches('\0')
                                .to_string();
                        }
                    }
                    let ns = stream.decode_ds_int(&comp_hdr, b"NS").unwrap_or(-1);
                    let np = stream.decode_ds_int(&comp_hdr, b"NP").unwrap_or(0);
                    tlen = stream.decode_ds_int(&comp_hdr, b"TS").unwrap_or(0);
                    if ns >= 0 && np > 0 && (flag & 0x08) == 0 {
                        mate_pos_0 = Some((np - 1) as u64);
                        if ns != rec_ref_id {
                            mate_ref_id = Some(ns as usize);
                        }
                    }
                } else if (cram_flag & 0x04) != 0 {
                    let nf = stream.decode_ds_int(&comp_hdr, b"NF").unwrap_or(0);
                    if nf >= 0 {
                        let mate_rec_idx = rec_idx + 1 + (nf as usize);
                        slice_assigned_names.insert(mate_rec_idx, read_name.clone());
                        slice_nf_links.push((rec_idx, mate_rec_idx));
                    }
                }

                // Auxiliary tags via TL + tag dictionary
                let tl_idx = stream.decode_ds_int(&comp_hdr, b"TL").unwrap_or(0).max(0) as usize;
                let mut raw_bam_aux = Vec::new();
                if let Some(tag_defs) = comp_hdr.tag_dictionary.get(tl_idx) {
                    for &[t0, t1, t_type] in tag_defs {
                        let tag_key = ((t0 as i32) << 16) | ((t1 as i32) << 8) | (t_type as i32);
                        if let Some(t_codec) = comp_hdr.tag_codecs.get(&tag_key) {
                            if let Ok(val_bytes) = stream.decode_byte_array(t_codec) {
                                raw_bam_aux.push(t0);
                                raw_bam_aux.push(t1);
                                raw_bam_aux.push(t_type);
                                raw_bam_aux.extend_from_slice(&val_bytes);
                            }
                        }
                    }
                }

                let is_unmapped = (flag & 0x4) != 0 || (cram_flag & 0x08) != 0;
                let mut seq_bases = vec![b'N'; read_len];
                let mut qual_bytes = vec![0xFFu8; read_len];
                let mut mapq = 0u8;
                let mut cigar_ops: Vec<(char, usize)> = Vec::new();

                if !is_unmapped {
                    let n_feat =
                        stream.decode_ds_int(&comp_hdr, b"FN").unwrap_or(0).max(0) as usize;
                    let rec_start_0 = (cur_ap_1.max(1) - 1) as u64;
                    let mut prev_f_pos_1 = 0usize;
                    let mut q_cursor = 0usize;
                    let mut r_cursor_0 = rec_start_0;

                    let fetch_ref = |r0: u64| -> u8 {
                        if let Some(emb) = embedded_ref {
                            if r0 >= slice_start_0 {
                                let idx = (r0 - slice_start_0) as usize;
                                if let Some(&b) = emb.get(idx) {
                                    return b.to_ascii_uppercase();
                                }
                            }
                        }
                        get_ref_base_at(r0)
                    };

                    for _ in 0..n_feat {
                        let fc = stream.decode_ds_byte(&comp_hdr, b"FC").unwrap_or(b'X') as char;
                        let fp_delta =
                            stream.decode_ds_int(&comp_hdr, b"FP").unwrap_or(0).max(0) as usize;
                        let f_pos_1 = prev_f_pos_1 + fp_delta;
                        prev_f_pos_1 = f_pos_1;
                        let target_q0 = f_pos_1.saturating_sub(1);

                        if target_q0 > q_cursor {
                            let match_len = target_q0 - q_cursor;
                            for m_i in 0..match_len {
                                if q_cursor + m_i < seq_bases.len() {
                                    seq_bases[q_cursor + m_i] = fetch_ref(r_cursor_0 + m_i as u64);
                                }
                            }
                            push_cigar_op(&mut cigar_ops, 'M', match_len);
                            q_cursor += match_len;
                            r_cursor_0 += match_len as u64;
                        }

                        match fc {
                            'X' => {
                                // Substitution via substitution matrix
                                let bs = stream.decode_ds_byte(&comp_hdr, b"BS").unwrap_or(0);
                                let ref_b = fetch_ref(r_cursor_0);
                                let sub_b = comp_hdr.substitution_matrix[ref_base_row(ref_b)]
                                    [(bs & 3) as usize];
                                if q_cursor < seq_bases.len() {
                                    seq_bases[q_cursor] = sub_b;
                                }
                                push_cigar_op(&mut cigar_ops, 'M', 1);
                                q_cursor += 1;
                                r_cursor_0 += 1;
                            }
                            'B' => {
                                // Base + quality score
                                let ba = stream.decode_ds_byte(&comp_hdr, b"BA").unwrap_or(b'N');
                                let qs = stream.decode_ds_byte(&comp_hdr, b"QS").unwrap_or(0);
                                if q_cursor < seq_bases.len() {
                                    seq_bases[q_cursor] = ba.to_ascii_uppercase();
                                    qual_bytes[q_cursor] = qs;
                                }
                                push_cigar_op(&mut cigar_ops, 'M', 1);
                                q_cursor += 1;
                                r_cursor_0 += 1;
                            }
                            'b' => {
                                let bb =
                                    stream.decode_ds_bytes(&comp_hdr, b"BB").unwrap_or_default();
                                for &b in &bb {
                                    if q_cursor < seq_bases.len() {
                                        seq_bases[q_cursor] = b.to_ascii_uppercase();
                                    }
                                    q_cursor += 1;
                                    r_cursor_0 += 1;
                                }
                                push_cigar_op(&mut cigar_ops, 'M', bb.len());
                            }
                            'Q' => {
                                let qs = stream.decode_ds_byte(&comp_hdr, b"QS").unwrap_or(0);
                                if target_q0 < qual_bytes.len() {
                                    qual_bytes[target_q0] = qs;
                                }
                            }
                            'q' => {
                                let qq =
                                    stream.decode_ds_bytes(&comp_hdr, b"QQ").unwrap_or_default();
                                for (k, &q) in qq.iter().enumerate() {
                                    if target_q0 + k < qual_bytes.len() {
                                        qual_bytes[target_q0 + k] = q;
                                    }
                                }
                            }
                            'I' => {
                                let ins =
                                    stream.decode_ds_bytes(&comp_hdr, b"IN").unwrap_or_default();
                                for &b in &ins {
                                    if q_cursor < seq_bases.len() {
                                        seq_bases[q_cursor] = b.to_ascii_uppercase();
                                    }
                                    q_cursor += 1;
                                }
                                push_cigar_op(&mut cigar_ops, 'I', ins.len());
                            }
                            'i' => {
                                let ba = stream.decode_ds_byte(&comp_hdr, b"BA").unwrap_or(b'N');
                                if q_cursor < seq_bases.len() {
                                    seq_bases[q_cursor] = ba.to_ascii_uppercase();
                                }
                                q_cursor += 1;
                                push_cigar_op(&mut cigar_ops, 'I', 1);
                            }
                            'D' => {
                                let dl = stream.decode_ds_int(&comp_hdr, b"DL").unwrap_or(0).max(0)
                                    as usize;
                                push_cigar_op(&mut cigar_ops, 'D', dl);
                                r_cursor_0 += dl as u64;
                            }
                            'N' => {
                                let rs = stream.decode_ds_int(&comp_hdr, b"RS").unwrap_or(0).max(0)
                                    as usize;
                                push_cigar_op(&mut cigar_ops, 'N', rs);
                                r_cursor_0 += rs as u64;
                            }
                            'S' => {
                                let sc =
                                    stream.decode_ds_bytes(&comp_hdr, b"SC").unwrap_or_default();
                                for &b in &sc {
                                    if q_cursor < seq_bases.len() {
                                        seq_bases[q_cursor] = b.to_ascii_uppercase();
                                    }
                                    q_cursor += 1;
                                }
                                push_cigar_op(&mut cigar_ops, 'S', sc.len());
                            }
                            'P' => {
                                let pd = stream.decode_ds_int(&comp_hdr, b"PD").unwrap_or(0).max(0)
                                    as usize;
                                push_cigar_op(&mut cigar_ops, 'P', pd);
                            }
                            'H' => {
                                let hc = stream.decode_ds_int(&comp_hdr, b"HC").unwrap_or(0).max(0)
                                    as usize;
                                push_cigar_op(&mut cigar_ops, 'H', hc);
                            }
                            _ => {}
                        }
                    }

                    if q_cursor < read_len {
                        let rem = read_len - q_cursor;
                        for m_i in 0..rem {
                            seq_bases[q_cursor + m_i] = fetch_ref(r_cursor_0 + m_i as u64);
                        }
                        push_cigar_op(&mut cigar_ops, 'M', rem);
                    }

                    mapq = stream.decode_ds_int(&comp_hdr, b"MQ").unwrap_or(0).clamp(0, 255) as u8;
                    if (cram_flag & 0x01) != 0 {
                        for slot in &mut qual_bytes {
                            *slot = stream.decode_ds_byte(&comp_hdr, b"QS").unwrap_or(30);
                        }
                    }
                } else {
                    for slot in &mut seq_bases {
                        *slot = stream.decode_ds_byte(&comp_hdr, b"BA").unwrap_or(b'N');
                    }
                    if (cram_flag & 0x01) != 0 {
                        for slot in &mut qual_bytes {
                            *slot = stream.decode_ds_byte(&comp_hdr, b"QS").unwrap_or(0);
                        }
                    }
                }

                let rec_pos = (cur_ap_1.max(1) - 1) as u64;
                let mut ref_cursor = rec_pos;
                for &(op_ch, op_len) in &cigar_ops {
                    if matches!(op_ch, 'M' | 'D' | 'N' | '=' | 'X') {
                        ref_cursor += op_len as u64;
                    }
                }
                let rec_end_pos = ref_cursor.max(rec_pos + 1);
                slice_rec_coords
                    .insert(rec_idx, (rec_pos, rec_end_pos, flag, is_unmapped, rec_ref_id));

                // Filter to target contig and mapped primary/supplementary reads overlapping
                // [start, end)
                if is_unmapped
                    || (flag & 0x100) != 0
                    || (flag & 0x200) != 0
                    || rec_ref_id != (ref_id as i32)
                    || rec_pos >= end
                    || rec_end_pos <= start
                {
                    continue;
                }

                total_reads_in_region += 1;
                let win_start = rec_pos.max(start);
                let win_end = rec_end_pos.min(end);
                let start_idx = (win_start - start) as usize;
                let mid_pos = win_start + (win_end.saturating_sub(win_start)) / 2;
                let mid_idx = (mid_pos - start) as usize;
                let end_pos_check = win_end.saturating_sub(1).max(win_start);
                let end_idx = (end_pos_check - start) as usize;

                let name_hash = crate::bam::fnv1a_hash64(read_name.as_bytes());
                let is_paired = (flag & 0x1) != 0;
                let is_duplicate = (flag & 0x400) != 0;

                let start_pileup = pileup_depth.get(start_idx).copied().unwrap_or(0);
                let mid_pileup = pileup_depth.get(mid_idx).copied().unwrap_or(0);
                let end_pileup = pileup_depth.get(end_idx).copied().unwrap_or(0);
                let keep_for_pileup = if is_paired && accepted_templates.contains(&name_hash) {
                    true
                } else if is_paired && rejected_templates.contains(&name_hash) {
                    false
                } else {
                    let keep = !(start_pileup >= depth_cap
                        && mid_pileup >= depth_cap
                        && end_pileup >= depth_cap);
                    if is_paired && !is_duplicate {
                        if keep {
                            accepted_templates.insert(name_hash);
                        } else {
                            rejected_templates.insert(name_hash);
                        }
                    }
                    keep
                };

                let start_cov_depth = coverage.get(start_idx).map(|b| b.depth).unwrap_or(0);
                let mid_cov_depth = coverage.get(mid_idx).map(|b| b.depth).unwrap_or(0);
                let end_cov_depth = coverage.get(end_idx).map(|b| b.depth).unwrap_or(0);
                if !keep_for_pileup
                    && (is_duplicate
                        || (start_cov_depth >= coverage_cap
                            && mid_cov_depth >= coverage_cap
                            && end_cov_depth >= coverage_cap))
                {
                    if total_reads_in_region >= scan_cap {
                        break 'container_loop;
                    }
                    continue;
                }

                let has_valid_quals = !qual_bytes.is_empty() && qual_bytes.first() != Some(&0xFF);
                let win_len = win_end.saturating_sub(win_start) as usize;
                let mut win_quals =
                    if keep_for_pileup && include_per_base_seq && has_valid_quals && win_len > 0 {
                        Some(vec![0xFFu8; win_len])
                    } else {
                        None
                    };
                let is_reverse = (flag & 0x10) != 0;
                let aux = parse_aux_tags_filtered(&raw_bam_aux, keep_for_pileup);

                let mut spans: Vec<AlignedSpan> = Vec::new();
                let mut mismatches = Vec::new();
                let mut insertions = Vec::new();
                let mut deletions = Vec::new();
                let mut ref_skips = Vec::new();
                let mut left_soft_clip = 0u32;
                let mut left_soft_clip_bases = String::new();
                let mut right_soft_clip = 0u32;
                let mut right_soft_clip_bases = String::new();
                let mut cigar_summary = String::new();

                let mut cur_ref = rec_pos;
                let mut cur_seq = 0usize;
                for (i, &(op_ch, op_len)) in cigar_ops.iter().enumerate() {
                    if keep_for_pileup {
                        if cigar_ops.len() <= 10 || i < 4 || i + 2 >= cigar_ops.len() {
                            cigar_summary.push_str(&format!("{op_len}{op_ch}"));
                        } else if i == 4 {
                            cigar_summary.push_str("..");
                        }
                    }
                    match op_ch {
                        'M' | '=' | 'X' => {
                            let span_start = cur_ref;
                            let span_end = cur_ref + op_len as u64;
                            if let Some(last) = spans.last_mut() {
                                if last.end == span_start
                                    && last.read_start + (last.end - last.start) as u32
                                        == cur_seq as u32
                                {
                                    last.end = span_end;
                                } else {
                                    spans.push(AlignedSpan {
                                        start: span_start,
                                        end: span_end,
                                        read_start: cur_seq as u32,
                                    });
                                }
                            } else {
                                spans.push(AlignedSpan {
                                    start: span_start,
                                    end: span_end,
                                    read_start: cur_seq as u32,
                                });
                            }
                            for offset in 0..op_len {
                                let r_pos = cur_ref + offset as u64;
                                let q_pos = cur_seq + offset;
                                let read_b = seq_bases.get(q_pos).copied().unwrap_or(b'N');
                                let qual_b = qual_bytes.get(q_pos).copied().unwrap_or(30).min(93);
                                if r_pos >= start && r_pos < end {
                                    if let Some(ref mut wq) = win_quals {
                                        if let Some(slot) = wq.get_mut((r_pos - win_start) as usize)
                                        {
                                            *slot = qual_b;
                                        }
                                    }
                                    let bin_idx = (r_pos - start) as usize;
                                    if !is_duplicate {
                                        if keep_for_pileup {
                                            if let Some(pd) = pileup_depth.get_mut(bin_idx) {
                                                *pd += 1;
                                            }
                                        }
                                        if let Some(bin) = coverage.get_mut(bin_idx) {
                                            bin.depth += 1;
                                            if has_valid_quals && qual_b <= 93 {
                                                bin.qual_sum += qual_b as u64;
                                                bin.qual_count += 1;
                                            }
                                            match read_b {
                                                b'A' => bin.a += 1,
                                                b'C' => bin.c += 1,
                                                b'G' => bin.g += 1,
                                                b'T' => bin.t += 1,
                                                _ => bin.n += 1,
                                            }
                                            match aux.haplotype {
                                                Some(1) => {
                                                    bin.hp1_depth += 1;
                                                    match read_b {
                                                        b'A' => bin.hp1_a += 1,
                                                        b'C' => bin.hp1_c += 1,
                                                        b'G' => bin.hp1_g += 1,
                                                        b'T' => bin.hp1_t += 1,
                                                        _ => {}
                                                    }
                                                }
                                                Some(2) => {
                                                    bin.hp2_depth += 1;
                                                    match read_b {
                                                        b'A' => bin.hp2_a += 1,
                                                        b'C' => bin.hp2_c += 1,
                                                        b'G' => bin.hp2_g += 1,
                                                        b'T' => bin.hp2_t += 1,
                                                        _ => {}
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    if keep_for_pileup {
                                        let ref_b = get_ref_base_at(r_pos);
                                        if read_b != ref_b && read_b != b'N' && ref_b != b'N' {
                                            mismatches.push(ReadMismatch {
                                                pos: r_pos,
                                                read_base: read_b as char,
                                                ref_base: ref_b as char,
                                                qual: qual_b,
                                            });
                                        }
                                    }
                                }
                            }
                            cur_ref = span_end;
                            cur_seq += op_len;
                        }
                        'I' => {
                            if keep_for_pileup {
                                let end_q = (cur_seq + op_len).min(seq_bases.len());
                                let ins_seq =
                                    String::from_utf8_lossy(&seq_bases[cur_seq..end_q]).to_string();
                                let ins_mean_qual = if has_valid_quals
                                    && cur_seq < end_q
                                    && end_q <= qual_bytes.len()
                                {
                                    let slice = &qual_bytes[cur_seq..end_q];
                                    let sum: u64 = slice.iter().map(|&q| q.min(93) as u64).sum();
                                    Some(
                                        ((sum + (slice.len() as u64 / 2)) / slice.len() as u64)
                                            .min(93) as u8,
                                    )
                                } else {
                                    None
                                };
                                insertions.push(ReadInsertion {
                                    pos: cur_ref,
                                    length: op_len as u32,
                                    bases: ins_seq,
                                    mean_qual: ins_mean_qual,
                                });
                            }
                            cur_seq += op_len;
                        }
                        'D' => {
                            let del_start = cur_ref;
                            let del_end = cur_ref + op_len as u64;
                            if keep_for_pileup {
                                deletions.push(ReadDeletion {
                                    start: del_start,
                                    end: del_end,
                                    length: op_len as u32,
                                    bases: String::new(),
                                });
                            }
                            if !is_duplicate && del_end > start && del_start < end {
                                for r_pos in del_start.max(start)..del_end.min(end) {
                                    if let Some(bin) = coverage.get_mut((r_pos - start) as usize) {
                                        bin.del += 1;
                                        match aux.haplotype {
                                            Some(1) => bin.hp1_del += 1,
                                            Some(2) => bin.hp2_del += 1,
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            cur_ref = del_end;
                        }
                        'N' => {
                            let skip_start = cur_ref;
                            let skip_end = cur_ref + op_len as u64;
                            if keep_for_pileup {
                                ref_skips.push(ReadRefSkip {
                                    start: skip_start,
                                    end: skip_end,
                                    length: op_len as u32,
                                });
                            }
                            if !is_duplicate && skip_end > start && skip_start < end {
                                let entry = junction_map
                                    .entry((skip_start, skip_end))
                                    .or_insert((0, 0, 0, None));
                                entry.0 += 1;
                                if is_reverse {
                                    entry.2 += 1;
                                } else {
                                    entry.1 += 1;
                                }
                                if entry.3.is_none() && aux.tx_strand.is_some() {
                                    entry.3 = aux.tx_strand;
                                }
                            }
                            cur_ref = skip_end;
                        }
                        'S' => {
                            if keep_for_pileup {
                                let end_q = (cur_seq + op_len).min(seq_bases.len());
                                let clip_seq =
                                    String::from_utf8_lossy(&seq_bases[cur_seq..end_q]).to_string();
                                if spans.is_empty() {
                                    left_soft_clip = op_len as u32;
                                    left_soft_clip_bases = clip_seq;
                                } else {
                                    right_soft_clip = op_len as u32;
                                    right_soft_clip_bases = clip_seq;
                                }
                            }
                            cur_seq += op_len;
                        }
                        _ => {}
                    }
                }

                let base_mods = if let Some(ref mm_str) = aux.mm_tag {
                    let mods = decode_base_modifications(
                        &seq_bases,
                        is_reverse,
                        &spans,
                        rec_pos,
                        rec_end_pos.saturating_add(1),
                        mm_str,
                        &aux.ml_tag,
                        aux.mn_len,
                    );
                    if !is_duplicate {
                        for bm in &mods {
                            accumulate_base_mod_in_coverage(
                                &mut coverage,
                                start,
                                end,
                                is_reverse,
                                aux.haplotype,
                                bm,
                            );
                        }
                    }
                    mods
                } else {
                    Vec::new()
                };

                if !keep_for_pileup {
                    continue;
                }

                coalesce_reference_spans(&mut spans);

                let mean_base_qual = if qual_bytes.is_empty() || qual_bytes.first() == Some(&0xFF) {
                    0u8
                } else {
                    let sum: u64 = qual_bytes.iter().map(|&q| q.min(93) as u64).sum();
                    (sum / qual_bytes.len() as u64).min(93) as u8
                };
                let (aligned_bases, aligned_quals) = (None, win_quals);
                slice_rec_to_read_idx.insert(rec_idx, reads.len());
                reads.push(BamReadRecord {
                    read_name,
                    flag,
                    pos: rec_pos,
                    end_pos: rec_end_pos,
                    mapq,
                    is_reverse,
                    is_paired: (flag & 0x1) != 0,
                    is_proper_pair: (flag & 0x2) != 0,
                    is_duplicate: (flag & 0x400) != 0,
                    is_supplementary: (flag & 0x800) != 0,
                    mate_pos: mate_pos_0,
                    mate_ref_id,
                    mate_contig: None,
                    insert_size: tlen,
                    haplotype: aux.haplotype,
                    phase_set: aux.phase_set,
                    edit_distance: aux.edit_distance,
                    read_group: aux.read_group,
                    sa_tag: aux.sa_tag,
                    aux_tags: aux.aux_tags,
                    has_methylation: aux.has_methylation,
                    base_mods,
                    cigar_summary,
                    read_len: read_len as u32,
                    left_soft_clip,
                    left_soft_clip_bases,
                    right_soft_clip,
                    right_soft_clip_bases,
                    spans,
                    mismatches,
                    insertions,
                    deletions,
                    ref_skips,
                    aligned_bases,
                    aligned_quals,
                    mean_base_qual,
                    row: 0,
                });
            }

            // Cross-link in-slice mate pairs encoded via CRAM CF bit 4 (NF offset)
            for (idx_a, idx_b) in slice_nf_links {
                let Some(&(pos_a, end_a, flag_a, unmap_a, ref_a)) = slice_rec_coords.get(&idx_a)
                else {
                    continue;
                };
                let Some(&(pos_b, end_b, flag_b, unmap_b, ref_b)) = slice_rec_coords.get(&idx_b)
                else {
                    continue;
                };
                let same_ref = ref_a == ref_b && !unmap_a && !unmap_b;
                let span_len = if same_ref {
                    let left_0 = pos_a.min(pos_b);
                    let right_0 = end_a.max(end_b);
                    right_0.saturating_sub(left_0) as i32
                } else {
                    0
                };
                let a_is_left = pos_a <= pos_b;
                if let Some(&r_idx_a) = slice_rec_to_read_idx.get(&idx_a) {
                    if let Some(ra) = reads.get_mut(r_idx_a) {
                        ra.flag |= 0x1;
                        if (flag_b & 0x10) != 0 {
                            ra.flag |= 0x20;
                        }
                        if unmap_b {
                            ra.flag |= 0x08;
                        }
                        if (ra.flag & 0xC0) == 0 {
                            ra.flag |= 0x40;
                        }
                        ra.is_paired = true;
                        ra.is_proper_pair = (ra.flag & 0x2) != 0;
                        if same_ref {
                            ra.mate_pos = Some(pos_b);
                            ra.insert_size = if a_is_left { span_len } else { -span_len };
                        }
                    }
                }
                if let Some(&r_idx_b) = slice_rec_to_read_idx.get(&idx_b) {
                    if let Some(rb) = reads.get_mut(r_idx_b) {
                        rb.flag |= 0x1;
                        if (flag_a & 0x10) != 0 {
                            rb.flag |= 0x20;
                        }
                        if unmap_a {
                            rb.flag |= 0x08;
                        }
                        if (rb.flag & 0xC0) == 0 {
                            rb.flag |= 0x80;
                        }
                        rb.is_paired = true;
                        rb.is_proper_pair = (rb.flag & 0x2) != 0;
                        if same_ref {
                            rb.mate_pos = Some(pos_a);
                            rb.insert_size = if a_is_left { -span_len } else { span_len };
                        }
                    }
                }
            }
        }
    }

    if reads.len() > max_reads && max_reads > 0 {
        reads = spatially_downsample_reads(reads, start, end, max_reads);
    }
    let splice_junctions: Vec<SpliceJunction> = junction_map
        .into_iter()
        .map(|((j_start, j_end), (count, fwd_count, rev_count, strand))| SpliceJunction {
            start: j_start,
            end: j_end,
            length: (j_end.saturating_sub(j_start)) as u32,
            count,
            fwd_count,
            rev_count,
            strand,
        })
        .collect();
    for bin in &mut coverage {
        if bin.qual_count > 0 {
            bin.mean_qual = ((bin.qual_sum + (bin.qual_count as u64 / 2)) / bin.qual_count as u64)
                .min(93) as u8;
        }
    }
    let max_row = pack_reads_into_rows(&mut reads);
    Ok(BamRegionResult {
        sampled: total_reads_in_region > reads.len(),
        reads,
        coverage,
        approx_coverage: Vec::new(),
        splice_junctions,
        total_reads_in_region,
        max_row,
        reads_skipped_zoom: false,
    })
}

fn push_cigar_op(ops: &mut Vec<(char, usize)>, ch: char, len: usize) {
    if len == 0 {
        return;
    }
    if let Some(last) = ops.last_mut() {
        if last.0 == ch {
            last.1 += len;
            return;
        }
    }
    ops.push((ch, len));
}

fn write_itf8(out: &mut Vec<u8>, val: i32) {
    let u = val as u32;
    if u < 0x80 {
        out.push(u as u8);
    } else if u < 0x4000 {
        out.push(0x80 | ((u >> 8) as u8 & 0x3F));
        out.push((u & 0xFF) as u8);
    } else if u < 0x20_0000 {
        out.push(0xC0 | ((u >> 16) as u8 & 0x1F));
        out.push(((u >> 8) & 0xFF) as u8);
        out.push((u & 0xFF) as u8);
    } else if u < 0x1000_0000 {
        out.push(0xE0 | ((u >> 24) as u8 & 0x0F));
        out.push(((u >> 16) & 0xFF) as u8);
        out.push(((u >> 8) & 0xFF) as u8);
        out.push((u & 0xFF) as u8);
    } else {
        out.push(0xF0 | ((u >> 28) as u8 & 0x0F));
        out.push(((u >> 20) & 0xFF) as u8);
        out.push(((u >> 12) & 0xFF) as u8);
        out.push(((u >> 4) & 0xFF) as u8);
        out.push((u & 0x0F) as u8);
    }
}

fn write_raw_cram_block(out: &mut Vec<u8>, content_type: u8, content_id: i32, data: &[u8]) {
    out.push(0); // method = 0 (raw)
    out.push(content_type);
    write_itf8(out, content_id);
    write_itf8(out, data.len() as i32);
    write_itf8(out, data.len() as i32);
    out.extend_from_slice(data);
    out.extend_from_slice(&[0u8; 4]); // CRC32 placeholder for v3
}

/// Constructs a valid minimal CRAM v3.0 byte buffer and companion `.crai` text for unit testing.
pub fn build_minimal_cram_and_crai_bytes(
    contig: &str,
    contig_len: u64,
    sample_name: &str,
    read_name: &str,
    aln_start_1: i32,
    read_len: i32,
) -> (Vec<u8>, String) {
    let mut cram = Vec::new();
    // 1. 26-byte CRAM v3.0 file definition
    cram.extend_from_slice(b"CRAM");
    cram.push(3); // major = 3
    cram.push(0); // minor = 0
    cram.extend_from_slice(&[b't'; 20]);

    // 2. SAM Header container
    let sam_text = format!(
        "@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:{contig}\tLN:{contig_len}\n@RG\tID:rg1\tSM:{sample_name}\n"
    );
    let mut sam_block_payload = Vec::new();
    let mut len_b = [0u8; 4];
    LittleEndian::write_i32(&mut len_b, sam_text.len() as i32);
    sam_block_payload.extend_from_slice(&len_b);
    sam_block_payload.extend_from_slice(sam_text.as_bytes());

    let mut sam_blocks = Vec::new();
    write_raw_cram_block(&mut sam_blocks, 0, 0, &sam_block_payload);

    let mut hdr_c = Vec::new();
    let mut c_len_b = [0u8; 4];
    LittleEndian::write_i32(&mut c_len_b, sam_blocks.len() as i32);
    hdr_c.extend_from_slice(&c_len_b);
    write_itf8(&mut hdr_c, -1); // ref_seq_id
    write_itf8(&mut hdr_c, 0); // start
    write_itf8(&mut hdr_c, 0); // span
    write_itf8(&mut hdr_c, 0); // num_records
    hdr_c.push(0); // record_counter LTF8
    hdr_c.push(0); // bases LTF8
    write_itf8(&mut hdr_c, 1); // num_blocks
    write_itf8(&mut hdr_c, 0); // num_landmarks
    hdr_c.extend_from_slice(&[0u8; 4]); // CRC32
    cram.extend_from_slice(&hdr_c);
    cram.extend_from_slice(&sam_blocks);

    // 3. Data container with 1 reference-matched read
    let data_container_offset = cram.len() as u64;

    // Build Compression Header payload
    let mut comp_hdr_data = Vec::new();
    let mut pmap = Vec::new();
    write_itf8(&mut pmap, 3); // 3 entries: RN=1, AP=0, TD=[[HPc\0]]
    pmap.extend_from_slice(b"RN\x01");
    pmap.extend_from_slice(b"AP\x00");
    pmap.extend_from_slice(b"TD");
    write_itf8(&mut pmap, 4);
    pmap.extend_from_slice(b"HPc\x00");
    write_itf8(&mut comp_hdr_data, pmap.len() as i32);
    comp_hdr_data.extend_from_slice(&pmap);

    let mut ds_map = Vec::new();
    let ext_int_keys: [&[u8; 2]; 7] = [b"BF", b"CF", b"RL", b"AP", b"RG", b"TL", b"FN"];
    write_itf8(&mut ds_map, (ext_int_keys.len() + 2) as i32); // + MQ + RN
    for key in &ext_int_keys {
        ds_map.extend_from_slice(*key);
        write_itf8(&mut ds_map, 1); // EXTERNAL codec
        write_itf8(&mut ds_map, 1); // param_len = 1
        write_itf8(&mut ds_map, 10); // block_content_id = 10
    }
    ds_map.extend_from_slice(b"MQ");
    write_itf8(&mut ds_map, 1);
    write_itf8(&mut ds_map, 1);
    write_itf8(&mut ds_map, 10);
    ds_map.extend_from_slice(b"RN");
    write_itf8(&mut ds_map, 6); // BYTE_ARRAY_STOP codec
    write_itf8(&mut ds_map, 2); // param_len = 2
    ds_map.push(0); // stop_byte = '\0'
    write_itf8(&mut ds_map, 11); // block_content_id = 11
    write_itf8(&mut comp_hdr_data, ds_map.len() as i32);
    comp_hdr_data.extend_from_slice(&ds_map);

    // Tag encoding map: HP:c ((b'H'<<16)|(b'P'<<8)|b'c') -> BYTE_ARRAY_LEN(len=EXTERNAL(10),
    // val=EXTERNAL(10))
    let mut te_map = Vec::new();
    write_itf8(&mut te_map, 1);
    let hp_key = ((b'H' as i32) << 16) | ((b'P' as i32) << 8) | (b'c' as i32);
    write_itf8(&mut te_map, hp_key);
    write_itf8(&mut te_map, 5); // BYTE_ARRAY_LEN
    write_itf8(&mut te_map, 6); // param_len = 6 bytes (two EXTERNAL(10) codecs)
    write_itf8(&mut te_map, 1);
    write_itf8(&mut te_map, 1);
    write_itf8(&mut te_map, 10);
    write_itf8(&mut te_map, 1);
    write_itf8(&mut te_map, 1);
    write_itf8(&mut te_map, 10);
    write_itf8(&mut comp_hdr_data, te_map.len() as i32);
    comp_hdr_data.extend_from_slice(&te_map);

    let mut comp_hdr_block = Vec::new();
    write_raw_cram_block(&mut comp_hdr_block, 1, 0, &comp_hdr_data);

    // Slice header block (content_type = 2)
    let mut slice_hdr_data = Vec::new();
    write_itf8(&mut slice_hdr_data, 0); // ref_seq_id = 0
    write_itf8(&mut slice_hdr_data, aln_start_1);
    write_itf8(&mut slice_hdr_data, read_len);
    write_itf8(&mut slice_hdr_data, 1); // num_records = 1
    slice_hdr_data.push(0); // record_counter LTF8
    write_itf8(&mut slice_hdr_data, 3); // num_blocks = 3 (core + ext 10 + ext 11)
    write_itf8(&mut slice_hdr_data, 2); // num_content_ids = 2
    write_itf8(&mut slice_hdr_data, 10);
    write_itf8(&mut slice_hdr_data, 11);
    write_itf8(&mut slice_hdr_data, -1); // embedded_ref_cid = -1 (use external FASTA)
    slice_hdr_data.extend_from_slice(&[0u8; 16]); // MD5

    let mut slice_blocks = Vec::new();
    write_raw_cram_block(&mut slice_blocks, 2, 0, &slice_hdr_data);
    write_raw_cram_block(&mut slice_blocks, 4, 0, &[]); // core block

    // External block 10: BF=0, CF=0, RL=read_len, AP=aln_start_1, RG=0, TL=0 (has HPc), HP_len=1,
    // HP_val=1, FN=0, MQ=60
    let mut ext10 = Vec::new();
    write_itf8(&mut ext10, 0); // BF
    write_itf8(&mut ext10, 0); // CF
    write_itf8(&mut ext10, read_len); // RL
    write_itf8(&mut ext10, aln_start_1); // AP (non-delta since AP=0)
    write_itf8(&mut ext10, 0); // RG
    write_itf8(&mut ext10, 0); // TL = 0
    write_itf8(&mut ext10, 1); // HP byte_array_len = 1
    ext10.push(1); // HP = 1
    write_itf8(&mut ext10, 0); // FN = 0 (all bases match reference!)
    write_itf8(&mut ext10, 60); // MQ = 60
    write_raw_cram_block(&mut slice_blocks, 5, 10, &ext10);

    // External block 11: read_name + '\0'
    let mut ext11 = Vec::new();
    ext11.extend_from_slice(read_name.as_bytes());
    ext11.push(0);
    write_raw_cram_block(&mut slice_blocks, 5, 11, &ext11);

    let slice_rel_offset = comp_hdr_block.len();
    let slice_byte_size = slice_blocks.len();
    let mut container_payload = Vec::new();
    container_payload.extend_from_slice(&comp_hdr_block);
    container_payload.extend_from_slice(&slice_blocks);

    let mut data_c_hdr = Vec::new();
    let mut dc_len_b = [0u8; 4];
    LittleEndian::write_i32(&mut dc_len_b, container_payload.len() as i32);
    data_c_hdr.extend_from_slice(&dc_len_b);
    write_itf8(&mut data_c_hdr, 0); // ref_seq_id = 0
    write_itf8(&mut data_c_hdr, aln_start_1);
    write_itf8(&mut data_c_hdr, read_len);
    write_itf8(&mut data_c_hdr, 1); // num_records = 1
    data_c_hdr.push(0); // record_counter LTF8
    data_c_hdr.push(read_len as u8); // bases LTF8
    write_itf8(&mut data_c_hdr, 5); // num_blocks
    write_itf8(&mut data_c_hdr, 1); // 1 landmark
    write_itf8(&mut data_c_hdr, slice_rel_offset as i32);
    data_c_hdr.extend_from_slice(&[0u8; 4]); // CRC32

    cram.extend_from_slice(&data_c_hdr);
    cram.extend_from_slice(&container_payload);

    let crai_text = format!(
        "0\t{aln_start_1}\t{read_len}\t{data_container_offset}\t{slice_rel_offset}\t{slice_byte_size}\n"
    );
    (cram, crai_text)
}
