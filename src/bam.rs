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

//! BAM alignment & BAI index parser with BGZF virtual-offset region queries,
//! reference mismatch/indel annotation, haplotype (`HP`) extraction, and row packing.

use crate::bgzf::BgzfReader;
use crate::gcs_io::{read_entire_file, IoStats};
use byteorder::{ByteOrder, LittleEndian, ReadBytesExt};
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Cursor, Read};

const BAM_NIBBLE_TO_BASE: &[u8; 16] = b"=ACMGRSVTWYHKDBN";
const BAI_METADATA_PSEUDO_BIN: u32 = 37450;
/// Largest compressed size of one BGZF block.
const BGZF_MAX_BLOCK_BYTES: u64 = 64 * 1024;
/// Most compressed bytes loaded ahead for one index chunk of a region query.
const BAM_CHUNK_PREFETCH_CAP_BYTES: u64 = 2 * 1024 * 1024;

/// Reference sequence entry from a BAM header.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BamContig {
    pub ref_id: usize,
    pub name: String,
    pub length: u64,
}

/// Parsed BAM header metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BamHeader {
    pub header_text: String,
    pub sample_name: Option<String>,
    pub contigs: Vec<BamContig>,
    pub first_record_virtual_offset: u64,
}

impl BamHeader {
    pub fn find_contig(&self, query: &str) -> Option<&BamContig> {
        let q = query.trim();
        if let Some(c) = self.contigs.iter().find(|c| c.name == q) {
            return Some(c);
        }
        let alt = if let Some(stripped) = q.strip_prefix("chr") {
            stripped.to_string()
        } else {
            format!("chr{q}")
        };
        if let Some(c) = self.contigs.iter().find(|c| c.name == alt) {
            return Some(c);
        }
        let target_key = crate::bigwig::canonical_chrom_key(q);
        self.contigs.iter().find(|c| crate::bigwig::canonical_chrom_key(&c.name) == target_key)
    }

    /// Extracts sample names (`SM:`) from `@RG` read-group lines in the SAM header text.
    pub fn extract_sample_from_header_text(header_text: &str) -> Option<String> {
        let mut samples = Vec::new();
        for line in header_text.lines() {
            if let Some(rest) = line.strip_prefix("@RG\t") {
                for field in rest.split('\t') {
                    if let Some(sm) = field.strip_prefix("SM:") {
                        let trimmed = sm.trim();
                        if !trimmed.is_empty() && !samples.iter().any(|s| s == trimmed) {
                            samples.push(trimmed.to_string());
                        }
                    }
                }
            }
        }
        if samples.is_empty() {
            None
        } else {
            Some(samples.join(", "))
        }
    }

    /// Extracts human-readable summaries of `@RG` (Read Group) and `@PG` (Program) header records
    /// keyed by their `ID:` values so `RG` and `PG` SAM auxiliary tag tooltips can display header
    /// metadata alongside the SAM specification description.
    pub fn extract_rg_and_pg_headers(
        header_text: &str,
    ) -> (std::collections::BTreeMap<String, String>, std::collections::BTreeMap<String, String>)
    {
        let mut rg_map = std::collections::BTreeMap::new();
        let mut pg_map = std::collections::BTreeMap::new();
        for raw_line in header_text.lines() {
            let line = raw_line.trim_end_matches(['\r', '\0']);
            if let Some(rest) = line.strip_prefix("@RG\t") {
                if rg_map.len() >= 64 {
                    continue;
                }
                let mut id_val = "";
                let mut parts = Vec::new();
                for field in rest.split('\t') {
                    if let Some(id) = field.strip_prefix("ID:") {
                        id_val = id.trim();
                    } else if let Some((k, v)) = field.split_once(':') {
                        let vt = v.trim();
                        if !vt.is_empty()
                            && matches!(k, "SM" | "PL" | "PM" | "LB" | "PU" | "DS" | "CN")
                        {
                            let capped: String = vt.chars().take(140).collect();
                            parts.push(format!("{k}={capped}"));
                        }
                    }
                }
                if !id_val.is_empty() && !parts.is_empty() {
                    rg_map.entry(id_val.to_string()).or_insert_with(|| parts.join(" · "));
                }
            } else if let Some(rest) = line.strip_prefix("@PG\t") {
                if pg_map.len() >= 64 {
                    continue;
                }
                let mut id_val = "";
                let mut parts = Vec::new();
                for field in rest.split('\t') {
                    if let Some(id) = field.strip_prefix("ID:") {
                        id_val = id.trim();
                    } else if let Some((k, v)) = field.split_once(':') {
                        let vt = v.trim();
                        if !vt.is_empty() && matches!(k, "PN" | "VN" | "DS" | "CL") {
                            let capped: String = if vt.chars().count() > 140 {
                                let prefix: String = vt.chars().take(137).collect();
                                format!("{prefix}...")
                            } else {
                                vt.to_string()
                            };
                            parts.push(format!("{k}={capped}"));
                        }
                    }
                }
                if !id_val.is_empty() && !parts.is_empty() {
                    pg_map.entry(id_val.to_string()).or_insert_with(|| parts.join(" · "));
                }
            }
        }
        (rg_map, pg_map)
    }
}

/// Virtual offset range `[cnk_beg, cnk_end)` in a BAI bin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaiChunk {
    pub cnk_beg: u64,
    pub cnk_end: u64,
}

/// Per-reference BAI/CSI index containing bins, 16,384 bp linear index intervals, optional CSI
/// per-bin `loffset`s, and optional pseudo-bin chromosome metadata.
#[derive(Debug, Clone, Default)]
pub struct BaiRefIndex {
    pub bins: Vec<(u32, Vec<BaiChunk>)>,
    pub intervals: Vec<u64>,
    /// Optional CSI per-bin `(bin, loffset)` pairs (sorted by `bin`).
    pub loffsets: Vec<(u32, u64)>,
    /// Binning shift (`14` for BAI/TBI and default CSI).
    pub min_shift: u32,
    /// Binning tree depth (`5` for BAI/TBI and default CSI).
    pub depth: u32,
    /// Start virtual offset of mapped records on this reference from BAI/CSI metadata pseudo-bin.
    pub meta_beg_vo: u64,
    /// End virtual offset of mapped records on this reference from BAI/CSI metadata pseudo-bin.
    pub meta_end_vo: u64,
    /// Total mapped read count on this reference from BAI/CSI metadata pseudo-bin.
    pub n_mapped: u64,
    /// Total unmapped read count on this reference from BAI/CSI metadata pseudo-bin.
    pub n_unmapped: u64,
}

/// Complete parsed `.bai` or `.csi` index with optional file-size and initial-record coverage
/// calibration.
#[derive(Debug, Clone, Default)]
pub struct BaiIndex {
    pub refs: Vec<BaiRefIndex>,
    /// Total size of the `.bam` file in bytes (if known).
    pub bam_file_size: u64,
    /// Calibrated average aligned reference length (`bp`) per mapped read from initial records.
    pub calibrated_avg_read_bp: f64,
    /// Calibrated compressed BAM bytes per 1x aligned reference base (`bp`).
    pub calibrated_bytes_per_bp: f64,
}

/// Approximate coverage bin over `[start, end)` (0-based half-open) estimated from `.bai` / `.csi`
/// / `.crai` index virtual-offset deltas and file size / record calibration when zoomed out beyond
/// the read-loading threshold.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ApproxCoverageBin {
    /// 0-based inclusive start coordinate of the bin.
    pub start: u64,
    /// 0-based exclusive end coordinate of the bin.
    pub end: u64,
    /// Estimated read depth (`X` coverage) in this bin.
    pub depth: f32,
}

/// Computes the candidate CSI/BAI/TBI bin numbers overlapping 0-based `[beg, end)` for a binning
/// tree with parameters `(min_shift, depth)`.
///
/// When `min_shift == 14` and `depth == 5`, this is identical to standard BAI/TBI 16 kb–512 Mb
/// binning (`reg2bins`), while larger `depth` or `min_shift` values support chromosomes `> 512 Mb`.
pub fn reg2bins_csi(beg: u64, end: u64, min_shift: u32, depth: u32) -> Vec<u32> {
    let min_shift = if min_shift == 0 { 14 } else { min_shift.min(30) };
    let depth = depth.min(10);
    let max_shift = min_shift + 3 * depth;
    let max_coord = if max_shift >= 63 { u64::MAX } else { (1u64 << max_shift).saturating_sub(1) };
    let end_inc = end.saturating_sub(1).max(beg).min(max_coord);
    let beg_clamped = beg.min(end_inc);

    let mut bins = Vec::with_capacity(64);
    let mut t = 0u64;
    let mut s = max_shift;
    for l in 0..=depth {
        let b = t + (beg_clamped >> s);
        let e = t + (end_inc >> s);
        for k in b..=e {
            if let Ok(k_u32) = u32::try_from(k) {
                bins.push(k_u32);
            }
        }
        t += 1u64 << (3 * l);
        s = s.saturating_sub(3);
    }
    bins
}

/// Computes the candidate BAI bin numbers overlapping 0-based `[beg, end)`.
pub fn reg2bins(beg: u32, end: u32) -> Vec<u32> {
    reg2bins_csi(beg as u64, end as u64, 14, 5)
}

#[inline]
fn csi_bin_first(level: u32) -> u32 {
    (((1u64 << (3 * level)) - 1) / 7) as u32
}

#[inline]
fn csi_bin_parent(bin: u32) -> u32 {
    if bin == 0 {
        0
    } else {
        (bin - 1) >> 3
    }
}

#[inline]
fn csi_metadata_pseudo_bin(depth: u32) -> u32 {
    csi_bin_first(depth + 1) + 1
}

/// Returns the 0-based genomic start coordinate (`bp`) of a CSI/BAI bin `bin`, or `None` if `bin`
/// is out of range (e.g. a metadata pseudo-bin).
fn csi_bin_bp_start(bin: u32, min_shift: u32, depth: u32) -> Option<u64> {
    let min_shift = if min_shift == 0 { 14 } else { min_shift.min(30) };
    let depth = depth.min(10);
    for l in 0..=depth {
        let first = csi_bin_first(l);
        let next_first = csi_bin_first(l + 1);
        if bin >= first && bin < next_first {
            let idx = (bin - first) as u64;
            let shift = min_shift + 3 * (depth - l);
            return if shift >= 63 { Some(0) } else { Some(idx << shift) };
        }
    }
    None
}

