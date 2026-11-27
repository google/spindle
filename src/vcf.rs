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

//! Tabix (`.tbi`) + BGZF-compressed VCF (`.vcf.gz`) random-access variant reader, plus an
//! in-memory binary-search fallback (`VcfInMemoryIndex`) for unindexed `.vcf` and `.vcf.gz` files.

use crate::bam::{BaiChunk, BaiIndex, BaiRefIndex};
use crate::bgzf::BgzfReader;
use crate::gcs_io::{normalize_gcs_path, read_entire_file, IoStats};
use byteorder::{LittleEndian, ReadBytesExt};
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Cursor, Read};

/// Maximum file size on disk (48 MiB) for loading an unindexed `.vcf` or `.vcf.gz` file into
/// memory (`VcfInMemoryIndex`) when no companion `.tbi` Tabix index is present.
pub const MAX_IN_MEMORY_VCF_BYTES: u64 = 48 * 1024 * 1024;

/// Maximum compressed file size on disk (8 MiB) for eagerly loading a `.vcf.gz` file into memory
/// (`VcfInMemoryIndex`) even when a `.tbi` index exists, enabling instantaneous whole-chromosome
/// variant call density histograms without additional network I/O.
pub const MAX_EAGER_IN_MEMORY_TABIX_VCF_BYTES: u64 = 8 * 1024 * 1024;

const TBI_METADATA_PSEUDO_BIN: u32 = 37450;

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_false_bool(v: &bool) -> bool {
    !*v
}

/// Binned VCF variant call count over 0-based `[start, end)` for zoomed-out density histograms.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VcfCallBin {
    /// 0-based inclusive start coordinate of the bin.
    pub start: u64,
    /// 0-based exclusive end coordinate of the bin.
    pub end: u64,
    /// Number of variant calls in this bin.
    pub count: u32,
    /// Number of SNV/MNV calls in this bin (exact mode).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub snv_count: u32,
    /// Number of insertion calls in this bin (exact mode).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub ins_count: u32,
    /// Number of deletion calls in this bin (exact mode).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub del_count: u32,
    /// True when `count` is estimated from `.tbi` index virtual-offset deltas rather than exact
    /// variant record counting.
    #[serde(default, skip_serializing_if = "is_false_bool")]
    pub is_approx: bool,
}

/// Parsed BCF v2.2 (`BCF\x02\x02` / `BCF\x02\x01`) header dictionary mapping numeric `IDX` IDs
/// to contig names and shared `FILTER`/`INFO`/`FORMAT` tag identifiers.
#[derive(Debug, Clone, Default)]
pub struct BcfDictionary {
    pub contigs: Vec<String>,
    pub strings: Vec<String>,
    next_contig_idx: usize,
    next_string_idx: usize,
}

impl BcfDictionary {
    pub fn new() -> Self {
        Self {
            contigs: Vec::new(),
            strings: vec!["PASS".to_string()],
            next_contig_idx: 0,
            next_string_idx: 1,
        }
    }

    pub fn register_contig(&mut self, id: &str, explicit_idx: Option<usize>) {
        if id.is_empty() {
            return;
        }
        if let Some(idx) = explicit_idx {
            if idx >= self.contigs.len() {
                self.contigs.resize(idx + 1, String::new());
            }
            self.contigs[idx] = id.to_string();
            if idx >= self.next_contig_idx {
                self.next_contig_idx = idx + 1;
            }
        } else {
            while self.next_contig_idx < self.contigs.len()
                && !self.contigs[self.next_contig_idx].is_empty()
            {
                self.next_contig_idx += 1;
            }
            if self.next_contig_idx >= self.contigs.len() {
                self.contigs.push(id.to_string());
            } else {
                self.contigs[self.next_contig_idx] = id.to_string();
            }
            self.next_contig_idx += 1;
        }
    }

    pub fn register_string(&mut self, id: &str, explicit_idx: Option<usize>) {
        if id.is_empty() {
            return;
        }
        if let Some(idx) = explicit_idx {
            if idx >= self.strings.len() {
                self.strings.resize(idx + 1, String::new());
            }
            self.strings[idx] = id.to_string();
            if idx >= self.next_string_idx {
                self.next_string_idx = idx + 1;
            }
        } else if id == "PASS" && self.strings.first().map(String::as_str) == Some("PASS") {
            // Implicitly present at index 0 per BCF v2.2 §6.2.1.
        } else {
            while self.next_string_idx < self.strings.len()
                && !self.strings[self.next_string_idx].is_empty()
            {
                self.next_string_idx += 1;
            }
            if self.next_string_idx >= self.strings.len() {
                self.strings.push(id.to_string());
            } else {
                self.strings[self.next_string_idx] = id.to_string();
            }
            self.next_string_idx += 1;
        }
    }
}

/// Parsed Tabix (`.tbi`) or CSI (`.csi`) index for a BGZF-compressed `.vcf.gz` or `.bcf` file.
#[derive(Debug, Clone, Default)]
pub struct TbiIndex {
    pub names: Vec<String>,
    pub bai_like: BaiIndex,
    /// Total `.vcf.gz` or `.bcf` file size in bytes (if known).
    pub vcf_file_size: u64,
    /// Calibrated compressed BGZF bytes per variant record from initial records.
    pub calibrated_bytes_per_variant: f64,
    /// Present when the indexed stream is binary BCF v2.2 (`BCF\x02\x02` or `BCF\x02\x01`).
    pub bcf_dict: Option<BcfDictionary>,
}

impl TbiIndex {
    /// Parses uncompressed `.tbi` (`TBI\1`) or `.csi` (`CSI\1`) bytes.
    pub fn parse_uncompressed(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() >= 4 && &bytes[0..4] == b"CSI\x01" {
            let (mut bai_like, aux) = BaiIndex::parse_csi_uncompressed(bytes)?;
            bai_like.calibrated_avg_read_bp = 150.0;
            bai_like.calibrated_bytes_per_bp = 0.75;
            let mut names = Vec::new();
            // In Tabix-generated CSI files (`tabix --csi`), `aux` starts with the 7 `i32` Tabix
            // header fields (`format, col_seq, col_beg, col_end, meta, skip, l_nm` = 28 bytes)
            // followed by `l_nm` bytes of NUL-terminated contig names. In `bcftools index`
            // `.bcf.csi` files, `l_aux` is 0 and `names` is populated from the BCF header's
            // `##contig=<ID=...,IDX=...>` dictionary during `read_vcf_header_meta_and_calibrate`.
            if aux.len() >= 28 {
                let mut aux_cur = Cursor::new(&aux[24..28]);
                let l_nm = aux_cur.read_i32::<LittleEndian>().unwrap_or(0).max(0) as usize;
                let name_end = (28 + l_nm).min(aux.len());
                if name_end > 28 {
                    names = aux[28..name_end]
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s).to_string())
                        .collect();
                }
            }
            return Ok(Self {
                names,
                bai_like,
                vcf_file_size: 0,
                calibrated_bytes_per_variant: 42.0,
                bcf_dict: None,
            });
        }

        let mut cur = Cursor::new(bytes);
        let mut magic = [0u8; 4];
        cur.read_exact(&mut magic)?;
        if &magic != b"TBI\x01" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid TBI/CSI magic header (expected TBI\\1 or CSI\\1)",
            ));
        }
        let n_ref = cur.read_i32::<LittleEndian>()?.max(0) as usize;
        let _format = cur.read_i32::<LittleEndian>()?;
        let _col_seq = cur.read_i32::<LittleEndian>()?;
        let _col_beg = cur.read_i32::<LittleEndian>()?;
        let _col_end = cur.read_i32::<LittleEndian>()?;
        let _meta = cur.read_i32::<LittleEndian>()?;
        let _skip = cur.read_i32::<LittleEndian>()?;
        let l_nm = cur.read_i32::<LittleEndian>()?.max(0) as usize;

        let mut name_buf = vec![0u8; l_nm];
        if l_nm > 0 {
            cur.read_exact(&mut name_buf)?;
        }
        let names: Vec<String> = name_buf
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect();

        let mut refs = Vec::with_capacity(n_ref);
        for _ in 0..n_ref {
            let n_bin = cur.read_i32::<LittleEndian>()?.max(0) as usize;
            let mut bins = Vec::with_capacity(n_bin);
            for _ in 0..n_bin {
                let bin = cur.read_u32::<LittleEndian>()?;
                let n_chunk = cur.read_i32::<LittleEndian>()?.max(0) as usize;
                let mut chunks = Vec::with_capacity(n_chunk);
                for _ in 0..n_chunk {
                    let cnk_beg = cur.read_u64::<LittleEndian>()?;
                    let cnk_end = cur.read_u64::<LittleEndian>()?;
                    chunks.push(BaiChunk { cnk_beg, cnk_end });
                }
                if bin != TBI_METADATA_PSEUDO_BIN {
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
                meta_beg_vo: 0,
                meta_end_vo: 0,
                n_mapped: 0,
                n_unmapped: 0,
            });
        }

        Ok(Self {
            names,
            bai_like: BaiIndex {
                refs,
                bam_file_size: 0,
                calibrated_avg_read_bp: 150.0,
                calibrated_bytes_per_bp: 0.75,
            },
            vcf_file_size: 0,
            calibrated_bytes_per_variant: 42.0,
            bcf_dict: None,
        })
    }

    /// Parses a `.tbi` or `.csi` byte buffer (automatically decompressing BGZF/gzip if needed).
    pub fn parse_bytes(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
            let mut dec = MultiGzDecoder::new(bytes);
            let mut uncompressed = Vec::new();
            dec.read_to_end(&mut uncompressed)?;
            Self::parse_uncompressed(&uncompressed)
        } else {
            Self::parse_uncompressed(bytes)
        }
    }

    /// Loads `<vcf_uri>.tbi` or `<vcf_uri>.csi` (also trying `<stem>.tbi` and `<stem>.csi` when
    /// `<vcf_uri>` ends in `.gz` or `.bgz`) from cloud storage or local disk.
    /// Loads `<vcf_uri>.tbi` or `<vcf_uri>.csi` (also trying `<stem>.tbi` and `<stem>.csi` when
    /// `<vcf_uri>` ends in `.gz`, `.bgz`, or `.bcf`) from cloud storage or local disk.
    pub fn load_for_vcf(vcf_uri: &str) -> io::Result<(Self, IoStats)> {
        let trimmed = vcf_uri.trim();
        let lower = trimmed.to_ascii_lowercase();
        let prefer_csi =
            lower.ends_with(".bcf") || lower.ends_with(".bcf.gz") || lower.ends_with(".bcf.bgz");
        let (first_idx, second_idx) = if prefer_csi {
            (format!("{trimmed}.csi"), format!("{trimmed}.tbi"))
        } else {
            (format!("{trimmed}.tbi"), format!("{trimmed}.csi"))
        };
        match read_entire_file(&first_idx) {
            Ok((bytes, stats)) => Ok((Self::parse_bytes(&bytes)?, stats)),
            Err(primary_err) => {
                if let Ok((bytes, stats)) = read_entire_file(&second_idx) {
                    return Ok((Self::parse_bytes(&bytes)?, stats));
                }
                if let Some(stem) = trimmed
                    .strip_suffix(".gz")
                    .or_else(|| trimmed.strip_suffix(".bgz"))
                    .or_else(|| trimmed.strip_suffix(".bcf"))
                {
                    let (alt_first, alt_second) = if prefer_csi {
                        (format!("{stem}.csi"), format!("{stem}.tbi"))
                    } else {
                        (format!("{stem}.tbi"), format!("{stem}.csi"))
                    };
                    if let Ok((bytes, stats)) = read_entire_file(&alt_first) {
                        return Ok((Self::parse_bytes(&bytes)?, stats));
                    }
                    if let Ok((bytes, stats)) = read_entire_file(&alt_second) {
                        return Ok((Self::parse_bytes(&bytes)?, stats));
                    }
                }
                Err(primary_err)
            }
        }
    }

    /// Finds the reference index ID for `contig` (matching `chr20` <-> `20` aliases, Roman
    /// numerals `chrI` <-> `I`, and RefSeq chromosome accessions).
    pub fn find_contig_id(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        if let Some(idx) = self.names.iter().position(|n| n == q) {
            return Some(idx);
        }
        let alt = if let Some(stripped) = q.strip_prefix("chr") {
            stripped.to_string()
        } else {
            format!("chr{q}")
        };
        if let Some(idx) = self.names.iter().position(|n| n == &alt) {
            return Some(idx);
        }
        let target_key = crate::bigwig::canonical_chrom_key(q);
        self.names.iter().position(|n| crate::bigwig::canonical_chrom_key(n) == target_key)
    }

    /// Estimates variant call counts across `num_bins` over 0-based `[start, end)` directly from
    /// `.tbi` linear-index and bin virtual-offset deltas with zero network I/O.
    pub fn estimate_region_bins(
        &self,
        contig: &str,
        contig_length: u64,
        start: u64,
        end: u64,
        num_bins: usize,
    ) -> Vec<VcfCallBin> {
        let num_bins = num_bins.max(1);
        let span = end.saturating_sub(start).max(1);
        let mut out = Vec::with_capacity(num_bins);
        for i in 0..num_bins {
            let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
            let b_end = start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64;
            out.push(VcfCallBin {
                start: b_start,
                end: b_end.max(b_start + 1),
                count: 0,
                snv_count: 0,
                ins_count: 0,
                del_count: 0,
                is_approx: true,
            });
        }
        let Some(ref_id) = self.find_contig_id(contig) else {
            return out;
        };
        let Some(ref_idx) = self.bai_like.refs.get(ref_id) else {
            return out;
        };

        // Determine the end virtual offset for this reference contig.
        let mut max_contig_vo = ref_idx.intervals.iter().copied().max().unwrap_or(0);
        for (_, chunks) in &ref_idx.bins {
            for c in chunks {
                if c.cnk_end > max_contig_vo {
                    max_contig_vo = c.cnk_end;
                }
            }
        }
        let mut next_contig_min_vo = u64::MAX;
        for next_ref in self.bai_like.refs.iter().skip(ref_id + 1) {
            for &vo in &next_ref.intervals {
                if vo > 0 && vo < next_contig_min_vo {
                    next_contig_min_vo = vo;
                }
            }
            for (_, chunks) in &next_ref.bins {
                for c in chunks {
                    if c.cnk_beg > 0 && c.cnk_beg < next_contig_min_vo {
                        next_contig_min_vo = c.cnk_beg;
                    }
                }
            }
            if next_contig_min_vo < u64::MAX {
                break;
            }
        }
        let file_end_vo =
            if self.vcf_file_size > 0 { self.vcf_file_size << 16 } else { max_contig_vo };
        let end_vo_bound = if next_contig_min_vo < u64::MAX {
            next_contig_min_vo.max(max_contig_vo)
        } else {
            file_end_vo.max(max_contig_vo)
        };

        let n_intv = ref_idx.intervals.len();
        let max_covered_bp = (n_intv as u64) * 16_384;
        let effective_len = contig_length.max(max_covered_bp).max(end).max(1);
        let num_16k = ((effective_len + 16_383) / 16_384) as usize;
        if num_16k == 0 {
            return out;
        }

        // Collect non-zero anchor points in the 16 kb linear index.
        let mut raw_vo = vec![0u64; num_16k + 1];
        for i in 0..n_intv.min(num_16k) {
            raw_vo[i] = ref_idx.intervals[i];
        }
        let depth = if ref_idx.depth == 0 { 5 } else { ref_idx.depth.clamp(1, 10) };
        let min_shift = if ref_idx.min_shift == 0 { 14 } else { ref_idx.min_shift.clamp(10, 30) };
        let leaf_first = ((1u32 << (3 * depth)) - 1) / 7;
        let leaf_end = ((1u32 << (3 * (depth + 1))) - 1) / 7;
        // Also seed from leaf bins in case intervals is sparse.
        for &(bin_id, ref chunks) in &ref_idx.bins {
            if (leaf_first..leaf_end).contains(&bin_id) {
                let bp_start = ((bin_id - leaf_first) as u64) << min_shift;
                let idx_16k = (bp_start >> 14) as usize;
                if idx_16k < num_16k {
                    if let Some(first_c) = chunks.first() {
                        if raw_vo[idx_16k] == 0 || first_c.cnk_beg < raw_vo[idx_16k] {
                            raw_vo[idx_16k] = first_c.cnk_beg;
                        }
                    }
                }
            }
        }
        raw_vo[num_16k] = end_vo_bound;

        // Enforce monotonicity on known non-zero anchors and distribute byte deltas across
        // 16 kb windows that actually contain chunks (supporting both TBI depth=5 and CSI depth=6).
        let mut has_data_16k = vec![false; num_16k];
        for &(bin_id, ref chunks) in &ref_idx.bins {
            if chunks.is_empty() {
                continue;
            }
            let mut matched_level = None;
            for d in 0..=depth {
                let d_first = ((1u32 << (3 * d)) - 1) / 7;
                let d_end = ((1u32 << (3 * (d + 1))) - 1) / 7;
                if (d_first..d_end).contains(&bin_id) {
                    let k = (bin_id - d_first) as u64;
                    let level_shift = min_shift + 3 * (depth - d);
                    let bp_s = k.checked_shl(level_shift as u32).unwrap_or(u64::MAX);
                    let bp_e = (k + 1).checked_shl(level_shift as u32).unwrap_or(u64::MAX);
                    matched_level = Some(((bp_s >> 14) as usize, ((bp_e + 16_383) >> 14) as usize));
                    break;
                }
            }
            let (b_start_16k, b_end_16k) = matched_level.unwrap_or((0, num_16k));
            for k in b_start_16k.min(num_16k)..b_end_16k.min(num_16k) {
                has_data_16k[k] = true;
            }
        }

        let vo_to_f64 = |vo: u64| -> f64 {
            let block = (vo >> 16) as f64;
            let uoff = (vo & 0xFFFF) as f64;
            block + (uoff / 65536.0) * 18_000.0
        };

        let bytes_per_var = self.calibrated_bytes_per_variant.clamp(8.0, 500.0);
        let mut win_est_variants = vec![0.0f64; num_16k];

        // Find anchor indices where raw_vo[i] > 0.
        let mut anchors: Vec<(usize, u64)> = Vec::new();
        let mut last_vo = 0u64;
        for (idx, &vo) in raw_vo.iter().enumerate() {
            if vo > 0 {
                let clamped = vo.max(last_vo);
                anchors.push((idx, clamped));
                last_vo = clamped;
            }
        }

        for pair in anchors.windows(2) {
            let (i0, vo0) = pair[0];
            let (i1, vo1) = pair[1];
            if i1 <= i0 || vo1 <= vo0 {
                continue;
            }
            let delta_bytes = (vo_to_f64(vo1) - vo_to_f64(vo0)).max(0.0);
            let est_vars = delta_bytes / bytes_per_var;
            let active_cnt = (i0..i1).filter(|&k| has_data_16k[k]).count();
            if active_cnt > 0 {
                let per_win = est_vars / (active_cnt as f64);
                for k in i0..i1 {
                    if has_data_16k[k] {
                        win_est_variants[k] = per_win;
                    }
                }
            } else {
                let per_win = est_vars / ((i1 - i0) as f64);
                for k in i0..i1 {
                    win_est_variants[k] = per_win;
                }
            }
        }

        for bin in &mut out {
            let b_start = bin.start;
            let b_end = bin.end.max(b_start + 1);
            let w0 = (b_start / 16_384) as usize;
            let w1 = ((b_end.saturating_sub(1)) / 16_384) as usize;
            let mut sum_vars = 0.0f64;
            for w in w0..=w1.min(num_16k.saturating_sub(1)) {
                let w_start = (w as u64) * 16_384;
                let w_end = ((w + 1) as u64) * 16_384;
                let overlap = b_end.min(w_end).saturating_sub(b_start.max(w_start));
                if overlap > 0 {
                    sum_vars += win_est_variants[w] * (overlap as f64 / 16_384.0);
                }
            }
            bin.count = sum_vars.round().max(0.0) as u32;
        }

        out
    }
}

