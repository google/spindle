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

//! BigWig (`.bw`, `.bigWig`) binary signal reader and bedGraph/Wiggle (`.bedGraph`, `.bedgraph.gz`,
//! `.wig`) parser with random-access range reads via `CachedRandomAccessFile`.

use crate::bgzf::BgzfReader;
use crate::gcs_io::{get_file_size, normalize_gcs_path, CachedRandomAccessFile, IoStats};
use crate::vcf::TbiIndex;
use byteorder::{BigEndian, ByteOrder, LittleEndian};
use flate2::read::{GzDecoder, ZlibDecoder};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Cursor, Read};

const BIGWIG_MAGIC_LE: u32 = 0x888F_FC26;
const BIGWIG_MAGIC_BE: u32 = 0x26FC_8F88;
pub const BIGBED_MAGIC_LE: u32 = 0x8789_F2EB;
pub const BIGBED_MAGIC_BE: u32 = 0xEBF2_8987;
const BPTREE_MAGIC: u32 = 0x78CA_8C91;
const RTREE_MAGIC: u32 = 0x2468_ACE0;

/// Maximum uncompressed/compressed bedGraph/wig size loaded into memory (`48 MiB`).
pub const MAX_IN_MEMORY_BEDGRAPH_BYTES: u64 = 48 * 1024 * 1024;

/// A single continuous signal interval `[start, end)` (0-based half-open) with a floating-point
/// value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BigWigInterval {
    /// 0-based inclusive start coordinate.
    #[serde(alias = "pos")]
    pub start: u64,
    /// 0-based exclusive end coordinate.
    #[serde(alias = "end_pos")]
    pub end: u64,
    /// Signal value across `[start, end)`.
    pub value: f32,
}

/// Summary and binned/interval values for a BigWig or bedGraph query over `[start, end)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BigWigRegionResult {
    pub intervals: Vec<BigWigInterval>,
    /// Fixed-width bins across the requested `[start, end)` window (`NaN`/empty bins represented
    /// as `None`).
    pub bins: Vec<Option<f32>>,
    pub min_value: f32,
    pub max_value: f32,
    pub mean_value: f32,
    pub point_count: usize,
}

impl BigWigRegionResult {
    /// Builds a `BigWigRegionResult` from overlapping `intervals` over `[start, end)` with at most
    /// `max_bins` screen bins.
    pub fn from_intervals(
        mut intervals: Vec<BigWigInterval>,
        start: u64,
        end: u64,
        max_bins: usize,
    ) -> Self {
        intervals.retain(|iv| iv.end > start && iv.start < end && iv.value.is_finite());
        intervals.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));

        let window_bp = end.saturating_sub(start).max(1);
        let num_bins = (window_bp as usize).min(max_bins.max(64));
        let mut bin_sums = vec![0.0f64; num_bins];
        let mut bin_weights = vec![0.0f64; num_bins];

        let mut min_value = f32::INFINITY;
        let mut max_value = f32::NEG_INFINITY;
        let mut weighted_sum = 0.0f64;
        let mut total_weight = 0.0f64;

        for iv in &intervals {
            let ov_start = iv.start.max(start);
            let ov_end = iv.end.min(end);
            if ov_end <= ov_start {
                continue;
            }
            let span = (ov_end - ov_start) as f64;
            min_value = min_value.min(iv.value);
            max_value = max_value.max(iv.value);
            weighted_sum += (iv.value as f64) * span;
            total_weight += span;

            let b_start =
                (((ov_start - start) as u128 * num_bins as u128) / window_bp as u128) as usize;
            let b_end = ((((ov_end - start).saturating_sub(1)) as u128 * num_bins as u128)
                / window_bp as u128) as usize;
            let b0 = b_start.min(num_bins - 1);
            let b1 = b_end.min(num_bins - 1);
            let per_bin_w = (span / ((b1 - b0 + 1) as f64)).max(1.0);
            for b in b0..=b1 {
                bin_sums[b] += (iv.value as f64) * per_bin_w;
                bin_weights[b] += per_bin_w;
            }
        }

        let bins: Vec<Option<f32>> = bin_sums
            .into_iter()
            .zip(bin_weights)
            .map(|(s, w)| if w > 0.0 { Some((s / w) as f32) } else { None })
            .collect();

        let point_count = intervals.len();
        if point_count == 0 || !min_value.is_finite() {
            min_value = 0.0;
            max_value = 0.0;
        }
        let mean_value =
            if total_weight > 0.0 { (weighted_sum / total_weight) as f32 } else { 0.0 };

        // Coalesce adjacent intervals when zoomed out (> 4,000 intervals) so JSON payload stays
        // compact without leaving gaps between 1-bp fixedStep/variableStep points.
        if intervals.len() > 4_000 {
            let step = ((intervals.len() + 3_999) / 4_000).max(1);
            let mut merged = Vec::with_capacity(4_000);
            for chunk in intervals.chunks(step) {
                if let (Some(first), Some(last)) = (chunk.first(), chunk.last()) {
                    let mut w_sum = 0.0f64;
                    let mut w_tot = 0.0f64;
                    for iv in chunk {
                        let w = (iv.end.saturating_sub(iv.start)).max(1) as f64;
                        w_sum += (iv.value as f64) * w;
                        w_tot += w;
                    }
                    let val = if w_tot > 0.0 { (w_sum / w_tot) as f32 } else { first.value };
                    merged.push(BigWigInterval {
                        start: first.start,
                        end: last.end.max(first.start + 1),
                        value: val,
                    });
                }
            }
            intervals = merged;
        }

        Self { intervals, bins, min_value, max_value, mean_value, point_count }
    }
}

pub fn canonical_chrom_key(name: &str) -> String {
    let trimmed = name.trim();
    let stripped = trimmed
        .strip_prefix("chr")
        .or_else(|| trimmed.strip_prefix("CHR"))
        .or_else(|| trimmed.strip_prefix("Chr"))
        .unwrap_or(trimmed);
    let lower = stripped.to_ascii_lowercase();
    let base_acc = lower.split('.').next().unwrap_or(&lower);
    // Human GRCh37 / GRCh38 / T2T-CHM13 RefSeq accession aliases: NC_000001..NC_000022 are
    // chromosomes 1..22, NC_000023 is X, NC_000024 is Y, and NC_012920 is the mitochondrion.
    // (Mouse uses NC_000067..NC_000087 below, so the ranges do not overlap.)
    if let Some(num) = base_acc.strip_prefix("nc_0000").and_then(|d| d.parse::<u32>().ok()) {
        match num {
            1..=22 => return num.to_string(),
            23 => return "x".to_string(),
            24 => return "y".to_string(),
            _ => {}
        }
    }
    match base_acc {
        "m" | "mt" | "mtdna" | "nc_012920" => "mt".to_string(),
        // C. elegans WBcel235 / ce11 RefSeq accession aliases (GCF_000002985.6)
        "nc_003279" => "i".to_string(),
        "nc_003280" => "ii".to_string(),
        "nc_003281" => "iii".to_string(),
        "nc_003282" => "iv".to_string(),
        "nc_003283" => "v".to_string(),
        "nc_003284" => "x".to_string(),
        "nc_001328" => "mt".to_string(),
        // Drosophila melanogaster BDGP6 / dm6 RefSeq accession aliases (GCF_000001215.4)
        "nt_033779" => "2l".to_string(),
        "nt_033778" => "2r".to_string(),
        "nt_037436" => "3l".to_string(),
        "nt_033777" => "3r".to_string(),
        "nc_004353" => "4".to_string(),
        "nc_004354" => "x".to_string(),
        "nc_024512" => "y".to_string(),
        "nc_024511" => "mt".to_string(),
        // Saccharomyces cerevisiae R64 / sacCer3 RefSeq accession aliases (GCF_000146045.2)
        "nc_001133" => "i".to_string(),
        "nc_001134" => "ii".to_string(),
        "nc_001135" => "iii".to_string(),
        "nc_001136" => "iv".to_string(),
        "nc_001137" => "v".to_string(),
        "nc_001138" => "vi".to_string(),
        "nc_001139" => "vii".to_string(),
        "nc_001140" => "viii".to_string(),
        "nc_001141" => "ix".to_string(),
        "nc_001142" => "x".to_string(),
        "nc_001143" => "xi".to_string(),
        "nc_001144" => "xii".to_string(),
        "nc_001145" => "xiii".to_string(),
        "nc_001146" => "xiv".to_string(),
        "nc_001147" => "xv".to_string(),
        "nc_001148" => "xvi".to_string(),
        "nc_001224" => "mt".to_string(),
        // Mus musculus GRCm39 / mm39 RefSeq accession aliases (GCF_000001635.27)
        "nc_000067" => "1".to_string(),
        "nc_000068" => "2".to_string(),
        "nc_000069" => "3".to_string(),
        "nc_000070" => "4".to_string(),
        "nc_000071" => "5".to_string(),
        "nc_000072" => "6".to_string(),
        "nc_000073" => "7".to_string(),
        "nc_000074" => "8".to_string(),
        "nc_000075" => "9".to_string(),
        "nc_000076" => "10".to_string(),
        "nc_000077" => "11".to_string(),
        "nc_000078" => "12".to_string(),
        "nc_000079" => "13".to_string(),
        "nc_000080" => "14".to_string(),
        "nc_000081" => "15".to_string(),
        "nc_000082" => "16".to_string(),
        "nc_000083" => "17".to_string(),
        "nc_000084" => "18".to_string(),
        "nc_000085" => "19".to_string(),
        "nc_000086" => "x".to_string(),
        "nc_000087" => "y".to_string(),
        "nc_005089" => "mt".to_string(),
        // Arabidopsis thaliana TAIR10 RefSeq accession aliases (GCF_000001735.4)
        "nc_003070" => "1".to_string(),
        "nc_003071" => "2".to_string(),
        "nc_003074" => "3".to_string(),
        "nc_003075" => "4".to_string(),
        "nc_003076" => "5".to_string(),
        "nc_037304" => "mt".to_string(),
        "nc_000932" => "pt".to_string(),
        _ => lower,
    }
}

/// Precomputed multi-resolution zoom level descriptor from a binary BigWig/BigBed header.
#[derive(Debug, Clone, Copy)]
pub struct BigWigZoomHeader {
    pub reduction_level: u32,
    pub data_offset: u64,
    pub index_offset: u64,
}

/// Maximum compressed BigBed full-data section size (`28 MiB`) indexed on demand for
/// gene/transcript feature search (`mane.1.0.bb` is `2.2 MiB`; `gencodeV47.bb` is `21.5 MiB`).
pub const MAX_BIGBED_GENE_SEARCH_DATA_BYTES: u64 = 28 * 1024 * 1024;

/// Maximum compressed BigBed full-data section size (`4 MiB`) indexed on demand for generic
/// non-gene BigBed files (skipping large structural-variant callsets such as `hgsvc3.bb`).
pub const MAX_BIGBED_GENERIC_SEARCH_DATA_BYTES: u64 = 4 * 1024 * 1024;