impl BaiIndex {
    /// Parses an uncompressed `.csi` (`CSI\1`) byte buffer, returning `(BaiIndex, aux_bytes)`.
    pub fn parse_csi_uncompressed(bytes: &[u8]) -> io::Result<(Self, Vec<u8>)> {
        let mut cur = Cursor::new(bytes);
        let mut magic = [0u8; 4];
        cur.read_exact(&mut magic)?;
        if &magic != b"CSI\x01" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid CSI magic header (expected CSI\\1)",
            ));
        }
        let min_shift = cur.read_i32::<LittleEndian>()?.clamp(1, 30) as u32;
        let depth = cur.read_i32::<LittleEndian>()?.clamp(0, 10) as u32;
        let l_aux = cur.read_i32::<LittleEndian>()?.max(0) as usize;
        let mut aux = vec![0u8; l_aux];
        if l_aux > 0 {
            cur.read_exact(&mut aux)?;
        }
        let n_ref = cur.read_i32::<LittleEndian>()?.max(0) as usize;
        let meta_bin = csi_metadata_pseudo_bin(depth);
        let leaf_first = csi_bin_first(depth);
        let leaf_end = csi_bin_first(depth + 1);
        let mut refs = Vec::with_capacity(n_ref);

        for _ in 0..n_ref {
            let n_bin = cur.read_i32::<LittleEndian>()?.max(0) as usize;
            let mut bins = Vec::with_capacity(n_bin);
            let mut loffsets = Vec::with_capacity(n_bin);
            let mut meta_beg_vo = 0u64;
            let mut meta_end_vo = 0u64;
            let mut n_mapped = 0u64;
            let mut n_unmapped = 0u64;
            let mut max_16k_slot = 0usize;
            let mut has_any_leaf = false;

            for _ in 0..n_bin {
                let bin = cur.read_u32::<LittleEndian>()?;
                let loffset = cur.read_u64::<LittleEndian>()?;
                let n_chunk = cur.read_i32::<LittleEndian>()?.max(0) as usize;
                let mut chunks = Vec::with_capacity(n_chunk);
                for _ in 0..n_chunk {
                    let cnk_beg = cur.read_u64::<LittleEndian>()?;
                    let cnk_end = cur.read_u64::<LittleEndian>()?;
                    chunks.push(BaiChunk { cnk_beg, cnk_end });
                }
                if bin == meta_bin || bin == BAI_METADATA_PSEUDO_BIN {
                    if chunks.len() >= 2 {
                        meta_beg_vo = chunks[0].cnk_beg;
                        meta_end_vo = chunks[0].cnk_end;
                        n_mapped = chunks[1].cnk_beg;
                        n_unmapped = chunks[1].cnk_end;
                    }
                } else {
                    if (leaf_first..leaf_end).contains(&bin) {
                        let k = (bin - leaf_first) as u64;
                        let bp_start = k << min_shift;
                        let slot_16k = ((bp_start >> 14) as usize).min(65_535);
                        if slot_16k > max_16k_slot {
                            max_16k_slot = slot_16k;
                        }
                        has_any_leaf = true;
                    }
                    loffsets.push((bin, loffset));
                    bins.push((bin, chunks));
                }
            }
            loffsets.sort_by_key(|&(b, _)| b);

            // Synthesize a 16,384 bp linear index (`intervals`) from CSI leaf bins and `loffset`s
            // so `estimate_region_coverage` and `TbiIndex::estimate_region_bins` work seamlessly.
            let mut intervals =
                if has_any_leaf { vec![0u64; max_16k_slot + 1] } else { Vec::new() };
            if !intervals.is_empty() {
                for &(bin, ref chunks) in &bins {
                    if (leaf_first..leaf_end).contains(&bin) {
                        let k = (bin - leaf_first) as u64;
                        let bp_start = k << min_shift;
                        let slot_16k = (bp_start >> 14) as usize;
                        if slot_16k < intervals.len() {
                            let loff = loffsets
                                .binary_search_by_key(&bin, |&(b, _)| b)
                                .ok()
                                .map(|idx| loffsets[idx].1)
                                .unwrap_or(0);
                            let cnk_vo = chunks.first().map(|c| c.cnk_beg).unwrap_or(0);
                            let vo = if cnk_vo > 0 { cnk_vo } else { loff };
                            if vo > 0 && (intervals[slot_16k] == 0 || vo < intervals[slot_16k]) {
                                intervals[slot_16k] = vo;
                            }
                        }
                    }
                }
            }

            refs.push(BaiRefIndex {
                bins,
                intervals,
                loffsets,
                min_shift,
                depth,
                meta_beg_vo,
                meta_end_vo,
                n_mapped,
                n_unmapped,
            });
        }

        Ok((
            Self {
                refs,
                bam_file_size: 0,
                calibrated_avg_read_bp: 0.0,
                calibrated_bytes_per_bp: 0.0,
            },
            aux,
        ))
    }

    /// Parses a `.bai` or `.csi` byte buffer (automatically decompressing gzip/BGZF-compressed
    /// `.csi` or `.bai` data if needed).
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let decompressed: Vec<u8>;
        let raw = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
            let mut dec = MultiGzDecoder::new(bytes);
            let mut buf = Vec::new();
            dec.read_to_end(&mut buf)?;
            decompressed = buf;
            &decompressed[..]
        } else {
            bytes
        };
        if raw.len() >= 4 && &raw[0..4] == b"CSI\x01" {
            return Self::parse_csi_uncompressed(raw).map(|(idx, _)| idx);
        }
        let mut cur = Cursor::new(raw);
        let mut magic = [0u8; 4];
        cur.read_exact(&mut magic)?;
        if &magic != b"BAI\x01" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid BAI/CSI magic header (expected BAI\\1 or CSI\\1)",
            ));
        }
        let n_ref = cur.read_i32::<LittleEndian>()?.max(0) as usize;
        let mut refs = Vec::with_capacity(n_ref);

        for _ in 0..n_ref {
            let n_bin = cur.read_i32::<LittleEndian>()?.max(0) as usize;
            let mut bins = Vec::with_capacity(n_bin);
            let mut meta_beg_vo = 0u64;
            let mut meta_end_vo = 0u64;
            let mut n_mapped = 0u64;
            let mut n_unmapped = 0u64;
            for _ in 0..n_bin {
                let bin = cur.read_u32::<LittleEndian>()?;
                let n_chunk = cur.read_i32::<LittleEndian>()?.max(0) as usize;
                let mut chunks = Vec::with_capacity(n_chunk);
                for _ in 0..n_chunk {
                    let cnk_beg = cur.read_u64::<LittleEndian>()?;
                    let cnk_end = cur.read_u64::<LittleEndian>()?;
                    chunks.push(BaiChunk { cnk_beg, cnk_end });
                }
                if bin == BAI_METADATA_PSEUDO_BIN {
                    if chunks.len() >= 2 {
                        meta_beg_vo = chunks[0].cnk_beg;
                        meta_end_vo = chunks[0].cnk_end;
                        n_mapped = chunks[1].cnk_beg;
                        n_unmapped = chunks[1].cnk_end;
                    }
                } else {
                    bins.push((bin, chunks));
                }
            }
            let n_intv = cur.read_i32::<LittleEndian>()?.max(0) as usize;
            let mut intervals = Vec::with_capacity(n_intv);
            for _ in 0..n_intv {
                intervals.push(cur.read_u64::<LittleEndian>()?);
            }
            refs.push(BaiRefIndex {
                bins,
                intervals,
                loffsets: Vec::new(),
                min_shift: 14,
                depth: 5,
                meta_beg_vo,
                meta_end_vo,
                n_mapped,
                n_unmapped,
            });
        }

        Ok(Self {
            refs,
            bam_file_size: 0,
            calibrated_avg_read_bp: 0.0,
            calibrated_bytes_per_bp: 0.0,
        })
    }

    /// Loads a `.bai` or `.csi` file for `<bam_uri>` (trying `<bam_uri>.bai`, `<stem>.bai`,
    /// `<bam_uri>.csi`, and `<stem>.csi`).
    pub fn load_for_bam(bam_uri: &str) -> io::Result<(Self, IoStats)> {
        let trimmed = bam_uri.trim();
        let primary_bai = format!("{trimmed}.bai");
        match read_entire_file(&primary_bai) {
            Ok((bytes, stats)) => Ok((Self::parse(&bytes)?, stats)),
            Err(primary_err) => {
                if let Some(stem) = trimmed.strip_suffix(".bam") {
                    let alt_bai = format!("{stem}.bai");
                    if let Ok((bytes, stats)) = read_entire_file(&alt_bai) {
                        return Ok((Self::parse(&bytes)?, stats));
                    }
                }
                let primary_csi = format!("{trimmed}.csi");
                if let Ok((bytes, stats)) = read_entire_file(&primary_csi) {
                    return Ok((Self::parse(&bytes)?, stats));
                }
                if let Some(stem) = trimmed.strip_suffix(".bam") {
                    let alt_csi = format!("{stem}.csi");
                    if let Ok((bytes, stats)) = read_entire_file(&alt_csi) {
                        return Ok((Self::parse(&bytes)?, stats));
                    }
                }
                Err(primary_err)
            }
        }
    }

    /// Computes coalesced BGZF virtual-offset chunks for `ref_id` overlapping 0-based `[start,
    /// end)`.
    pub fn query_chunks(&self, ref_id: usize, start: u64, end: u64) -> Vec<BaiChunk> {
        let Some(ref_idx) = self.refs.get(ref_id) else {
            return Vec::new();
        };
        let min_shift = if ref_idx.min_shift > 0 { ref_idx.min_shift } else { 14 };
        let depth = if ref_idx.depth > 0 { ref_idx.depth } else { 5 };
        let candidate_bins = reg2bins_csi(start, end, min_shift, depth);

        // Determine minimum virtual offset from either the CSI per-bin `loffsets` tree or the
        // 16,384 bp linear index (`intervals`).
        let mut min_offset = 0u64;
        if !ref_idx.loffsets.is_empty() {
            let max_shift = min_shift + 3 * depth;
            let max_coord =
                if max_shift >= 63 { u64::MAX } else { (1u64 << max_shift).saturating_sub(1) };
            let beg_clamped = start.min(max_coord);
            let rel_off = (beg_clamped >> min_shift) as u32;
            let mut bin = csi_bin_first(depth).saturating_add(rel_off);
            loop {
                if let Ok(idx) = ref_idx.loffsets.binary_search_by_key(&bin, |&(b, _)| b) {
                    min_offset = ref_idx.loffsets[idx].1;
                    break;
                }
                if bin == 0 {
                    break;
                }
                let parent = csi_bin_parent(bin);
                let first_sibling = (parent << 3) + 1;
                if bin > first_sibling {
                    bin -= 1;
                } else {
                    bin = parent;
                }
            }
        } else if !ref_idx.intervals.is_empty() {
            let linear_slot = (start >> 14) as usize;
            let end_slot = ((end.saturating_sub(1)) >> 14) as usize;
            if linear_slot < ref_idx.intervals.len() {
                let max_end_slot = end_slot.min(ref_idx.intervals.len() - 1);
                for idx in linear_slot..=max_end_slot {
                    if ref_idx.intervals[idx] != 0 {
                        min_offset = ref_idx.intervals[idx];
                        break;
                    }
                }
                if min_offset == 0 {
                    let lookback_start = linear_slot.saturating_sub(4);
                    for idx in (lookback_start..linear_slot).rev() {
                        if ref_idx.intervals[idx] != 0 {
                            min_offset = ref_idx.intervals[idx];
                            break;
                        }
                    }
                }
                if min_offset == 0 && ref_idx.intervals.iter().any(|&v| v != 0) {
                    return Vec::new();
                }
            } else if ref_idx.intervals.iter().any(|&v| v != 0) {
                return Vec::new();
            }
        }

        // Determine a safe upper-bound virtual offset (`max_offset`) from the earliest leaf bin
        // strictly downstream of `end`. Every record in a leaf bin `leaf_first + k` is guaranteed
        // to lie within `[k << min_shift, (k + 1) << min_shift)`, so for `k > (end >> min_shift)`
        // every record has `pos > end`.
        let leaf_first = csi_bin_first(depth);
        let meta_bin = csi_metadata_pseudo_bin(depth);
        let end_leaf_offset =
            u32::try_from((end >> min_shift).saturating_add(1)).unwrap_or(u32::MAX);
        let first_sortable_leaf_after_end = leaf_first.saturating_add(end_leaf_offset);
        let mut max_offset = u64::MAX;
        for &(bin_id, ref chunks) in &ref_idx.bins {
            if bin_id >= first_sortable_leaf_after_end && bin_id < meta_bin {
                for &c in chunks {
                    if c.cnk_beg > min_offset && c.cnk_beg < max_offset {
                        max_offset = c.cnk_beg;
                    }
                }
            }
        }

        let mut raw_chunks = Vec::new();
        for &(bin_id, ref chunks) in &ref_idx.bins {
            if candidate_bins.binary_search(&bin_id).is_ok() || candidate_bins.contains(&bin_id) {
                for &c in chunks {
                    if c.cnk_end > min_offset && c.cnk_beg < max_offset && c.cnk_end > c.cnk_beg {
                        let clamped_beg = c.cnk_beg.max(min_offset);
                        // Allow reading slightly into max_offset's block so we hit `rec_pos >= end`
                        // cleanly.
                        let clamped_end = c.cnk_end.min(max_offset.saturating_add(1 << 16));
                        if clamped_end > clamped_beg {
                            raw_chunks
                                .push(BaiChunk { cnk_beg: clamped_beg, cnk_end: clamped_end });
                        }
                    }
                }
            }
        }

        if raw_chunks.is_empty() {
            return Vec::new();
        }
        raw_chunks.sort_by_key(|c| c.cnk_beg);

        // Coalesce overlapping or immediately adjacent chunks.
        let mut merged = Vec::with_capacity(raw_chunks.len());
        let mut cur = raw_chunks[0];
        for next in raw_chunks.into_iter().skip(1) {
            let cur_block = cur.cnk_end >> 16;
            let next_block = next.cnk_beg >> 16;
            if next.cnk_beg <= cur.cnk_end || next_block <= cur_block.saturating_add(8192) {
                cur.cnk_end = cur.cnk_end.max(next.cnk_end);
            } else {
                merged.push(cur);
                cur = next;
            }
        }
        merged.push(cur);
        merged
    }

    /// Returns the leaf-bin shift (`14` for `.bai` / `16,384 bp` slots) for `ref_id`.
    pub fn min_shift_for_ref(&self, ref_id: usize) -> u32 {
        self.refs.get(ref_id).map(|r| if r.min_shift == 0 { 14 } else { r.min_shift }).unwrap_or(14)
    }

    /// Finds the earliest virtual offset strictly greater than `after_vo` that begins a chunk in a
    /// bin whose genomic start lies within `[next_slot << min_shift, end_bp)`, allowing region
    /// scans to fast-forward past collapsed centromeric/telomeric satellite mega-pileups in
    /// `next_slot - 1` while still populating downstream slots up to `end_bp`.
    pub fn next_slot_start_vo(
        &self,
        ref_id: usize,
        next_slot: usize,
        end_slot: usize,
        after_vo: u64,
        end_bp: u64,
    ) -> Option<u64> {
        let ref_idx = self.refs.get(ref_id)?;
        let min_shift = if ref_idx.min_shift == 0 { 14 } else { ref_idx.min_shift };
        let depth = if ref_idx.depth == 0 && ref_idx.min_shift == 0 { 5 } else { ref_idx.depth };
        let target_bp = (next_slot as u64).checked_shl(min_shift)?;
        if target_bp >= end_bp {
            return None;
        }
        let mut best_vo = u64::MAX;
        for &(bin_id, ref chunks) in &ref_idx.bins {
            if let Some(bin_beg_bp) = csi_bin_bp_start(bin_id, min_shift, depth) {
                if bin_beg_bp >= target_bp && bin_beg_bp < end_bp {
                    for &c in chunks {
                        if c.cnk_beg > after_vo && c.cnk_beg < best_vo {
                            best_vo = c.cnk_beg;
                        }
                    }
                }
            }
        }
        if best_vo < u64::MAX {
            return Some(best_vo);
        }
        let min_jump_vo = after_vo.saturating_add((2 * 1024 * 1024_u64) << 16);
        let max_s = end_slot.min(ref_idx.intervals.len().saturating_sub(1));
        for s in next_slot..=max_s {
            let vo = ref_idx.intervals[s];
            if ((s >= next_slot + 2 && vo > after_vo) || vo >= min_jump_vo) && vo < best_vo {
                best_vo = vo;
            }
        }
        if best_vo < u64::MAX {
            Some(best_vo)
        } else {
            None
        }
    }

    /// Approximates regional coverage (`ApproxCoverageBin`s) over 0-based `[start, end)` on
    /// `ref_id` directly from the `.bai` index (`16,384 bp` linear intervals, leaf bins, and
    /// pseudo-bin 37450 metadata) plus the calibrated bytes-per-aligned-base ratio, performing
    /// zero additional file or network I/O.
    pub fn estimate_region_coverage(
        &self,
        ref_id: usize,
        contig_length: u64,
        start: u64,
        end: u64,
        max_bins: usize,
    ) -> Vec<ApproxCoverageBin> {
        let Some(ref_idx) = self.refs.get(ref_id) else {
            return Vec::new();
        };
        let contig_len = contig_length.max(end).max(1);
        let total_tiles = ((contig_len + 16_383) / 16_384) as usize;
        if total_tiles == 0 {
            return Vec::new();
        }

        let mut leaf_beg = vec![0u64; total_tiles];
        let mut leaf_end = vec![0u64; total_tiles];
        let mut max_any_end_vo = ref_idx.meta_end_vo;

        for &(bin_id, ref chunks) in &ref_idx.bins {
            for &c in chunks {
                if c.cnk_end > c.cnk_beg {
                    max_any_end_vo = max_any_end_vo.max(c.cnk_end);
                }
            }
            if (4681..BAI_METADATA_PSEUDO_BIN).contains(&bin_id) {
                let k = (bin_id - 4681) as usize;
                if k < total_tiles {
                    for &c in chunks {
                        if c.cnk_end > c.cnk_beg {
                            leaf_beg[k] = if leaf_beg[k] == 0 {
                                c.cnk_beg
                            } else {
                                leaf_beg[k].min(c.cnk_beg)
                            };
                            leaf_end[k] = leaf_end[k].max(c.cnk_end);
                        }
                    }
                }
            }
        }
        if self.bam_file_size > 0 && max_any_end_vo == 0 {
            max_any_end_vo = self.bam_file_size << 16;
        }

        let mut mono_vo = vec![0u64; total_tiles];
        let mut cur_max = 0u64;
        for k in 0..total_tiles {
            let intv = ref_idx.intervals.get(k).copied().unwrap_or(0);
            let raw = intv.max(leaf_beg[k]);
            if raw > 0 {
                cur_max = cur_max.max(raw);
                mono_vo[k] = cur_max;
            }
        }

        let vo_byte_diff = |v1: u64, v2: u64| -> f64 {
            if v2 <= v1 {
                return 0.0;
            }
            let b1 = v1 >> 16;
            let b2 = v2 >> 16;
            let u1 = (v1 & 0xFFFF) as f64;
            let u2 = (v2 & 0xFFFF) as f64;
            if b1 == b2 {
                (u2 - u1).max(0.0) * 0.28
            } else {
                let block_diff = (b2 - b1) as f64;
                let sub_diff = (u2 - u1) * 0.22;
                (block_diff + sub_diff).max(block_diff * 0.25)
            }
        };

        let mut tile_comp_bytes = vec![0.0f64; total_tiles];
        let mut k = 0usize;
        while k < total_tiles {
            let v_start = mono_vo[k];
            if v_start == 0 {
                k += 1;
                continue;
            }
            let mut k_run_end = k + 1;
            while k_run_end < total_tiles && mono_vo[k_run_end] == v_start {
                k_run_end += 1;
            }
            let mut next_k = k_run_end;
            while next_k < total_tiles && mono_vo[next_k] == 0 {
                next_k += 1;
            }
            let max_leaf_in_run = leaf_end[k..k_run_end].iter().copied().max().unwrap_or(0);
            let v_end = if next_k < total_tiles && mono_vo[next_k] > v_start {
                if next_k > k_run_end && max_leaf_in_run > v_start {
                    mono_vo[next_k].min(max_leaf_in_run)
                } else {
                    mono_vo[next_k]
                }
            } else {
                max_leaf_in_run.max(max_any_end_vo).max(v_start)
            };
            let delta_bytes = vo_byte_diff(v_start, v_end);
            let run_len = (k_run_end - k) as f64;
            let per_tile = delta_bytes / run_len;
            for slot in &mut tile_comp_bytes[k..k_run_end] {
                *slot = per_tile;
            }
            k = k_run_end;
        }

        let bytes_per_bp =
            if self.calibrated_bytes_per_bp > 0.0 { self.calibrated_bytes_per_bp } else { 0.55 };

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
                let t_start = (tile as u64) * 16_384;
                let t_end = ((tile as u64 + 1) * 16_384).min(contig_len);
                let t_bp = t_end.saturating_sub(t_start).max(1) as f64;
                sum_bytes += tile_comp_bytes[tile];
                sum_bp += t_bp;
            }
            let raw_depth = (sum_bytes / (bytes_per_bp * sum_bp.max(1.0))).max(0.0);
            let depth = ((raw_depth * 10.0).round() / 10.0) as f32;
            out.push(ApproxCoverageBin { start: bin_start_bp, end: bin_end_bp, depth });
            t_idx = group_end_tile;
        }
        out
    }
}