/// Parsed `##INFO=<ID=...,Number=...,Type=...,Description="...">` metadata from a VCF header
/// (or inferred from observed variant `INFO` keys).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VcfInfoFieldMeta {
    /// INFO tag identifier (e.g. `"type"`, `"AF"`, `"DP"`, `"SOMATIC"`).
    pub id: String,
    /// Cardinality (`"1"`, `"A"`, `"R"`, `"G"`, `"."`, `"0"`).
    pub number: String,
    /// Value type (`"Integer"`, `"Float"`, `"Flag"`, `"Character"`, `"String"`).
    pub field_type: String,
    /// Human-readable description from the `##INFO` header line.
    pub description: String,
    /// Up to 16 distinct categorical values observed in variant records (for low-cardinality
    /// `String`/`Character` fields such as `type=ref|germline|somatic`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_values: Vec<String>,
}

/// Parsed VCF header metadata (`##INFO`, `##FORMAT`, `##FILTER`, `##contig`, `##reference`,
/// `#CHROM` sample names, and whether numeric `QUAL` values are present).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VcfHeaderMeta {
    pub sample_name: Option<String>,
    pub info_schema: Vec<VcfInfoFieldMeta>,
    pub format_schema: Vec<VcfInfoFieldMeta>,
    pub filter_ids: Vec<String>,
    pub has_qual: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contig_lengths: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_hint: Option<String>,
}