/// Parsed metadata and chromosome B+ tree for a binary BigWig (`.bw`) or BigBed (`.bb`) file.
#[derive(Debug, Clone)]
pub struct BigWigHeaderIndex {
    pub is_big_endian: bool,
    pub is_bigbed: bool,
    pub is_gene_table: bool,
    pub version: u16,
    pub zoom_levels: u16,
    pub chrom_tree_offset: u64,
    pub full_data_offset: u64,
    pub full_index_offset: u64,
    pub field_count: u16,
    pub defined_field_count: u16,
    pub uncompress_buf_size: u32,
    pub zoom_headers: Vec<BigWigZoomHeader>,
    /// Maps chromosome name to `(chrom_id, chrom_size)`.
    pub chroms: Vec<(String, u32, u32)>,
}

impl BigWigHeaderIndex {
    pub fn find_chrom(&self, contig: &str) -> Option<(u32, u32)> {
        let target_key = canonical_chrom_key(contig);
        self.chroms
            .iter()
            .find(|(name, _, _)| name == contig || canonical_chrom_key(name) == target_key)
            .map(|(_, id, sz)| (*id, *sz))
    }

    /// Reads the 64-byte BigWig header, zoom level headers, and chromosome B+ tree from `file`.
    pub fn read_from_file(file: &mut CachedRandomAccessFile) -> io::Result<Self> {
        Self::read_bbi_header(file, false)
    }

    /// Reads the 64-byte BigBed (`.bb`) header, zoom level headers, and chromosome B+ tree from
    /// `file`.
    pub fn read_bigbed_from_file(file: &mut CachedRandomAccessFile) -> io::Result<Self> {
        Self::read_bbi_header(file, true)
    }