/// Calibrates `bai.bam_file_size`, `bai.calibrated_avg_read_bp`, and `bai.calibrated_bytes_per_bp`
/// by inspecting up to 48 mapped records in the already-cached initial 256 KiB page right after
/// `read_bam_header`, incurring zero additional GCS network calls.
pub fn calibrate_bai_from_initial_records(
    reader: &mut BgzfReader,
    header: &BamHeader,
    bai: &mut BaiIndex,
    bam_file_size: u64,
) {
    bai.bam_file_size = bam_file_size;
    let start_vo = header.first_record_virtual_offset;
    let max_cached_block_offset = (start_vo >> 16).saturating_add(180 * 1024);
    if reader.seek_virtual(start_vo).is_err() {
        return;
    }

    let mut total_uncomp_bytes = 0u64;
    let mut primary_uncomp_bytes = 0u64;
    let mut primary_seq_bp = 0u64;
    let mut total_aligned_bp = 0u64;
    let mut mapped_reads = 0u64;
    let mut rec_buf = Vec::with_capacity(4096);

    for _ in 0..48 {
        let cur_vo = reader.virtual_offset();
        if (cur_vo >> 16) > max_cached_block_offset {
            break;
        }
        let Ok(block_size_i32) = reader.read_i32::<LittleEndian>() else {
            break;
        };
        if block_size_i32 <= 0 || block_size_i32 > 4 * 1024 * 1024 {
            break;
        }
        let block_size = block_size_i32 as usize;
        rec_buf.resize(block_size, 0);
        if reader.read_exact(&mut rec_buf).is_err() {
            break;
        }
        let rec_uncomp = (4 + block_size) as u64;
        total_uncomp_bytes += rec_uncomp;
        if block_size < 32 {
            continue;
        }
        let l_read_name = rec_buf[8] as usize;
        let n_cigar_op = LittleEndian::read_u16(&rec_buf[12..14]) as usize;
        let flag = LittleEndian::read_u16(&rec_buf[14..16]);
        let l_seq = LittleEndian::read_i32(&rec_buf[16..20]).max(0) as u64;
        if (flag & 0x4) != 0 || (flag & 0x900) != 0 {
            continue;
        }
        let cigar_offset = 32 + l_read_name;
        let cigar_end = cigar_offset + n_cigar_op * 4;
        let mut ref_span = 0u64;
        if cigar_end <= block_size {
            for i in 0..n_cigar_op {
                let op_word = LittleEndian::read_u32(
                    &rec_buf[cigar_offset + i * 4..cigar_offset + (i + 1) * 4],
                );
                let op_len = (op_word >> 4) as u64;
                let op_code = op_word & 0xF;
                if matches!(op_code, 0 | 2 | 7 | 8) {
                    ref_span += op_len;
                }
            }
        }
        let aligned_bp = if ref_span > 0 { ref_span } else { l_seq };
        let seq_bp = l_seq.max(aligned_bp);
        if seq_bp > 0 {
            primary_uncomp_bytes += rec_uncomp;
            primary_seq_bp += seq_bp;
            total_aligned_bp += aligned_bp.max(seq_bp);
            mapped_reads += 1;
        }
    }

    let end_vo = reader.virtual_offset();
    let comp_block_delta = (end_vo >> 16).saturating_sub(start_vo >> 16);
    let comp_ratio = if comp_block_delta > 0 && total_uncomp_bytes > 0 {
        (comp_block_delta as f64 / total_uncomp_bytes as f64).clamp(0.14, 0.55)
    } else {
        0.29
    };

    if mapped_reads > 0 && primary_seq_bp > 0 {
        let avg_read_bp = (total_aligned_bp as f64 / mapped_reads as f64).clamp(40.0, 250_000.0);
        let uncomp_per_bp = primary_uncomp_bytes as f64 / primary_seq_bp as f64;
        bai.calibrated_avg_read_bp = avg_read_bp;
        bai.calibrated_bytes_per_bp = (uncomp_per_bp * comp_ratio).clamp(0.12, 2.5);
    } else {
        bai.calibrated_avg_read_bp = 150.0;
        bai.calibrated_bytes_per_bp = 0.55;
    }
}