fn parse_vcf_structured_header_line(
    line: &str,
    prefix: &str,
    default_type_obs: bool,
) -> Option<VcfInfoFieldMeta> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix(prefix)?.strip_suffix('>')?;
    let mut id = String::new();
    let mut number = "1".to_string();
    let mut field_type = "String".to_string();
    let mut description = String::new();

    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escape_next = false;
    let mut parts = Vec::new();
    for ch in inner.chars() {
        if escape_next {
            cur.push(ch);
            escape_next = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape_next = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == ',' && !in_quotes {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }

    for part in parts {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k_trim = k.trim();
        let v_trim = v.trim().trim_matches('"');
        match k_trim {
            "ID" => id = v_trim.to_string(),
            "Number" => number = v_trim.to_string(),
            "Type" => field_type = v_trim.to_string(),
            "Description" => description = v_trim.to_string(),
            _ => {}
        }
    }

    if id.is_empty() {
        return None;
    }
    let observed_values = if default_type_obs && id.eq_ignore_ascii_case("type") {
        vec!["somatic".to_string(), "germline".to_string(), "ref".to_string()]
    } else {
        Vec::new()
    };
    Some(VcfInfoFieldMeta { id, number, field_type, description, observed_values })
}

/// Parses a `##INFO=<ID=...,Number=...,Type=...,Description="...">` VCF header line.
pub fn parse_vcf_info_header_line(line: &str) -> Option<VcfInfoFieldMeta> {
    parse_vcf_structured_header_line(line, "##INFO=<", true)
}

/// Parses a `##FORMAT=<ID=...,Number=...,Type=...,Description="...">` VCF header line.
pub fn parse_vcf_format_header_line(line: &str) -> Option<VcfInfoFieldMeta> {
    parse_vcf_structured_header_line(line, "##FORMAT=<", false)
}

/// Parses a `##FILTER=<ID=...,Description="...">` VCF header line and returns its `ID`.
///
/// `PASS` is returned like any other ID because BCF needs it in its string dictionary; callers
/// leave it out of the list of filters shown to the user. The missing-value ID `.` is rejected.
pub fn parse_vcf_filter_header_id(line: &str) -> Option<String> {
    parse_vcf_structured_header_line(line, "##FILTER=<", false).map(|m| m.id).filter(|id| id != ".")
}

/// Parses a `##contig=<ID=...,length=...,assembly=...>` VCF header line and returns
/// `(contig_id, optional_length, optional_assembly_hint)`.
pub fn parse_vcf_contig_header_line(line: &str) -> Option<(String, Option<u64>, Option<String>)> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix("##contig=<")?.strip_suffix('>')?;
    let mut id = String::new();
    let mut length: Option<u64> = None;
    let mut assembly: Option<String> = None;

    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escape_next = false;
    let mut parts = Vec::new();
    for ch in inner.chars() {
        if escape_next {
            cur.push(ch);
            escape_next = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape_next = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == ',' && !in_quotes {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }

    for part in parts {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k_trim = k.trim();
        let v_trim = v.trim().trim_matches('"');
        if k_trim.eq_ignore_ascii_case("ID") {
            id = v_trim.to_string();
        } else if k_trim.eq_ignore_ascii_case("length") {
            length = v_trim.parse::<u64>().ok().filter(|&n| n > 0);
        } else if k_trim.eq_ignore_ascii_case("assembly") && !v_trim.is_empty() {
            assembly = Some(v_trim.to_string());
        }
    }

    if id.is_empty() {
        None
    } else {
        Some((id, length, assembly))
    }
}

fn infer_info_field_type(key: &str, val: &str) -> &'static str {
    if key.eq_ignore_ascii_case("type") {
        return "String";
    }
    if val == "true" {
        return "Flag";
    }
    let non_empty: Vec<&str> =
        val.split(',').map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").collect();
    if non_empty.is_empty() {
        return "String";
    }
    if non_empty.iter().all(|s| s.parse::<i64>().is_ok()) {
        "Integer"
    } else if non_empty.iter().all(|s| s.parse::<f64>().is_ok()) {
        "Float"
    } else {
        "String"
    }
}

/// Merges observed `INFO` key-value pairs from a parsed `VcfVariantRecord` into `schema`,
/// registering any undeclared `INFO` tags and collecting distinct values for categorical fields.
pub fn merge_observed_info_into_schema(schema: &mut Vec<VcfInfoFieldMeta>, rec: &VcfVariantRecord) {
    for (k, v) in &rec.info_fields {
        let idx = if let Some(pos) = schema.iter().position(|m| m.id == *k) {
            pos
        } else {
            let ft = infer_info_field_type(k, v).to_string();
            let is_type_field = k.eq_ignore_ascii_case("type");
            let desc = if is_type_field {
                "Variant label class (ref, germline, somatic)".to_string()
            } else {
                String::new()
            };
            let initial_obs = if is_type_field {
                vec!["somatic".to_string(), "germline".to_string(), "ref".to_string()]
            } else {
                Vec::new()
            };
            let entry = VcfInfoFieldMeta {
                id: k.clone(),
                number: if ft == "Flag" { "0".to_string() } else { "1".to_string() },
                field_type: ft,
                description: desc,
                observed_values: initial_obs,
            };
            if is_type_field {
                schema.insert(0, entry);
                0
            } else {
                schema.push(entry);
                schema.len() - 1
            }
        };

        let meta = &mut schema[idx];
        if meta.field_type == "String"
            || meta.field_type == "Character"
            || meta.id.eq_ignore_ascii_case("type")
        {
            for tok in v.split(',') {
                let t = tok.trim();
                if !t.is_empty()
                    && t != "."
                    && t.len() <= 48
                    && meta.observed_values.len() < 16
                    && !meta.observed_values.iter().any(|existing| existing == t)
                {
                    meta.observed_values.push(t.to_string());
                }
            }
        }
    }
}

fn ensure_format_field(schema: &mut Vec<VcfInfoFieldMeta>, id: &str, field_type: &str, desc: &str) {
    if !schema.iter().any(|m| m.id.eq_ignore_ascii_case(id)) {
        schema.push(VcfInfoFieldMeta {
            id: id.to_string(),
            number: "1".to_string(),
            field_type: field_type.to_string(),
            description: desc.to_string(),
            observed_values: Vec::new(),
        });
    }
}

/// Merges observed `FORMAT` key-value pairs from a parsed `VcfVariantRecord` into `schema`,
/// registering any undeclared `FORMAT` tags and collecting distinct values for categorical fields.
pub fn merge_observed_format_into_schema(
    schema: &mut Vec<VcfInfoFieldMeta>,
    rec: &VcfVariantRecord,
) {
    for (k, v) in &rec.format_fields {
        let idx = if let Some(pos) = schema.iter().position(|m| m.id.eq_ignore_ascii_case(k)) {
            pos
        } else {
            let (ft, desc) = match k.to_ascii_uppercase().as_str() {
                "GT" => ("String", "Genotype"),
                "GQ" => ("Integer", "Genotype Quality"),
                "DP" => ("Integer", "Read Depth"),
                "AD" => ("Integer", "Allelic Depths"),
                "VAF" | "AF" => ("Float", "Variant Allele Frequency"),
                "PL" => ("Integer", "Phred-scaled genotype likelihoods"),
                "FT" => ("String", "Sample genotype filter"),
                "PS" => ("Integer", "Phase set identifier"),
                "MIN_DP" => ("Integer", "Minimum read depth in GVCF block"),
                _ => {
                    let inferred = infer_info_field_type(k, v);
                    (if inferred == "Flag" { "String" } else { inferred }, "")
                }
            };
            schema.push(VcfInfoFieldMeta {
                id: k.clone(),
                number: "1".to_string(),
                field_type: ft.to_string(),
                description: desc.to_string(),
                observed_values: Vec::new(),
            });
            schema.len() - 1
        };

        let meta = &mut schema[idx];
        if meta.field_type == "String" || meta.field_type == "Character" {
            let is_gt = meta.id.eq_ignore_ascii_case("GT");
            if is_gt {
                let t = v.trim();
                if !t.is_empty()
                    && t != "."
                    && t != "./."
                    && t != ".|."
                    && t.len() <= 48
                    && meta.observed_values.len() < 16
                    && !meta.observed_values.iter().any(|existing| existing == t)
                {
                    meta.observed_values.push(t.to_string());
                }
            } else {
                for tok in v.split(',') {
                    let t = tok.trim();
                    if !t.is_empty()
                        && t != "."
                        && t.len() <= 48
                        && meta.observed_values.len() < 16
                        && !meta.observed_values.iter().any(|existing| existing == t)
                    {
                        meta.observed_values.push(t.to_string());
                    }
                }
            }
        }
    }
}

/// Merges observed `INFO`, `FORMAT`, `FILTER`, and `QUAL` properties from a parsed
/// `VcfVariantRecord` into `meta`.
pub fn merge_observed_record_into_header_meta(meta: &mut VcfHeaderMeta, rec: &VcfVariantRecord) {
    merge_observed_info_into_schema(&mut meta.info_schema, rec);
    merge_observed_format_into_schema(&mut meta.format_schema, rec);
    if !meta.has_qual && !rec.qual.is_empty() && rec.qual != "." && rec.qual.parse::<f64>().is_ok()
    {
        meta.has_qual = true;
    }
    if !rec.filter.is_empty() && rec.filter != "." {
        for f_tok in rec.filter.split(';') {
            let trimmed = f_tok.trim();
            if !trimmed.is_empty()
                && trimmed != "."
                && !trimmed.eq_ignore_ascii_case("PASS")
                && !meta.filter_ids.iter().any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                meta.filter_ids.push(trimmed.to_string());
            }
        }
    }
    if rec.genotype.is_some() {
        ensure_format_field(&mut meta.format_schema, "GT", "String", "Genotype");
    }
    if rec.gq.is_some() {
        ensure_format_field(&mut meta.format_schema, "GQ", "Integer", "Genotype Quality");
    }
    if rec.dp.is_some() && !rec.info_fields.keys().any(|k| k.eq_ignore_ascii_case("DP")) {
        ensure_format_field(&mut meta.format_schema, "DP", "Integer", "Read Depth");
    }
    if rec.ad.is_some() {
        ensure_format_field(&mut meta.format_schema, "AD", "Integer", "Allelic Depths");
    }
    if rec.vaf.is_some()
        && !rec.info_fields.keys().any(|k| {
            k.eq_ignore_ascii_case("AF")
                || k.eq_ignore_ascii_case("VAF")
                || k.eq_ignore_ascii_case("MAF")
        })
        && rec.ad.is_none()
    {
        ensure_format_field(&mut meta.format_schema, "VAF", "Float", "Variant Allele Frequency");
    }
}

/// Decoded VCF variant record for UI visualization.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcfVariantRecord {
    pub chrom: String,
    /// 0-based start coordinate (`POS - 1`).
    pub pos: u64,
    /// 0-based exclusive end coordinate (`pos + ref_allele.len()`).
    pub end_pos: u64,
    /// 1-based VCF POS coordinate.
    pub vcf_pos: u64,
    pub id: String,
    pub ref_allele: String,
    pub alt_allele: String,
    pub qual: String,
    pub filter: String,
    pub variant_type: String,
    pub genotype: Option<String>,
    pub gq: Option<String>,
    pub dp: Option<String>,
    pub ad: Option<String>,
    pub vaf: Option<f64>,
    pub info_summary: String,
    /// Full key-value map of the VCF `INFO` column (`Flag` attributes map to `"true"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub info_fields: BTreeMap<String, String>,
    /// Key-value map of the sample `FORMAT` column (`cols[8]` -> `cols[9]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub format_fields: BTreeMap<String, String>,
    /// `FORMAT` key-value maps of the 2nd and later sample columns (`cols[10..]`), kept for up to
    /// `MAX_EXTRA_VCF_SAMPLES` samples in text VCFs. hap.py writes its benchmark decisions in two
    /// sample columns (`TRUTH`, `QUERY`), so the second one is needed to see false positives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sample_fields: Vec<BTreeMap<String, String>>,
}

/// Maximum number of sample columns after the first whose `FORMAT` values are kept per record.
pub const MAX_EXTRA_VCF_SAMPLES: usize = 3;

/// Maximum number of records returned by one benchmark scan (`scan_vcf_region_benchmark`).
pub const MAX_BENCHMARK_SCAN_RECORDS: usize = 20_000;

/// Benchmark decision classes (`FORMAT/BD`) to return from a benchmark scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VcfBenchClassFilter {
    pub tp: bool,
    pub fp: bool,
    pub fn_: bool,
}

impl VcfBenchClassFilter {
    /// Parses a comma-separated class list such as `"FP,FN"`. Returns `None` when no known class
    /// is named, which means "not a benchmark scan".
    pub fn parse(raw: &str) -> Option<Self> {
        let mut f = Self::default();
        for tok in raw.split(',') {
            match tok.trim().to_ascii_uppercase().as_str() {
                "TP" => f.tp = true,
                "FP" => f.fp = true,
                "FN" => f.fn_ = true,
                _ => {}
            }
        }
        if f.tp || f.fp || f.fn_ {
            Some(f)
        } else {
            None
        }
    }
}

/// Number of records carrying each benchmark decision in a scanned region. A record labelled both
/// `FN` (truth sample) and `FP` (query sample), as hap.py writes for genotype mismatches, is
/// counted in both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcfBenchCounts {
    pub tp: u32,
    pub fp: u32,
    #[serde(rename = "fn")]
    pub fn_: u32,
}

/// Result of scanning a region for benchmark decisions.
#[derive(Debug, Clone, Default)]
pub struct VcfBenchScan {
    /// Records with at least one requested class, in file order, capped at the scan limit.
    pub variants: Vec<VcfVariantRecord>,
    /// Counts over every record in the region, including classes that were not requested.
    pub counts: VcfBenchCounts,
    /// True when more matching records existed than `variants` holds.
    pub truncated: bool,
}

impl VcfBenchScan {
    fn push(&mut self, rec: VcfVariantRecord, filter: VcfBenchClassFilter, max_records: usize) {
        let (tp, fp, fn_) = vcf_record_benchmark_classes(&rec);
        if tp {
            self.counts.tp += 1;
        }
        if fp {
            self.counts.fp += 1;
        }
        if fn_ {
            self.counts.fn_ += 1;
        }
        if (tp && filter.tp) || (fp && filter.fp) || (fn_ && filter.fn_) {
            if self.variants.len() < max_records {
                self.variants.push(rec);
            } else {
                self.truncated = true;
            }
        }
    }
}

/// Returns which benchmark decisions (`TP`, `FP`, `FN`) a record carries in `FORMAT/BD` across its
/// sample columns. Aardvark writes one sample per file; hap.py writes `TRUTH` and `QUERY`.
pub fn vcf_record_benchmark_classes(rec: &VcfVariantRecord) -> (bool, bool, bool) {
    let mut out = (false, false, false);
    let all_samples = std::iter::once(&rec.format_fields).chain(rec.extra_sample_fields.iter());
    for fields in all_samples {
        match fields.get("BD").map(|s| s.as_str()) {
            Some("TP") => out.0 = true,
            Some("FP") => out.1 = true,
            Some("FN") => out.2 = true,
            _ => {}
        }
    }
    out
}

/// Collects a benchmark scan from already-loaded records (in-memory VCFs).
pub fn collect_vcf_benchmark_scan(
    records: Vec<VcfVariantRecord>,
    filter: VcfBenchClassFilter,
    max_records: usize,
) -> VcfBenchScan {
    let mut scan = VcfBenchScan::default();
    for rec in records {
        scan.push(rec, filter, max_records);
    }
    scan
}

/// Scans every record of a Tabix/CSI-indexed VCF or BCF over 0-based `[start, end)` and returns
/// the records carrying a requested benchmark decision, plus per-class counts for the region.
/// Unlike `query_vcf_region_with_cap` this reads the whole region, so it is meant for one
/// chromosome at a time.
pub fn scan_vcf_region_benchmark(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    filter: VcfBenchClassFilter,
    max_records: usize,
) -> io::Result<VcfBenchScan> {
    let mut scan = VcfBenchScan::default();
    if start >= end {
        return Ok(scan);
    }
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(scan);
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    // Chunks can overlap by a record; skip an immediate repeat of the previous record.
    let mut last_key: Option<(u64, String, String)> = None;
    let mut accept = |rec: VcfVariantRecord, scan: &mut VcfBenchScan| {
        let key = (rec.pos, rec.ref_allele.clone(), rec.alt_allele.clone());
        if last_key.as_ref() == Some(&key) {
            return;
        }
        last_key = Some(key);
        scan.push(rec, filter, max_records);
    };

    if let Some(ref bcf_dict) = tbi.bcf_dict {
        let mut shared_buf = Vec::with_capacity(256);
        let mut indiv_buf = Vec::with_capacity(256);
        'bcf_loop: for chunk in chunks {
            reader.seek_virtual(chunk.cnk_beg)?;
            while reader.virtual_offset() < chunk.cnk_end {
                let Some((rec_rid, rec)) =
                    read_bcf_record(reader, bcf_dict, &mut shared_buf, &mut indiv_buf)?
                else {
                    break;
                };
                if rec_rid != ref_id {
                    if rec_rid > ref_id {
                        break 'bcf_loop;
                    }
                    continue;
                }
                if rec.pos >= end {
                    break 'bcf_loop;
                }
                if rec.end_pos > start && rec.pos < end {
                    accept(rec, &mut scan);
                }
            }
        }
        return Ok(scan);
    }

    'chunk_loop: for chunk in chunks {
        reader.seek_virtual(chunk.cnk_beg)?;
        let mut line_bytes = Vec::with_capacity(512);
        while reader.virtual_offset() < chunk.cnk_end {
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(rec) = parse_vcf_line(&line) {
                if rec.pos >= end {
                    break 'chunk_loop;
                }
                if rec.end_pos > start && rec.pos < end {
                    accept(rec, &mut scan);
                }
            }
            if n == 0 {
                break;
            }
        }
    }
    Ok(scan)
}