    fn read_bbi_header(file: &mut CachedRandomAccessFile, expect_bigbed: bool) -> io::Result<Self> {
        let hdr = file.read_range(0, 64)?;
        if hdr.len() < 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                if expect_bigbed {
                    "BigBed file is shorter than 64-byte header"
                } else {
                    "BigWig file is shorter than 64-byte header"
                },
            ));
        }
        let magic_le = LittleEndian::read_u32(&hdr[0..4]);
        let (is_big_endian, is_bigbed) = if !expect_bigbed && magic_le == BIGWIG_MAGIC_LE {
            (false, false)
        } else if !expect_bigbed && magic_le == BIGWIG_MAGIC_BE {
            (true, false)
        } else if expect_bigbed && magic_le == BIGBED_MAGIC_LE {
            (false, true)
        } else if expect_bigbed && magic_le == BIGBED_MAGIC_BE {
            (true, true)
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                if expect_bigbed {
                    format!("Invalid BigBed magic 0x{magic_le:08x}")
                } else {
                    format!("Invalid BigWig magic 0x{magic_le:08x}")
                },
            ));
        };

        let read_u16 = |b: &[u8]| -> u16 {
            if is_big_endian {
                BigEndian::read_u16(b)
            } else {
                LittleEndian::read_u16(b)
            }
        };
        let read_u32 = |b: &[u8]| -> u32 {
            if is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let read_u64 = |b: &[u8]| -> u64 {
            if is_big_endian {
                BigEndian::read_u64(b)
            } else {
                LittleEndian::read_u64(b)
            }
        };

        let version = read_u16(&hdr[4..6]);
        let zoom_levels = read_u16(&hdr[6..8]);
        let chrom_tree_offset = read_u64(&hdr[8..16]);
        let full_data_offset = read_u64(&hdr[16..24]);
        let full_index_offset = read_u64(&hdr[24..32]);
        let field_count = read_u16(&hdr[32..34]);
        let defined_field_count = read_u16(&hdr[34..36]);
        let auto_sql_offset = read_u64(&hdr[36..44]);
        let uncompress_buf_size = read_u32(&hdr[52..56]);

        let mut is_gene_table = is_bigbed && defined_field_count >= 12;
        if is_bigbed && !is_gene_table && auto_sql_offset > 0 {
            if let Ok(as_bytes) = file.read_range(auto_sql_offset, 512) {
                let nul_pos = as_bytes.iter().position(|&b| b == 0).unwrap_or(as_bytes.len());
                let as_lower = String::from_utf8_lossy(&as_bytes[..nul_pos]).to_ascii_lowercase();
                if as_lower.contains("genepred")
                    || as_lower.contains("ensembl")
                    || as_lower.contains("bigcat")
                    || as_lower.contains("transcript")
                    || as_lower.contains("gene symbol")
                {
                    is_gene_table = true;
                }
            }
        }

        let mut zoom_headers = Vec::new();
        let num_zooms = (zoom_levels as usize).min(32);
        if num_zooms > 0
            && (chrom_tree_offset == 0 || 64 + (num_zooms as u64) * 24 <= chrom_tree_offset)
        {
            if let Ok(z_bytes) = file.read_range(64, num_zooms * 24) {
                for z in 0..num_zooms {
                    let off = z * 24;
                    if off + 24 > z_bytes.len() {
                        break;
                    }
                    let reduction_level = read_u32(&z_bytes[off..off + 4]);
                    let data_offset = read_u64(&z_bytes[off + 8..off + 16]);
                    let index_offset = read_u64(&z_bytes[off + 16..off + 24]);
                    if reduction_level > 0 && index_offset > 0 {
                        zoom_headers.push(BigWigZoomHeader {
                            reduction_level,
                            data_offset,
                            index_offset,
                        });
                    }
                }
            }
        }

        let mut chroms = Vec::new();
        if chrom_tree_offset > 0 {
            let tree_hdr = file.read_range(chrom_tree_offset, 32)?;
            if tree_hdr.len() >= 32 {
                let tree_magic = read_u32(&tree_hdr[0..4]);
                if tree_magic == BPTREE_MAGIC {
                    let key_size = read_u32(&tree_hdr[8..12]) as usize;
                    let val_size = read_u32(&tree_hdr[12..16]) as usize;
                    if key_size > 0 && key_size <= 1024 && val_size == 8 {
                        Self::walk_bptree_node(
                            file,
                            chrom_tree_offset + 32,
                            key_size,
                            is_big_endian,
                            &mut chroms,
                            0,
                        )?;
                    }
                }
            }
        }

        Ok(Self {
            is_big_endian,
            is_bigbed,
            is_gene_table,
            version,
            zoom_levels,
            chrom_tree_offset,
            full_data_offset,
            full_index_offset,
            field_count,
            defined_field_count,
            uncompress_buf_size,
            zoom_headers,
            chroms,
        })
    }

    fn walk_bptree_node(
        file: &mut CachedRandomAccessFile,
        node_offset: u64,
        key_size: usize,
        is_big_endian: bool,
        out: &mut Vec<(String, u32, u32)>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 16 || out.len() > 100_000 {
            return Ok(());
        }
        let node_hdr = file.read_range(node_offset, 4)?;
        if node_hdr.len() < 4 {
            return Ok(());
        }
        let is_leaf = node_hdr[0] != 0;
        let count = if is_big_endian {
            BigEndian::read_u16(&node_hdr[2..4])
        } else {
            LittleEndian::read_u16(&node_hdr[2..4])
        } as usize;

        let item_size = key_size + 8;
        let payload = file.read_range(node_offset + 4, count * item_size)?;
        if payload.len() < count * item_size {
            return Ok(());
        }

        if is_leaf {
            for i in 0..count {
                let base = i * item_size;
                let key_bytes = &payload[base..base + key_size];
                let nul_pos = key_bytes.iter().position(|&b| b == 0).unwrap_or(key_size);
                let name = String::from_utf8_lossy(&key_bytes[..nul_pos]).trim().to_string();
                let val_bytes = &payload[base + key_size..base + item_size];
                let (chrom_id, chrom_size) = if is_big_endian {
                    (BigEndian::read_u32(&val_bytes[0..4]), BigEndian::read_u32(&val_bytes[4..8]))
                } else {
                    (
                        LittleEndian::read_u32(&val_bytes[0..4]),
                        LittleEndian::read_u32(&val_bytes[4..8]),
                    )
                };
                if !name.is_empty() {
                    out.push((name, chrom_id, chrom_size));
                }
            }
        } else {
            let mut child_offsets = Vec::with_capacity(count);
            for i in 0..count {
                let base = i * item_size;
                let child_off = if is_big_endian {
                    BigEndian::read_u64(&payload[base + key_size..base + item_size])
                } else {
                    LittleEndian::read_u64(&payload[base + key_size..base + item_size])
                };
                if child_off > 0 {
                    child_offsets.push(child_off);
                }
            }
            for child_off in child_offsets {
                Self::walk_bptree_node(file, child_off, key_size, is_big_endian, out, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Queries the binary BigWig R-tree (automatically selecting a precomputed zoom level when
    /// viewing large genomic windows) and decodes all signal intervals overlapping
    /// `contig:start-end` (0-based half-open `[start, end)`).
    pub fn query_region(
        &self,
        file: &mut CachedRandomAccessFile,
        contig: &str,
        start: u64,
        end: u64,
    ) -> io::Result<BigWigRegionResult> {
        let Some((chrom_id, _)) = self.find_chrom(contig) else {
            return Ok(BigWigRegionResult::default());
        };
        if self.full_index_offset == 0 || start >= end {
            return Ok(BigWigRegionResult::default());
        }

        let window_bp = end.saturating_sub(start);
        if window_bp >= 32_768 && !self.zoom_headers.is_empty() {
            let max_reduction = (window_bp / 256).max(1) as u32;
            let chosen_zoom = self
                .zoom_headers
                .iter()
                .filter(|z| z.reduction_level <= max_reduction)
                .max_by_key(|z| z.reduction_level)
                .or_else(|| {
                    if window_bp >= 131_072 {
                        self.zoom_headers.iter().min_by_key(|z| z.reduction_level)
                    } else {
                        None
                    }
                });
            if let Some(zh) = chosen_zoom {
                if let Ok(zoom_ivs) =
                    self.query_zoom_rtree(file, zh.index_offset, chrom_id, start, end)
                {
                    if !zoom_ivs.is_empty() {
                        return Ok(BigWigRegionResult::from_intervals(zoom_ivs, start, end, 512));
                    }
                }
            }
        }

        let rtree_hdr = file.read_range(self.full_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(BigWigRegionResult::default());
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid BigWig R-tree magic 0x{rtree_magic:08x}"),
            ));
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_node(
            file,
            self.full_index_offset + 48,
            chrom_id,
            start as u32,
            end.min(u32::MAX as u64) as u32,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;

        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();

        let mut intervals = Vec::new();
        let mut decomp_buf = Vec::new();
        for (data_offset, data_size) in blocks {
            if data_size == 0 || data_size > 16 * 1024 * 1024 {
                continue;
            }
            let raw = file.read_range(data_offset, data_size as usize)?;
            let section_bytes: &[u8] = if self.uncompress_buf_size > 0 {
                decomp_buf.clear();
                let mut z = ZlibDecoder::new(Cursor::new(&raw));
                if z.read_to_end(&mut decomp_buf).is_err() {
                    &raw
                } else {
                    &decomp_buf
                }
            } else {
                &raw
            };

            Self::parse_section_bytes(
                section_bytes,
                chrom_id,
                start,
                end,
                self.is_big_endian,
                &mut intervals,
            );
        }

        Ok(BigWigRegionResult::from_intervals(intervals, start, end, 512))
    }

    fn query_zoom_rtree(
        &self,
        file: &mut CachedRandomAccessFile,
        zoom_index_offset: u64,
        chrom_id: u32,
        start: u64,
        end: u64,
    ) -> io::Result<Vec<BigWigInterval>> {
        let rtree_hdr = file.read_range(zoom_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(Vec::new());
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Ok(Vec::new());
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_node(
            file,
            zoom_index_offset + 48,
            chrom_id,
            start as u32,
            end.min(u32::MAX as u64) as u32,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;
        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();

        let read_u32 = |b: &[u8]| -> u32 {
            if self.is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let read_f32 = |b: &[u8]| -> f32 {
            if self.is_big_endian {
                BigEndian::read_f32(b)
            } else {
                LittleEndian::read_f32(b)
            }
        };

        let mut intervals = Vec::new();
        let mut decomp_buf = Vec::new();
        for (data_offset, data_size) in blocks {
            if data_size == 0 || data_size > 16 * 1024 * 1024 {
                continue;
            }
            let raw = file.read_range(data_offset, data_size as usize)?;
            let buf: &[u8] = if self.uncompress_buf_size > 0 {
                decomp_buf.clear();
                let mut z = ZlibDecoder::new(Cursor::new(&raw));
                if z.read_to_end(&mut decomp_buf).is_err() {
                    &raw
                } else {
                    &decomp_buf
                }
            } else {
                &raw
            };
            let count = buf.len() / 32;
            for i in 0..count {
                let off = i * 32;
                let rec_chr = read_u32(&buf[off..off + 4]);
                if rec_chr != chrom_id {
                    continue;
                }
                let iv_s = read_u32(&buf[off + 4..off + 8]) as u64;
                let iv_e = read_u32(&buf[off + 8..off + 12]) as u64;
                if iv_e <= start || iv_s >= end || iv_e <= iv_s {
                    continue;
                }
                let valid_count = read_u32(&buf[off + 12..off + 16]);
                let sum_data = read_f32(&buf[off + 24..off + 28]);
                let mean_val = if valid_count > 0 {
                    sum_data / (valid_count as f32)
                } else {
                    read_f32(&buf[off + 16..off + 20])
                };
                if mean_val.is_finite() {
                    intervals.push(BigWigInterval { start: iv_s, end: iv_e, value: mean_val });
                }
            }
        }
        Ok(intervals)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_rtree_node(
        file: &mut CachedRandomAccessFile,
        node_offset: u64,
        chrom_id: u32,
        start: u32,
        end: u32,
        is_big_endian: bool,
        blocks: &mut Vec<(u64, u64)>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 16 || blocks.len() > 256 {
            return Ok(());
        }
        let hdr = file.read_range(node_offset, 4)?;
        if hdr.len() < 4 {
            return Ok(());
        }
        let is_leaf = hdr[0] != 0;
        let count = if is_big_endian {
            BigEndian::read_u16(&hdr[2..4])
        } else {
            LittleEndian::read_u16(&hdr[2..4])
        } as usize;

        let item_size = if is_leaf { 32 } else { 24 };
        let payload = file.read_range(node_offset + 4, count * item_size)?;
        if payload.len() < count * item_size {
            return Ok(());
        }

        let read_u32 = |b: &[u8]| -> u32 {
            if is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let read_u64 = |b: &[u8]| -> u64 {
            if is_big_endian {
                BigEndian::read_u64(b)
            } else {
                LittleEndian::read_u64(b)
            }
        };

        let overlaps = |s_chr: u32, s_base: u32, e_chr: u32, e_base: u32| -> bool {
            if chrom_id < s_chr || chrom_id > e_chr {
                return false;
            }
            if chrom_id == s_chr && end <= s_base {
                return false;
            }
            if chrom_id == e_chr && start >= e_base {
                return false;
            }
            true
        };

        if is_leaf {
            for i in 0..count {
                let base = i * 32;
                let s_chr = read_u32(&payload[base..base + 4]);
                let s_base = read_u32(&payload[base + 4..base + 8]);
                let e_chr = read_u32(&payload[base + 8..base + 12]);
                let e_base = read_u32(&payload[base + 12..base + 16]);
                if overlaps(s_chr, s_base, e_chr, e_base) {
                    let data_off = read_u64(&payload[base + 16..base + 24]);
                    let data_sz = read_u64(&payload[base + 24..base + 32]);
                    blocks.push((data_off, data_sz));
                }
            }
        } else {
            let mut child_offsets = Vec::new();
            for i in 0..count {
                let base = i * 24;
                let s_chr = read_u32(&payload[base..base + 4]);
                let s_base = read_u32(&payload[base + 4..base + 8]);
                let e_chr = read_u32(&payload[base + 8..base + 12]);
                let e_base = read_u32(&payload[base + 12..base + 16]);
                if overlaps(s_chr, s_base, e_chr, e_base) {
                    let child_off = read_u64(&payload[base + 16..base + 24]);
                    if child_off > 0 {
                        child_offsets.push(child_off);
                    }
                }
            }
            for child_off in child_offsets {
                Self::walk_rtree_node(
                    file,
                    child_off,
                    chrom_id,
                    start,
                    end,
                    is_big_endian,
                    blocks,
                    depth + 1,
                )?;
            }
        }
        Ok(())
    }

    fn parse_section_bytes(
        buf: &[u8],
        target_chrom_id: u32,
        start: u64,
        end: u64,
        is_big_endian: bool,
        out: &mut Vec<BigWigInterval>,
    ) {
        if buf.len() < 24 {
            return;
        }
        let read_u16 = |b: &[u8]| -> u16 {
            if is_big_endian {
                BigEndian::read_u16(b)
            } else {
                LittleEndian::read_u16(b)
            }
        };
        let read_u32 = |b: &[u8]| -> u32 {
            if is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let read_f32 = |b: &[u8]| -> f32 {
            if is_big_endian {
                BigEndian::read_f32(b)
            } else {
                LittleEndian::read_f32(b)
            }
        };

        let sec_chrom_id = read_u32(&buf[0..4]);
        if sec_chrom_id != target_chrom_id {
            return;
        }
        let chrom_start = read_u32(&buf[4..8]) as u64;
        let _chrom_end = read_u32(&buf[8..12]) as u64;
        let item_step = read_u32(&buf[12..16]).max(1) as u64;
        let item_span = read_u32(&buf[16..20]).max(1) as u64;
        let section_type = buf[20];
        let item_count = read_u16(&buf[22..24]) as usize;
        let body = &buf[24..];

        match section_type {
            1 => {
                // bedGraph section: (start: u32, end: u32, val: f32) = 12 bytes
                for i in 0..item_count {
                    let off = i * 12;
                    if off + 12 > body.len() {
                        break;
                    }
                    let iv_s = read_u32(&body[off..off + 4]) as u64;
                    let iv_e = read_u32(&body[off + 4..off + 8]) as u64;
                    let val = read_f32(&body[off + 8..off + 12]);
                    if iv_e > start && iv_s < end && iv_e > iv_s {
                        out.push(BigWigInterval { start: iv_s, end: iv_e, value: val });
                    }
                }
            }
            2 => {
                // variableStep section: (start: u32, val: f32) = 8 bytes
                for i in 0..item_count {
                    let off = i * 8;
                    if off + 8 > body.len() {
                        break;
                    }
                    let iv_s = read_u32(&body[off..off + 4]) as u64;
                    let iv_e = iv_s + item_span;
                    let val = read_f32(&body[off + 4..off + 8]);
                    if iv_e > start && iv_s < end {
                        out.push(BigWigInterval { start: iv_s, end: iv_e, value: val });
                    }
                }
            }
            3 => {
                // fixedStep section: (val: f32) = 4 bytes
                for i in 0..item_count {
                    let off = i * 4;
                    if off + 4 > body.len() {
                        break;
                    }
                    let iv_s = chrom_start + (i as u64) * item_step;
                    let iv_e = iv_s + item_span;
                    let val = read_f32(&body[off..off + 4]);
                    if iv_e > start && iv_s < end {
                        out.push(BigWigInterval { start: iv_s, end: iv_e, value: val });
                    }
                }
            }
            _ => {}
        }
    }

    /// Queries the binary BigBed (`.bb`) R-tree and decodes all BED/gene records overlapping
    /// `contig:start-end` (0-based half-open `[start, end)`), up to `max_intervals`.
    pub fn query_bigbed_region(
        &self,
        file: &mut CachedRandomAccessFile,
        contig: &str,
        start: u64,
        end: u64,
        max_intervals: usize,
    ) -> io::Result<Vec<crate::bed::BedIntervalRecord>> {
        let Some((chrom_id, _)) = self.find_chrom(contig) else {
            return Ok(Vec::new());
        };
        if self.full_index_offset == 0 || start >= end || max_intervals == 0 {
            return Ok(Vec::new());
        }

        let rtree_hdr = file.read_range(self.full_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(Vec::new());
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid BigBed R-tree magic 0x{rtree_magic:08x}"),
            ));
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_node(
            file,
            self.full_index_offset + 48,
            chrom_id,
            start as u32,
            end.min(u32::MAX as u64) as u32,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;

        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();

        let mut intervals = Vec::new();
        let mut decomp_buf = Vec::new();
        for (data_offset, data_size) in blocks {
            if intervals.len() >= max_intervals {
                break;
            }
            if data_size == 0 || data_size > 16 * 1024 * 1024 {
                continue;
            }
            let raw = file.read_range(data_offset, data_size as usize)?;
            let section_bytes: &[u8] = if self.uncompress_buf_size > 0 {
                decomp_buf.clear();
                let mut z = ZlibDecoder::new(Cursor::new(&raw));
                if z.read_to_end(&mut decomp_buf).is_err() {
                    &raw
                } else {
                    &decomp_buf
                }
            } else {
                &raw
            };

            Self::parse_bigbed_block_bytes(
                section_bytes,
                chrom_id,
                contig,
                start,
                end,
                self.is_big_endian,
                max_intervals,
                &mut intervals,
            );
        }

        Ok(intervals)
    }

    /// Queries the binary BigBed (`.bb`) R-tree over `contig:start-end` (`[start, end)`) only when
    /// overlapping R-tree leaf blocks total at most `max_compressed_bytes` and the decoded record
    /// count does not exceed `max_intervals`.
    ///
    /// Returns `Ok(Some(intervals))` when complete within both budgets (coalescing nearby leaf
    /// blocks to minimize HTTP Range requests on whole-chromosome gene tracks like `mane.1.0.bb`),
    /// or `Ok(None)` when leaf blocks exceed `max_compressed_bytes` or intervals exceed
    /// `max_intervals` so callers can fall back to whole-window density bins instead of rendering a
    /// truncated slice.
    pub fn query_bigbed_region_if_compact(
        &self,
        file: &mut CachedRandomAccessFile,
        contig: &str,
        start: u64,
        end: u64,
        max_intervals: usize,
        max_compressed_bytes: u64,
    ) -> io::Result<Option<Vec<crate::bed::BedIntervalRecord>>> {
        let Some((chrom_id, _)) = self.find_chrom(contig) else {
            return Ok(Some(Vec::new()));
        };
        if self.full_index_offset == 0 || start >= end {
            return Ok(Some(Vec::new()));
        }
        if max_intervals == 0 {
            return Ok(None);
        }

        let rtree_hdr = file.read_range(self.full_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(Some(Vec::new()));
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid BigBed R-tree magic 0x{rtree_magic:08x}"),
            ));
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_node(
            file,
            self.full_index_offset + 48,
            chrom_id,
            start as u32,
            end.min(u32::MAX as u64) as u32,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;

        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();
        if blocks.is_empty() {
            return Ok(Some(Vec::new()));
        }

        let total_leaf_bytes: u64 = blocks.iter().map(|&(_, sz)| sz).sum();
        if total_leaf_bytes > max_compressed_bytes {
            return Ok(None);
        }

        let parse_limit = max_intervals.saturating_add(1);
        let mut intervals = Vec::new();
        let mut decomp_buf = Vec::new();
        let mut i = 0usize;
        while i < blocks.len() {
            let batch_start = blocks[i].0;
            let mut batch_end = batch_start.saturating_add(blocks[i].1);
            let mut j = i + 1;
            while j < blocks.len() {
                let (next_off, next_sz) = blocks[j];
                let next_end = next_off.saturating_add(next_sz);
                if next_off.saturating_sub(batch_end) <= 32 * 1024
                    && next_end.saturating_sub(batch_start) <= 1024 * 1024
                {
                    batch_end = batch_end.max(next_end);
                    j += 1;
                } else {
                    break;
                }
            }
            let batch_len = batch_end.saturating_sub(batch_start);
            if batch_len > 0 && batch_len <= 16 * 1024 * 1024 {
                let batch_raw = file.read_range(batch_start, batch_len as usize)?;
                for &(data_offset, data_size) in &blocks[i..j] {
                    if data_size == 0 || data_size > 16 * 1024 * 1024 {
                        continue;
                    }
                    let rel_start = data_offset.saturating_sub(batch_start) as usize;
                    let rel_end = rel_start.saturating_add(data_size as usize);
                    if rel_end > batch_raw.len() {
                        continue;
                    }
                    let raw = &batch_raw[rel_start..rel_end];
                    let section_bytes: &[u8] = if self.uncompress_buf_size > 0 {
                        decomp_buf.clear();
                        let mut z = ZlibDecoder::new(Cursor::new(raw));
                        if z.read_to_end(&mut decomp_buf).is_err() {
                            raw
                        } else {
                            &decomp_buf
                        }
                    } else {
                        raw
                    };
                    Self::parse_bigbed_block_bytes(
                        section_bytes,
                        chrom_id,
                        contig,
                        start,
                        end,
                        self.is_big_endian,
                        parse_limit,
                        &mut intervals,
                    );
                    if intervals.len() > max_intervals {
                        return Ok(None);
                    }
                }
            }
            i = j;
        }

        Ok(Some(intervals))
    }

    /// Queries binned interval density and base-pair coverage across `num_bins` over 0-based
    /// `[start, end)` from a binary BigBed (`.bb`) file using its precomputed zoom R-trees when
    /// available, or falling back to exact interval aggregation.
    pub fn query_bigbed_bins(
        &self,
        file: &mut CachedRandomAccessFile,
        contig: &str,
        start: u64,
        end: u64,
        num_bins: usize,
    ) -> io::Result<Vec<crate::bed::BedIntervalBin>> {
        let num_bins = num_bins.max(1);
        let span = end.saturating_sub(start).max(1);
        let mut bins = Vec::with_capacity(num_bins);
        for i in 0..num_bins {
            let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
            let b_end = (start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64)
                .max(b_start + 1);
            bins.push(crate::bed::BedIntervalBin {
                start: b_start,
                end: b_end,
                count: 0,
                covered_bp: 0,
                is_approx: false,
            });
        }
        let Some((chrom_id, _)) = self.find_chrom(contig) else {
            return Ok(bins);
        };
        if start >= end {
            return Ok(bins);
        }

        if !self.zoom_headers.is_empty() && span >= 32_768 {
            let target_reduction = (span / (num_bins as u64)).max(1) as u32;
            let chosen_zoom = self
                .zoom_headers
                .iter()
                .filter(|z| z.reduction_level <= target_reduction)
                .max_by_key(|z| z.reduction_level)
                .or_else(|| self.zoom_headers.iter().min_by_key(|z| z.reduction_level));
            if let Some(zh) = chosen_zoom {
                if let Ok(zoom_ivs) =
                    self.query_zoom_rtree(file, zh.index_offset, chrom_id, start, end)
                {
                    if !zoom_ivs.is_empty() {
                        for iv in zoom_ivs {
                            let ov_s = iv.start.max(start);
                            let ov_e = iv.end.min(end);
                            if ov_e <= ov_s {
                                continue;
                            }
                            let b0 = (((ov_s - start) as u128 * num_bins as u128) / span as u128)
                                .min((num_bins - 1) as u128)
                                as usize;
                            let b1 = (((ov_e.saturating_sub(1) - start) as u128 * num_bins as u128)
                                / span as u128)
                                .min((num_bins - 1) as u128)
                                as usize;
                            let est_cnt = (iv.value.ceil().max(1.0) as u32).min(100_000);
                            for b_idx in b0..=b1 {
                                let b = &mut bins[b_idx];
                                let b_ov_s = iv.start.max(b.start);
                                let b_ov_e = iv.end.min(b.end);
                                if b_ov_e > b_ov_s {
                                    b.count = b.count.saturating_add(est_cnt);
                                    b.covered_bp = b
                                        .covered_bp
                                        .saturating_add(b_ov_e - b_ov_s)
                                        .min(b.end.saturating_sub(b.start));
                                    b.is_approx = true;
                                }
                            }
                        }
                        return Ok(bins);
                    }
                }
            }
        }

        let ivs = self.query_bigbed_region(file, contig, start, end, 5_000)?;
        let table = crate::bed::ContigBedIntervals::from_records(contig.to_string(), ivs);
        Ok(table.query_bins(start, end, num_bins))
    }

    /// Walks a single zoom R-tree (`zoom_index_offset`) across all chromosomes in one pass with
    /// coalesced block reads, returning `(chrom_idx_in_slice, local_start, local_end, mean_val)`
    /// tuples for records belonging to `chroms`.
    fn query_zoom_rtree_across_chroms(
        &self,
        file: &mut CachedRandomAccessFile,
        zoom_index_offset: u64,
        chroms: &[crate::GenomeChromSpan],
    ) -> io::Result<Vec<(usize, u64, u64, f32)>> {
        let mut chrom_idx_by_id: HashMap<u32, usize> = HashMap::new();
        for (idx, c) in chroms.iter().enumerate() {
            if let Some((cid, _)) = self.find_chrom(&c.name) {
                chrom_idx_by_id.entry(cid).or_insert(idx);
            }
        }
        if chrom_idx_by_id.is_empty() {
            return Ok(Vec::new());
        }

        let rtree_hdr = file.read_range(zoom_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(Vec::new());
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Ok(Vec::new());
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_all_leaves(
            file,
            zoom_index_offset + 48,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;
        if blocks.is_empty() {
            return Ok(Vec::new());
        }
        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();

        // Safety guard against unexpectedly huge zoom trees.
        let total_zoom_bytes: u64 = blocks.iter().map(|&(_, sz)| sz).sum();
        if total_zoom_bytes > 8 * 1024 * 1024 {
            return Ok(Vec::new());
        }

        let read_u32 = |b: &[u8]| -> u32 {
            if self.is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let read_f32 = |b: &[u8]| -> f32 {
            if self.is_big_endian {
                BigEndian::read_f32(b)
            } else {
                LittleEndian::read_f32(b)
            }
        };

        let mut out = Vec::new();
        let mut decomp_buf = Vec::new();
        let mut i = 0usize;
        while i < blocks.len() {
            let batch_start = blocks[i].0;
            let mut batch_end = batch_start.saturating_add(blocks[i].1);
            let mut j = i + 1;
            while j < blocks.len() {
                let (next_off, next_sz) = blocks[j];
                let next_end = next_off.saturating_add(next_sz);
                if next_off.saturating_sub(batch_end) <= 64 * 1024
                    && next_end.saturating_sub(batch_start) <= 2 * 1024 * 1024
                {
                    batch_end = batch_end.max(next_end);
                    j += 1;
                } else {
                    break;
                }
            }
            let batch_len = batch_end.saturating_sub(batch_start);
            if batch_len > 0 && batch_len <= 8 * 1024 * 1024 {
                let batch_raw = file.read_range(batch_start, batch_len as usize)?;
                for &(blk_off, blk_sz) in &blocks[i..j] {
                    if blk_sz == 0 || blk_off < batch_start {
                        continue;
                    }
                    let rel_s = (blk_off - batch_start) as usize;
                    let rel_e = rel_s.saturating_add(blk_sz as usize);
                    if rel_e > batch_raw.len() {
                        continue;
                    }
                    let raw = &batch_raw[rel_s..rel_e];
                    let buf: &[u8] = if self.uncompress_buf_size > 0 {
                        decomp_buf.clear();
                        let mut z = ZlibDecoder::new(Cursor::new(raw));
                        if z.read_to_end(&mut decomp_buf).is_err() {
                            raw
                        } else {
                            &decomp_buf
                        }
                    } else {
                        raw
                    };
                    let count = buf.len() / 32;
                    for r_idx in 0..count {
                        let off = r_idx * 32;
                        let rec_chr = read_u32(&buf[off..off + 4]);
                        let Some(&c_idx) = chrom_idx_by_id.get(&rec_chr) else {
                            continue;
                        };
                        let c_len = chroms[c_idx].length;
                        let iv_s = (read_u32(&buf[off + 4..off + 8]) as u64).min(c_len);
                        let iv_e = (read_u32(&buf[off + 8..off + 12]) as u64).min(c_len);
                        if iv_e <= iv_s {
                            continue;
                        }
                        let valid_count = read_u32(&buf[off + 12..off + 16]);
                        let sum_data = read_f32(&buf[off + 24..off + 28]);
                        let mean_val = if valid_count > 0 {
                            sum_data / (valid_count as f32)
                        } else {
                            read_f32(&buf[off + 16..off + 20])
                        };
                        if mean_val.is_finite() {
                            out.push((c_idx, iv_s, iv_e, mean_val));
                        }
                    }
                }
            }
            i = j;
        }

        Ok(out)
    }

    /// Queries a binary BigWig (`.bw`) file across all primary chromosomes in `chroms` using a
    /// single cross-chromosome pass over the coarsest precomputed zoom R-tree (typically 1-2
    /// coalesced HTTP Range reads of ~8-32 KB total), falling back to per-chromosome queries only
    /// when `zoom_headers` is empty.
    pub fn query_whole_genome(
        &self,
        file: &mut CachedRandomAccessFile,
        chroms: &[crate::GenomeChromSpan],
        max_bins: usize,
    ) -> io::Result<BigWigRegionResult> {
        let Some(last_chrom) = chroms.last() else {
            return Ok(BigWigRegionResult::default());
        };
        let total_bp = last_chrom.offset.saturating_add(last_chrom.length);
        if total_bp == 0 || self.full_index_offset == 0 {
            return Ok(BigWigRegionResult::default());
        }

        if !self.zoom_headers.is_empty() {
            let target_reduction = (total_bp / (max_bins.max(64) as u64)).max(1) as u32;
            let chosen_zoom = self
                .zoom_headers
                .iter()
                .filter(|z| z.reduction_level <= target_reduction)
                .max_by_key(|z| z.reduction_level)
                .or_else(|| self.zoom_headers.iter().min_by_key(|z| z.reduction_level));
            if let Some(zh) = chosen_zoom {
                if let Ok(zoom_tuples) =
                    self.query_zoom_rtree_across_chroms(file, zh.index_offset, chroms)
                {
                    if !zoom_tuples.is_empty() {
                        let ivs: Vec<BigWigInterval> = zoom_tuples
                            .into_iter()
                            .map(|(c_idx, s, e, val)| {
                                let off = chroms[c_idx].offset;
                                BigWigInterval {
                                    start: off.saturating_add(s),
                                    end: off.saturating_add(e),
                                    value: val,
                                }
                            })
                            .collect();
                        return Ok(BigWigRegionResult::from_intervals(ivs, 0, total_bp, max_bins));
                    }
                }
            }
        }

        let mut all_ivs = Vec::new();
        for chrom in chroms {
            let sub = self.query_region(file, &chrom.name, 0, chrom.length)?;
            for iv in sub.intervals {
                let s0 = iv.start.min(chrom.length);
                let e0 = iv.end.min(chrom.length);
                if e0 > s0 {
                    all_ivs.push(BigWigInterval {
                        start: chrom.offset.saturating_add(s0),
                        end: chrom.offset.saturating_add(e0),
                        value: iv.value,
                    });
                }
            }
        }
        Ok(BigWigRegionResult::from_intervals(all_ivs, 0, total_bp, max_bins))
    }

    /// Queries a binary BigBed (`.bb`) file across all primary chromosomes in `chroms` for
    /// Genome-Wide View, returning exact shifted intervals when the entire BigBed is compact (`<=
    /// 256 KiB` and `<= max_compact_intervals`) or single-pass zoom R-tree density bins otherwise.
    pub fn query_bigbed_whole_genome(
        &self,
        file: &mut CachedRandomAccessFile,
        chroms: &[crate::GenomeChromSpan],
        max_compact_intervals: usize,
        target_bins: usize,
    ) -> io::Result<(Vec<crate::bed::BedIntervalRecord>, Vec<crate::bed::BedIntervalBin>)> {
        if chroms.is_empty() || self.full_index_offset == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);
        let full_data_bytes = self.full_index_offset.saturating_sub(self.full_data_offset);

        if full_data_bytes <= 256 * 1024 && max_compact_intervals > 0 {
            let mut per_chrom_ivs: Vec<Vec<crate::bed::BedIntervalRecord>> =
                Vec::with_capacity(chroms.len());
            let mut total_ivs = 0usize;
            let mut fits_compact = true;
            for chrom in chroms {
                let rem = max_compact_intervals.saturating_add(1).saturating_sub(total_ivs);
                match self.query_bigbed_region_if_compact(
                    file,
                    &chrom.name,
                    0,
                    chrom.length,
                    rem,
                    256 * 1024,
                )? {
                    Some(ivs) if total_ivs + ivs.len() <= max_compact_intervals => {
                        total_ivs += ivs.len();
                        per_chrom_ivs.push(ivs);
                    }
                    _ => {
                        fits_compact = false;
                        break;
                    }
                }
            }
            if fits_compact {
                let mut all_shifted = Vec::with_capacity(total_ivs);
                let mut all_bins = Vec::new();
                let emit_bins = total_ivs > 12;
                for ((chrom, n_bins), ivs) in
                    chroms.iter().zip(alloc.iter().copied()).zip(per_chrom_ivs)
                {
                    if emit_bins {
                        let table = crate::bed::ContigBedIntervals::from_records(
                            chrom.name.clone(),
                            ivs.clone(),
                        );
                        for mut b in table.query_bins(0, chrom.length, n_bins) {
                            b.start = chrom.offset.saturating_add(b.start);
                            b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                            all_bins.push(b);
                        }
                    }
                    for iv in ivs {
                        all_shifted.push(crate::bed::shift_bed_interval_to_genome(iv, chrom));
                    }
                }
                return Ok((all_shifted, all_bins));
            }
        }

        let total_bp = chroms.last().map_or(0, |c| c.offset.saturating_add(c.length));
        if !self.zoom_headers.is_empty() && total_bp > 0 {
            let target_reduction = (total_bp / (target_bins.max(64) as u64)).max(1) as u32;
            let chosen_zoom = self
                .zoom_headers
                .iter()
                .filter(|z| z.reduction_level <= target_reduction)
                .max_by_key(|z| z.reduction_level)
                .or_else(|| self.zoom_headers.iter().min_by_key(|z| z.reduction_level));
            if let Some(zh) = chosen_zoom {
                if let Ok(zoom_tuples) =
                    self.query_zoom_rtree_across_chroms(file, zh.index_offset, chroms)
                {
                    if !zoom_tuples.is_empty() {
                        let mut per_chrom_bins: Vec<Vec<crate::bed::BedIntervalBin>> = chroms
                            .iter()
                            .zip(alloc.iter().copied())
                            .map(|(chrom, n_bins)| {
                                let n = n_bins.max(1);
                                let span = chrom.length.max(1);
                                (0..n)
                                    .map(|i| {
                                        let b_s = ((i as u128 * span as u128) / n as u128) as u64;
                                        let b_e = (((i + 1) as u128 * span as u128) / n as u128)
                                            .max((b_s + 1) as u128)
                                            as u64;
                                        crate::bed::BedIntervalBin {
                                            start: b_s,
                                            end: b_e,
                                            count: 0,
                                            covered_bp: 0,
                                            is_approx: true,
                                        }
                                    })
                                    .collect()
                            })
                            .collect();

                        for (c_idx, iv_s, iv_e, mean_val) in zoom_tuples {
                            let span = chroms[c_idx].length.max(1);
                            let c_bins = &mut per_chrom_bins[c_idx];
                            let n = c_bins.len();
                            let b0 = ((iv_s as u128 * n as u128) / span as u128)
                                .min((n - 1) as u128) as usize;
                            let b1 = ((iv_e.saturating_sub(1) as u128 * n as u128) / span as u128)
                                .min((n - 1) as u128) as usize;
                            let est_cnt = (mean_val.ceil().max(1.0) as u32).min(100_000);
                            for b in &mut c_bins[b0..=b1] {
                                let ov_s = iv_s.max(b.start);
                                let ov_e = iv_e.min(b.end);
                                if ov_e > ov_s {
                                    b.count = b.count.saturating_add(est_cnt);
                                    b.covered_bp = b
                                        .covered_bp
                                        .saturating_add(ov_e - ov_s)
                                        .min(b.end.saturating_sub(b.start));
                                }
                            }
                        }

                        let mut flat_bins = Vec::with_capacity(alloc.iter().sum());
                        for (chrom, c_bins) in chroms.iter().zip(per_chrom_bins) {
                            for mut b in c_bins {
                                b.start = chrom.offset.saturating_add(b.start);
                                b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                                flat_bins.push(b);
                            }
                        }
                        return Ok((Vec::new(), flat_bins));
                    }
                }
            }
        }

        let mut flat_bins = Vec::with_capacity(alloc.iter().sum());
        for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
            let local_bins = self.query_bigbed_bins(file, &chrom.name, 0, chrom.length, n_bins)?;
            for mut b in local_bins {
                b.start = chrom.offset.saturating_add(b.start);
                b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                flat_bins.push(b);
            }
        }
        Ok((Vec::new(), flat_bins))
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_bigbed_block_bytes(
        buf: &[u8],
        target_chrom_id: u32,
        contig: &str,
        start: u64,
        end: u64,
        is_big_endian: bool,
        max_intervals: usize,
        out: &mut Vec<crate::bed::BedIntervalRecord>,
    ) {
        let read_u32 = |b: &[u8]| -> u32 {
            if is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };

        let mut offset = 0usize;
        while offset + 12 <= buf.len() && out.len() < max_intervals {
            let rec_chrom_id = read_u32(&buf[offset..offset + 4]);
            let iv_start = read_u32(&buf[offset + 4..offset + 8]) as u64;
            let iv_end = read_u32(&buf[offset + 8..offset + 12]) as u64;
            let rest_start = offset + 12;
            let nul_rel =
                buf[rest_start..].iter().position(|&b| b == 0).unwrap_or(buf.len() - rest_start);
            let rest_bytes = &buf[rest_start..rest_start + nul_rel];
            offset = (rest_start + nul_rel + 1).min(buf.len());

            if rec_chrom_id != target_chrom_id {
                continue;
            }
            if iv_start >= end {
                // Records within a BigBed leaf block are sorted by (chrom_id, start).
                break;
            }
            if iv_end > start && iv_start < end && iv_end > iv_start {
                let rest_str = String::from_utf8_lossy(rest_bytes);
                out.push(parse_bigbed_rest_fields(contig, iv_start, iv_end, &rest_str));
            }
        }
    }

    /// Lazily builds a lightweight `BedInMemoryIndex` containing all searchable named gene/feature
    /// entries from a BigBed (`.bb`) file using coalesced bulk range reads (`<= 4 MiB` chunks).
    ///
    /// Indexes BigBed gene/transcript tables up to `28 MiB` (`mane.1.0.bb`, `gencodeV47.bb`,
    /// `knownGene.bb`, `ncbiRefSeqCurated.bb`, `catLiftOffGenesV1.bb`, etc.) and generic BigBed
    /// files up to `4 MiB`, returning `Ok(None)` without network I/O on larger structural-variant
    /// callsets.
    pub fn build_bigbed_feature_search_index(
        &self,
        file: &mut CachedRandomAccessFile,
    ) -> io::Result<Option<crate::bed::BedInMemoryIndex>> {
        if !self.is_bigbed || self.full_index_offset <= self.full_data_offset {
            return Ok(None);
        }
        let data_bytes = self.full_index_offset.saturating_sub(self.full_data_offset);
        let max_allowed = if self.is_gene_table {
            MAX_BIGBED_GENE_SEARCH_DATA_BYTES
        } else {
            MAX_BIGBED_GENERIC_SEARCH_DATA_BYTES
        };
        if data_bytes == 0 || data_bytes > max_allowed {
            return Ok(None);
        }

        let rtree_hdr = file.read_range(self.full_index_offset, 48)?;
        if rtree_hdr.len() < 48 {
            return Ok(None);
        }
        let rtree_magic = if self.is_big_endian {
            BigEndian::read_u32(&rtree_hdr[0..4])
        } else {
            LittleEndian::read_u32(&rtree_hdr[0..4])
        };
        if rtree_magic != RTREE_MAGIC {
            return Ok(None);
        }

        let mut blocks: Vec<(u64, u64)> = Vec::new();
        Self::walk_rtree_all_leaves(
            file,
            self.full_index_offset + 48,
            self.is_big_endian,
            &mut blocks,
            0,
        )?;
        if blocks.is_empty() {
            return Ok(None);
        }
        blocks.sort_by_key(|&(off, _)| off);
        blocks.dedup();

        let chrom_by_id: HashMap<u32, &str> =
            self.chroms.iter().map(|(name, id, _)| (*id, name.as_str())).collect();
        let mut raw_by_chrom: HashMap<String, Vec<crate::bed::BedIntervalRecord>> = HashMap::new();
        let mut decomp_buf = Vec::new();

        const MAX_BULK_SPAN_BYTES: u64 = 4 * 1024 * 1024;
        const MAX_COALESCE_GAP_BYTES: u64 = 64 * 1024;

        let mut i = 0usize;
        while i < blocks.len() {
            let span_start = blocks[i].0;
            let mut span_end = span_start.saturating_add(blocks[i].1);
            let mut j = i + 1;
            while j < blocks.len() {
                let (next_off, next_sz) = blocks[j];
                if next_sz == 0 || next_sz > 16 * 1024 * 1024 {
                    j += 1;
                    continue;
                }
                let next_end = next_off.saturating_add(next_sz);
                if next_off <= span_end.saturating_add(MAX_COALESCE_GAP_BYTES)
                    && next_end.saturating_sub(span_start) <= MAX_BULK_SPAN_BYTES
                {
                    span_end = span_end.max(next_end);
                    j += 1;
                } else {
                    break;
                }
            }

            let span_len = span_end.saturating_sub(span_start) as usize;
            if span_len > 0 {
                let bulk = file.read_bulk_uncached(span_start, span_len)?;
                for &(blk_off, blk_sz) in &blocks[i..j] {
                    if blk_sz == 0 || blk_sz > 16 * 1024 * 1024 || blk_off < span_start {
                        continue;
                    }
                    let rel_start = (blk_off - span_start) as usize;
                    let rel_end = rel_start.saturating_add(blk_sz as usize);
                    if rel_end > bulk.len() {
                        continue;
                    }
                    let raw_slice = &bulk[rel_start..rel_end];
                    let section_bytes: &[u8] = if self.uncompress_buf_size > 0 {
                        decomp_buf.clear();
                        let mut z = ZlibDecoder::new(Cursor::new(raw_slice));
                        if z.read_to_end(&mut decomp_buf).is_err() {
                            raw_slice
                        } else {
                            &decomp_buf
                        }
                    } else {
                        raw_slice
                    };
                    Self::parse_bigbed_block_all_chroms(
                        section_bytes,
                        &chrom_by_id,
                        self.is_big_endian,
                        &mut raw_by_chrom,
                    );
                }
            }
            i = j;
        }

        Ok(Some(crate::bed::BedInMemoryIndex::from_records_for_search_only(raw_by_chrom)))
    }

    fn walk_rtree_all_leaves(
        file: &mut CachedRandomAccessFile,
        node_offset: u64,
        is_big_endian: bool,
        blocks: &mut Vec<(u64, u64)>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 16 || blocks.len() > 200_000 {
            return Ok(());
        }
        let node_hdr = file.read_range(node_offset, 4)?;
        if node_hdr.len() < 4 {
            return Ok(());
        }
        let is_leaf = node_hdr[0] != 0;
        let count = if is_big_endian {
            BigEndian::read_u16(&node_hdr[2..4])
        } else {
            LittleEndian::read_u16(&node_hdr[2..4])
        } as usize;
        if count == 0 {
            return Ok(());
        }
        let item_size = if is_leaf { 32 } else { 24 };
        let payload = file.read_range(node_offset + 4, count * item_size)?;
        if payload.len() < count * item_size {
            return Ok(());
        }
        let read_u64 = |b: &[u8]| -> u64 {
            if is_big_endian {
                BigEndian::read_u64(b)
            } else {
                LittleEndian::read_u64(b)
            }
        };
        if is_leaf {
            for i in 0..count {
                let base = i * 32;
                let data_off = read_u64(&payload[base + 16..base + 24]);
                let data_sz = read_u64(&payload[base + 24..base + 32]);
                if data_sz > 0 {
                    blocks.push((data_off, data_sz));
                }
            }
        } else {
            let mut child_offsets = Vec::with_capacity(count);
            for i in 0..count {
                let base = i * 24;
                let child_off = read_u64(&payload[base + 16..base + 24]);
                if child_off > 0 {
                    child_offsets.push(child_off);
                }
            }
            for child_off in child_offsets {
                Self::walk_rtree_all_leaves(file, child_off, is_big_endian, blocks, depth + 1)?;
            }
        }
        Ok(())
    }

    fn parse_bigbed_block_all_chroms(
        buf: &[u8],
        chrom_by_id: &HashMap<u32, &str>,
        is_big_endian: bool,
        out: &mut HashMap<String, Vec<crate::bed::BedIntervalRecord>>,
    ) {
        let read_u32 = |b: &[u8]| -> u32 {
            if is_big_endian {
                BigEndian::read_u32(b)
            } else {
                LittleEndian::read_u32(b)
            }
        };
        let mut offset = 0usize;
        while offset + 12 <= buf.len() {
            let rec_chrom_id = read_u32(&buf[offset..offset + 4]);
            let iv_start = read_u32(&buf[offset + 4..offset + 8]) as u64;
            let iv_end = read_u32(&buf[offset + 8..offset + 12]) as u64;
            let rest_start = offset + 12;
            let nul_rel =
                buf[rest_start..].iter().position(|&b| b == 0).unwrap_or(buf.len() - rest_start);
            let rest_bytes = &buf[rest_start..rest_start + nul_rel];
            offset = (rest_start + nul_rel + 1).min(buf.len());

            if iv_end <= iv_start || rest_bytes.is_empty() {
                continue;
            }
            let Some(&raw_chrom_name) = chrom_by_id.get(&rec_chrom_id) else {
                continue;
            };
            let normalized_chrom = if raw_chrom_name.starts_with("NC_")
                || raw_chrom_name.starts_with("NT_")
                || raw_chrom_name.starts_with("NW_")
            {
                canonical_chrom_key(raw_chrom_name)
            } else {
                raw_chrom_name.to_string()
            };
            let rest_str = String::from_utf8_lossy(rest_bytes);
            let rec = parse_bigbed_rest_fields(&normalized_chrom, iv_start, iv_end, &rest_str);
            if !rec.name.is_empty() || rec.gene_id.is_some() || rec.transcript_id.is_some() {
                out.entry(normalized_chrom).or_default().push(rec);
            }
        }
    }
}

/// Parses the nul-terminated tab-separated `rest` payload of a BigBed record (`BED` columns 4+
/// and optional `bigGenePred` / `bigEnsembl` / `bigCat` extension columns) into a
/// `BedIntervalRecord`.
pub fn parse_bigbed_rest_fields(
    contig: &str,
    pos: u64,
    end_pos: u64,
    rest: &str,
) -> crate::bed::BedIntervalRecord {
    let trimmed = rest.trim_matches(|c| c == '\r' || c == '\n');
    let cols: Vec<&str> =
        if trimmed.is_empty() { Vec::new() } else { trimmed.split('\t').collect() };

    let is_valid =
        |s: &str| -> bool { !s.is_empty() && s != "." && s != "none" && s != "n/a" && s != "NA" };
    let is_ucsc_tx = |s: &str| -> bool {
        s.len() >= 5 && s.starts_with("uc") && s.as_bytes()[2].is_ascii_digit()
    };
    let is_gene_id_token = |s: &str| -> bool {
        s.starts_with("ENSG0")
            || s.starts_with("ENSMUSG0")
            || s.starts_with("FBgn")
            || s.starts_with("WBGene")
            || s.starts_with("LOFF_G")
            || s.chars().all(|c| c.is_ascii_digit())
    };

    let col0 = cols.first().map(|s| s.trim()).unwrap_or("");
    let mut name = if is_valid(col0) { col0.to_string() } else { String::new() };
    let score =
        cols.get(1).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").map(|s| s.to_string());
    let strand =
        cols.get(2).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").map(|s| s.to_string());

    let mut thick_start = None;
    let mut thick_end = None;
    if cols.len() >= 5 {
        if let (Ok(ts), Ok(te)) = (cols[3].trim().parse::<u64>(), cols[4].trim().parse::<u64>()) {
            if te > ts && ts >= pos && te <= end_pos {
                thick_start = Some(ts);
                thick_end = Some(te);
            }
        }
    }

    let mut blocks = Vec::new();
    if cols.len() >= 9 {
        let sizes: Vec<u64> = cols[7]
            .trim()
            .trim_end_matches(',')
            .split(',')
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .collect();
        let starts: Vec<u64> = cols[8]
            .trim()
            .trim_end_matches(',')
            .split(',')
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .collect();
        if !sizes.is_empty() && sizes.len() == starts.len() {
            for (sz, rel_st) in sizes.into_iter().zip(starts.into_iter()) {
                let b_start = pos.saturating_add(rel_st);
                let b_end = b_start.saturating_add(sz).min(end_pos);
                if b_end > b_start {
                    blocks.push([b_start, b_end]);
                }
            }
        }
    }

    let mut transcript_id = None;
    let mut gene_id = None;
    let mut biotype = None;
    let mut feature_type = None;

    if cols.len() >= 15 {
        if is_valid(col0) {
            transcript_id = Some(col0.to_string());
        }
        let c9 = cols.get(9).map(|s| s.trim()).unwrap_or("");
        let c13 = cols.get(13).map(|s| s.trim()).unwrap_or("");
        let c14 = cols.get(14).map(|s| s.trim()).unwrap_or("");
        let c15 = cols.get(15).map(|s| s.trim()).unwrap_or("");
        let c16 = cols.get(16).map(|s| s.trim()).unwrap_or("");

        if is_valid(c9) && c9 != col0 && !is_ucsc_tx(c9) {
            name = c9.to_string();
        } else if is_valid(c14) && !is_gene_id_token(c14) {
            name = c14.to_string();
        } else if is_valid(c15) {
            name = c15.to_string();
        }

        if is_valid(c14) && is_gene_id_token(c14) {
            gene_id = Some(c14.to_string());
        } else if is_valid(c15) && is_gene_id_token(c15) {
            gene_id = Some(c15.to_string());
        }

        // Report the bigGenePred `type` and `geneType` columns as the file gives them, without
        // guessing which one holds the biotype. (MANE puts `protein_coding` in `type` and `mRNA`
        // in `geneType`; other tracks do the reverse.)
        if is_valid(c16) {
            biotype = Some(c16.to_string());
        }
        if is_valid(c13) && !c13.starts_with("LOFF_") {
            feature_type = Some(c13.to_string());
        }
    }

    crate::bed::BedIntervalRecord {
        chrom: contig.to_string(),
        pos,
        end_pos,
        name,
        score,
        strand,
        thick_start,
        thick_end,
        blocks,
        feature_type,
        gene_id,
        transcript_id,
        biotype,
        merged_count: 1,
    }
}

/// In-memory index for `.bedGraph`, `.bedgraph.gz`, or `.wig` continuous signal files.
#[derive(Debug, Clone, Default)]
pub struct BedGraphInMemoryIndex {
    pub by_chrom: HashMap<String, Vec<BigWigInterval>>,
    pub prefix_max_end: HashMap<String, Vec<u64>>,
    pub total_intervals: usize,
}

impl BedGraphInMemoryIndex {
    pub fn load_from_uri(uri: &str) -> io::Result<(Self, IoStats)> {
        let path = normalize_gcs_path(uri);
        let file_size = get_file_size(&path)?;
        if file_size > MAX_IN_MEMORY_BEDGRAPH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bedGraph/wig file exceeds 48 MiB ({file_size} bytes)"),
            ));
        }
        let mut reader = CachedRandomAccessFile::open_with_page_size(&path, 1024 * 1024)?;
        let raw_bytes = reader.read_range(0, file_size as usize)?;
        let stats = reader.take_stats();

        let is_gzip = raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b;
        let idx = if is_gzip {
            let gz = GzDecoder::new(Cursor::new(raw_bytes));
            Self::from_reader(BufReader::new(gz))?
        } else {
            Self::from_reader(Cursor::new(raw_bytes))?
        };
        Ok((idx, stats))
    }

    pub fn from_reader<R: BufRead>(reader: R) -> io::Result<Self> {
        let mut by_chrom: HashMap<String, Vec<BigWigInterval>> = HashMap::new();
        let mut total_intervals = 0usize;

        // Track active wiggle step state (`fixedStep` or `variableStep`)
        let mut wig_mode: Option<(&'static str, String, u64, u64, u64)> = None; // (mode, chrom,
                                                                                // next_start_0,
                                                                                // step, span)

        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.starts_with("track")
                || trimmed.starts_with("browser")
            {
                continue;
            }
            if trimmed.starts_with("fixedStep") || trimmed.starts_with("variableStep") {
                let is_fixed = trimmed.starts_with("fixedStep");
                let mut chrom = String::new();
                let mut start_1 = 1u64;
                let mut step = 1u64;
                let mut span = 1u64;
                for tok in trimmed.split_whitespace().skip(1) {
                    if let Some((k, v)) = tok.split_once('=') {
                        match k {
                            "chrom" => chrom = v.to_string(),
                            "start" => start_1 = v.parse::<u64>().unwrap_or(1).max(1),
                            "step" => step = v.parse::<u64>().unwrap_or(1).max(1),
                            "span" => span = v.parse::<u64>().unwrap_or(1).max(1),
                            _ => {}
                        }
                    }
                }
                if !chrom.is_empty() {
                    wig_mode = Some((
                        if is_fixed { "fixed" } else { "var" },
                        canonical_chrom_key(&chrom),
                        start_1 - 1,
                        step,
                        span,
                    ));
                }
                continue;
            }

            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() >= 4 {
                if let (Ok(s), Ok(e), Ok(val)) =
                    (cols[1].parse::<u64>(), cols[2].parse::<u64>(), cols[3].parse::<f32>())
                {
                    if e > s && val.is_finite() {
                        by_chrom
                            .entry(canonical_chrom_key(cols[0]))
                            .or_default()
                            .push(BigWigInterval { start: s, end: e, value: val });
                        total_intervals += 1;
                        continue;
                    }
                }
            }
            if let Some((mode, ref chrom_key, ref mut next_start_0, step, span)) = wig_mode {
                if mode == "fixed" && cols.len() == 1 {
                    if let Ok(val) = cols[0].parse::<f32>() {
                        let s = *next_start_0;
                        *next_start_0 = s + step;
                        if val.is_finite() {
                            by_chrom.entry(chrom_key.clone()).or_default().push(BigWigInterval {
                                start: s,
                                end: s + span,
                                value: val,
                            });
                            total_intervals += 1;
                        }
                    }
                } else if mode == "var" && cols.len() >= 2 {
                    if let (Ok(pos_1), Ok(val)) = (cols[0].parse::<u64>(), cols[1].parse::<f32>()) {
                        let s = pos_1.saturating_sub(1);
                        if val.is_finite() {
                            by_chrom.entry(chrom_key.clone()).or_default().push(BigWigInterval {
                                start: s,
                                end: s + span,
                                value: val,
                            });
                            total_intervals += 1;
                        }
                    }
                }
            }
        }

        let mut prefix_max_end: HashMap<String, Vec<u64>> = HashMap::with_capacity(by_chrom.len());
        for (chrom_key, list) in &mut by_chrom {
            list.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
            let mut max_ends = Vec::with_capacity(list.len());
            let mut running_max = 0u64;
            for iv in list.iter() {
                running_max = running_max.max(iv.end);
                max_ends.push(running_max);
            }
            prefix_max_end.insert(chrom_key.clone(), max_ends);
        }

        Ok(Self { by_chrom, prefix_max_end, total_intervals })
    }

    pub fn query_region(&self, contig: &str, start: u64, end: u64) -> BigWigRegionResult {
        let key = canonical_chrom_key(contig);
        let Some(list) = self.by_chrom.get(&key) else {
            return BigWigRegionResult::default();
        };
        let first_after = list.partition_point(|iv| iv.start < end);
        let first_possible = self
            .prefix_max_end
            .get(&key)
            .map(|max_ends| max_ends[..first_after].partition_point(|&max_end| max_end <= start))
            .unwrap_or(0);
        let mut hits = Vec::with_capacity(first_after.saturating_sub(first_possible));
        for iv in &list[first_possible..first_after] {
            if iv.end > start && iv.start < end {
                hits.push(*iv);
            }
        }
        BigWigRegionResult::from_intervals(hits, start, end, 512)
    }

    /// Returns observed `(chrom_key, max_end_bp)` pairs across all in-memory bedGraph/WIG contigs.
    pub fn observed_chrom_max_ends(&self) -> Vec<(String, u64)> {
        let mut keys: Vec<&String> = self.by_chrom.keys().collect();
        keys.sort();
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            if let Some(max_ends) = self.prefix_max_end.get(k) {
                if let Some(&max_e) = max_ends.last() {
                    if max_e > 0 {
                        let padded = max_e.saturating_add((max_e / 20).max(1_000));
                        out.push((k.clone(), padded));
                    }
                }
            }
        }
        out
    }

    /// Queries an in-memory bedGraph/WIG signal track across all primary chromosomes in `chroms`.
    pub fn query_whole_genome(
        &self,
        chroms: &[crate::GenomeChromSpan],
        max_bins: usize,
    ) -> BigWigRegionResult {
        let Some(last_chrom) = chroms.last() else {
            return BigWigRegionResult::default();
        };
        let total_bp = last_chrom.offset.saturating_add(last_chrom.length);
        if total_bp == 0 {
            return BigWigRegionResult::default();
        }
        let mut all_ivs = Vec::new();
        for chrom in chroms {
            let key = canonical_chrom_key(&chrom.name);
            if let Some(list) = self.by_chrom.get(&key) {
                for iv in list {
                    let s0 = iv.start.min(chrom.length);
                    let e0 = iv.end.min(chrom.length);
                    if e0 > s0 {
                        all_ivs.push(BigWigInterval {
                            start: chrom.offset.saturating_add(s0),
                            end: chrom.offset.saturating_add(e0),
                            value: iv.value,
                        });
                    }
                }
            }
        }
        BigWigRegionResult::from_intervals(all_ivs, 0, total_bp, max_bins)
    }
}

/// Queries a Tabix-indexed `.bedGraph.gz` file across all primary chromosomes in `chroms`.
pub fn query_tabix_bedgraph_whole_genome(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    max_bins: usize,
) -> io::Result<BigWigRegionResult> {
    let Some(last_chrom) = chroms.last() else {
        return Ok(BigWigRegionResult::default());
    };
    let total_bp = last_chrom.offset.saturating_add(last_chrom.length);
    if total_bp == 0 {
        return Ok(BigWigRegionResult::default());
    }
    if tbi.vcf_file_size > 0 && tbi.vcf_file_size <= 512 * 1024 {
        let mut all_ivs = Vec::new();
        for chrom in chroms {
            let sub = query_tabix_bedgraph_region(reader, tbi, &chrom.name, 0, chrom.length)?;
            for iv in sub.intervals {
                let s0 = iv.start.min(chrom.length);
                let e0 = iv.end.min(chrom.length);
                if e0 > s0 {
                    all_ivs.push(BigWigInterval {
                        start: chrom.offset.saturating_add(s0),
                        end: chrom.offset.saturating_add(e0),
                        value: iv.value,
                    });
                }
            }
        }
        return Ok(BigWigRegionResult::from_intervals(all_ivs, 0, total_bp, max_bins));
    }

    let alloc = crate::allocate_proportional_chrom_bins(chroms, max_bins, 2);
    let mut est_ivs = Vec::with_capacity(alloc.iter().sum());
    for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
        for b in tbi.estimate_region_bins(&chrom.name, chrom.length, 0, chrom.length, n_bins) {
            if b.count > 0 {
                let s = chrom.offset.saturating_add(b.start);
                let e = chrom.offset.saturating_add(b.end).max(s + 1);
                est_ivs.push(BigWigInterval { start: s, end: e, value: b.count as f32 });
            }
        }
    }
    Ok(BigWigRegionResult::from_intervals(est_ivs, 0, total_bp, max_bins))
}

/// Queries a Tabix-indexed `.bedGraph.gz` file over `contig:start-end`.
pub fn query_tabix_bedgraph_region(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
) -> io::Result<BigWigRegionResult> {
    if start >= end {
        return Ok(BigWigRegionResult::default());
    }
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(BigWigRegionResult::default());
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    if chunks.is_empty() {
        return Ok(BigWigRegionResult::default());
    }
    let mut intervals = Vec::new();
    let mut line_bytes = Vec::with_capacity(256);
    for chunk in chunks {
        reader.seek_virtual(chunk.cnk_beg)?;
        while reader.virtual_offset() < chunk.cnk_end {
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            let line_buf = String::from_utf8_lossy(&line_bytes);
            let trimmed = line_buf.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() < 4 {
                continue;
            }
            let Ok(s) = cols[1].parse::<u64>() else {
                continue;
            };
            if s >= end {
                break;
            }
            let Ok(e) = cols[2].parse::<u64>() else {
                continue;
            };
            if e <= start || e <= s {
                continue;
            }
            if let Ok(val) = cols[3].parse::<f32>() {
                if val.is_finite() {
                    intervals.push(BigWigInterval { start: s, end: e, value: val });
                }
            }
            if n == 0 {
                break;
            }
        }
    }
    Ok(BigWigRegionResult::from_intervals(intervals, start, end, 512))
}

/// Constructs a valid uncompressed binary BigWig (`.bw`) byte buffer in memory for testing.
pub fn build_minimal_bigwig_bytes(
    contig: &str,
    contig_len: u32,
    intervals: &[(u32, u32, f32)],
) -> Vec<u8> {
    let mut buf = Vec::new();
    let key_size = 16usize;
    let chrom_tree_offset = 64u64;
    let bptree_size = 32 + 4 + (key_size + 8);
    let full_data_offset = chrom_tree_offset + bptree_size as u64;
    let section_size = 24 + intervals.len() * 12;
    let full_index_offset = full_data_offset + 4 + section_size as u64;

    // 1. 64-byte BigWig header (little-endian, uncompress_buf_size = 0)
    let mut hdr = [0u8; 64];
    LittleEndian::write_u32(&mut hdr[0..4], BIGWIG_MAGIC_LE);
    LittleEndian::write_u16(&mut hdr[4..6], 4); // version
    LittleEndian::write_u16(&mut hdr[6..8], 0); // zoom_levels
    LittleEndian::write_u64(&mut hdr[8..16], chrom_tree_offset);
    LittleEndian::write_u64(&mut hdr[16..24], full_data_offset);
    LittleEndian::write_u64(&mut hdr[24..32], full_index_offset);
    LittleEndian::write_u32(&mut hdr[52..56], 0); // uncompress_buf_size = 0 (uncompressed)
    buf.extend_from_slice(&hdr);

    // 2. Chromosome B+ tree at offset 64
    let mut bptree_hdr = [0u8; 32];
    LittleEndian::write_u32(&mut bptree_hdr[0..4], BPTREE_MAGIC);
    LittleEndian::write_u32(&mut bptree_hdr[4..8], 1); // block_size
    LittleEndian::write_u32(&mut bptree_hdr[8..12], key_size as u32);
    LittleEndian::write_u32(&mut bptree_hdr[12..16], 8); // val_size
    LittleEndian::write_u64(&mut bptree_hdr[16..24], 1); // item_count
    buf.extend_from_slice(&bptree_hdr);

    // B+ tree root leaf node (1 item)
    buf.extend_from_slice(&[1u8, 0u8, 1u8, 0u8]); // is_leaf=1, reserved=0, count=1
    let mut key_bytes = vec![0u8; key_size];
    let name_b = contig.as_bytes();
    let copy_len = name_b.len().min(key_size);
    key_bytes[..copy_len].copy_from_slice(&name_b[..copy_len]);
    buf.extend_from_slice(&key_bytes);
    let mut val_bytes = [0u8; 8];
    LittleEndian::write_u32(&mut val_bytes[0..4], 0); // chrom_id = 0
    LittleEndian::write_u32(&mut val_bytes[4..8], contig_len);
    buf.extend_from_slice(&val_bytes);

    // 3. Full data section at `full_data_offset`
    let mut data_cnt = [0u8; 4];
    LittleEndian::write_u32(&mut data_cnt, intervals.len() as u32);
    buf.extend_from_slice(&data_cnt);
    let section_offset = buf.len() as u64;

    let min_s = intervals.first().map(|x| x.0).unwrap_or(0);
    let max_e = intervals.last().map(|x| x.1).unwrap_or(0);
    let mut sec_hdr = [0u8; 24];
    LittleEndian::write_u32(&mut sec_hdr[0..4], 0); // chrom_id = 0
    LittleEndian::write_u32(&mut sec_hdr[4..8], min_s);
    LittleEndian::write_u32(&mut sec_hdr[8..12], max_e);
    LittleEndian::write_u32(&mut sec_hdr[12..16], 0); // item_step
    LittleEndian::write_u32(&mut sec_hdr[16..20], 0); // item_span
    sec_hdr[20] = 1; // section_type = 1 (bedGraph)
    LittleEndian::write_u16(&mut sec_hdr[22..24], intervals.len() as u16);
    buf.extend_from_slice(&sec_hdr);
    for &(s, e, v) in intervals {
        let mut item = [0u8; 12];
        LittleEndian::write_u32(&mut item[0..4], s);
        LittleEndian::write_u32(&mut item[4..8], e);
        LittleEndian::write_f32(&mut item[8..12], v);
        buf.extend_from_slice(&item);
    }

    // 4. R-tree index at `full_index_offset`
    let mut rtree_hdr = [0u8; 48];
    LittleEndian::write_u32(&mut rtree_hdr[0..4], RTREE_MAGIC);
    LittleEndian::write_u32(&mut rtree_hdr[4..8], 256); // block_size
    LittleEndian::write_u64(&mut rtree_hdr[8..16], 1); // item_count
    LittleEndian::write_u32(&mut rtree_hdr[16..20], 0); // start_chrom_ix
    LittleEndian::write_u32(&mut rtree_hdr[20..24], min_s);
    LittleEndian::write_u32(&mut rtree_hdr[24..28], 0); // end_chrom_ix
    LittleEndian::write_u32(&mut rtree_hdr[28..32], max_e);
    buf.extend_from_slice(&rtree_hdr);

    // R-tree leaf node (1 item pointing to `section_offset`)
    buf.extend_from_slice(&[1u8, 0u8, 1u8, 0u8]);
    let mut leaf_item = [0u8; 32];
    LittleEndian::write_u32(&mut leaf_item[0..4], 0); // start_chrom_ix
    LittleEndian::write_u32(&mut leaf_item[4..8], min_s);
    LittleEndian::write_u32(&mut leaf_item[8..12], 0); // end_chrom_ix
    LittleEndian::write_u32(&mut leaf_item[12..16], max_e);
    LittleEndian::write_u64(&mut leaf_item[16..24], section_offset);
    LittleEndian::write_u64(&mut leaf_item[24..32], section_size as u64);
    buf.extend_from_slice(&leaf_item);

    buf
}

/// Constructs a valid uncompressed binary BigBed (`.bb`) byte buffer in memory for testing.
pub fn build_minimal_bigbed_bytes(
    contig: &str,
    contig_len: u32,
    records: &[(u32, u32, &str)],
) -> Vec<u8> {
    let mut buf = Vec::new();
    let key_size = 16usize;
    let chrom_tree_offset = 64u64;
    let bptree_size = 32 + 4 + (key_size + 8);
    let full_data_offset = chrom_tree_offset + bptree_size as u64;

    let mut block_payload = Vec::new();
    for &(s, e, rest) in records {
        let mut hdr12 = [0u8; 12];
        LittleEndian::write_u32(&mut hdr12[0..4], 0); // chrom_id = 0
        LittleEndian::write_u32(&mut hdr12[4..8], s);
        LittleEndian::write_u32(&mut hdr12[8..12], e);
        block_payload.extend_from_slice(&hdr12);
        block_payload.extend_from_slice(rest.as_bytes());
        block_payload.push(0u8); // nul-terminated rest string
    }
    let section_size = block_payload.len();
    let full_index_offset = full_data_offset + 4 + section_size as u64;

    // 1. 64-byte BigBed header (little-endian, uncompress_buf_size = 0)
    let mut hdr = [0u8; 64];
    LittleEndian::write_u32(&mut hdr[0..4], BIGBED_MAGIC_LE);
    LittleEndian::write_u16(&mut hdr[4..6], 4); // version
    LittleEndian::write_u16(&mut hdr[6..8], 0); // zoom_levels
    LittleEndian::write_u64(&mut hdr[8..16], chrom_tree_offset);
    LittleEndian::write_u64(&mut hdr[16..24], full_data_offset);
    LittleEndian::write_u64(&mut hdr[24..32], full_index_offset);
    LittleEndian::write_u16(&mut hdr[32..34], 12); // field_count
    LittleEndian::write_u16(&mut hdr[34..36], 12); // defined_field_count
    LittleEndian::write_u32(&mut hdr[52..56], 0); // uncompress_buf_size = 0
    buf.extend_from_slice(&hdr);

    // 2. Chromosome B+ tree at offset 64
    let mut bptree_hdr = [0u8; 32];
    LittleEndian::write_u32(&mut bptree_hdr[0..4], BPTREE_MAGIC);
    LittleEndian::write_u32(&mut bptree_hdr[4..8], 1); // block_size
    LittleEndian::write_u32(&mut bptree_hdr[8..12], key_size as u32);
    LittleEndian::write_u32(&mut bptree_hdr[12..16], 8); // val_size
    LittleEndian::write_u64(&mut bptree_hdr[16..24], 1); // item_count
    buf.extend_from_slice(&bptree_hdr);

    buf.extend_from_slice(&[1u8, 0u8, 1u8, 0u8]);
    let mut key_bytes = vec![0u8; key_size];
    let name_b = contig.as_bytes();
    let copy_len = name_b.len().min(key_size);
    key_bytes[..copy_len].copy_from_slice(&name_b[..copy_len]);
    buf.extend_from_slice(&key_bytes);
    let mut val_bytes = [0u8; 8];
    LittleEndian::write_u32(&mut val_bytes[0..4], 0); // chrom_id = 0
    LittleEndian::write_u32(&mut val_bytes[4..8], contig_len);
    buf.extend_from_slice(&val_bytes);

    // 3. Full data section at `full_data_offset`
    let mut data_cnt = [0u8; 4];
    LittleEndian::write_u32(&mut data_cnt, records.len() as u32);
    buf.extend_from_slice(&data_cnt);
    let section_offset = buf.len() as u64;
    buf.extend_from_slice(&block_payload);

    // 4. R-tree index at `full_index_offset`
    let min_s = records.first().map(|x| x.0).unwrap_or(0);
    let max_e = records.iter().map(|x| x.1).max().unwrap_or(0);
    let mut rtree_hdr = [0u8; 48];
    LittleEndian::write_u32(&mut rtree_hdr[0..4], RTREE_MAGIC);
    LittleEndian::write_u32(&mut rtree_hdr[4..8], 256);
    LittleEndian::write_u64(&mut rtree_hdr[8..16], 1);
    LittleEndian::write_u32(&mut rtree_hdr[16..20], 0);
    LittleEndian::write_u32(&mut rtree_hdr[20..24], min_s);
    LittleEndian::write_u32(&mut rtree_hdr[24..28], 0);
    LittleEndian::write_u32(&mut rtree_hdr[28..32], max_e);
    buf.extend_from_slice(&rtree_hdr);

    buf.extend_from_slice(&[1u8, 0u8, 1u8, 0u8]);
    let mut leaf_item = [0u8; 32];
    LittleEndian::write_u32(&mut leaf_item[0..4], 0);
    LittleEndian::write_u32(&mut leaf_item[4..8], min_s);
    LittleEndian::write_u32(&mut leaf_item[8..12], 0);
    LittleEndian::write_u32(&mut leaf_item[12..16], max_e);
    LittleEndian::write_u64(&mut leaf_item[16..24], section_offset);
    LittleEndian::write_u64(&mut leaf_item[24..32], section_size as u64);
    buf.extend_from_slice(&leaf_item);

    buf
}