/// Reads the BAM header from the start of a `BgzfReader`.
pub fn read_bam_header(reader: &mut BgzfReader) -> io::Result<BamHeader> {
    reader.seek_raw_block(0);
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    if &magic != b"BAM\x01" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid BAM magic header (expected BAM\\1)",
        ));
    }

    let l_text = reader.read_i32::<LittleEndian>()?.max(0) as usize;
    let mut text_bytes = vec![0u8; l_text];
    if l_text > 0 {
        reader.read_exact(&mut text_bytes)?;
    }
    let header_text = String::from_utf8_lossy(&text_bytes).trim_end_matches('\0').to_string();

    let n_ref = reader.read_i32::<LittleEndian>()?.max(0) as usize;
    let mut contigs = Vec::with_capacity(n_ref);
    for ref_id in 0..n_ref {
        let l_name = reader.read_i32::<LittleEndian>()?.max(0) as usize;
        let mut name_bytes = vec![0u8; l_name];
        if l_name > 0 {
            reader.read_exact(&mut name_bytes)?;
        }
        let name = String::from_utf8_lossy(&name_bytes).trim_end_matches('\0').to_string();
        let l_ref = reader.read_i32::<LittleEndian>()?.max(0) as u64;
        contigs.push(BamContig { ref_id, name, length: l_ref });
    }

    let sample_name = BamHeader::extract_sample_from_header_text(&header_text);

    Ok(BamHeader {
        header_text,
        sample_name,
        contigs,
        first_record_virtual_offset: reader.virtual_offset(),
    })
}

/// Mismatch between an aligned read base and the reference genome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadMismatch {
    pub pos: u64,
    pub read_base: char,
    pub ref_base: char,
    pub qual: u8,
}

/// Insertion (`I` CIGAR op) anchored at reference coordinate `pos`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadInsertion {
    pub pos: u64,
    pub length: u32,
    pub bases: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_qual: Option<u8>,
}

/// Deletion (`D` CIGAR op) spanning reference `[start, end)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadDeletion {
    pub start: u64,
    pub end: u64,
    pub length: u32,
    #[serde(default)]
    pub bases: String,
}

/// Skipped reference region (`N` CIGAR op, e.g. spliced intron in RNA-seq) spanning `[start, end)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadRefSkip {
    pub start: u64,
    pub end: u64,
    pub length: u32,
}

/// Aggregated RNA-seq splice junction (`N` CIGAR op) across all reads in the region.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpliceJunction {
    pub start: u64,
    pub end: u64,
    pub length: u32,
    pub count: u32,
    pub fwd_count: u32,
    pub rev_count: u32,
    /// Transcription strand from `XS:A:+/-` or `ts:A:+/-` SAM tags when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strand: Option<char>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Coalesces reference-contiguous `AlignedSpan`s (`prev.end == next.start`) into a single span so
/// that only reference gaps (`D`/`N`) split `read.spans` in the JSON payload.
pub(crate) fn coalesce_reference_spans(spans: &mut Vec<AlignedSpan>) {
    if spans.len() <= 1 {
        return;
    }
    let mut write_idx = 0usize;
    for read_idx in 1..spans.len() {
        if spans[write_idx].end == spans[read_idx].start {
            spans[write_idx].end = spans[read_idx].end;
        } else {
            write_idx += 1;
            if write_idx != read_idx {
                spans[write_idx] = spans[read_idx].clone();
            }
        }
    }
    spans.truncate(write_idx + 1);
}

/// Aligned segment (`M`, `=`, `X`) spanning reference `[start, end)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AlignedSpan {
    pub start: u64,
    pub end: u64,
    #[serde(default, skip_serializing)]
    pub read_start: u32,
}

/// Base modification event (`MM`/`ML` SAM auxiliary tags) anchored at reference coordinate `pos`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadBaseModification {
    /// 0-based reference coordinate where this modified/evaluated base aligns.
    pub pos: u64,
    /// Canonical unmodified base (`'C'`, `'A'`, `'T'`, `'G'`, `'U'`, or `'N'`).
    pub canonical_base: char,
    /// Modification code (`"m"` for 5mC, `"h"` for 5hmC, `"a"` for 6mA, or ChEBI code).
    pub mod_code: String,
    /// Strand relative to the sequenced read (`'+'` or `'-'`).
    pub strand: char,
    /// Scaled modification probability `0..=255` from `ML` (`>= 128` is >= 50% modified).
    pub prob: u8,
}

/// Decoded BAM alignment record ready for Canvas pileup rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BamReadRecord {
    pub read_name: String,
    pub flag: u16,
    pub pos: u64,
    pub end_pos: u64,
    pub mapq: u8,
    pub is_reverse: bool,
    pub is_paired: bool,
    pub is_proper_pair: bool,
    pub is_duplicate: bool,
    pub is_supplementary: bool,
    pub mate_pos: Option<u64>,
    #[serde(skip)]
    pub mate_ref_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mate_contig: Option<String>,
    pub insert_size: i32,
    pub haplotype: Option<u8>,
    pub phase_set: Option<u64>,
    pub edit_distance: Option<i32>,
    pub read_group: Option<String>,
    /// Supplementary/chimeric alignment string from SAM `SA:Z:` tag
    /// (`rname,pos,strand,CIGAR,mapQ,NM;...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sa_tag: Option<String>,
    /// Scalar SAM auxiliary tags (`AS`, `XS`, `YC`, `MI`, `ZM`, `tp`, `de`, etc.) for custom tag
    /// grouping and coloring.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aux_tags: BTreeMap<String, String>,
    pub has_methylation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_mods: Vec<ReadBaseModification>,
    pub cigar_summary: String,
    pub read_len: u32,
    pub left_soft_clip: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub left_soft_clip_bases: String,
    pub right_soft_clip: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub right_soft_clip_bases: String,
    pub spans: Vec<AlignedSpan>,
    pub mismatches: Vec<ReadMismatch>,
    pub insertions: Vec<ReadInsertion>,
    pub deletions: Vec<ReadDeletion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_skips: Vec<ReadRefSkip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aligned_bases: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aligned_quals: Option<Vec<u8>>,
    /// Mean Phred base quality (`QUAL`) across the read's sequence (`0..=93`).
    #[serde(default)]
    pub mean_base_qual: u8,
    pub row: usize,
}

/// Per-base coverage and allele depth at a single genomic coordinate, including phased
/// haplotype-partitioned (`HP:1` vs `HP:2`) allele and CpG methylation counts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaseCoverageBin {
    pub pos: u64,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub a: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub c: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub g: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub t: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub n: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub del: u32,
    /// Total methylated calls (`prob >= 128`) anchored at this column.
    /// For CpG cytosines (`C+m`/`C+h`), forward (`+`) calls at `pos` and reverse (`-`) calls at
    /// `pos + 1` (`G`) are combined onto the reference `C` position `pos`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub meth_count: u32,
    /// Total unmethylated calls (`prob < 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unmeth_count: u32,
    /// Forward-strand (`+`) methylated calls (`prob >= 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub meth_fwd: u32,
    /// Forward-strand (`+`) unmethylated calls (`prob < 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unmeth_fwd: u32,
    /// Reverse-strand (`-`) methylated calls (`prob >= 128`) combined into this CpG `C` bin.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub meth_rev: u32,
    /// Reverse-strand (`-`) unmethylated calls (`prob < 128`) combined into this CpG `C` bin.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unmeth_rev: u32,
    /// Whether forward (`+`) and reverse (`-`) strand cytosine calls for a symmetric CpG site
    /// (`[pos, pos + 1]`) are combined onto this `C` coordinate (`pos`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cpg_combined: bool,
    /// Phased `HP:1` depth and allele/methylation counts at this position.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_depth: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_a: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_c: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_g: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_t: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_del: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_meth: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_unmeth: u32,
    /// Phased `HP:2` depth and allele/methylation counts at this position.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_depth: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_a: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_c: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_g: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_t: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_del: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_meth: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_unmeth: u32,
    /// Total 6mA modified calls (`prob >= 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub m6a_count: u32,
    /// Total 6mA unmodified calls (`prob < 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unm6a_count: u32,
    /// Forward-strand (`+`) 6mA modified calls (`prob >= 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub m6a_fwd: u32,
    /// Forward-strand (`+`) 6mA unmodified calls (`prob < 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unm6a_fwd: u32,
    /// Reverse-strand (`-`) 6mA modified calls (`prob >= 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub m6a_rev: u32,
    /// Reverse-strand (`-`) 6mA unmodified calls (`prob < 128`) anchored at this column.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unm6a_rev: u32,
    /// Phased `HP:1` 6mA modified and unmodified counts at this position.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_m6a: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp1_unm6a: u32,
    /// Phased `HP:2` 6mA modified and unmodified counts at this position.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_m6a: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub hp2_unm6a: u32,
    /// Mean Phred base quality (`0..=93`) across all non-deleted reads covering this column.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub mean_qual: u8,
    /// Internal accumulator for Phred base quality sum at this column.
    #[serde(default, skip_serializing)]
    pub qual_sum: u64,
    /// Internal accumulator for count of bases with valid Phred quality (`<= 93`) at this column.
    #[serde(default, skip_serializing)]
    pub qual_count: u32,
}