fn classify_variant(ref_allele: &str, alt_allele: &str) -> &'static str {
    let first_alt = alt_allele.split(',').next().unwrap_or(alt_allele);
    if ref_allele.len() == 1 && first_alt.len() == 1 {
        "SNV"
    } else if ref_allele.len() < first_alt.len() {
        "Insertion"
    } else if ref_allele.len() > first_alt.len() {
        "Deletion"
    } else {
        "MNV"
    }
}

fn parse_vcf_line(line: &str) -> Option<VcfVariantRecord> {
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let cols: Vec<&str> = line.split('\t').collect();
    if cols.len() < 8 {
        return None;
    }
    let chrom = cols[0].trim().to_string();
    let vcf_pos: u64 = cols[1].trim().parse().ok()?;
    let pos = vcf_pos.saturating_sub(1);
    let id = cols[2].trim().to_string();
    let ref_allele = cols[3].trim().to_string();
    let alt_allele = cols[4].trim().to_string();
    let qual = cols[5].trim().to_string();
    let filter = cols[6].trim().to_string();
    let info_raw = cols[7].trim();

    let variant_type = classify_variant(&ref_allele, &alt_allele).to_string();

    let mut genotype = None;
    let mut gq = None;
    let mut dp = None;
    let mut ad = None;
    let mut vaf: Option<f64> = None;
    let mut info_fields = BTreeMap::new();
    let mut format_fields = BTreeMap::new();
    let mut extra_sample_fields: Vec<BTreeMap<String, String>> = Vec::new();

    // Parse all INFO key-value and Flag attributes, and extract AF/VAF/DP if present.
    if !info_raw.is_empty() && info_raw != "." {
        for field in info_raw.split(';') {
            let trimmed = field.trim();
            if trimmed.is_empty() || trimmed == "." {
                continue;
            }
            if let Some((raw_k, raw_v)) = trimmed.split_once('=') {
                let k = raw_k.trim();
                let v = raw_v.trim();
                if !k.is_empty() {
                    if (k.eq_ignore_ascii_case("AF") || k.eq_ignore_ascii_case("VAF"))
                        && vaf.is_none()
                    {
                        if let Ok(parsed) = v.split(',').next().unwrap_or(v).parse::<f64>() {
                            vaf = Some(parsed);
                        }
                    } else if k.eq_ignore_ascii_case("DP") && dp.is_none() {
                        dp = Some(v.to_string());
                    }
                    info_fields.insert(k.to_string(), v.to_string());
                }
            } else {
                info_fields.insert(trimmed.to_string(), "true".to_string());
            }
        }
    }

    if cols.len() >= 10 {
        let fmt_keys: Vec<&str> = cols[8].split(':').collect();
        let sample_vals: Vec<&str> = cols[9].split(':').collect();
        for (k, v) in fmt_keys.iter().zip(sample_vals.iter()) {
            let k_trimmed = k.trim();
            let v_trimmed = v.trim();
            if !k_trimmed.is_empty() && !v_trimmed.is_empty() && v_trimmed != "." {
                format_fields.insert(k_trimmed.to_string(), v_trimmed.to_string());
            }
            match *k {
                "GT" => genotype = Some((*v).to_string()),
                "GQ" => gq = Some((*v).to_string()),
                "DP" => dp = Some((*v).to_string()),
                "AD" => {
                    ad = Some((*v).to_string());
                    if vaf.is_none() {
                        let counts: Vec<f64> =
                            v.split(',').filter_map(|x| x.parse::<f64>().ok()).collect();
                        if counts.len() >= 2 {
                            let total: f64 = counts.iter().sum();
                            if total > 0.0 {
                                vaf = Some(counts[1] / total);
                            }
                        }
                    }
                }
                "VAF" | "AF" => {
                    if let Ok(parsed) = v.split(',').next().unwrap_or(v).parse::<f64>() {
                        vaf = Some(parsed);
                    }
                }
                _ => {}
            }
        }
        // Keep the FORMAT values of a few further sample columns (e.g. hap.py's `QUERY`).
        for sample_col in cols.iter().skip(10).take(MAX_EXTRA_VCF_SAMPLES) {
            let mut fields = BTreeMap::new();
            for (k, v) in fmt_keys.iter().zip(sample_col.split(':')) {
                let k_trimmed = k.trim();
                let v_trimmed = v.trim();
                if !k_trimmed.is_empty() && !v_trimmed.is_empty() && v_trimmed != "." {
                    fields.insert(k_trimmed.to_string(), v_trimmed.to_string());
                }
            }
            extra_sample_fields.push(fields);
        }
    }

    let info_summary =
        if info_raw.len() <= 96 { info_raw.to_string() } else { format!("{}...", &info_raw[..96]) };

    let mut end_pos = pos + (ref_allele.len().max(1) as u64);
    if alt_allele.contains('<') {
        if let Some(end_val) = info_fields.get("END").and_then(|s| s.parse::<u64>().ok()) {
            if end_val > pos {
                end_pos = end_pos.max(end_val);
            }
        }
    }

    Some(VcfVariantRecord {
        chrom,
        pos,
        end_pos,
        vcf_pos,
        id,
        ref_allele,
        alt_allele,
        qual,
        filter,
        variant_type,
        genotype,
        gq,
        dp,
        ad,
        vaf,
        info_summary,
        info_fields,
        format_fields,
        extra_sample_fields,
    })
}

fn parse_header_attr_idx(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    let open_idx = trimmed.find('<')?;
    let inner = trimmed[open_idx + 1..].strip_suffix('>')?;
    let mut in_quotes = false;
    let mut escape_next = false;
    let mut cur = String::new();
    let mut parts = Vec::new();
    for ch in inner.chars() {
        if escape_next {
            cur.push(ch);
            escape_next = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape_next = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == ',' && !in_quotes {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    for part in parts {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("IDX") {
            return v.trim().trim_matches('"').parse::<usize>().ok();
        }
    }
    None
}

fn apply_vcf_header_line_to_meta_and_bcf(
    line: &str,
    meta: &mut VcfHeaderMeta,
    mut bcf_dict: Option<&mut BcfDictionary>,
) {
    if let Some(info_meta) = parse_vcf_info_header_line(line) {
        if let Some(ref mut dict) = bcf_dict {
            dict.register_string(&info_meta.id, parse_header_attr_idx(line));
        }
        if !meta.info_schema.iter().any(|m: &VcfInfoFieldMeta| m.id == info_meta.id) {
            if info_meta.id.eq_ignore_ascii_case("type") {
                meta.info_schema.insert(0, info_meta);
            } else {
                meta.info_schema.push(info_meta);
            }
        }
        return;
    }
    if let Some(fmt_meta) = parse_vcf_format_header_line(line) {
        if let Some(ref mut dict) = bcf_dict {
            dict.register_string(&fmt_meta.id, parse_header_attr_idx(line));
        }
        if !meta.format_schema.iter().any(|m: &VcfInfoFieldMeta| m.id == fmt_meta.id) {
            meta.format_schema.push(fmt_meta);
        }
        return;
    }
    if let Some(flt_id) = parse_vcf_filter_header_id(line) {
        if let Some(ref mut dict) = bcf_dict {
            dict.register_string(&flt_id, parse_header_attr_idx(line));
        }
        if !flt_id.eq_ignore_ascii_case("PASS")
            && !meta.filter_ids.iter().any(|existing| existing == &flt_id)
        {
            meta.filter_ids.push(flt_id);
        }
        return;
    }
    if let Some((contig_id, opt_len, opt_asm)) = parse_vcf_contig_header_line(line) {
        if let Some(ref mut dict) = bcf_dict {
            dict.register_contig(&contig_id, parse_header_attr_idx(line));
        }
        if let Some(len) = opt_len {
            if meta.contig_lengths.len() < 128 {
                meta.contig_lengths.push((contig_id, len));
            }
        }
        if meta.reference_hint.is_none() {
            meta.reference_hint = opt_asm;
        }
        return;
    }
    if let Some(ref_val) = line.trim().strip_prefix("##reference=") {
        let trimmed_ref = ref_val.trim().trim_matches('"');
        if !trimmed_ref.is_empty() {
            meta.reference_hint = Some(trimmed_ref.to_string());
        }
        return;
    }
    if let Some(rest) = line.strip_prefix("#CHROM\t") {
        let cols: Vec<&str> = rest.split('\t').collect();
        if cols.len() >= 9 {
            let samples: Vec<&str> =
                cols[8..].iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            if !samples.is_empty() {
                meta.sample_name = Some(samples.join(", "));
            }
        }
    }
}

fn parse_bcf_header_text(header_text: &str) -> (VcfHeaderMeta, BcfDictionary) {
    let mut meta = VcfHeaderMeta::default();
    let mut dict = BcfDictionary::new();
    for line in header_text.lines() {
        let clean = line.trim_end_matches(['\r', '\0']);
        if clean.is_empty() {
            continue;
        }
        apply_vcf_header_line_to_meta_and_bcf(clean, &mut meta, Some(&mut dict));
    }
    (meta, dict)
}

#[inline]
fn is_bcf_magic(magic: &[u8]) -> bool {
    magic.len() >= 5 && (&magic[..5] == b"BCF\x02\x02" || &magic[..5] == b"BCF\x02\x01")
}

#[inline]
fn bcf_type_elem_size(val_type: u8) -> Option<usize> {
    match val_type {
        0 => Some(0),
        1 | 7 => Some(1),
        2 => Some(2),
        3 | 5 => Some(4),
        _ => None,
    }
}

fn read_bcf_typed_int_scalar(buf: &[u8], off: &mut usize) -> Option<i64> {
    if *off >= buf.len() {
        return None;
    }
    let desc = buf[*off];
    *off += 1;
    let val_type = desc & 0x0F;
    let raw_cnt = (desc >> 4) as usize;
    if raw_cnt == 0 {
        return Some(0);
    }
    match val_type {
        0 => Some(0),
        1 => {
            if *off + 1 > buf.len() {
                return None;
            }
            let v = buf[*off] as i8 as i64;
            *off += 1;
            Some(v)
        }
        2 => {
            if *off + 2 > buf.len() {
                return None;
            }
            let v = i16::from_le_bytes([buf[*off], buf[*off + 1]]) as i64;
            *off += 2;
            Some(v)
        }
        3 => {
            if *off + 4 > buf.len() {
                return None;
            }
            let v =
                i32::from_le_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]) as i64;
            *off += 4;
            Some(v)
        }
        _ => None,
    }
}

fn read_bcf_typed_descriptor(buf: &[u8], off: &mut usize) -> Option<(u8, usize)> {
    if *off >= buf.len() {
        return None;
    }
    let desc = buf[*off];
    *off += 1;
    let val_type = desc & 0x0F;
    let raw_len = (desc >> 4) as usize;
    if raw_len < 15 {
        Some((val_type, raw_len))
    } else {
        let ext_len = read_bcf_typed_int_scalar(buf, off)?.max(0) as usize;
        Some((val_type, ext_len))
    }
}

fn read_bcf_typed_string(buf: &[u8], off: &mut usize) -> Option<String> {
    let (val_type, count) = read_bcf_typed_descriptor(buf, off)?;
    if val_type == 0 || count == 0 {
        return Some(String::new());
    }
    let elem_sz = bcf_type_elem_size(val_type)?;
    let byte_len = count.checked_mul(elem_sz)?;
    if *off + byte_len > buf.len() {
        return None;
    }
    let slice = &buf[*off..*off + byte_len];
    *off += byte_len;
    if val_type != 7 {
        return Some(String::new());
    }
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Some(String::from_utf8_lossy(&slice[..end]).to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BcfIntItem {
    Val(i64),
    Missing,
    EndOfVector,
}

fn decode_bcf_int_elem(val_type: u8, bytes: &[u8]) -> Option<BcfIntItem> {
    match val_type {
        1 => {
            let v = bytes[0] as i8;
            if v == i8::MIN {
                Some(BcfIntItem::Missing)
            } else if v == i8::MIN + 1 {
                Some(BcfIntItem::EndOfVector)
            } else {
                Some(BcfIntItem::Val(v as i64))
            }
        }
        2 => {
            let v = i16::from_le_bytes([bytes[0], bytes[1]]);
            if v == i16::MIN {
                Some(BcfIntItem::Missing)
            } else if v == i16::MIN + 1 {
                Some(BcfIntItem::EndOfVector)
            } else {
                Some(BcfIntItem::Val(v as i64))
            }
        }
        3 => {
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if v == i32::MIN {
                Some(BcfIntItem::Missing)
            } else if v == i32::MIN + 1 {
                Some(BcfIntItem::EndOfVector)
            } else {
                Some(BcfIntItem::Val(v as i64))
            }
        }
        _ => None,
    }
}

fn decode_bcf_typed_value_as_string(
    val_type: u8,
    count: usize,
    payload: &[u8],
    is_gt: bool,
) -> Option<String> {
    if count == 0 {
        return Some(String::new());
    }
    match val_type {
        0 => Some(String::new()),
        7 => {
            let end = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
            Some(String::from_utf8_lossy(&payload[..end]).to_string())
        }
        1 | 2 | 3 => {
            let elem_sz = bcf_type_elem_size(val_type)?;
            if is_gt {
                let mut gt_out = String::new();
                for i in 0..count {
                    let elem = &payload[i * elem_sz..(i + 1) * elem_sz];
                    match decode_bcf_int_elem(val_type, elem)? {
                        BcfIntItem::EndOfVector => break,
                        BcfIntItem::Missing => {
                            if i > 0 {
                                gt_out.push('/');
                            }
                            gt_out.push('.');
                        }
                        BcfIntItem::Val(raw) => {
                            if i > 0 {
                                gt_out.push(if (raw & 1) != 0 { '|' } else { '/' });
                            }
                            let shifted = raw >> 1;
                            if shifted <= 0 {
                                gt_out.push('.');
                            } else {
                                gt_out.push_str(&(shifted - 1).to_string());
                            }
                        }
                    }
                }
                Some(gt_out)
            } else {
                let mut parts = Vec::with_capacity(count);
                for i in 0..count {
                    let elem = &payload[i * elem_sz..(i + 1) * elem_sz];
                    match decode_bcf_int_elem(val_type, elem)? {
                        BcfIntItem::EndOfVector => break,
                        BcfIntItem::Missing => parts.push(".".to_string()),
                        BcfIntItem::Val(v) => parts.push(v.to_string()),
                    }
                }
                Some(parts.join(","))
            }
        }
        5 => {
            let mut parts = Vec::with_capacity(count);
            for i in 0..count {
                let bits = u32::from_le_bytes([
                    payload[i * 4],
                    payload[i * 4 + 1],
                    payload[i * 4 + 2],
                    payload[i * 4 + 3],
                ]);
                if bits == 0x7F80_0002 {
                    break;
                }
                if bits == 0x7F80_0001 {
                    parts.push(".".to_string());
                    continue;
                }
                let f = f32::from_bits(bits);
                if !f.is_finite() {
                    parts.push(".".to_string());
                } else if f == 0.0 {
                    parts.push("0".to_string());
                } else {
                    parts.push(format!("{f}"));
                }
            }
            Some(parts.join(","))
        }
        _ => None,
    }
}

fn decode_bcf_record_bytes(
    dict: &BcfDictionary,
    shared: &[u8],
    indiv: &[u8],
) -> Option<(usize, VcfVariantRecord)> {
    if shared.len() < 24 {
        return None;
    }
    let chrom_rid = i32::from_le_bytes([shared[0], shared[1], shared[2], shared[3]]);
    if chrom_rid < 0 {
        return None;
    }
    let chrom_idx = chrom_rid as usize;
    let chrom = dict
        .contigs
        .get(chrom_idx)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| chrom_idx.to_string());

    let pos_0 = i32::from_le_bytes([shared[4], shared[5], shared[6], shared[7]]).max(0) as u64;
    let vcf_pos = pos_0 + 1;
    let rlen = i32::from_le_bytes([shared[8], shared[9], shared[10], shared[11]]).max(1) as u64;
    let qual_bits = u32::from_le_bytes([shared[12], shared[13], shared[14], shared[15]]);
    let qual = if qual_bits == 0x7F80_0001 {
        ".".to_string()
    } else {
        let qf = f32::from_bits(qual_bits);
        if !qf.is_finite() {
            ".".to_string()
        } else if qf.fract() == 0.0 && qf.abs() < 1e9 {
            format!("{}", qf as i64)
        } else {
            format!("{qf}")
        }
    };

    let n_info = u16::from_le_bytes([shared[16], shared[17]]) as usize;
    let n_allele = u16::from_le_bytes([shared[18], shared[19]]) as usize;
    let n_sample =
        (shared[20] as usize) | ((shared[21] as usize) << 8) | ((shared[22] as usize) << 16);
    let n_fmt = shared[23] as usize;

    let mut off = 24usize;
    let raw_id = read_bcf_typed_string(shared, &mut off)?;
    let id = if raw_id.is_empty() { ".".to_string() } else { raw_id };

    let mut ref_allele = String::new();
    let mut alt_alleles = Vec::with_capacity(n_allele.saturating_sub(1));
    for a_idx in 0..n_allele {
        let allele = read_bcf_typed_string(shared, &mut off)?;
        if a_idx == 0 {
            ref_allele = allele;
        } else if !allele.is_empty() {
            alt_alleles.push(allele);
        }
    }
    if ref_allele.is_empty() {
        ref_allele = "N".to_string();
    }
    let alt_allele = if alt_alleles.is_empty() { ".".to_string() } else { alt_alleles.join(",") };
    let end_pos = pos_0 + rlen.max(ref_allele.len() as u64).max(1);
    let variant_type = classify_variant(&ref_allele, &alt_allele).to_string();

    // Decode FILTER integer vector.
    let (flt_type, flt_cnt) = read_bcf_typed_descriptor(shared, &mut off)?;
    let flt_elem_sz = bcf_type_elem_size(flt_type)?;
    let flt_bytes = flt_cnt.checked_mul(flt_elem_sz)?;
    if off + flt_bytes > shared.len() {
        return None;
    }
    let mut filter_tokens = Vec::with_capacity(flt_cnt);
    if flt_cnt > 0 && matches!(flt_type, 1..=3) {
        for i in 0..flt_cnt {
            let elem = &shared[off + i * flt_elem_sz..off + (i + 1) * flt_elem_sz];
            match decode_bcf_int_elem(flt_type, elem)? {
                BcfIntItem::EndOfVector => break,
                BcfIntItem::Missing => {}
                BcfIntItem::Val(idx) => {
                    if idx >= 0 {
                        if let Some(name) = dict.strings.get(idx as usize).filter(|s| !s.is_empty())
                        {
                            filter_tokens.push(name.clone());
                        }
                    }
                }
            }
        }
    }
    off += flt_bytes;
    let filter = if filter_tokens.is_empty() { ".".to_string() } else { filter_tokens.join(";") };

    let mut genotype = None;
    let mut gq = None;
    let mut dp = None;
    let mut ad = None;
    let mut vaf: Option<f64> = None;
    let mut info_fields = BTreeMap::new();
    let mut format_fields = BTreeMap::new();
    let mut info_summary_parts = Vec::with_capacity(n_info.min(16));

    // Decode INFO key-value pairs.
    for _ in 0..n_info {
        if off >= shared.len() {
            break;
        }
        let key_idx = read_bcf_typed_int_scalar(shared, &mut off)?;
        let (val_type, val_cnt) = read_bcf_typed_descriptor(shared, &mut off)?;
        let elem_sz = bcf_type_elem_size(val_type)?;
        let byte_len = val_cnt.checked_mul(elem_sz)?;
        if off + byte_len > shared.len() {
            break;
        }
        let payload = &shared[off..off + byte_len];
        off += byte_len;

        if key_idx < 0 {
            continue;
        }
        let Some(k) = dict.strings.get(key_idx as usize).filter(|s| !s.is_empty()) else {
            continue;
        };
        if val_cnt == 0 {
            info_fields.insert(k.clone(), "true".to_string());
            if info_summary_parts.len() < 16 {
                info_summary_parts.push(k.clone());
            }
        } else if let Some(v) = decode_bcf_typed_value_as_string(val_type, val_cnt, payload, false)
        {
            if !v.is_empty() && v != "." {
                if (k.eq_ignore_ascii_case("AF") || k.eq_ignore_ascii_case("VAF")) && vaf.is_none()
                {
                    if let Ok(parsed) = v.split(',').next().unwrap_or(&v).parse::<f64>() {
                        vaf = Some(parsed);
                    }
                } else if k.eq_ignore_ascii_case("DP") && dp.is_none() {
                    dp = Some(v.clone());
                }
                if info_summary_parts.len() < 16 {
                    info_summary_parts.push(format!("{k}={v}"));
                }
                info_fields.insert(k.clone(), v);
            }
        }
    }

    // Decode first-sample FORMAT fields from `indiv` when genotypes/sample fields are present.
    if n_sample > 0 && n_fmt > 0 && !indiv.is_empty() {
        let mut ioff = 0usize;
        for _ in 0..n_fmt {
            if ioff >= indiv.len() {
                break;
            }
            let Some(fmt_key_idx) = read_bcf_typed_int_scalar(indiv, &mut ioff) else {
                break;
            };
            let Some((val_type, per_sample_cnt)) = read_bcf_typed_descriptor(indiv, &mut ioff)
            else {
                break;
            };
            let Some(elem_sz) = bcf_type_elem_size(val_type) else {
                break;
            };
            let Some(sample_stride) = per_sample_cnt.checked_mul(elem_sz) else {
                break;
            };
            let Some(total_fmt_bytes) = sample_stride.checked_mul(n_sample) else {
                break;
            };
            if ioff + total_fmt_bytes > indiv.len() {
                break;
            }
            let sample0_payload = &indiv[ioff..ioff + sample_stride];
            ioff += total_fmt_bytes;

            if fmt_key_idx < 0 || per_sample_cnt == 0 {
                continue;
            }
            let Some(k) = dict.strings.get(fmt_key_idx as usize).filter(|s| !s.is_empty()) else {
                continue;
            };
            let is_gt = k == "GT";
            let Some(v) =
                decode_bcf_typed_value_as_string(val_type, per_sample_cnt, sample0_payload, is_gt)
            else {
                continue;
            };
            if v.is_empty() || v == "." {
                continue;
            }
            format_fields.insert(k.clone(), v.clone());
            match k.as_str() {
                "GT" => genotype = Some(v),
                "GQ" => gq = Some(v),
                "DP" => dp = Some(v),
                "AD" => {
                    if vaf.is_none() {
                        let counts: Vec<f64> =
                            v.split(',').filter_map(|x| x.parse::<f64>().ok()).collect();
                        if counts.len() >= 2 {
                            let total: f64 = counts.iter().sum();
                            if total > 0.0 {
                                vaf = Some(counts[1] / total);
                            }
                        }
                    }
                    ad = Some(v);
                }
                "VAF" | "AF" => {
                    if let Ok(parsed) = v.split(',').next().unwrap_or(&v).parse::<f64>() {
                        vaf = Some(parsed);
                    }
                }
                _ => {}
            }
        }
    }

    let joined_info =
        if info_summary_parts.is_empty() { ".".to_string() } else { info_summary_parts.join(";") };
    let info_summary =
        if joined_info.len() <= 96 { joined_info } else { format!("{}...", &joined_info[..96]) };

    let mut final_end_pos = end_pos;
    if alt_allele.contains('<') {
        if let Some(end_val) = info_fields.get("END").and_then(|s| s.parse::<u64>().ok()) {
            if end_val > pos_0 {
                final_end_pos = final_end_pos.max(end_val);
            }
        }
    }

    Some((
        chrom_idx,
        VcfVariantRecord {
            chrom,
            pos: pos_0,
            end_pos: final_end_pos,
            vcf_pos,
            id,
            ref_allele,
            alt_allele,
            qual,
            filter,
            variant_type,
            genotype,
            gq,
            dp,
            ad,
            vaf,
            info_summary,
            info_fields,
            format_fields,
            extra_sample_fields: Vec::new(),
        },
    ))
}

fn read_bcf_record<R: Read>(
    reader: &mut R,
    dict: &BcfDictionary,
    shared_buf: &mut Vec<u8>,
    indiv_buf: &mut Vec<u8>,
) -> io::Result<Option<(usize, VcfVariantRecord)>> {
    let mut hdr = [0u8; 8];
    let first_n = reader.read(&mut hdr[..1])?;
    if first_n == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut hdr[1..8])?;
    let l_shared = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let l_indiv = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if !(24..=64 * 1024 * 1024).contains(&l_shared) || l_indiv > 128 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid BCF record block sizes (l_shared={l_shared}, l_indiv={l_indiv})"),
        ));
    }
    shared_buf.resize(l_shared, 0);
    reader.read_exact(shared_buf)?;
    indiv_buf.resize(l_indiv, 0);
    if l_indiv > 0 {
        reader.read_exact(indiv_buf)?;
    }
    Ok(decode_bcf_record_bytes(dict, shared_buf, indiv_buf))
}