/// Result of querying a BAM file over a genomic region `[start, end)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BamRegionResult {
    pub reads: Vec<BamReadRecord>,
    pub coverage: Vec<BaseCoverageBin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approx_coverage: Vec<ApproxCoverageBin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub splice_junctions: Vec<SpliceJunction>,
    pub total_reads_in_region: usize,
    pub sampled: bool,
    pub max_row: usize,
    #[serde(default)]
    pub reads_skipped_zoom: bool,
}

impl BamRegionResult {
    /// Filters candidate per-base positions in `mismatches` against `ref_seq` once a concurrent
    /// FASTA query completes.
    pub fn apply_reference(&mut self, start: u64, ref_seq: &str) {
        let ref_bytes = ref_seq.as_bytes();
        if ref_bytes.is_empty() {
            for read in &mut self.reads {
                read.mismatches.retain(|m| m.ref_base != 'N');
            }
            return;
        }
        for read in &mut self.reads {
            read.mismatches.retain_mut(|m| {
                if m.ref_base != 'N' && m.ref_base != '?' {
                    return true;
                }
                let idx = (m.pos.saturating_sub(start)) as usize;
                if let Some(&ref_b) = ref_bytes.get(idx) {
                    let ref_ch = ref_b as char;
                    if ref_b != b'N' && m.read_base != ref_ch {
                        m.ref_base = ref_ch;
                        return true;
                    }
                }
                false
            });
            for del in &mut read.deletions {
                if del.bases.is_empty() && del.end > start {
                    let rel_start = del.start.saturating_sub(start) as usize;
                    let rel_end = (del.end.saturating_sub(start) as usize).min(ref_bytes.len());
                    if rel_start < rel_end && rel_end <= ref_bytes.len() {
                        let del_str = String::from_utf8_lossy(&ref_bytes[rel_start..rel_end]);
                        del.bases = if del_str.len() <= 256 {
                            del_str.into_owned()
                        } else {
                            format!("{}...", &del_str[..256])
                        };
                    }
                }
            }
        }
    }
}

/// Auxiliary tags extracted from a BAM or CRAM record.
#[derive(Debug, Default)]
pub(crate) struct ParsedAuxTags {
    pub(crate) haplotype: Option<u8>,
    pub(crate) phase_set: Option<u64>,
    pub(crate) edit_distance: Option<i32>,
    pub(crate) read_group: Option<String>,
    pub(crate) sa_tag: Option<String>,
    pub(crate) tx_strand: Option<char>,
    pub(crate) aux_tags: BTreeMap<String, String>,
    pub(crate) has_methylation: bool,
    pub(crate) mm_tag: Option<String>,
    pub(crate) ml_tag: Vec<u8>,
    pub(crate) mn_len: Option<usize>,
}

pub(crate) fn parse_aux_tags(aux: &[u8]) -> ParsedAuxTags {
    parse_aux_tags_filtered(aux, true)
}

pub(crate) fn parse_aux_tags_filtered(mut aux: &[u8], include_all_tags: bool) -> ParsedAuxTags {
    let mut out = ParsedAuxTags::default();
    while aux.len() >= 3 {
        let tag = [aux[0], aux[1]];
        let val_type = aux[2];
        aux = &aux[3..];
        let tag_key =
            if include_all_tags && tag[0].is_ascii_alphanumeric() && tag[1].is_ascii_alphanumeric()
            {
                Some(String::from_utf8_lossy(&tag).to_string())
            } else {
                None
            };

        let read_int = |buf: &mut &[u8], vt: u8| -> Option<i64> {
            match vt {
                b'c' if !buf.is_empty() => {
                    let v = buf[0] as i8 as i64;
                    *buf = &buf[1..];
                    Some(v)
                }
                b'C' if !buf.is_empty() => {
                    let v = buf[0] as i64;
                    *buf = &buf[1..];
                    Some(v)
                }
                b's' if buf.len() >= 2 => {
                    let v = LittleEndian::read_i16(&buf[..2]) as i64;
                    *buf = &buf[2..];
                    Some(v)
                }
                b'S' if buf.len() >= 2 => {
                    let v = LittleEndian::read_u16(&buf[..2]) as i64;
                    *buf = &buf[2..];
                    Some(v)
                }
                b'i' if buf.len() >= 4 => {
                    let v = LittleEndian::read_i32(&buf[..4]) as i64;
                    *buf = &buf[4..];
                    Some(v)
                }
                b'I' if buf.len() >= 4 => {
                    let v = LittleEndian::read_u32(&buf[..4]) as i64;
                    *buf = &buf[4..];
                    Some(v)
                }
                _ => None,
            }
        };

        if let Some(int_val) = read_int(&mut aux, val_type) {
            match &tag {
                b"HP" => {
                    if int_val >= 1 && int_val <= 255 {
                        out.haplotype = Some(int_val as u8);
                    }
                }
                b"PS" if include_all_tags => {
                    if int_val >= 0 {
                        out.phase_set = Some(int_val as u64);
                    }
                }
                b"NM" if include_all_tags => {
                    out.edit_distance = Some(int_val as i32);
                }
                b"MN" => {
                    if int_val >= 0 {
                        out.mn_len = Some(int_val as usize);
                    }
                }
                _ => {}
            }
            if let Some(k) = tag_key {
                if out.aux_tags.len() < 24 {
                    out.aux_tags.insert(k, int_val.to_string());
                }
            }
            continue;
        }

        match val_type {
            b'A' => {
                if aux.is_empty() {
                    break;
                }
                let ch = aux[0] as char;
                if (&tag == b"XS" || &tag == b"ts") && (ch == '+' || ch == '-') {
                    if out.tx_strand.is_none() || &tag == b"XS" {
                        out.tx_strand = Some(ch);
                    }
                }
                if let Some(k) = tag_key {
                    if ch.is_ascii_graphic() && out.aux_tags.len() < 24 {
                        out.aux_tags.insert(k, ch.to_string());
                    }
                }
                aux = &aux[1..];
            }
            b'f' => {
                if aux.len() < 4 {
                    break;
                }
                if let Some(k) = tag_key {
                    let v = LittleEndian::read_f32(&aux[..4]);
                    if v.is_finite() && out.aux_tags.len() < 24 {
                        out.aux_tags.insert(k, format!("{v:.3}"));
                    }
                }
                aux = &aux[4..];
            }
            b'd' => {
                if aux.len() < 8 {
                    break;
                }
                if let Some(k) = tag_key {
                    let v = LittleEndian::read_f64(&aux[..8]);
                    if v.is_finite() && out.aux_tags.len() < 24 {
                        out.aux_tags.insert(k, format!("{v:.3}"));
                    }
                }
                aux = &aux[8..];
            }
            b'Z' | b'H' => {
                let Some(nul_pos) = aux.iter().position(|&b| b == 0) else {
                    break;
                };
                let str_slice = &aux[..nul_pos];
                if (&tag == b"XS" || &tag == b"ts") && !str_slice.is_empty() {
                    let ch = str_slice[0] as char;
                    if (ch == '+' || ch == '-') && (out.tx_strand.is_none() || &tag == b"XS") {
                        out.tx_strand = Some(ch);
                    }
                }
                if &tag == b"MM" || &tag == b"Mm" {
                    out.has_methylation = true;
                    if let Ok(s) = std::str::from_utf8(str_slice) {
                        if !s.is_empty() {
                            out.mm_tag = Some(s.to_string());
                        }
                    }
                } else if include_all_tags {
                    if &tag == b"RG" {
                        let s = String::from_utf8_lossy(str_slice).to_string();
                        if let Some(k) = tag_key {
                            if out.aux_tags.len() < 24 {
                                out.aux_tags.insert(k, s.clone());
                            }
                        }
                        out.read_group = Some(s);
                    } else if &tag == b"SA" {
                        if !str_slice.is_empty() {
                            out.sa_tag = Some(String::from_utf8_lossy(str_slice).to_string());
                        }
                    } else if !matches!(
                        &tag,
                        b"MD" | b"BQ" | b"OQ" | b"CS" | b"CQ" | b"E2" | b"U2" | b"FZ"
                    ) && str_slice.len() <= 64
                    {
                        if let Some(k) = tag_key {
                            if out.aux_tags.len() < 24 {
                                out.aux_tags
                                    .insert(k, String::from_utf8_lossy(str_slice).to_string());
                            }
                        }
                    }
                }
                aux = &aux[nul_pos + 1..];
            }
            b'B' => {
                if aux.len() < 5 {
                    break;
                }
                let elem_type = aux[0];
                let count = LittleEndian::read_u32(&aux[1..5]) as usize;
                aux = &aux[5..];
                let elem_size = match elem_type {
                    b'c' | b'C' => 1,
                    b's' | b'S' => 2,
                    b'i' | b'I' | b'f' => 4,
                    _ => break,
                };
                let total_bytes = count.saturating_mul(elem_size);
                if aux.len() < total_bytes {
                    break;
                }
                if (&tag == b"ML" || &tag == b"Ml") && (elem_type == b'C' || elem_type == b'c') {
                    out.has_methylation = true;
                    out.ml_tag = aux[..total_bytes].to_vec();
                }
                aux = &aux[total_bytes..];
            }
            _ => break,
        }
    }
    out
}

fn complement_ascii_base(b: u8) -> u8 {
    match b.to_ascii_uppercase() {
        b'A' => b'T',
        b'T' | b'U' => b'A',
        b'C' => b'G',
        b'G' => b'C',
        other => other,
    }
}

fn map_query_to_ref(spans: &[AlignedSpan], q_pos: u32) -> Option<u64> {
    let idx = spans.partition_point(|s| s.read_start <= q_pos);
    if idx == 0 {
        return None;
    }
    let span = &spans[idx - 1];
    let len = (span.end.saturating_sub(span.start)) as u32;
    let offset = q_pos.saturating_sub(span.read_start);
    if offset < len {
        Some(span.start + offset as u64)
    } else {
        None
    }
}

/// Decodes SAM/BAM `MM`/`Mm` and `ML`/`Ml` base modification tags and maps each evaluated query
/// base to its 0-based reference coordinate in `[region_start, region_end)`.
pub fn decode_base_modifications(
    seq_bases: &[u8],
    is_reverse: bool,
    spans: &[AlignedSpan],
    region_start: u64,
    region_end: u64,
    mm_str: &str,
    ml_vals: &[u8],
    mn_len: Option<usize>,
) -> Vec<ReadBaseModification> {
    let l_seq = seq_bases.len();
    if l_seq == 0 || mm_str.is_empty() || spans.is_empty() || region_start >= region_end {
        return Vec::new();
    }
    if let Some(mn) = mn_len {
        if mn != l_seq {
            return Vec::new();
        }
    }

    let mut raw_mods: Vec<ReadBaseModification> = Vec::new();
    let mut ml_idx = 0usize;

    for raw_series in mm_str.split(';') {
        let series = raw_series.trim();
        if series.is_empty() {
            continue;
        }
        let mut parts = series.split(',');
        let Some(header) = parts.next() else {
            continue;
        };
        let header_bytes = header.as_bytes();
        if header_bytes.len() < 3 {
            continue;
        }
        let canonical_base = header_bytes[0].to_ascii_uppercase();
        let strand_byte = header_bytes[1];
        if strand_byte != b'+' && strand_byte != b'-' {
            continue;
        }
        let mut mod_part = &header[2..];
        if mod_part.ends_with('.') || mod_part.ends_with('?') {
            mod_part = &mod_part[..mod_part.len() - 1];
        }
        if mod_part.is_empty() {
            continue;
        }

        let mod_codes: Vec<String> = if mod_part.as_bytes()[0].is_ascii_digit() {
            let normalized = match mod_part.trim() {
                "21839" => "a",
                "27551" => "m",
                "76792" => "h",
                other => other,
            };
            vec![normalized.to_string()]
        } else {
            mod_part.chars().map(|c| c.to_string()).collect()
        };
        let num_mods = mod_codes.len();

        let target_base_in_seq = if canonical_base == b'N' {
            b'N'
        } else if is_reverse {
            complement_ascii_base(canonical_base)
        } else {
            canonical_base
        };

        let mut seq_idx = 0usize;
        for delta_str in parts {
            let Ok(mut skip) = delta_str.trim().parse::<usize>() else {
                break;
            };
            let mut found_q_pos = None;
            while seq_idx < l_seq {
                let q_pos = if is_reverse { l_seq - 1 - seq_idx } else { seq_idx };
                seq_idx += 1;
                let b = seq_bases[q_pos].to_ascii_uppercase();
                let matches = canonical_base == b'N' || b == target_base_in_seq;
                if matches {
                    if skip == 0 {
                        found_q_pos = Some(q_pos);
                        break;
                    }
                    skip -= 1;
                }
            }
            let Some(q_pos) = found_q_pos else {
                ml_idx = ml_idx.saturating_add(num_mods);
                continue;
            };

            let r_pos_opt = map_query_to_ref(spans, q_pos as u32);
            for mod_code_str in &mod_codes {
                let prob = if ml_vals.is_empty() {
                    255u8
                } else if let Some(&p) = ml_vals.get(ml_idx) {
                    p
                } else {
                    0u8
                };
                ml_idx += 1;
                if let Some(r_pos) = r_pos_opt {
                    if r_pos >= region_start && r_pos < region_end {
                        raw_mods.push(ReadBaseModification {
                            pos: r_pos,
                            canonical_base: canonical_base as char,
                            mod_code: mod_code_str.clone(),
                            strand: strand_byte as char,
                            prob,
                        });
                    }
                }
            }
        }
    }

    if raw_mods.len() <= 1 {
        return raw_mods;
    }

    // Sort by reference position and coalesce multiple modification codes at the same coordinate
    // (e.g., ONT Dorado `5mC_5hmC` emitting both `C+h` and `C+m` series at the same cytosine).
    raw_mods.sort_by_key(|m| m.pos);
    let mut merged: Vec<ReadBaseModification> = Vec::with_capacity(raw_mods.len());
    let mut i = 0usize;
    while i < raw_mods.len() {
        let pos = raw_mods[i].pos;
        let mut j = i + 1;
        while j < raw_mods.len() && raw_mods[j].pos == pos {
            j += 1;
        }
        if j == i + 1 {
            merged.push(raw_mods[i].clone());
        } else {
            let mut sum_prob = 0u16;
            let mut best_idx = i;
            for k in i..j {
                sum_prob = sum_prob.saturating_add(raw_mods[k].prob as u16);
                let better = raw_mods[k].prob > raw_mods[best_idx].prob
                    || (raw_mods[k].prob == raw_mods[best_idx].prob && raw_mods[k].mod_code == "m");
                if better {
                    best_idx = k;
                }
            }
            let mut chosen = raw_mods[best_idx].clone();
            if chosen.prob < 128 {
                chosen.prob = sum_prob.min(255) as u8;
            }
            merged.push(chosen);
        }
        i = j;
    }
    merged
}

/// Accumulates a decoded `ReadBaseModification` into the regional `coverage` bins.
///
/// Follows the `modkit --combine-strands` / bedMethyl convention (Option A): for cytosine
/// modifications (`canonical_base == 'C'`) on reverse-strand reads (`is_reverse == true`), the
/// call at `bm.pos` (the reference `G` of a CpG dinucleotide at `pos + 1`) is folded into the
/// 5' reference `C` coordinate at `bm.pos.saturating_sub(1)` (`pos`), while preserving per-strand
/// counts (`meth_fwd`, `unmeth_fwd`, `meth_rev`, `unmeth_rev`) and marking `cpg_combined = true`.
/// Adenine 6mA modifications (`mod_code == "a"` or `canonical_base == 'A'`) are accumulated into
/// `m6a_count` / `unm6a_count` at their exact reference coordinate `bm.pos`.
pub fn accumulate_base_mod_in_coverage(
    coverage: &mut [BaseCoverageBin],
    start: u64,
    end: u64,
    is_reverse: bool,
    haplotype: Option<u8>,
    bm: &ReadBaseModification,
) {
    let is_6ma = bm.mod_code == "a" || bm.canonical_base.eq_ignore_ascii_case(&'A');
    if is_6ma {
        if bm.pos >= start && bm.pos < end {
            if let Some(bin) = coverage.get_mut((bm.pos - start) as usize) {
                if bm.prob >= 128 {
                    bin.m6a_count += 1;
                    if is_reverse {
                        bin.m6a_rev += 1;
                    } else {
                        bin.m6a_fwd += 1;
                    }
                    match haplotype {
                        Some(1) => bin.hp1_m6a += 1,
                        Some(2) => bin.hp2_m6a += 1,
                        _ => {}
                    }
                } else {
                    bin.unm6a_count += 1;
                    if is_reverse {
                        bin.unm6a_rev += 1;
                    } else {
                        bin.unm6a_fwd += 1;
                    }
                    match haplotype {
                        Some(1) => bin.hp1_unm6a += 1,
                        Some(2) => bin.hp2_unm6a += 1,
                        _ => {}
                    }
                }
            }
        }
        return;
    }

    let is_c_mod = bm.canonical_base.eq_ignore_ascii_case(&'C');
    let target_pos = if is_c_mod && is_reverse { bm.pos.saturating_sub(1) } else { bm.pos };
    if target_pos >= start && target_pos < end {
        if let Some(bin) = coverage.get_mut((target_pos - start) as usize) {
            if is_c_mod {
                bin.cpg_combined = true;
            }
            if bm.prob >= 128 {
                bin.meth_count += 1;
                if is_reverse {
                    bin.meth_rev += 1;
                } else {
                    bin.meth_fwd += 1;
                }
                match haplotype {
                    Some(1) => bin.hp1_meth += 1,
                    Some(2) => bin.hp2_meth += 1,
                    _ => {}
                }
            } else {
                bin.unmeth_count += 1;
                if is_reverse {
                    bin.unmeth_rev += 1;
                } else {
                    bin.unmeth_fwd += 1;
                }
                match haplotype {
                    Some(1) => bin.hp1_unmeth += 1,
                    Some(2) => bin.hp2_unmeth += 1,
                    _ => {}
                }
            }
        }
    }
}

fn decode_bam_seq_into(encoded: &[u8], l_seq: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(l_seq);
    let full_bytes = (l_seq / 2).min(encoded.len());
    for &byte in &encoded[..full_bytes] {
        out.push(BAM_NIBBLE_TO_BASE[((byte >> 4) & 0xF) as usize]);
        out.push(BAM_NIBBLE_TO_BASE[(byte & 0xF) as usize]);
    }
    if l_seq % 2 == 1 {
        if let Some(&byte) = encoded.get(full_bytes) {
            out.push(BAM_NIBBLE_TO_BASE[((byte >> 4) & 0xF) as usize]);
        }
    }
}

fn decode_bam_seq(encoded: &[u8], l_seq: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(l_seq);
    decode_bam_seq_into(encoded, l_seq, &mut out);
    out
}

/// Packs reads into non-overlapping horizontal rows grouped by Haplotype (`HP:1`, `HP:2`,
/// `Unphased`) in $O(N \log R)$ time using a min-heap of row end coordinates per haplotype group.
pub fn pack_reads_into_rows(reads: &mut [BamReadRecord]) -> usize {
    if reads.is_empty() {
        return 0;
    }
    // Sort by haplotype group (HP=1, HP=2, None), then by leftmost reference coordinate.
    reads.sort_by(|a, b| {
        let hp_rank = |hp: Option<u8>| match hp {
            Some(1) => 0u8,
            Some(2) => 1u8,
            Some(other) => other,
            None => 255u8,
        };
        hp_rank(a.haplotype)
            .cmp(&hp_rank(b.haplotype))
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| b.end_pos.cmp(&a.end_pos))
    });

    let min_gap = 2u64;
    let mut total_rows = 0usize;
    let mut active_hp: Option<Option<u8>> = None;
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<(u64, usize)>> =
        std::collections::BinaryHeap::new();

    for read in reads.iter_mut() {
        if active_hp != Some(read.haplotype) {
            active_hp = Some(read.haplotype);
            heap.clear();
        }
        let assigned_row = if let Some(&std::cmp::Reverse((earliest_end, row_idx))) = heap.peek() {
            if read.pos >= earliest_end.saturating_add(min_gap) {
                heap.pop();
                heap.push(std::cmp::Reverse((read.end_pos, row_idx)));
                row_idx
            } else {
                let new_idx = total_rows;
                total_rows += 1;
                heap.push(std::cmp::Reverse((read.end_pos, new_idx)));
                new_idx
            }
        } else {
            let new_idx = total_rows;
            total_rows += 1;
            heap.push(std::cmp::Reverse((read.end_pos, new_idx)));
            new_idx
        };
        read.row = assigned_row;
    }

    total_rows
}