/// Fast binary BCF reader extracting `(chrom_idx, pos_0, end_0, subtype_code)` without decoding
/// INFO/FORMAT dictionaries for zoomed-out variant density histograms.
fn read_bcf_pos_and_subtype<R: Read>(
    reader: &mut R,
    shared_buf: &mut Vec<u8>,
    indiv_buf: &mut Vec<u8>,
) -> io::Result<Option<(usize, u64, u64, u8)>> {
    let mut hdr = [0u8; 8];
    let first_n = reader.read(&mut hdr[..1])?;
    if first_n == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut hdr[1..8])?;
    let l_shared = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let l_indiv = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if !(24..=64 * 1024 * 1024).contains(&l_shared) || l_indiv > 128 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid BCF record block sizes (l_shared={l_shared}, l_indiv={l_indiv})"),
        ));
    }
    shared_buf.resize(l_shared, 0);
    reader.read_exact(shared_buf)?;
    indiv_buf.resize(l_indiv, 0);
    if l_indiv > 0 {
        reader.read_exact(indiv_buf)?;
    }
    let chrom_rid =
        i32::from_le_bytes([shared_buf[0], shared_buf[1], shared_buf[2], shared_buf[3]]);
    if chrom_rid < 0 {
        return Ok(None);
    }
    let pos_0 = i32::from_le_bytes([shared_buf[4], shared_buf[5], shared_buf[6], shared_buf[7]])
        .max(0) as u64;
    let rlen = i32::from_le_bytes([shared_buf[8], shared_buf[9], shared_buf[10], shared_buf[11]])
        .max(1) as u64;
    let n_allele = u16::from_le_bytes([shared_buf[18], shared_buf[19]]) as usize;
    let mut off = 24usize;
    let _ = read_bcf_typed_string(shared_buf, &mut off);
    let ref_len = if n_allele >= 1 {
        read_bcf_typed_string(shared_buf, &mut off).map(|s| s.len()).unwrap_or(1)
    } else {
        1
    };
    let first_alt_len = if n_allele >= 2 {
        read_bcf_typed_string(shared_buf, &mut off).map(|s| s.len()).unwrap_or(ref_len)
    } else {
        ref_len
    };
    let end_0 = pos_0 + rlen.max(ref_len as u64).max(1);
    let subtype = if ref_len == first_alt_len {
        0
    } else if ref_len < first_alt_len {
        1
    } else {
        2
    };
    Ok(Some((chrom_rid as usize, pos_0, end_0, subtype)))
}