/// Maximum query buffer span (in base pairs) for which per-base Phred quality arrays
/// (`aligned_quals`) are populated on each read (`18,000 bp`, corresponding to a `<= 3,000 bp`
/// visible viewport with `6x` overscan, the widest view at which the frontend still draws
/// individual reference bases). Beyond this zoom level, individual per-base quality scores are
/// automatically stripped (`aligned_quals = None`) and only `mean_base_qual` +
/// mismatch/insertion qualities are retained.
pub const MAX_PER_BASE_QUAL_BUFFER_BP: usize = 18_000;

/// Queries a BAM file for all reads overlapping `ref_id:start-end` (0-based half-open `[start,
/// end)`).
pub fn query_bam_region(
    reader: &mut BgzfReader,
    bai: &BaiIndex,
    ref_id: usize,
    start: u64,
    end: u64,
    ref_seq: &str,
    max_reads: usize,
) -> io::Result<BamRegionResult> {
    query_bam_region_with_depth_cap(reader, bai, ref_id, start, end, ref_seq, max_reads, max_reads)
}

/// Queries a BAM file over `ref_id:start-end` with a separate `per_base_depth_cap` so `6x`
/// horizontal overscan buffers can carry up to `max_reads` across wide spans while still capping
/// single-locus pileup depth at the user's configured `Max Reads`.
pub fn query_bam_region_with_depth_cap(
    reader: &mut BgzfReader,
    bai: &BaiIndex,
    ref_id: usize,
    start: u64,
    end: u64,
    ref_seq: &str,
    max_reads: usize,
    per_base_depth_cap: usize,
) -> io::Result<BamRegionResult> {
    if start >= end {
        return Ok(BamRegionResult::default());
    }
    let window_len = (end - start) as usize;
    let include_per_base_seq = window_len <= MAX_PER_BASE_QUAL_BUFFER_BP;
    let ref_bytes = ref_seq.as_bytes();

    let mut coverage: Vec<BaseCoverageBin> = (0..window_len)
        .map(|i| BaseCoverageBin { pos: start + i as u64, ..Default::default() })
        .collect();

    let chunks = bai.query_chunks(ref_id, start, end);
    let mut reads = Vec::new();
    let mut total_reads_in_region = 0usize;
    let mut record_buf = Vec::with_capacity(4096);
    let mut seq_bases = Vec::with_capacity(4096);
    let mut junction_map: BTreeMap<(u64, u64), (u32, u32, u32, Option<char>)> = BTreeMap::new();
    let mut pileup_depth: Vec<u32> = vec![0u32; window_len];
    let mut accepted_templates: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut rejected_templates: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let eff_base_cap = per_base_depth_cap.clamp(10, max_reads.max(10));
    let depth_cap = if window_len > 4_000 {
        (eff_base_cap / 2).clamp(250, 2_500) as u32
    } else {
        eff_base_cap.max(10) as u32
    };
    let max_collected_reads = if eff_base_cap < max_reads && window_len <= 2_400 {
        (eff_base_cap.saturating_mul(2)).min(max_reads).clamp(1_000, 20_000)
    } else {
        (max_reads.saturating_mul(2)).clamp(1_000, 20_000)
    };
    let coverage_cap = if window_len > 4_000 {
        eff_base_cap.clamp(1_500, 5_000) as u32
    } else {
        eff_base_cap.clamp(2_500, 10_000) as u32
    };
    let scan_cap = (eff_base_cap.saturating_mul(3)).max(max_reads).clamp(10_000, 30_000);
    let slot_shift = bai.min_shift_for_ref(ref_id);
    let start_slot = (start >> slot_shift) as usize;
    let end_slot = ((end.saturating_sub(1)) >> slot_shift) as usize;
    let num_slots = (end_slot.saturating_sub(start_slot) + 1).max(1);
    let per_slot_pileup_cap = if num_slots > 1 {
        ((max_collected_reads.saturating_mul(2)) / num_slots).max(500)
    } else {
        max_collected_reads
    };
    let mut cur_slot: Option<usize> = None;
    let mut slot_start_block_off = 0u64;
    let mut slot_reads_scanned = 0usize;
    let mut slot_pileup_kept = 0usize;
    let mut slot_saturated_skips = 0usize;
    let mut min_resume_vo = 0u64;
    let mut sampled_by_slot_skip = false;

    'chunk_loop: for chunk in chunks {
        if chunk.cnk_end <= min_resume_vo {
            continue;
        }
        let chunk_start_vo = chunk.cnk_beg.max(min_resume_vo);
        reader.seek_virtual(chunk_start_vo)?;
        // The index gives this chunk's compressed extent up front, so load it in one request
        // rather than one page at a time. The cap matches the per-slot scan limit below: past
        // it the scan usually jumps ahead, and anything fetched further on would be wasted.
        let chunk_beg_off = chunk_start_vo >> 16;
        let chunk_end_off = (chunk.cnk_end >> 16).saturating_add(BGZF_MAX_BLOCK_BYTES);
        reader.prefetch_compressed(
            chunk_beg_off,
            chunk_end_off.saturating_sub(chunk_beg_off).min(BAM_CHUNK_PREFETCH_CAP_BYTES),
        )?;
        while reader.virtual_offset() < chunk.cnk_end {
            let mut size_buf = [0u8; 4];
            match reader.read_exact(&mut size_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let block_size = LittleEndian::read_i32(&size_buf);
            if block_size <= 0 {
                break;
            }
            let block_len = block_size as usize;
            record_buf.resize(block_len, 0);
            reader.read_exact(&mut record_buf)?;

            if block_len < 32 {
                continue;
            }
            let rec_ref_id = LittleEndian::read_i32(&record_buf[0..4]);
            let rec_pos_i32 = LittleEndian::read_i32(&record_buf[4..8]);
            if rec_ref_id < 0 || (rec_ref_id as usize) != ref_id || rec_pos_i32 < 0 {
                if rec_ref_id >= 0 && (rec_ref_id as usize) > ref_id {
                    break 'chunk_loop;
                }
                continue;
            }
            let rec_pos = rec_pos_i32 as u64;
            // Since BAM records and chunks are coordinate-sorted, once rec_pos >= end we can stop
            // all chunks!
            if rec_pos >= end {
                break 'chunk_loop;
            }

            let bin_mq_nl = LittleEndian::read_u32(&record_buf[8..12]);
            let l_read_name = (bin_mq_nl & 0xFF) as usize;
            let mapq = ((bin_mq_nl >> 8) & 0xFF) as u8;

            let flag_nc = LittleEndian::read_u32(&record_buf[12..16]);
            let n_cigar_op = (flag_nc & 0xFFFF) as usize;
            let flag = ((flag_nc >> 16) & 0xFFFF) as u16;

            // Skip unmapped (0x4), secondary (0x100), or QC-fail (0x200) reads.
            if (flag & 0x4) != 0 || (flag & 0x100) != 0 || (flag & 0x200) != 0 {
                continue;
            }

            let l_seq = LittleEndian::read_i32(&record_buf[16..20]).max(0) as usize;
            let next_ref_id = LittleEndian::read_i32(&record_buf[20..24]);
            let next_pos_i32 = LittleEndian::read_i32(&record_buf[24..28]);
            let tlen = LittleEndian::read_i32(&record_buf[28..32]);

            let name_start = 32usize;
            let cigar_start = name_start + l_read_name;
            let seq_start = cigar_start + n_cigar_op * 4;
            let seq_byte_len = (l_seq + 1) / 2;
            let qual_start = seq_start + seq_byte_len;
            let aux_start = qual_start + l_seq;
            if aux_start > block_len {
                continue;
            }

            // Walk CIGAR first to find end_pos and check overlap with [start, end).
            let cigar_bytes = &record_buf[cigar_start..seq_start];
            let mut ref_cursor = rec_pos;
            for i in 0..n_cigar_op {
                let op_word = LittleEndian::read_u32(&cigar_bytes[i * 4..i * 4 + 4]);
                let op_len = (op_word >> 4) as u64;
                let op_code = op_word & 0xF;
                if matches!(op_code, 0 | 2 | 3 | 7 | 8) {
                    ref_cursor += op_len;
                }
            }
            let rec_end_pos = ref_cursor.max(rec_pos + 1);
            if rec_end_pos <= start {
                continue;
            }

            total_reads_in_region += 1;
            let cur_vo = reader.virtual_offset();
            let rec_slot = (rec_pos >> slot_shift) as usize;
            if cur_slot != Some(rec_slot) {
                cur_slot = Some(rec_slot);
                slot_start_block_off = cur_vo >> 16;
                slot_reads_scanned = 0;
                slot_pileup_kept = 0;
                slot_saturated_skips = 0;
            }
            slot_reads_scanned += 1;

            let win_start = rec_pos.max(start);
            let win_end = rec_end_pos.min(end);
            let start_idx = (win_start - start) as usize;
            let mid_pos = win_start + (win_end.saturating_sub(win_start)) / 2;
            let mid_idx = (mid_pos - start) as usize;
            let end_pos_check = win_end.saturating_sub(1).max(win_start);
            let end_idx = (end_pos_check - start) as usize;

            let name_raw = &record_buf[name_start..cigar_start];
            let name_clean = name_raw.strip_suffix(&[0]).unwrap_or(name_raw);
            let name_hash = fnv1a_hash64(name_clean);
            let is_paired = (flag & 0x1) != 0;
            let is_duplicate = (flag & 0x400) != 0;

            let start_pileup = pileup_depth.get(start_idx).copied().unwrap_or(0);
            let mid_pileup = pileup_depth.get(mid_idx).copied().unwrap_or(0);
            let end_pileup = pileup_depth.get(end_idx).copied().unwrap_or(0);
            let keep_for_pileup =
                if reads.len() >= max_collected_reads || slot_pileup_kept >= per_slot_pileup_cap {
                    false
                } else if is_paired && accepted_templates.contains(&name_hash) {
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
            if keep_for_pileup {
                slot_pileup_kept += 1;
            }

            let start_cov_depth = coverage.get(start_idx).map(|b| b.depth).unwrap_or(0);
            let mid_cov_depth = coverage.get(mid_idx).map(|b| b.depth).unwrap_or(0);
            let end_cov_depth = coverage.get(end_idx).map(|b| b.depth).unwrap_or(0);
            let skip_cov = is_duplicate
                || (start_cov_depth >= coverage_cap
                    && mid_cov_depth >= coverage_cap
                    && end_cov_depth >= coverage_cap);
            if !keep_for_pileup && skip_cov {
                slot_saturated_skips += 1;
            } else {
                slot_saturated_skips = 0;
            }
            let slot_bytes_scanned = (cur_vo >> 16).saturating_sub(slot_start_block_off);
            if slot_saturated_skips >= 512
                || (slot_bytes_scanned >= 2 * 1024 * 1024 && slot_reads_scanned >= 400)
            {
                sampled_by_slot_skip = true;
                if rec_slot >= end_slot {
                    break 'chunk_loop;
                }
                if let Some(jump_vo) =
                    bai.next_slot_start_vo(ref_id, rec_slot + 1, end_slot, cur_vo, end)
                {
                    cur_slot = None;
                    if jump_vo < chunk.cnk_end {
                        reader.seek_virtual(jump_vo)?;
                        continue;
                    }
                    min_resume_vo = jump_vo;
                    break;
                } else {
                    break 'chunk_loop;
                }
            }
            if total_reads_in_region >= scan_cap {
                break 'chunk_loop;
            }
            if !keep_for_pileup && skip_cov {
                continue;
            }

            decode_bam_seq_into(&record_buf[seq_start..qual_start], l_seq, &mut seq_bases);
            let qual_bytes = &record_buf[qual_start..aux_start];
            let has_valid_quals = !qual_bytes.is_empty() && qual_bytes.first() != Some(&0xFF);
            let win_len = win_end.saturating_sub(win_start) as usize;
            let mut win_quals =
                if keep_for_pileup && include_per_base_seq && has_valid_quals && win_len > 0 {
                    Some(vec![0xFFu8; win_len])
                } else {
                    None
                };
            let is_reverse = (flag & 0x10) != 0;
            let aux = parse_aux_tags_filtered(&record_buf[aux_start..block_len], keep_for_pileup);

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

            for i in 0..n_cigar_op {
                let op_word = LittleEndian::read_u32(&cigar_bytes[i * 4..i * 4 + 4]);
                let op_len = (op_word >> 4) as usize;
                let op_code = op_word & 0xF;
                if keep_for_pileup {
                    let op_char = match op_code {
                        0 => 'M',
                        1 => 'I',
                        2 => 'D',
                        3 => 'N',
                        4 => 'S',
                        5 => 'H',
                        6 => 'P',
                        7 => '=',
                        8 => 'X',
                        _ => '?',
                    };
                    if n_cigar_op <= 10 || i < 4 || i + 2 >= n_cigar_op {
                        cigar_summary.push_str(&format!("{op_len}{op_char}"));
                    } else if i == 4 {
                        cigar_summary.push_str("..");
                    }
                }

                match op_code {
                    0 | 7 | 8 => {
                        // Alignment match/mismatch (consumes both query and reference)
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
                            let qual_b = qual_bytes.get(q_pos).copied().unwrap_or(0);

                            if r_pos >= start && r_pos < end {
                                if let Some(ref mut wq) = win_quals {
                                    if let Some(slot) = wq.get_mut((r_pos - win_start) as usize) {
                                        *slot = qual_b.min(93);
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
                                if keep_for_pileup && op_code != 7 {
                                    if let Some(&ref_b) = ref_bytes.get(bin_idx) {
                                        if read_b != ref_b && read_b != b'N' && ref_b != b'N' {
                                            mismatches.push(ReadMismatch {
                                                pos: r_pos,
                                                read_base: read_b as char,
                                                ref_base: ref_b as char,
                                                qual: qual_b,
                                            });
                                        }
                                    } else if ref_bytes.is_empty() && read_b != b'N' {
                                        mismatches.push(ReadMismatch {
                                            pos: r_pos,
                                            read_base: read_b as char,
                                            ref_base: if op_code == 8 { '?' } else { 'N' },
                                            qual: qual_b,
                                        });
                                    }
                                }
                            }
                        }
                        cur_ref = span_end;
                        cur_seq += op_len;
                    }
                    1 => {
                        // Insertion to the reference (consumes query only)
                        if keep_for_pileup {
                            let end_q = (cur_seq + op_len).min(seq_bases.len());
                            let ins_seq = if cur_seq < end_q {
                                String::from_utf8_lossy(&seq_bases[cur_seq..end_q]).to_string()
                            } else {
                                String::new()
                            };
                            let ins_mean_qual = if has_valid_quals
                                && cur_seq < end_q
                                && end_q <= qual_bytes.len()
                            {
                                let slice = &qual_bytes[cur_seq..end_q];
                                let sum: u64 = slice.iter().map(|&q| q.min(93) as u64).sum();
                                Some(
                                    ((sum + (slice.len() as u64 / 2)) / slice.len() as u64).min(93)
                                        as u8,
                                )
                            } else {
                                None
                            };
                            insertions.push(ReadInsertion {
                                pos: cur_ref,
                                length: op_len as u32,
                                bases: if ins_seq.len() <= 256 {
                                    ins_seq
                                } else {
                                    format!("{}...", &ins_seq[..256])
                                },
                                mean_qual: ins_mean_qual,
                            });
                        }
                        cur_seq += op_len;
                    }
                    2 => {
                        // Deletion (D) from the reference (consumes reference only)
                        let del_start = cur_ref;
                        let del_end = cur_ref + op_len as u64;
                        if keep_for_pileup {
                            let del_bases =
                                if !ref_bytes.is_empty() && del_end > start && del_start < end {
                                    let rel_start = del_start.saturating_sub(start) as usize;
                                    let rel_end = (del_end.saturating_sub(start) as usize)
                                        .min(ref_bytes.len());
                                    if rel_start < rel_end && rel_end <= ref_bytes.len() {
                                        let s =
                                            String::from_utf8_lossy(&ref_bytes[rel_start..rel_end]);
                                        if s.len() <= 256 {
                                            s.into_owned()
                                        } else {
                                            format!("{}...", &s[..256])
                                        }
                                    } else {
                                        String::new()
                                    }
                                } else {
                                    String::new()
                                };
                            deletions.push(ReadDeletion {
                                start: del_start,
                                end: del_end,
                                length: op_len as u32,
                                bases: del_bases,
                            });
                        }
                        if !is_duplicate && del_end > start && del_start < end {
                            let ov_start = del_start.max(start);
                            let ov_end = del_end.min(end);
                            for r_pos in ov_start..ov_end {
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
                    3 => {
                        // Skipped region (N) from the reference (RNA-seq splice junction)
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
                    4 => {
                        // Soft clip (consumes query only)
                        if keep_for_pileup {
                            let end_q = (cur_seq + op_len).min(seq_bases.len());
                            let clip_seq = if cur_seq < end_q {
                                let s = String::from_utf8_lossy(&seq_bases[cur_seq..end_q]);
                                if s.len() <= 256 {
                                    s.into_owned()
                                } else {
                                    format!("{}...", &s[..256])
                                }
                            } else {
                                String::new()
                            };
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
                    _ => {
                        // Hard clip (H) or Padding (P) consume neither seq nor ref
                    }
                }
            }

            let base_mods = if let Some(ref mm_str) = aux.mm_tag {
                let mod_start = start.max(rec_pos);
                let mod_end = end.saturating_add(1).min(rec_end_pos.saturating_add(1));
                let mods = decode_base_modifications(
                    &seq_bases,
                    is_reverse,
                    &spans,
                    mod_start,
                    mod_end,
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

            // Coalesce reference-contiguous spans (`prev.end == next.start`, e.g. across `I`
            // insertions) after `decode_base_modifications` has finished using `read_start`.
            coalesce_reference_spans(&mut spans);

            // Collect reads passing the per-position depth cap across the entire window; if total
            // reads across `[start, end)` exceed `max_reads`, `spatially_downsample_reads`
            // downsamples uniformly across `[start, end)` using a deterministic hash of `read_name`
            // so coverage stays uniform across the entire viewport and paired mates are retained
            // together.
            let read_name = String::from_utf8_lossy(&record_buf[name_start..cigar_start])
                .trim_end_matches('\0')
                .to_string();

            let mean_base_qual = if qual_bytes.is_empty() || qual_bytes.first() == Some(&0xFF) {
                0u8
            } else {
                let sum: u64 = qual_bytes.iter().map(|&q| q.min(93) as u64).sum();
                (sum / qual_bytes.len() as u64).min(93) as u8
            };

            let (aligned_bases, aligned_quals) = (None, win_quals);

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
                mate_pos: if (flag & 0x8) == 0 && next_ref_id >= 0 && next_pos_i32 >= 0 {
                    Some(next_pos_i32 as u64)
                } else {
                    None
                },
                mate_ref_id: if (flag & 0x8) == 0
                    && next_ref_id >= 0
                    && (next_ref_id as usize) != ref_id
                {
                    Some(next_ref_id as usize)
                } else {
                    None
                },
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
                read_len: l_seq as u32,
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
        sampled: sampled_by_slot_skip || total_reads_in_region > reads.len(),
        reads,
        coverage,
        approx_coverage: Vec::new(),
        splice_junctions,
        total_reads_in_region,
        max_row,
        reads_skipped_zoom: false,
    })
}

pub(crate) fn fnv1a_hash64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Downsamples `reads` to at most `max_reads` while preserving spatial uniformity across `[start,
/// end)` and keeping paired-end mates (and split/supplementary segments) together as atomic
/// template units anchored to fixed chromosome-coordinate tiles.
pub fn spatially_downsample_reads(
    reads: Vec<BamReadRecord>,
    start: u64,
    end: u64,
    max_reads: usize,
) -> Vec<BamReadRecord> {
    let total = reads.len();
    if total <= max_reads {
        return reads;
    }

    // Group reads by `read_name` into template bundles so paired-end mates (`R1` + `R2`) and
    // supplementary segments are never split apart during downsampling.
    let mut bundle_indices: HashMap<String, usize> = HashMap::with_capacity(total);
    let mut bundles: Vec<Vec<BamReadRecord>> = Vec::with_capacity(total);
    for r in reads {
        if let Some(&idx) = bundle_indices.get(&r.read_name) {
            bundles[idx].push(r);
        } else {
            let idx = bundles.len();
            bundle_indices.insert(r.read_name.clone(), idx);
            bundles.push(vec![r]);
        }
    }

    let span = (end.saturating_sub(start)).max(1);
    let tile_bp = ((span / 32).next_power_of_two()).max(64);
    let mut tiles: BTreeMap<u64, (usize, Vec<(u64, u64, Vec<BamReadRecord>)>)> = BTreeMap::new();

    for mut bundle in bundles {
        bundle.sort_by_key(|r| (r.pos, r.flag));
        let h = fnv1a_hash64(bundle[0].read_name.as_bytes());
        let anchor_pos = bundle
            .iter()
            .map(|r| {
                if r.mate_ref_id.is_none() && r.mate_contig.is_none() {
                    r.pos.min(r.mate_pos.unwrap_or(r.pos))
                } else {
                    r.pos
                }
            })
            .min()
            .unwrap_or(start);
        let tile_id = anchor_pos / tile_bp;
        let entry = tiles.entry(tile_id).or_insert_with(|| (0, Vec::new()));
        entry.0 += bundle.len();
        entry.1.push((h, anchor_pos, bundle));
    }

    let mut out = Vec::with_capacity(max_reads);
    for (_, (tile_read_count, mut tile_bundles)) in tiles {
        if tile_bundles.is_empty() {
            continue;
        }
        let quota_reads = (((tile_read_count * max_reads) + total - 1) / total).max(1);
        tile_bundles.sort_by_key(|(h, anchor_pos, bundle)| {
            (bundle.iter().all(|r| r.is_duplicate), *h, *anchor_pos)
        });
        let mut taken_in_tile = 0usize;
        for (_, _, bundle) in tile_bundles {
            if taken_in_tile >= quota_reads || out.len() >= max_reads {
                break;
            }
            taken_in_tile += bundle.len();
            for r in bundle {
                if out.len() < max_reads {
                    out.push(r);
                }
            }
        }
    }
    out.sort_by_key(|r| (r.pos, r.end_pos));
    out
}