/// Reads the VCF or binary BCF v2.2 header from virtual offset 0 to extract the sample name(s),
/// `##INFO`, `##FORMAT`, and `##FILTER` schemas, and scans up to 48 initial variant records
/// (already in the initial 64 KiB page cache) to calibrate `tbi.calibrated_bytes_per_variant` and
/// discover observed `INFO`/`FORMAT`/`FILTER`/`QUAL` metadata.
pub fn read_vcf_header_meta_and_calibrate(
    reader: &mut BgzfReader,
    tbi: &mut TbiIndex,
    vcf_file_size: u64,
) -> VcfHeaderMeta {
    tbi.vcf_file_size = vcf_file_size;
    reader.seek_raw_block(0);

    // Probe for binary BCF v2.2 (`BCF\x02\x02` / `BCF\x02\x01`) magic bytes first.
    let mut probe = [0u8; 5];
    if reader.read_exact(&mut probe).is_ok() && is_bcf_magic(&probe) {
        let mut len_bytes = [0u8; 4];
        if reader.read_exact(&mut len_bytes).is_err() {
            return VcfHeaderMeta::default();
        }
        let l_text = u32::from_le_bytes(len_bytes) as usize;
        if l_text > 64 * 1024 * 1024 {
            return VcfHeaderMeta::default();
        }
        let mut hdr_buf = vec![0u8; l_text];
        if l_text > 0 && reader.read_exact(&mut hdr_buf).is_err() {
            return VcfHeaderMeta::default();
        }
        let hdr_text = String::from_utf8_lossy(&hdr_buf);
        let (mut meta, dict) = parse_bcf_header_text(&hdr_text);
        if tbi.names.is_empty() && !dict.contigs.is_empty() {
            tbi.names = dict.contigs.clone();
        }

        let start_vo = reader.virtual_offset();
        let mut variant_count = 0u64;
        let mut total_uncompressed_bytes = 0u64;
        let mut shared_buf = Vec::with_capacity(256);
        let mut indiv_buf = Vec::with_capacity(256);
        for _ in 0..48 {
            match read_bcf_record(reader, &dict, &mut shared_buf, &mut indiv_buf) {
                Ok(Some((_, rec))) => {
                    variant_count += 1;
                    total_uncompressed_bytes += (8 + shared_buf.len() + indiv_buf.len()) as u64;
                    merge_observed_record_into_header_meta(&mut meta, &rec);
                }
                _ => break,
            }
            if (reader.virtual_offset() >> 16) > (start_vo >> 16) + 32_768 {
                break;
            }
        }
        let end_vo = reader.virtual_offset();
        if variant_count >= 8 {
            let b0 = (start_vo >> 16) as f64 + ((start_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
            let b1 = (end_vo >> 16) as f64 + ((end_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
            let compressed_delta = (b1 - b0).max(0.0);
            if compressed_delta >= 64.0 {
                tbi.calibrated_bytes_per_variant =
                    (compressed_delta / variant_count as f64).clamp(8.0, 400.0);
            } else {
                let avg_uncompressed = total_uncompressed_bytes as f64 / variant_count as f64;
                tbi.calibrated_bytes_per_variant = (avg_uncompressed / 2.8).clamp(8.0, 400.0);
            }
        }
        tbi.bcf_dict = Some(dict);
        return meta;
    }

    reader.seek_raw_block(0);
    let mut line_bytes = Vec::with_capacity(512);
    let mut meta = VcfHeaderMeta::default();
    for _ in 0..8000 {
        line_bytes.clear();
        let Ok(n) = reader.read_line_bytes(&mut line_bytes) else {
            return meta;
        };
        if n == 0 && line_bytes.is_empty() {
            return meta;
        }
        let line = String::from_utf8_lossy(&line_bytes);
        if line.starts_with("##") {
            apply_vcf_header_line_to_meta_and_bcf(&line, &mut meta, None);
            continue;
        }
        if line.starts_with("#CHROM\t") {
            apply_vcf_header_line_to_meta_and_bcf(&line, &mut meta, None);
            break;
        }
        if !line.starts_with('#') {
            return meta;
        }
    }

    // Calibrate average compressed BGZF bytes per variant using up to 48 variant lines right
    // after the #CHROM header (which reside in the already-fetched first 64 KiB block).
    let start_vo = reader.virtual_offset();
    let mut variant_count = 0u64;
    let mut total_uncompressed_bytes = 0u64;
    for _ in 0..48 {
        line_bytes.clear();
        let Ok(n) = reader.read_line_bytes(&mut line_bytes) else {
            break;
        };
        if n == 0 && line_bytes.is_empty() {
            break;
        }
        if !line_bytes.starts_with(b"#") {
            variant_count += 1;
            total_uncompressed_bytes += line_bytes.len() as u64;
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(rec) = parse_vcf_line(&line) {
                merge_observed_record_into_header_meta(&mut meta, &rec);
            }
        }
        if (reader.virtual_offset() >> 16) > (start_vo >> 16) + 32_768 {
            break;
        }
    }
    let end_vo = reader.virtual_offset();
    if variant_count >= 8 {
        let b0 = (start_vo >> 16) as f64 + ((start_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
        let b1 = (end_vo >> 16) as f64 + ((end_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
        let compressed_delta = (b1 - b0).max(0.0);
        if compressed_delta >= 64.0 {
            tbi.calibrated_bytes_per_variant =
                (compressed_delta / variant_count as f64).clamp(10.0, 400.0);
        } else {
            // Fallback using typical BGZF compression ratio (~3.6x on VCF lines).
            let avg_uncompressed = total_uncompressed_bytes as f64 / variant_count as f64;
            tbi.calibrated_bytes_per_variant = (avg_uncompressed / 3.6).clamp(10.0, 400.0);
        }
    }

    meta
}

/// Reads the VCF header from virtual offset 0 up to `#CHROM` to extract the sample name(s) and
/// `##INFO` schema, and scans up to 48 initial variant records (already in the initial 64 KiB
/// page cache) to calibrate `tbi.calibrated_bytes_per_variant` and discover observed `INFO` keys.
pub fn read_vcf_header_and_calibrate(
    reader: &mut BgzfReader,
    tbi: &mut TbiIndex,
    vcf_file_size: u64,
) -> (Option<String>, Vec<VcfInfoFieldMeta>) {
    let meta = read_vcf_header_meta_and_calibrate(reader, tbi, vcf_file_size);
    (meta.sample_name, meta.info_schema)
}

/// Reads the VCF header from virtual offset 0 up to `#CHROM` to extract the sample name(s), and
/// optionally scans up to 48 initial variant records to calibrate
/// `tbi.calibrated_bytes_per_variant`.
pub fn read_vcf_sample_name_and_calibrate(
    reader: &mut BgzfReader,
    tbi: &mut TbiIndex,
    vcf_file_size: u64,
) -> Option<String> {
    read_vcf_header_and_calibrate(reader, tbi, vcf_file_size).0
}

/// Reads the VCF header from virtual offset 0 up to `#CHROM` to extract the sample name(s).
pub fn read_vcf_sample_name(reader: &mut BgzfReader) -> Option<String> {
    let mut dummy_tbi = TbiIndex::default();
    read_vcf_sample_name_and_calibrate(reader, &mut dummy_tbi, 0)
}

/// Fast zero-allocation parser for `(pos_0, end_0, subtype_code)` from a raw VCF line for
/// binned variant density counting (`0 = SNV/MNV`, `1 = Insertion`, `2 = Deletion`).
fn parse_vcf_pos_and_subtype(line: &[u8]) -> Option<(u64, u64, u8)> {
    if line.is_empty() || line[0] == b'#' {
        return None;
    }
    let mut it = line.split(|&b| b == b'\t');
    let _chrom = it.next()?;
    let pos_bytes = it.next()?;
    let _id = it.next()?;
    let ref_bytes = it.next()?;
    let alt_bytes = it.next()?;

    let mut vcf_pos = 0u64;
    for &b in pos_bytes {
        if b.is_ascii_digit() {
            vcf_pos = vcf_pos.saturating_mul(10).saturating_add((b - b'0') as u64);
        } else if !b.is_ascii_whitespace() {
            return None;
        }
    }
    if vcf_pos == 0 {
        return None;
    }
    let pos = vcf_pos - 1;
    let ref_len = ref_bytes.len();
    let first_alt_len = alt_bytes.split(|&b| b == b',').next().unwrap_or(alt_bytes).len();
    let end_pos = pos + (ref_len.max(1) as u64);
    let subtype = if ref_len == first_alt_len {
        0 // SNV or MNV
    } else if ref_len < first_alt_len {
        1 // Insertion
    } else {
        2 // Deletion
    };
    Some((pos, end_pos, subtype))
}

/// Computes binned variant counts across `num_bins` over 0-based `[start, end)`.
///
/// If the Tabix chunks covering `[start, end)` span at most 256 KiB of compressed BGZF data
/// (and at most 12 coalesced chunks), scans the variant records directly for exact SNV/Ins/Del
/// counts; otherwise falls back to zero-I/O `.tbi` virtual-offset estimation.
pub fn query_vcf_bins_or_estimate(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    contig_length: u64,
    start: u64,
    end: u64,
    num_bins: usize,
) -> io::Result<Vec<VcfCallBin>> {
    let num_bins = num_bins.max(1);
    let span = end.saturating_sub(start).max(1);
    let mut bins = Vec::with_capacity(num_bins);
    for i in 0..num_bins {
        let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
        let b_end = start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64;
        bins.push(VcfCallBin {
            start: b_start,
            end: b_end.max(b_start + 1),
            count: 0,
            snv_count: 0,
            ins_count: 0,
            del_count: 0,
            is_approx: false,
        });
    }
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(bins);
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    if chunks.is_empty() {
        return Ok(bins);
    }

    let total_compressed_span: u64 =
        chunks.iter().map(|c| (c.cnk_end >> 16).saturating_sub(c.cnk_beg >> 16) + 16_384).sum();

    if chunks.len() > 12 || total_compressed_span > 256 * 1024 {
        return Ok(tbi.estimate_region_bins(contig, contig_length, start, end, num_bins));
    }

    let mut scanned_records = 0usize;
    let mut last_pos_end: Option<(u64, u64, u8)> = None;
    if tbi.bcf_dict.is_some() {
        let mut shared_buf = Vec::with_capacity(256);
        let mut indiv_buf = Vec::with_capacity(256);
        'bcf_chunk_loop: for chunk in chunks {
            reader.seek_virtual(chunk.cnk_beg)?;
            while reader.virtual_offset() < chunk.cnk_end {
                let Some((rec_rid, pos, end_pos, subtype)) =
                    read_bcf_pos_and_subtype(reader, &mut shared_buf, &mut indiv_buf)?
                else {
                    break;
                };
                if rec_rid != ref_id {
                    if rec_rid > ref_id {
                        break 'bcf_chunk_loop;
                    }
                    continue;
                }
                if pos >= end {
                    break 'bcf_chunk_loop;
                }
                if end_pos > start && pos < end {
                    let key = (pos, end_pos, subtype);
                    if last_pos_end != Some(key) {
                        last_pos_end = Some(key);
                        let rel = pos.saturating_sub(start).min(span.saturating_sub(1));
                        let bin_idx = ((rel as u128 * num_bins as u128) / span as u128) as usize;
                        if let Some(b) = bins.get_mut(bin_idx.min(num_bins - 1)) {
                            b.count += 1;
                            match subtype {
                                0 => b.snv_count += 1,
                                1 => b.ins_count += 1,
                                _ => b.del_count += 1,
                            }
                        }
                    }
                    scanned_records += 1;
                    if scanned_records >= 50_000 {
                        return Ok(tbi.estimate_region_bins(
                            contig,
                            contig_length,
                            start,
                            end,
                            num_bins,
                        ));
                    }
                }
            }
        }
        return Ok(bins);
    }

    'chunk_loop: for chunk in chunks {
        reader.seek_virtual(chunk.cnk_beg)?;
        let mut line_bytes = Vec::with_capacity(512);
        while reader.virtual_offset() < chunk.cnk_end {
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            if let Some((pos, end_pos, subtype)) = parse_vcf_pos_and_subtype(&line_bytes) {
                if pos >= end {
                    break 'chunk_loop;
                }
                if end_pos > start && pos < end {
                    let key = (pos, end_pos, subtype);
                    if last_pos_end != Some(key) {
                        last_pos_end = Some(key);
                        let rel = pos.saturating_sub(start).min(span.saturating_sub(1));
                        let bin_idx = ((rel as u128 * num_bins as u128) / span as u128) as usize;
                        if let Some(b) = bins.get_mut(bin_idx.min(num_bins - 1)) {
                            b.count += 1;
                            match subtype {
                                0 => b.snv_count += 1,
                                1 => b.ins_count += 1,
                                _ => b.del_count += 1,
                            }
                        }
                    }
                    scanned_records += 1;
                    if scanned_records >= 50_000 {
                        return Ok(tbi.estimate_region_bins(
                            contig,
                            contig_length,
                            start,
                            end,
                            num_bins,
                        ));
                    }
                }
            }
            if n == 0 {
                break;
            }
        }
    }

    Ok(bins)
}

/// Queries a `.vcf.gz` or `.bcf` file using its `TbiIndex` for variants overlapping 0-based
/// `[start, end)` (capped at 2,500 variants for legacy callers).
pub fn query_vcf_region(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
) -> io::Result<Vec<VcfVariantRecord>> {
    query_vcf_region_with_cap(reader, tbi, contig, start, end, 2_500)
}

/// Queries a `.vcf.gz` or `.bcf` file using its `TbiIndex` for up to `max_variants` unique
/// variants overlapping 0-based `[start, end)`.
pub fn query_vcf_region_with_cap(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_variants: usize,
) -> io::Result<Vec<VcfVariantRecord>> {
    if max_variants == 0 || start >= end {
        return Ok(Vec::new());
    }
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(Vec::new());
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    let raw_scan_cap = max_variants.saturating_add(16);
    let mut variants = Vec::new();

    if let Some(ref bcf_dict) = tbi.bcf_dict {
        let mut shared_buf = Vec::with_capacity(256);
        let mut indiv_buf = Vec::with_capacity(256);
        'bcf_loop: for chunk in chunks {
            reader.seek_virtual(chunk.cnk_beg)?;
            while reader.virtual_offset() < chunk.cnk_end {
                let Some((rec_rid, rec)) =
                    read_bcf_record(reader, bcf_dict, &mut shared_buf, &mut indiv_buf)?
                else {
                    break;
                };
                if rec_rid != ref_id {
                    if rec_rid > ref_id {
                        break 'bcf_loop;
                    }
                    continue;
                }
                if rec.pos >= end {
                    break 'bcf_loop;
                }
                if rec.end_pos > start && rec.pos < end {
                    variants.push(rec);
                    if variants.len() >= raw_scan_cap {
                        break 'bcf_loop;
                    }
                }
            }
        }
        variants.dedup_by(|a, b| {
            a.pos == b.pos && a.ref_allele == b.ref_allele && a.alt_allele == b.alt_allele
        });
        if variants.len() > max_variants {
            variants.truncate(max_variants);
        }
        return Ok(variants);
    }

    'chunk_loop: for chunk in chunks {
        reader.seek_virtual(chunk.cnk_beg)?;
        let mut line_bytes = Vec::with_capacity(512);
        while reader.virtual_offset() < chunk.cnk_end {
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(rec) = parse_vcf_line(&line) {
                if rec.pos >= end {
                    break 'chunk_loop;
                }
                if rec.end_pos > start && rec.pos < end {
                    variants.push(rec);
                    if variants.len() >= raw_scan_cap {
                        break 'chunk_loop;
                    }
                }
            }
            if n == 0 {
                break;
            }
        }
    }

    // Deduplicate in case a long indel spanned multiple chunks.
    variants.dedup_by(|a, b| {
        a.pos == b.pos && a.ref_allele == b.ref_allele && a.alt_allele == b.alt_allele
    });
    if variants.len() > max_variants {
        variants.truncate(max_variants);
    }
    Ok(variants)
}

/// Queries a Tabix/CSI-indexed `.vcf.gz` or `.bcf` file over `contig:start-end` (`[start, end)`)
/// only when overlapping compressed BGZF chunks span at most `max_compressed_bytes` and the
/// decoded variant count does not exceed `max_variants` (returning `Ok(None)` in $O(1)$ on dense
/// population VCFs like gnomAD so callers fall back to whole-window density bins without reading
/// multi-megabyte BGZF blocks).
pub fn query_vcf_region_if_compact(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_variants: usize,
    max_compressed_bytes: u64,
) -> io::Result<Option<Vec<VcfVariantRecord>>> {
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(Some(Vec::new()));
    };
    if start >= end {
        return Ok(Some(Vec::new()));
    };
    if max_variants == 0 {
        return Ok(None);
    }
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    if chunks.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let total_compressed_span: u64 =
        chunks.iter().map(|c| (c.cnk_end >> 16).saturating_sub(c.cnk_beg >> 16) + 16_384).sum();
    if chunks.len() > 48 || total_compressed_span > max_compressed_bytes {
        return Ok(None);
    }
    let vars =
        query_vcf_region_with_cap(reader, tbi, contig, start, end, max_variants.saturating_add(1))?;
    if vars.len() > max_variants {
        Ok(None)
    } else {
        Ok(Some(vars))
    }
}

/// Aggregates an already-decoded slice of `VcfVariantRecord`s across `num_bins` over 0-based
/// `[start, end)` with zero additional I/O so client-side histogram mode / threshold overrides
/// always have exact SNV/Insertion/Deletion density bins available.
pub fn compute_vcf_bins_from_variants(
    variants: &[VcfVariantRecord],
    start: u64,
    end: u64,
    num_bins: usize,
) -> Vec<VcfCallBin> {
    let num_bins = num_bins.max(1);
    let span = end.saturating_sub(start).max(1);
    let mut bins = Vec::with_capacity(num_bins);
    for i in 0..num_bins {
        let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
        let b_end = start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64;
        bins.push(VcfCallBin {
            start: b_start,
            end: b_end.max(b_start + 1),
            count: 0,
            snv_count: 0,
            ins_count: 0,
            del_count: 0,
            is_approx: false,
        });
    }
    if variants.is_empty() || end <= start {
        return bins;
    }
    for v in variants {
        if v.end_pos > start && v.pos < end {
            let rel = v.pos.saturating_sub(start).min(span.saturating_sub(1));
            let bin_idx = ((rel as u128 * num_bins as u128) / span as u128) as usize;
            if let Some(b) = bins.get_mut(bin_idx.min(num_bins - 1)) {
                b.count += 1;
                match v.variant_type.as_str() {
                    "Insertion" => b.ins_count += 1,
                    "Deletion" => b.del_count += 1,
                    _ => b.snv_count += 1,
                }
            }
        }
    }
    bins
}

/// Shifts a chromosome-local `VcfVariantRecord` onto `[chrom.offset, chrom.offset + chrom.length)`
/// while preserving `v.chrom = chrom.name` and `v.vcf_pos` (local 1-based POS) so Whole-Genome View
/// tooltips, Variant Inspector cards, and double-click zoom retain exact chromosome coordinates.
pub fn shift_vcf_variant_to_genome(
    mut v: VcfVariantRecord,
    chrom: &crate::GenomeChromSpan,
) -> VcfVariantRecord {
    let max_bp = chrom.length.max(1);
    let s0 = v.pos.min(max_bp.saturating_sub(1));
    let e0 = v.end_pos.min(max_bp).max(s0 + 1);
    v.chrom = chrom.name.clone();
    v.pos = chrom.offset.saturating_add(s0);
    v.end_pos = chrom.offset.saturating_add(e0);
    v
}

/// Parses plain-text VCF lines or uncompressed binary BCF records (used in unit tests or
/// uncompressed `.vcf`/`.bcf` files).
pub fn parse_plain_vcf_region<R: Read>(
    reader: R,
    contig: &str,
    start: u64,
    end: u64,
) -> io::Result<Vec<VcfVariantRecord>> {
    let mut buf = BufReader::new(reader);
    let q = contig.trim();
    let alt = if let Some(stripped) = q.strip_prefix("chr") {
        stripped.to_string()
    } else {
        format!("chr{q}")
    };
    let peek = buf.fill_buf()?;
    if is_bcf_magic(peek) {
        let mut magic = [0u8; 5];
        buf.read_exact(&mut magic)?;
        let mut len_bytes = [0u8; 4];
        buf.read_exact(&mut len_bytes)?;
        let l_text = u32::from_le_bytes(len_bytes) as usize;
        if l_text > 64 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "BCF header exceeds 64 MiB"));
        }
        let mut hdr_buf = vec![0u8; l_text];
        if l_text > 0 {
            buf.read_exact(&mut hdr_buf)?;
        }
        let (_, dict) = parse_bcf_header_text(&String::from_utf8_lossy(&hdr_buf));
        let mut shared_buf = Vec::with_capacity(256);
        let mut indiv_buf = Vec::with_capacity(256);
        let mut out = Vec::new();
        while let Some((_, rec)) =
            read_bcf_record(&mut buf, &dict, &mut shared_buf, &mut indiv_buf)?
        {
            if (rec.chrom == q || rec.chrom == alt) && rec.end_pos > start && rec.pos < end {
                out.push(rec);
            }
        }
        return Ok(out);
    }

    let mut out = Vec::new();
    for line_res in buf.lines() {
        let line = line_res?;
        if let Some(rec) = parse_vcf_line(&line) {
            if (rec.chrom == q || rec.chrom == alt) && rec.end_pos > start && rec.pos < end {
                out.push(rec);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct ContigVcfVariants {
    pub contig_name: String,
    pub variants: Vec<VcfVariantRecord>,
    pub prefix_max_end: Vec<u64>,
}

impl ContigVcfVariants {
    fn from_unsorted(contig_name: String, mut variants: Vec<VcfVariantRecord>) -> Self {
        variants.sort_by(|a, b| a.pos.cmp(&b.pos).then_with(|| a.end_pos.cmp(&b.end_pos)));
        let mut prefix_max_end = Vec::with_capacity(variants.len());
        let mut cur_max = 0u64;
        for v in &variants {
            if v.end_pos > cur_max {
                cur_max = v.end_pos;
            }
            prefix_max_end.push(cur_max);
        }
        Self { contig_name, variants, prefix_max_end }
    }

    pub fn query(&self, start: u64, end: u64, max_variants: usize) -> Vec<VcfVariantRecord> {
        if self.variants.is_empty() || end <= start {
            return Vec::new();
        }
        let first_idx = self.prefix_max_end.partition_point(|&max_end| max_end <= start);
        let upper_idx = self.variants.partition_point(|v| v.pos < end);
        let mut out = Vec::new();
        if first_idx >= upper_idx {
            return out;
        }
        for v in &self.variants[first_idx..upper_idx] {
            if v.end_pos > start && v.pos < end {
                let mut cloned = v.clone();
                if cloned.chrom.is_empty() {
                    cloned.chrom = self.contig_name.clone();
                }
                out.push(cloned);
                if out.len() >= max_variants {
                    break;
                }
            }
        }
        out
    }

    pub fn query_bins(&self, start: u64, end: u64, num_bins: usize) -> Vec<VcfCallBin> {
        let num_bins = num_bins.max(1);
        let span = end.saturating_sub(start).max(1);
        let mut bins = Vec::with_capacity(num_bins);
        for i in 0..num_bins {
            let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
            let b_end = start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64;
            bins.push(VcfCallBin {
                start: b_start,
                end: b_end.max(b_start + 1),
                count: 0,
                snv_count: 0,
                ins_count: 0,
                del_count: 0,
                is_approx: false,
            });
        }
        if self.variants.is_empty() || end <= start {
            return bins;
        }
        let first_idx = self.prefix_max_end.partition_point(|&max_end| max_end <= start);
        let upper_idx = self.variants.partition_point(|v| v.pos < end);
        if first_idx >= upper_idx {
            return bins;
        }
        for v in &self.variants[first_idx..upper_idx] {
            if v.end_pos > start && v.pos < end {
                let rel = v.pos.saturating_sub(start).min(span.saturating_sub(1));
                let bin_idx = ((rel as u128 * num_bins as u128) / span as u128) as usize;
                if let Some(b) = bins.get_mut(bin_idx.min(num_bins - 1)) {
                    b.count += 1;
                    match v.variant_type.as_str() {
                        "Insertion" => b.ins_count += 1,
                        "Deletion" => b.del_count += 1,
                        _ => b.snv_count += 1,
                    }
                }
            }
        }
        bins
    }
}

/// In-memory indexed VCF dataset for `.vcf` or `.vcf.gz` files lacking a `.tbi` index.
#[derive(Debug, Clone, Default)]
pub struct VcfInMemoryIndex {
    pub by_contig: HashMap<String, ContigVcfVariants>,
    pub sample_name: Option<String>,
    pub info_schema: Vec<VcfInfoFieldMeta>,
    pub format_schema: Vec<VcfInfoFieldMeta>,
    pub filter_ids: Vec<String>,
    pub has_qual: bool,
    pub contig_lengths: Vec<(String, u64)>,
    pub reference_hint: Option<String>,
}

impl VcfInMemoryIndex {
    pub fn from_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut buf = BufReader::with_capacity(64 * 1024, reader);
        let peek = buf.fill_buf()?;
        if is_bcf_magic(peek) {
            let mut magic = [0u8; 5];
            buf.read_exact(&mut magic)?;
            let mut len_bytes = [0u8; 4];
            buf.read_exact(&mut len_bytes)?;
            let l_text = u32::from_le_bytes(len_bytes) as usize;
            if l_text > 64 * 1024 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BCF header exceeds 64 MiB",
                ));
            }
            let mut hdr_buf = vec![0u8; l_text];
            if l_text > 0 {
                buf.read_exact(&mut hdr_buf)?;
            }
            let (mut header_meta, dict) = parse_bcf_header_text(&String::from_utf8_lossy(&hdr_buf));
            let mut raw_map: HashMap<String, Vec<VcfVariantRecord>> = HashMap::new();
            let mut observed_merged_count = 0usize;
            let mut shared_buf = Vec::with_capacity(256);
            let mut indiv_buf = Vec::with_capacity(256);
            while let Some((_, mut rec)) =
                read_bcf_record(&mut buf, &dict, &mut shared_buf, &mut indiv_buf)?
            {
                if observed_merged_count < 2_000 {
                    merge_observed_record_into_header_meta(&mut header_meta, &rec);
                    observed_merged_count += 1;
                }
                let chrom_key = std::mem::take(&mut rec.chrom);
                if let Some(vec) = raw_map.get_mut(&chrom_key) {
                    vec.push(rec);
                } else {
                    raw_map.insert(chrom_key, vec![rec]);
                }
            }
            let by_contig = raw_map
                .into_iter()
                .map(|(k, v)| {
                    let table = ContigVcfVariants::from_unsorted(k.clone(), v);
                    (k, table)
                })
                .collect();
            return Ok(Self {
                by_contig,
                sample_name: header_meta.sample_name,
                info_schema: header_meta.info_schema,
                format_schema: header_meta.format_schema,
                filter_ids: header_meta.filter_ids,
                has_qual: header_meta.has_qual,
                contig_lengths: header_meta.contig_lengths,
                reference_hint: header_meta.reference_hint,
            });
        }

        let mut raw_map: HashMap<String, Vec<VcfVariantRecord>> = HashMap::new();
        let mut header_meta = VcfHeaderMeta::default();
        let mut observed_merged_count = 0usize;
        let mut line = String::with_capacity(512);
        loop {
            line.clear();
            let n = buf.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if line.starts_with("##") || line.starts_with("#CHROM\t") {
                apply_vcf_header_line_to_meta_and_bcf(&line, &mut header_meta, None);
                continue;
            }
            if let Some(mut rec) = parse_vcf_line(&line) {
                if observed_merged_count < 2_000 {
                    merge_observed_record_into_header_meta(&mut header_meta, &rec);
                    observed_merged_count += 1;
                }
                let chrom_key = std::mem::take(&mut rec.chrom);
                if let Some(vec) = raw_map.get_mut(&chrom_key) {
                    vec.push(rec);
                } else {
                    raw_map.insert(chrom_key, vec![rec]);
                }
            }
        }
        let by_contig = raw_map
            .into_iter()
            .map(|(k, v)| {
                let table = ContigVcfVariants::from_unsorted(k.clone(), v);
                (k, table)
            })
            .collect();
        Ok(Self {
            by_contig,
            sample_name: header_meta.sample_name,
            info_schema: header_meta.info_schema,
            format_schema: header_meta.format_schema,
            filter_ids: header_meta.filter_ids,
            has_qual: header_meta.has_qual,
            contig_lengths: header_meta.contig_lengths,
            reference_hint: header_meta.reference_hint,
        })
    }

    pub fn load_from_uri(uri: &str) -> io::Result<(Self, IoStats)> {
        let resolved = normalize_gcs_path(uri);
        let (raw_bytes, stats) = read_entire_file(uri)?;
        let is_gz = resolved.ends_with(".gz")
            || resolved.ends_with(".bgz")
            || (raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b);
        let index = if is_gz {
            let decoder = MultiGzDecoder::new(&raw_bytes[..]);
            Self::from_reader(decoder)?
        } else {
            Self::from_reader(&raw_bytes[..])?
        };
        Ok((index, stats))
    }

    pub fn query_region(
        &self,
        contig: &str,
        start: u64,
        end: u64,
        max_variants: usize,
    ) -> Vec<VcfVariantRecord> {
        if let Some(table) = self.find_contig_table(contig) {
            return table.query(start, end, max_variants);
        }
        Vec::new()
    }

    pub fn query_bins(
        &self,
        contig: &str,
        start: u64,
        end: u64,
        num_bins: usize,
    ) -> Vec<VcfCallBin> {
        if let Some(table) = self.find_contig_table(contig) {
            return table.query_bins(start, end, num_bins);
        }
        let num_bins = num_bins.max(1);
        let span = end.saturating_sub(start).max(1);
        (0..num_bins)
            .map(|i| {
                let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
                let b_end = start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64;
                VcfCallBin {
                    start: b_start,
                    end: b_end.max(b_start + 1),
                    count: 0,
                    snv_count: 0,
                    ins_count: 0,
                    del_count: 0,
                    is_approx: false,
                }
            })
            .collect()
    }

    fn find_contig_table(&self, contig: &str) -> Option<&ContigVcfVariants> {
        let q = contig.trim();
        if let Some(table) = self.by_contig.get(q) {
            return Some(table);
        }
        let alt = if let Some(stripped) = q.strip_prefix("chr") {
            stripped.to_string()
        } else {
            format!("chr{q}")
        };
        if let Some(table) = self.by_contig.get(&alt) {
            return Some(table);
        }
        let target_key = crate::bigwig::canonical_chrom_key(q);
        self.by_contig
            .iter()
            .find(|(name, _)| crate::bigwig::canonical_chrom_key(name) == target_key)
            .map(|(_, table)| table)
    }

    /// Returns observed `(chrom, max_end_bp)` pairs across all in-memory VCF contigs.
    pub fn observed_chrom_max_ends(&self) -> Vec<(String, u64)> {
        if !self.contig_lengths.is_empty() {
            return self.contig_lengths.clone();
        }
        let mut names: Vec<&String> = self.by_contig.keys().collect();
        names.sort();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if let Some(table) = self.by_contig.get(name) {
                let max_end = table.prefix_max_end.last().copied().unwrap_or(0);
                if max_end > 0 {
                    let padded = max_end.saturating_add((max_end / 20).max(1_000));
                    out.push((name.clone(), padded));
                }
            }
        }
        out
    }

    /// Aggregates exact SNV/Insertion/Deletion variant density bins across all primary chromosomes
    /// in `chroms` for Genome-Wide View (`contig == "all"`).
    pub fn query_whole_genome_bins(
        &self,
        chroms: &[crate::GenomeChromSpan],
        target_bins: usize,
    ) -> Vec<VcfCallBin> {
        if chroms.is_empty() {
            return Vec::new();
        }
        let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);
        let mut out = Vec::with_capacity(alloc.iter().sum());
        for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
            for mut b in self.query_bins(&chrom.name, 0, chrom.length, n_bins) {
                b.start = chrom.offset.saturating_add(b.start);
                b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                out.push(b);
            }
        }
        out
    }

    /// Queries an in-memory VCF across all primary chromosomes in `chroms` for Genome-Wide View
    /// (`contig == "all"`), returning exact shifted `VcfVariantRecord`s when total overlapping
    /// variants `<= max_compact_variants` alongside proportional `VcfCallBin`s across `chroms`.
    pub fn query_whole_genome(
        &self,
        chroms: &[crate::GenomeChromSpan],
        max_compact_variants: usize,
        target_bins: usize,
    ) -> (Vec<VcfVariantRecord>, Vec<VcfCallBin>) {
        if chroms.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let bins = self.query_whole_genome_bins(chroms, target_bins);
        if max_compact_variants == 0 {
            return (Vec::new(), bins);
        }
        let total_count: usize = chroms
            .iter()
            .map(|c| self.find_contig_table(&c.name).map_or(0, |t| t.variants.len()))
            .sum();
        if total_count <= max_compact_variants {
            let mut shifted = Vec::with_capacity(total_count);
            for chrom in chroms {
                if let Some(table) = self.find_contig_table(&chrom.name) {
                    for v in &table.variants {
                        if v.end_pos > 0 && v.pos < chrom.length {
                            shifted.push(shift_vcf_variant_to_genome(v.clone(), chrom));
                        }
                    }
                }
            }
            (shifted, bins)
        } else {
            (Vec::new(), bins)
        }
    }
}

/// Computes proportional variant call density bins across all primary chromosomes in `chroms` for
/// a Tabix/CSI-indexed `.vcf.gz` or `.bcf` file (`0` network bytes read on multi-megabyte VCFs).
pub fn query_tabix_vcf_whole_genome_bins(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    target_bins: usize,
) -> io::Result<Vec<VcfCallBin>> {
    if chroms.is_empty() {
        return Ok(Vec::new());
    }
    let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);
    let mut out = Vec::with_capacity(alloc.iter().sum());
    let scan_exact = tbi.vcf_file_size > 0 && tbi.vcf_file_size <= 192 * 1024;
    for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
        let local_bins = if scan_exact {
            query_vcf_bins_or_estimate(
                reader,
                tbi,
                &chrom.name,
                chrom.length,
                0,
                chrom.length,
                n_bins,
            )?
        } else {
            tbi.estimate_region_bins(&chrom.name, chrom.length, 0, chrom.length, n_bins)
        };
        for mut b in local_bins {
            b.start = chrom.offset.saturating_add(b.start);
            b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
            out.push(b);
        }
    }
    Ok(out)
}

/// Queries a Tabix/CSI-indexed `.vcf.gz` or `.bcf` file across all primary chromosomes in `chroms`
/// for Genome-Wide View (`contig == "all"`), returning exact shifted variants on compact callsets
/// (`<= 384 KiB` compressed and `<= max_compact_variants` total calls) alongside proportional
/// density bins, and falling back to zero-I/O Tabix virtual-offset bins on larger VCFs.
pub fn query_tabix_vcf_whole_genome(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    max_compact_variants: usize,
    target_bins: usize,
) -> io::Result<(Vec<VcfVariantRecord>, Vec<VcfCallBin>)> {
    if chroms.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    if tbi.vcf_file_size > 0 && tbi.vcf_file_size <= 384 * 1024 && max_compact_variants > 0 {
        let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);
        let mut per_chrom_vars: Vec<Vec<VcfVariantRecord>> = Vec::with_capacity(chroms.len());
        let mut total_vars = 0usize;
        let mut fits_compact = true;
        for chrom in chroms {
            let rem = max_compact_variants.saturating_add(1).saturating_sub(total_vars);
            match query_vcf_region_if_compact(
                reader,
                tbi,
                &chrom.name,
                0,
                chrom.length,
                rem,
                384 * 1024,
            )? {
                Some(vars) if total_vars + vars.len() <= max_compact_variants => {
                    total_vars += vars.len();
                    per_chrom_vars.push(vars);
                }
                _ => {
                    fits_compact = false;
                    break;
                }
            }
        }
        if fits_compact {
            let mut all_shifted = Vec::with_capacity(total_vars);
            let mut all_bins = Vec::with_capacity(alloc.iter().sum());
            for ((chrom, n_bins), vars) in
                chroms.iter().zip(alloc.iter().copied()).zip(per_chrom_vars)
            {
                for mut b in compute_vcf_bins_from_variants(&vars, 0, chrom.length, n_bins) {
                    b.start = chrom.offset.saturating_add(b.start);
                    b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                    all_bins.push(b);
                }
                for v in vars {
                    all_shifted.push(shift_vcf_variant_to_genome(v, chrom));
                }
            }
            return Ok((all_shifted, all_bins));
        }
    }

    let bins = query_tabix_vcf_whole_genome_bins(reader, tbi, chroms, target_bins)?;
    Ok((Vec::new(), bins))
}
