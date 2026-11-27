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

//! Pangenome graph track support (`.gbz.db`, `.gbz`, `.gfa`, `.gfa.gz`) for projecting
//! haplotype walks and graph variation onto linear reference coordinates.

use crate::bam::{AlignedSpan, ReadDeletion, ReadInsertion, ReadMismatch};
use crate::fasta::FaiRecord;
use crate::gcs_io::{get_file_size, read_entire_file, IoStats};
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::Arc;

#[cfg(feature = "native_backends")]
use gbz::{FullPathName, GENERIC_SAMPLE, REFERENCE_SAMPLES_KEY};
#[cfg(feature = "native_backends")]
use gbz_base::{
    AlignmentMode, DistanceMode, GBZBase, GraphInterface, GraphReference, HaplotypeOutput, Subgraph,
};
#[cfg(feature = "native_backends")]
use std::path::{Path, PathBuf};
#[cfg(feature = "native_backends")]
use std::sync::Mutex;

/// Maximum buffer span (in bp) over which pangenome subgraph walks are extracted
/// (supporting per-track `Walk Visibility Range` up to `500 kb` + overscan).
/// Beyond this zoom level, the track displays a zoom-in prompt.
pub const MAX_PANGENOME_QUERY_BP: u64 = 550_000;

/// Default single-query subgraph reference span (in bp) at the default `50 kb` walk visibility
/// setting (`50 kb` + overscan).
pub const MAX_GBZ_SUBGRAPH_SPAN_BP: u64 = 52_000;

/// Maximum file size (in bytes) for loading an uncompressed or gzip-compressed `.gfa` into memory.
pub const MAX_IN_MEMORY_GFA_BYTES: u64 = 64 * 1024 * 1024;

/// Auto-resolves a `.gbz` URI to its companion `.gbz.db` SQLite database URI (`<path>.gbz.db`),
/// since Spindle streams subgraphs on demand from `.gbz.db` rather than loading monolithic `.gbz`
/// files into memory.
pub fn resolve_pangenome_uri(uri: &str) -> String {
    let trimmed = uri.trim();
    let (base, suffix) = match trimmed.find(['?', '#']) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    if base.to_ascii_lowercase().ends_with(".gbz") {
        format!("{base}.db{suffix}")
    } else {
        trimmed.to_string()
    }
}

/// Returns `true` if `uri` has a supported pangenome graph extension (`.gbz.db`, `.gbz` which
/// auto-resolves to `.gbz.db`, `.gfa`, `.gfa.gz`, `.gfa.bgz`).
pub fn is_valid_pangenome_extension(uri: &str) -> bool {
    let clean = uri.trim().split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    clean.ends_with(".gbz.db")
        || clean.ends_with(".gbz")
        || clean.ends_with(".gfa")
        || clean.ends_with(".gfa.gz")
        || clean.ends_with(".gfa.bgz")
}

/// Projected pangenome haplotype walk aligned to the linear reference coordinate axis.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PangenomeWalkRecord {
    /// Stable identifier within the region result (e.g. `"ref"`, `"walk_1"`, `"walk_2"`).
    pub walk_id: String,
    /// Display label (e.g. `"GRCh38#0#chr6"` or `"Allele Walk #1"`).
    pub name: String,
    /// Sample/haplotype names collapsed into this walk when known from GFA metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<String>,
    /// True if this walk is the reference backbone walk.
    pub is_reference: bool,
    /// 0-based inclusive start coordinate on the reference contig (clipped to the viewport).
    pub pos: u64,
    /// 0-based exclusive end coordinate on the reference contig (clipped to the viewport).
    pub end_pos: u64,
    /// Number of pangenome haplotypes collapsed into this distinct walk (`>= 1`).
    pub weight: u32,
    /// Total number of pangenome haplotypes traversing the subgraph (`>= weight`).
    pub total_haplotypes: u32,
    /// Haplotype frequency (`weight / total_haplotypes`, in `0.0..=1.0`).
    pub frequency: f64,
    /// CIGAR string aligning this walk to the subgraph's reference walk.
    pub cigar: String,
    /// Total sequence length (in bp) of the walk within the extracted subgraph.
    pub seq_len: u32,
    /// Contiguous reference-aligned match/mismatch spans (`[start, end]` 1-based inclusive).
    pub spans: Vec<AlignedSpan>,
    /// Per-base substitutions relative to the reference walk.
    pub mismatches: Vec<ReadMismatch>,
    /// Insertions relative to the reference walk.
    pub insertions: Vec<ReadInsertion>,
    /// Deletions relative to the reference walk.
    pub deletions: Vec<ReadDeletion>,
    /// Oriented graph node steps (`>node_id` or `<node_id`) traversed by this walk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_steps: Vec<String>,
    /// Display row index (`0` for the reference backbone, `1..` for distinct allele walks).
    pub row: usize,
}

/// Reference coordinate span of a single graph node along the reference backbone walk.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PangenomeNodeSpan {
    /// Oriented graph node step (e.g. `">101"` or `"<102"`).
    pub node: String,
    /// 0-based inclusive start coordinate on the reference contig.
    pub start: u64,
    /// 0-based exclusive end coordinate on the reference contig.
    pub end: u64,
}

/// A distinct allele branch inside a local pangenome snarl / bubble.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PangenomeSnarlAllele {
    /// Short allele branch label (`"REF"`, `"ALT1"`, `"ALT2"`, ...).
    #[serde(default)]
    pub allele_label: String,
    /// True if this branch is the reference allele walk between the snarl anchor nodes.
    pub is_reference: bool,
    /// Oriented interior node steps (`>node_id` or `<node_id`) between `start_node` and `end_node`
    /// (empty for a pure node-deletion edge `start_node -> end_node`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_steps: Vec<String>,
    /// Sequence preview of the interior allele (capped at 128 bp), or `"-"` if 0 bp.
    pub sequence: String,
    /// Total sequence length (in bp) of the interior branch between the anchor nodes.
    pub seq_len: u32,
    /// Number of haplotypes taking this allele branch through the snarl (`>= 1`).
    pub weight: u32,
    /// Haplotype frequency (`weight / total_haplotypes`, in `0.0..=1.0`).
    pub frequency: f64,
    /// Walk IDs (`"ref"`, `"walk_1"`, ...) that traverse this allele branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub walk_ids: Vec<String>,
}

/// A local diverging variation bubble (snarl) anchored between two shared reference nodes
/// (`start_node` and `end_node`) along the reference backbone.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PangenomeSnarlBubble {
    /// Stable identifier within the region result (e.g. `"snarl_1"`).
    pub snarl_id: String,
    /// Oriented start anchor node step on the reference walk (e.g. `">101"`).
    pub start_node: String,
    /// Oriented end anchor node step on the reference walk (e.g. `">104"`).
    pub end_node: String,
    /// 0-based inclusive start coordinate of the snarl on the reference contig.
    pub start: u64,
    /// 0-based exclusive end coordinate of the snarl on the reference contig (`end >= start`).
    pub end: u64,
    /// Reference allele length (in bp) inside the snarl (`end - start`).
    pub ref_len: u32,
    /// Maximum alternate allele length (in bp) inside the snarl.
    pub max_alt_len: u32,
    /// Classification of the snarl bubble (`"SNV"`, `"MNV"`, `"Insertion"`, `"Deletion"`, `"SV"`,
    /// `"Complex"`).
    pub bubble_type: String,
    /// Number of distinct allele branches observed across haplotypes at this snarl (`>= 2`).
    pub allele_count: usize,
    /// Total haplotypes traversing this snarl (`>= 1`).
    pub total_haplotypes: u32,
    /// Frequency of the reference allele (`0.0..=1.0`).
    pub ref_frequency: f64,
    /// Distinct allele branches (reference branch first if present, followed by alternate branches
    /// sorted by descending weight).
    pub alleles: Vec<PangenomeSnarlAllele>,
}

/// Region query result for a single pangenome track.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PangenomeRegionResult {
    /// Reference walk (`row = 0`) followed by distinct non-reference allele walks sorted by
    /// descending haplotype frequency.
    pub walks: Vec<PangenomeWalkRecord>,
    /// Local top-level snarl / variation bubbles anchored along the reference backbone.
    #[serde(default)]
    pub snarls: Vec<PangenomeSnarlBubble>,
    /// Reference-aligned graph node intervals along the reference backbone walk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_nodes: Vec<PangenomeNodeSpan>,
    /// Total haplotype paths traversing the extracted subgraph.
    pub total_haplotypes: u32,
    /// Number of distinct haplotype walks in the subgraph (including the reference walk).
    pub distinct_walks: usize,
    /// Number of graph nodes (segments) in the extracted subgraph.
    pub node_count: usize,
    /// Number of graph edges (links) in the extracted subgraph.
    pub edge_count: usize,
    /// Name of the reference path used to anchor the subgraph (e.g. `"GRCh38#0#chr6"`).
    pub ref_path_name: String,
    /// 0-based start coordinate of the extracted subgraph on the reference contig.
    pub ref_start: u64,
    /// 0-based exclusive end coordinate of the extracted subgraph on the reference contig.
    pub ref_end: u64,
    /// True when the viewport exceeds `MAX_PANGENOME_QUERY_BP` and subgraph extraction was
    /// skipped.
    #[serde(default)]
    pub skipped_zoom: bool,
}

/// In-memory representation of a `.gfa` / `.gfa.gz` pangenome subgraph.
#[derive(Debug, Clone, Default)]
pub struct GfaInMemoryGraph {
    /// Forward node sequence bytes keyed by numeric node ID.
    pub nodes: BTreeMap<u64, Vec<u8>>,
    /// Directed canonical links `(from_id, from_is_rev, to_id, to_is_rev)`.
    pub edges: Vec<(u64, bool, u64, bool)>,
    /// Parsed `W` and `P` walks in file order.
    pub walks: Vec<GfaRawWalk>,
    /// Reference sample names declared in `H\t...\tRS:Z:...`.
    pub reference_samples: Vec<String>,
    /// Inferred contig lengths `(contig_name, max_end_bp)`.
    pub contig_lengths: Vec<(String, u64)>,
}

/// A single raw `W` or `P` walk parsed from a GFA stream.
#[derive(Debug, Clone)]
pub struct GfaRawWalk {
    pub sample: String,
    pub haplotype: u32,
    pub contig: String,
    /// 0-based start coordinate on `contig`.
    pub start_0: u64,
    /// 0-based exclusive end coordinate on `contig`.
    pub end_0: u64,
    /// Oriented node steps `(node_id, is_reverse)`.
    pub steps: Vec<(u64, bool)>,
    /// Optional haplotype count (`WT:i:` tag).
    pub weight: Option<u32>,
    /// Optional CIGAR string relative to the reference walk (`CG:Z:` tag).
    pub cigar: Option<String>,
}

/// Cached pangenome source stored in `SpindleEngine::cache`.
#[derive(Clone)]
pub enum CachedPangenomeSource {
    Gfa(Arc<GfaInMemoryGraph>),
    #[cfg(feature = "native_backends")]
    GbzDb(Arc<CachedGbzDb>),
}

#[cfg(feature = "native_backends")]
pub struct CachedGbzDb {
    pub db: Mutex<GBZBase>,
    pub cached_subgraph: Mutex<Subgraph>,
    pub resolved_contig_paths: Mutex<HashMap<String, FullPathName>>,
    pub cached_last_result: Mutex<Option<(String, u64, u64, PangenomeRegionResult)>>,
    pub indexed_paths: Vec<(FullPathName, u64)>,
    pub reference_samples: Vec<String>,
    pub total_haplotypes: u32,
    pub temp_file_path: Option<PathBuf>,
    pub vfs_key: Option<String>,
    pub vfs_stats: Arc<Mutex<IoStats>>,
}

#[cfg(feature = "native_backends")]
impl Drop for CachedGbzDb {
    fn drop(&mut self) {
        if let Some(ref key) = self.vfs_key {
            sqlite_remote_vfs::unregister_vfs_uri(key);
        }
        if let Some(ref tmp) = self.temp_file_path {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

fn reverse_complement_bytes(seq: &[u8]) -> Vec<u8> {
    seq.iter()
        .rev()
        .map(|&b| match b.to_ascii_uppercase() {
            b'A' => b'T',
            b'T' => b'A',
            b'C' => b'G',
            b'G' => b'C',
            other => other,
        })
        .collect()
}

/// Parses a CIGAR string (e.g. `"120M3I80M"`) into `(op_byte, len)` pairs.
pub fn parse_cigar_str(cigar: &str) -> Vec<(u8, usize)> {
    let mut ops: Vec<(u8, usize)> = Vec::new();
    let mut num: usize = 0;
    let mut has_digits = false;
    for b in cigar.bytes() {
        if b.is_ascii_digit() {
            num = num.saturating_mul(10).saturating_add((b - b'0') as usize);
            has_digits = true;
        } else if has_digits {
            if num > 0 {
                let op = b.to_ascii_uppercase();
                if let Some(last) = ops.last_mut()
                    && last.0 == op
                {
                    last.1 += num;
                } else {
                    ops.push((op, num));
                }
            }
            num = 0;
            has_digits = false;
        }
    }
    ops
}

/// Formats `(op_byte, len)` pairs into a compact CIGAR string.
pub fn format_cigar_ops(ops: &[(u8, usize)]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for &(op, len) in ops {
        if len > 0 {
            let _ = write!(out, "{len}{}", op as char);
        }
    }
    out
}

/// Projects a haplotype walk sequence aligned via `cigar_ops` against `ref_seq_bytes` (starting at
/// 0-based coordinate `ref_start_0`) onto the 0-based half-open linear reference coordinate
/// interval `[clip_start_0, clip_end_0)`.
pub fn project_walk_to_reference(
    ref_start_0: u64,
    ref_seq_bytes: &[u8],
    walk_seq_bytes: &[u8],
    cigar_ops: &[(u8, usize)],
    clip_start_0: u64,
    clip_end_0: u64,
) -> (u64, u64, Vec<AlignedSpan>, Vec<ReadMismatch>, Vec<ReadInsertion>, Vec<ReadDeletion>) {
    let mut spans: Vec<AlignedSpan> = Vec::new();
    let mut mismatches: Vec<ReadMismatch> = Vec::new();
    let mut insertions: Vec<ReadInsertion> = Vec::new();
    let mut deletions: Vec<ReadDeletion> = Vec::new();

    let mut ref_cursor_0: usize = 0;
    let mut walk_cursor_0: usize = 0;

    for &(raw_op, len) in cigar_ops {
        if len == 0 {
            continue;
        }
        let op = raw_op.to_ascii_uppercase();
        match op {
            b'M' | b'=' | b'X' => {
                let span_start_0 = ref_start_0 + ref_cursor_0 as u64;
                let span_end_0 = span_start_0 + len as u64;

                if span_end_0 > clip_start_0 && span_start_0 < clip_end_0 {
                    let cs = span_start_0.max(clip_start_0);
                    let ce = span_end_0.min(clip_end_0);
                    if let Some(prev) = spans.last_mut()
                        && prev.end >= cs
                    {
                        prev.end = prev.end.max(ce);
                    } else {
                        spans.push(AlignedSpan {
                            start: cs,
                            end: ce,
                            read_start: walk_cursor_0 as u32,
                        });
                    }

                    let start_i = cs.saturating_sub(span_start_0) as usize;
                    let end_i = ce.saturating_sub(span_start_0) as usize;
                    for i in start_i..end_i.min(len) {
                        let pos_0 = span_start_0 + i as u64;
                        let w_b = walk_seq_bytes
                            .get(walk_cursor_0 + i)
                            .copied()
                            .unwrap_or(b'N')
                            .to_ascii_uppercase();
                        let r_b = ref_seq_bytes
                            .get(ref_cursor_0 + i)
                            .copied()
                            .unwrap_or(b'N')
                            .to_ascii_uppercase();
                        if w_b != r_b && w_b != b'N' && r_b != b'N' {
                            mismatches.push(ReadMismatch {
                                pos: pos_0,
                                read_base: w_b as char,
                                ref_base: r_b as char,
                                qual: 60,
                            });
                        }
                    }
                }

                ref_cursor_0 += len;
                walk_cursor_0 += len;
            }
            b'I' => {
                let ins_pos_0 = ref_start_0 + ref_cursor_0 as u64;
                if ins_pos_0 >= clip_start_0 && ins_pos_0 <= clip_end_0 {
                    let slice_end = (walk_cursor_0 + len).min(walk_seq_bytes.len());
                    let inserted_bytes = if walk_cursor_0 < slice_end {
                        &walk_seq_bytes[walk_cursor_0..slice_end]
                    } else {
                        &[][..]
                    };
                    let capped_len = inserted_bytes.len().min(512);
                    let bases_str =
                        String::from_utf8_lossy(&inserted_bytes[..capped_len]).to_ascii_uppercase();
                    insertions.push(ReadInsertion {
                        pos: ins_pos_0.min(clip_end_0),
                        length: len as u32,
                        bases: bases_str,
                        mean_qual: None,
                    });
                }
                walk_cursor_0 += len;
            }
            b'D' | b'N' => {
                let del_start_0 = ref_start_0 + ref_cursor_0 as u64;
                let del_end_0 = del_start_0 + len as u64;
                if del_end_0 > clip_start_0 && del_start_0 < clip_end_0 {
                    let slice_end = (ref_cursor_0 + len).min(ref_seq_bytes.len());
                    let deleted_bytes = if ref_cursor_0 < slice_end {
                        &ref_seq_bytes[ref_cursor_0..slice_end]
                    } else {
                        &[][..]
                    };
                    let capped_len = deleted_bytes.len().min(512);
                    let bases_str =
                        String::from_utf8_lossy(&deleted_bytes[..capped_len]).to_ascii_uppercase();
                    deletions.push(ReadDeletion {
                        start: del_start_0.max(clip_start_0),
                        end: del_end_0.min(clip_end_0),
                        length: len as u32,
                        bases: bases_str,
                    });
                }
                ref_cursor_0 += len;
            }
            b'S' => {
                walk_cursor_0 += len;
            }
            _ => {}
        }
    }

    let pos = spans
        .first()
        .map(|s| s.start)
        .or_else(|| deletions.first().map(|d| d.start))
        .unwrap_or(ref_start_0.max(clip_start_0));
    let end_pos =
        spans.last().map(|s| s.end).or_else(|| deletions.last().map(|d| d.end)).unwrap_or(pos);

    (pos, end_pos, spans, mismatches, insertions, deletions)
}

fn push_cigar_op(ops: &mut Vec<(u8, usize)>, op: u8, len: usize) {
    if len == 0 {
        return;
    }
    if let Some(last) = ops.last_mut()
        && last.0 == op
    {
        last.1 += len;
    } else {
        ops.push((op, len));
    }
}

/// Computes the node-length-weighted Longest Common Subsequence (LCS) of oriented node steps
/// `(walk_step_idx, ref_step_idx)` between `walk_steps` and `ref_steps`.
pub fn compute_step_lcs(
    walk_steps: &[(u64, bool)],
    ref_steps: &[(u64, bool)],
    nodes: &BTreeMap<u64, Vec<u8>>,
) -> Vec<(usize, usize)> {
    let n = walk_steps.len();
    let m = ref_steps.len();
    if n == 0 || m == 0 {
        return Vec::new();
    }

    let mut prefix = 0usize;
    let max_prefix = n.min(m);
    while prefix < max_prefix && walk_steps[prefix] == ref_steps[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    let max_suffix = (n - prefix).min(m - prefix);
    while suffix < max_suffix && walk_steps[n - 1 - suffix] == ref_steps[m - 1 - suffix] {
        suffix += 1;
    }

    let mut out: Vec<(usize, usize)> = Vec::with_capacity(prefix + suffix + 16);
    for k in 0..prefix {
        out.push((k, k));
    }

    let w_mid = &walk_steps[prefix..n - suffix];
    let r_mid = &ref_steps[prefix..m - suffix];
    if !w_mid.is_empty() && !r_mid.is_empty() {
        let step_len = |step: (u64, bool)| -> usize {
            nodes.get(&step.0).map(|s| s.len().max(1)).unwrap_or(1)
        };
        #[cfg(feature = "native_backends")]
        if w_mid.len().saturating_mul(r_mid.len()) > 256 {
            let encode =
                |(id, rev): (u64, bool)| -> usize { ((id as usize) << 1) | usize::from(rev) };
            let decode_id = |handle: usize| -> u64 { (handle >> 1) as u64 };
            let a_enc: Vec<usize> = w_mid.iter().copied().map(encode).collect();
            let b_enc: Vec<usize> = r_mid.iter().copied().map(encode).collect();
            let (mid_lcs, _) = gbz::algorithms::fast_weighted_lcs(&a_enc, &b_enc, |h| {
                nodes.get(&decode_id(h)).map(|s| s.len().max(1)).unwrap_or(1)
            });
            for (wi, ri) in mid_lcs {
                out.push((prefix + wi, prefix + ri));
            }
            for k in 0..suffix {
                out.push((n - suffix + k, m - suffix + k));
            }
            return out;
        }

        let wn = w_mid.len();
        let rm = r_mid.len();
        let cols = rm + 1;
        let mut dp = vec![0usize; (wn + 1) * cols];
        for i in 0..wn {
            let w_len = step_len(w_mid[i]);
            for j in 0..rm {
                dp[(i + 1) * cols + j + 1] = if w_mid[i] == r_mid[j] {
                    dp[i * cols + j] + w_len
                } else {
                    dp[i * cols + j + 1].max(dp[(i + 1) * cols + j])
                };
            }
        }

        let mut mid_lcs: Vec<(usize, usize)> = Vec::new();
        let (mut i, mut j) = (wn, rm);
        while i > 0 && j > 0 {
            if w_mid[i - 1] == r_mid[j - 1] {
                mid_lcs.push((prefix + i - 1, prefix + j - 1));
                i -= 1;
                j -= 1;
            } else if dp[(i - 1) * cols + j] >= dp[i * cols + j - 1] {
                i -= 1;
            } else {
                j -= 1;
            }
        }
        mid_lcs.reverse();
        out.extend(mid_lcs);
    }

    for k in 0..suffix {
        out.push((n - suffix + k, m - suffix + k));
    }
    out
}

/// Extracts local top-level snarl / variation bubbles anchored between shared reference nodes
/// (`start_node` and `end_node`) across the reference walk and collapsed non-reference walks.
pub fn extract_snarl_bubbles(
    ref_steps: &[(u64, bool)],
    ref_start_0: u64,
    ref_weight: u32,
    non_ref_walks: &[(Vec<(u64, bool)>, u32)],
    nodes: &BTreeMap<u64, Vec<u8>>,
    clip_start_0: u64,
    clip_end_0: u64,
) -> Vec<PangenomeSnarlBubble> {
    if ref_steps.len() < 2 || non_ref_walks.is_empty() {
        return Vec::new();
    }
    let walk_lcs_list: Vec<Vec<(usize, usize)>> = non_ref_walks
        .iter()
        .map(|(walk_steps, _)| compute_step_lcs(walk_steps, ref_steps, nodes))
        .collect();
    extract_snarl_bubbles_with_lcs(
        ref_steps,
        ref_start_0,
        ref_weight,
        non_ref_walks,
        &walk_lcs_list,
        nodes,
        clip_start_0,
        clip_end_0,
    )
}

/// Extracts local top-level snarl / variation bubbles using precomputed `walk_lcs_list` alignments
/// so `compute_step_lcs` does not need to be recomputed when aligning walks.
pub fn extract_snarl_bubbles_with_lcs(
    ref_steps: &[(u64, bool)],
    ref_start_0: u64,
    ref_weight: u32,
    non_ref_walks: &[(Vec<(u64, bool)>, u32)],
    walk_lcs_list: &[Vec<(usize, usize)>],
    nodes: &BTreeMap<u64, Vec<u8>>,
    clip_start_0: u64,
    clip_end_0: u64,
) -> Vec<PangenomeSnarlBubble> {
    if ref_steps.len() < 2 || non_ref_walks.is_empty() {
        return Vec::new();
    }

    let mut ref_step_coords: Vec<(u64, u64)> = Vec::with_capacity(ref_steps.len());
    let mut cur_0 = ref_start_0;
    for &(node_id, _) in ref_steps {
        let len = nodes.get(&node_id).map(|s| s.len() as u64).unwrap_or(0);
        ref_step_coords.push((cur_0, cur_0 + len));
        cur_0 += len;
    }

    let mut raw_intervals: Vec<(usize, usize)> = Vec::new();

    for ((walk_steps, _weight), lcs) in non_ref_walks.iter().zip(walk_lcs_list.iter()) {
        for pair in lcs.windows(2) {
            let (w_a, r_a) = pair[0];
            let (w_b, r_b) = pair[1];
            if r_a < r_b && (w_b > w_a + 1 || r_b > r_a + 1) {
                let w_slice = &walk_steps[w_a + 1..w_b];
                let r_slice = &ref_steps[r_a + 1..r_b];
                if w_slice != r_slice {
                    raw_intervals.push((r_a, r_b));
                }
            }
        }
    }

    if raw_intervals.is_empty() {
        return Vec::new();
    }

    raw_intervals.sort_by_key(|&(a, b)| (a, b));
    let mut coalesced: Vec<(usize, usize)> = Vec::new();
    for (r_a, r_b) in raw_intervals {
        if let Some(last) = coalesced.last_mut() {
            if (r_a, r_b) == *last {
                continue;
            }
            if r_a < last.1 {
                last.1 = last.1.max(r_b);
                continue;
            }
        }
        coalesced.push((r_a, r_b));
    }

    let format_single_step =
        |step: (u64, bool)| -> String { format!("{}{}", if step.1 { '<' } else { '>' }, step.0) };
    let assemble_slice_seq = |slice: &[(u64, bool)]| -> (u32, String) {
        let mut total_bp: u32 = 0;
        let mut preview_bytes: Vec<u8> = Vec::new();
        for &(node_id, is_rev) in slice {
            if let Some(node_seq) = nodes.get(&node_id) {
                total_bp = total_bp.saturating_add(node_seq.len() as u32);
                if preview_bytes.len() < 128 {
                    let oriented =
                        if is_rev { reverse_complement_bytes(node_seq) } else { node_seq.clone() };
                    let take_n = (128 - preview_bytes.len()).min(oriented.len());
                    preview_bytes.extend_from_slice(&oriented[..take_n]);
                }
            }
        }
        if total_bp == 0 {
            (0, "-".to_string())
        } else {
            let mut s = String::from_utf8_lossy(&preview_bytes).to_ascii_uppercase();
            if total_bp as usize > preview_bytes.len() {
                s.push_str("...");
            }
            (total_bp, s)
        }
    };

    let mut snarls_out: Vec<PangenomeSnarlBubble> = Vec::new();
    for (r_a, r_b) in coalesced {
        let snarl_start_0 = ref_step_coords[r_a].1;
        let snarl_end_0 = ref_step_coords[r_b].0.max(snarl_start_0);
        if snarl_end_0 < clip_start_0 || snarl_start_0 > clip_end_0 {
            continue;
        }

        let ref_interior = ref_steps[r_a + 1..r_b].to_vec();
        let mut branch_weights: Vec<(Vec<(u64, bool)>, u32, bool, Vec<String>)> =
            vec![(ref_interior.clone(), ref_weight, true, vec!["ref".to_string()])];
        let mut branch_idx_map: HashMap<Vec<(u64, bool)>, usize> = HashMap::new();
        branch_idx_map.insert(ref_interior.clone(), 0);

        for (walk_idx, (walk_steps, weight)) in non_ref_walks.iter().enumerate() {
            let lcs = &walk_lcs_list[walk_idx];
            let left_anchor = lcs.iter().rfind(|&&(_w, r)| r <= r_a).copied();
            let right_anchor = lcs.iter().find(|&&(_w, r)| r >= r_b).copied();
            let Some((w_left, r_left)) = left_anchor else {
                continue;
            };
            let Some((w_right, r_right)) = right_anchor else {
                continue;
            };
            if r_left != r_a || r_right != r_b || w_left >= w_right {
                continue;
            }
            let walk_id = format!("walk_{}", walk_idx + 1);
            let interior = walk_steps[w_left + 1..w_right].to_vec();
            if let Some(&b_idx) = branch_idx_map.get(&interior) {
                branch_weights[b_idx].1 += *weight;
                branch_weights[b_idx].3.push(walk_id);
            } else {
                let new_idx = branch_weights.len();
                branch_idx_map.insert(interior.clone(), new_idx);
                branch_weights.push((interior, *weight, false, vec![walk_id]));
            }
        }

        if branch_weights.len() < 2 {
            continue;
        }

        // Sort: reference allele first, then non-reference alleles by descending weight.
        branch_weights[1..].sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let total_snarl_haplotypes: u32 = branch_weights.iter().map(|b| b.1).sum::<u32>().max(1);
        let denom = total_snarl_haplotypes as f64;
        let ref_len = (snarl_end_0 - snarl_start_0) as u32;
        let mut max_alt_len: u32 = 0;
        let mut alleles: Vec<PangenomeSnarlAllele> = Vec::with_capacity(branch_weights.len());
        let mut alt_rank: usize = 0;

        for (steps, weight, is_ref, walk_ids) in branch_weights {
            let (seq_len, sequence) = assemble_slice_seq(&steps);
            let allele_label = if is_ref {
                "REF".to_string()
            } else {
                alt_rank += 1;
                format!("ALT{alt_rank}")
            };
            if !is_ref {
                max_alt_len = max_alt_len.max(seq_len);
            }
            let node_steps = steps.iter().take(32).map(|&st| format_single_step(st)).collect();
            alleles.push(PangenomeSnarlAllele {
                allele_label,
                is_reference: is_ref,
                node_steps,
                sequence,
                seq_len,
                weight,
                frequency: (weight as f64) / denom,
                walk_ids,
            });
        }

        let non_ref_alleles: Vec<&PangenomeSnarlAllele> =
            alleles.iter().filter(|a| !a.is_reference).collect();
        let max_size_diff =
            non_ref_alleles.iter().map(|a| a.seq_len.abs_diff(ref_len)).max().unwrap_or(0);
        let all_same_len_as_ref = non_ref_alleles.iter().all(|a| a.seq_len == ref_len);
        let all_pure_ins = ref_len == 0 && non_ref_alleles.iter().all(|a| a.seq_len > 0);
        let all_pure_del = ref_len > 0 && non_ref_alleles.iter().all(|a| a.seq_len == 0);

        let bubble_type = if max_size_diff >= 50 || (ref_len >= 50 && !all_same_len_as_ref) {
            "SV".to_string()
        } else if all_same_len_as_ref {
            if ref_len <= 1 {
                "SNV".to_string()
            } else {
                "MNV".to_string()
            }
        } else if all_pure_ins
            || (non_ref_alleles.len() == 1 && non_ref_alleles[0].seq_len > ref_len)
        {
            "Insertion".to_string()
        } else if all_pure_del
            || (non_ref_alleles.len() == 1 && non_ref_alleles[0].seq_len < ref_len)
        {
            "Deletion".to_string()
        } else {
            "Complex".to_string()
        };

        let ref_frequency =
            alleles.iter().find(|a| a.is_reference).map(|a| a.frequency).unwrap_or(0.0);
        let snarl_num = snarls_out.len() + 1;
        snarls_out.push(PangenomeSnarlBubble {
            snarl_id: format!("snarl_{snarl_num}"),
            start_node: format_single_step(ref_steps[r_a]),
            end_node: format_single_step(ref_steps[r_b]),
            start: snarl_start_0,
            end: snarl_end_0,
            ref_len,
            max_alt_len,
            bubble_type,
            allele_count: alleles.len(),
            total_haplotypes: total_snarl_haplotypes,
            ref_frequency,
            alleles,
        });
    }

    snarls_out
}

/// Aligns a walk's sequence of oriented node steps `(node_id, is_reverse)` against the reference
/// walk's steps using node-length-weighted LCS and base-level prefix/suffix matching inside
/// diverging bubbles.
pub fn align_steps_to_reference(
    walk_steps: &[(u64, bool)],
    ref_steps: &[(u64, bool)],
    nodes: &BTreeMap<u64, Vec<u8>>,
) -> Vec<(u8, usize)> {
    let lcs = compute_step_lcs(walk_steps, ref_steps, nodes);
    align_steps_to_reference_with_lcs(walk_steps, ref_steps, nodes, &lcs)
}

/// Aligns `walk_steps` against `ref_steps` using a precomputed `lcs` vector of `(walk_idx,
/// ref_idx)` anchor pairs.
pub fn align_steps_to_reference_with_lcs(
    walk_steps: &[(u64, bool)],
    ref_steps: &[(u64, bool)],
    nodes: &BTreeMap<u64, Vec<u8>>,
    lcs: &[(usize, usize)],
) -> Vec<(u8, usize)> {
    let step_seq = |step: (u64, bool)| -> Vec<u8> {
        let Some(seq) = nodes.get(&step.0) else {
            return Vec::new();
        };
        if step.1 {
            reverse_complement_bytes(seq)
        } else {
            seq.clone()
        }
    };
    let step_len =
        |step: (u64, bool)| -> usize { nodes.get(&step.0).map(|s| s.len()).unwrap_or(0) };

    let align_diverging = |w_slice: &[(u64, bool)],
                           r_slice: &[(u64, bool)],
                           ops: &mut Vec<(u8, usize)>| {
        if w_slice.is_empty() && r_slice.is_empty() {
            return;
        }
        let mut w_seq = Vec::new();
        for &s in w_slice {
            w_seq.extend_from_slice(&step_seq(s));
        }
        let mut r_seq = Vec::new();
        for &s in r_slice {
            r_seq.extend_from_slice(&step_seq(s));
        }
        let w_len = w_seq.len();
        let r_len = r_seq.len();
        let max_prefix = w_len.min(r_len);
        let mut prefix = 0usize;
        while prefix < max_prefix && w_seq[prefix].eq_ignore_ascii_case(&r_seq[prefix]) {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < (w_len - prefix).min(r_len - prefix)
            && w_seq[w_len - 1 - suffix].eq_ignore_ascii_case(&r_seq[r_len - 1 - suffix])
        {
            suffix += 1;
        }

        push_cigar_op(ops, b'M', prefix);
        let w_mid = w_len - prefix - suffix;
        let r_mid = r_len - prefix - suffix;
        if w_mid == 0 {
            push_cigar_op(ops, b'D', r_mid);
        } else if r_mid == 0 {
            push_cigar_op(ops, b'I', w_mid);
        } else {
            let mismatch = w_mid.min(r_mid);
            let gap_pen = |g: usize| if g == 0 { 0 } else { 6 + (g - 1) };
            let mm_indel_pen = 4 * mismatch + gap_pen(w_mid - mismatch) + gap_pen(r_mid - mismatch);
            let ins_del_pen = gap_pen(w_mid) + gap_pen(r_mid);
            if mm_indel_pen <= ins_del_pen {
                push_cigar_op(ops, b'M', mismatch);
                push_cigar_op(ops, b'I', w_mid - mismatch);
                push_cigar_op(ops, b'D', r_mid - mismatch);
            } else {
                push_cigar_op(ops, b'I', w_mid);
                push_cigar_op(ops, b'D', r_mid);
            }
        }
        push_cigar_op(ops, b'M', suffix);
    };

    let mut ops = Vec::new();
    let (mut w_idx, mut r_idx) = (0usize, 0usize);
    for &(next_w, next_r) in lcs {
        align_diverging(&walk_steps[w_idx..next_w], &ref_steps[r_idx..next_r], &mut ops);
        push_cigar_op(&mut ops, b'M', step_len(walk_steps[next_w]));
        w_idx = next_w + 1;
        r_idx = next_r + 1;
    }
    align_diverging(&walk_steps[w_idx..], &ref_steps[r_idx..], &mut ops);
    ops
}

fn parse_walk_steps_str(walk_str: &str) -> Vec<(u64, bool)> {
    let mut steps = Vec::new();
    let bytes = walk_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'>' || b == b'<' {
            let is_rev = b == b'<';
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'>' && bytes[i] != b'<' {
                i += 1;
            }
            if let Ok(id) = walk_str[start..i].trim().parse::<u64>() {
                steps.push((id, is_rev));
            }
        } else {
            i += 1;
        }
    }
    steps
}

fn parse_p_line_steps_str(seg_list: &str) -> Vec<(u64, bool)> {
    let mut steps = Vec::new();
    for token in seg_list.split(',') {
        let t = token.trim();
        if t.len() < 2 {
            continue;
        }
        let orient = t.as_bytes()[t.len() - 1];
        if orient == b'+' || orient == b'-' {
            if let Ok(id) = t[..t.len() - 1].parse::<u64>() {
                steps.push((id, orient == b'-'));
            }
        }
    }
    steps
}

fn parse_pansn_or_region_path_name(raw_name: &str) -> (String, u32, String, u64) {
    // Supports PanSN `sample#hap#contig` or `sample#hap#contig:start-end` or plain `contig`.
    let (name_part, start_0) = if let Some((left, right)) = raw_name.rsplit_once(':') {
        let start_val = right.split('-').next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        (left, start_val)
    } else {
        (raw_name, 0)
    };
    let parts: Vec<&str> = name_part.splitn(3, '#').collect();
    if parts.len() == 3 {
        let hap = parts[1].parse::<u32>().unwrap_or(0);
        (parts[0].to_string(), hap, parts[2].to_string(), start_0)
    } else if parts.len() == 2 {
        (parts[0].to_string(), 0, parts[1].to_string(), start_0)
    } else {
        ("_gbwt_ref".to_string(), 0, name_part.to_string(), start_0)
    }
}

impl GfaInMemoryGraph {
    /// Loads a `.gfa` or `.gfa.gz` file from `uri` into memory.
    pub fn load_from_uri(uri: &str) -> Result<(Self, IoStats), String> {
        let size = get_file_size(uri).unwrap_or(0);
        if size > MAX_IN_MEMORY_GFA_BYTES {
            return Err(format!(
                "GFA file exceeds 64 MiB in-memory limit ({size} bytes); use .gbz.db or .gbz for whole-genome pangenome graphs"
            ));
        }
        let (raw_bytes, stats) = read_entire_file(uri).map_err(|e| e.to_string())?;
        let text_bytes = if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b {
            let mut decoder = MultiGzDecoder::new(&raw_bytes[..]);
            let mut decompressed = Vec::new();
            decoder
                .read_to_end(&mut decompressed)
                .map_err(|e| format!("Failed to decompress .gfa.gz: {e}"))?;
            decompressed
        } else {
            raw_bytes
        };
        let graph = Self::parse_from_bytes(&text_bytes)?;
        Ok((graph, stats))
    }

    /// Parses a GFA 1.0/1.1 byte buffer into a `GfaInMemoryGraph`.
    pub fn parse_from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let text = String::from_utf8_lossy(bytes);
        let mut nodes: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut edges: Vec<(u64, bool, u64, bool)> = Vec::new();
        let mut walks: Vec<GfaRawWalk> = Vec::new();
        let mut reference_samples: Vec<String> = Vec::new();

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split('\t');
            let Some(rec_type) = fields.next() else {
                continue;
            };
            match rec_type {
                "H" => {
                    for tag in fields {
                        if let Some(rs) = tag.strip_prefix("RS:Z:") {
                            for s in rs.split_whitespace() {
                                if !s.is_empty() && !reference_samples.iter().any(|x| x == s) {
                                    reference_samples.push(s.to_string());
                                }
                            }
                        }
                    }
                }
                "S" => {
                    let Some(id_str) = fields.next() else {
                        continue;
                    };
                    let Some(seq_str) = fields.next() else {
                        continue;
                    };
                    let Ok(node_id) = id_str.trim().parse::<u64>() else {
                        continue;
                    };
                    let seq_bytes =
                        if seq_str == "*" { Vec::new() } else { seq_str.as_bytes().to_vec() };
                    nodes.insert(node_id, seq_bytes);
                }
                "L" => {
                    let Some(from_str) = fields.next() else {
                        continue;
                    };
                    let Some(from_orient) = fields.next() else {
                        continue;
                    };
                    let Some(to_str) = fields.next() else {
                        continue;
                    };
                    let Some(to_orient) = fields.next() else {
                        continue;
                    };
                    if let (Ok(from_id), Ok(to_id)) =
                        (from_str.trim().parse::<u64>(), to_str.trim().parse::<u64>())
                    {
                        edges.push((
                            from_id,
                            from_orient.trim() == "-",
                            to_id,
                            to_orient.trim() == "-",
                        ));
                    }
                }
                "W" => {
                    let Some(sample) = fields.next() else {
                        continue;
                    };
                    let Some(hap_str) = fields.next() else {
                        continue;
                    };
                    let Some(contig) = fields.next() else {
                        continue;
                    };
                    let Some(start_str) = fields.next() else {
                        continue;
                    };
                    let Some(end_str) = fields.next() else {
                        continue;
                    };
                    let Some(walk_str) = fields.next() else {
                        continue;
                    };
                    let haplotype = hap_str.trim().parse::<u32>().unwrap_or(0);
                    let start_0 = start_str.trim().parse::<u64>().unwrap_or(0);
                    let end_0 = end_str.trim().parse::<u64>().unwrap_or(start_0);
                    let steps = parse_walk_steps_str(walk_str);
                    if steps.is_empty() {
                        continue;
                    }
                    let mut weight: Option<u32> = None;
                    let mut cigar: Option<String> = None;
                    for tag in fields {
                        if let Some(wt_str) = tag.strip_prefix("WT:i:") {
                            weight = wt_str.trim().parse::<u32>().ok();
                        } else if let Some(cg_str) = tag.strip_prefix("CG:Z:") {
                            let trimmed = cg_str.trim();
                            if !trimmed.is_empty() && trimmed != "*" {
                                cigar = Some(trimmed.to_string());
                            }
                        }
                    }
                    walks.push(GfaRawWalk {
                        sample: sample.trim().to_string(),
                        haplotype,
                        contig: contig.trim().to_string(),
                        start_0,
                        end_0,
                        steps,
                        weight,
                        cigar,
                    });
                }
                "P" => {
                    let Some(path_name) = fields.next() else {
                        continue;
                    };
                    let Some(seg_list) = fields.next() else {
                        continue;
                    };
                    let _overlaps = fields.next();
                    let steps = parse_p_line_steps_str(seg_list);
                    if steps.is_empty() {
                        continue;
                    }
                    let (sample, haplotype, contig, start_0) =
                        parse_pansn_or_region_path_name(path_name.trim());
                    let mut weight: Option<u32> = None;
                    let mut cigar: Option<String> = None;
                    for tag in fields {
                        if let Some(wt_str) = tag.strip_prefix("WT:i:") {
                            weight = wt_str.trim().parse::<u32>().ok();
                        } else if let Some(cg_str) = tag.strip_prefix("CG:Z:") {
                            let trimmed = cg_str.trim();
                            if !trimmed.is_empty() && trimmed != "*" {
                                cigar = Some(trimmed.to_string());
                            }
                        }
                    }
                    walks.push(GfaRawWalk {
                        sample,
                        haplotype,
                        contig,
                        start_0,
                        end_0: 0,
                        steps,
                        weight,
                        cigar,
                    });
                }
                _ => {}
            }
        }

        // Compute contig lengths from reference/named walks.
        let mut contig_max: HashMap<String, u64> = HashMap::new();
        for w in &walks {
            let seq_len: u64 = w
                .steps
                .iter()
                .map(|&(id, _)| nodes.get(&id).map(|s| s.len() as u64).unwrap_or(0))
                .sum();
            let end_coord = w.end_0.max(w.start_0 + seq_len);
            if !w.contig.is_empty() && w.contig != "unknown" {
                let entry = contig_max.entry(w.contig.clone()).or_insert(0);
                *entry = (*entry).max(end_coord);
            }
        }
        let mut contig_lengths: Vec<(String, u64)> = contig_max.into_iter().collect();
        contig_lengths.sort_by(|a, b| a.0.cmp(&b.0));

        Ok(Self { nodes, edges, walks, reference_samples, contig_lengths })
    }

    fn assemble_steps_sequence(&self, steps: &[(u64, bool)]) -> Vec<u8> {
        let mut seq = Vec::new();
        for &(node_id, is_rev) in steps {
            if let Some(node_seq) = self.nodes.get(&node_id) {
                if is_rev {
                    seq.extend_from_slice(&reverse_complement_bytes(node_seq));
                } else {
                    seq.extend_from_slice(node_seq);
                }
            }
        }
        seq
    }

    /// Projects the walks in this GFA subgraph onto `query_contig` over 0-based `[start_0, end_0)`.
    pub fn query_region(
        &self,
        query_contig: &str,
        start_0: u64,
        end_0: u64,
    ) -> PangenomeRegionResult {
        let span_bp = end_0.saturating_sub(start_0);
        if span_bp > MAX_PANGENOME_QUERY_BP {
            return PangenomeRegionResult {
                skipped_zoom: true,
                node_count: self.nodes.len(),
                edge_count: self.edges.len(),
                ..Default::default()
            };
        }
        if self.walks.is_empty() {
            return PangenomeRegionResult {
                node_count: self.nodes.len(),
                edge_count: self.edges.len(),
                ..Default::default()
            };
        }

        let q_norm = crate::bigwig::canonical_chrom_key(query_contig).to_ascii_uppercase();
        let is_ref_sample = |s: &str| -> bool {
            s == "_gbwt_ref"
                || self.reference_samples.iter().any(|r| r.eq_ignore_ascii_case(s))
                || s.eq_ignore_ascii_case("GRCh38")
                || s.eq_ignore_ascii_case("CHM13")
                || s.eq_ignore_ascii_case("GRCh37")
                || s.eq_ignore_ascii_case("hg38")
                || s.eq_ignore_ascii_case("hs1")
        };

        // Pick the reference walk: prefer a reference-sample walk matching `query_contig`,
        // then any walk matching `query_contig`, then walk 0 if only one component is present.
        let ref_walk_idx = self
            .walks
            .iter()
            .position(|w| {
                is_ref_sample(&w.sample)
                    && (w.contig == query_contig
                        || crate::bigwig::canonical_chrom_key(&w.contig)
                            .eq_ignore_ascii_case(&q_norm))
            })
            .or_else(|| {
                self.walks.iter().position(|w| {
                    w.contig == query_contig
                        || crate::bigwig::canonical_chrom_key(&w.contig)
                            .eq_ignore_ascii_case(&q_norm)
                })
            });

        let Some(ref_idx) = ref_walk_idx else {
            return PangenomeRegionResult {
                node_count: self.nodes.len(),
                edge_count: self.edges.len(),
                ..Default::default()
            };
        };

        let ref_raw = &self.walks[ref_idx];
        let ref_seq_bytes = self.assemble_steps_sequence(&ref_raw.steps);
        let ref_start_0 = ref_raw.start_0;
        let ref_end_0 = ref_start_0 + ref_seq_bytes.len() as u64;

        let clip_start_0 = start_0.max(ref_start_0);
        let clip_end_0 = end_0.max(clip_start_0 + 1).min(ref_end_0.max(clip_start_0 + 1));

        // Deduplicate non-reference walks by identical node steps (or sequence) so raw `.gfa`
        // files collapse identical haplotypes just like `HaplotypeOutput::Distinct`.
        struct CollapsedWalk {
            steps: Vec<(u64, bool)>,
            weight: u32,
            cigar: Option<String>,
            samples: Vec<String>,
        }

        let mut ref_weight: u32 = ref_raw.weight.unwrap_or(1).max(1);
        let mut ref_samples: Vec<String> = Vec::new();
        if !ref_raw.sample.is_empty()
            && ref_raw.sample != "unknown"
            && ref_raw.sample != "_gbwt_ref"
        {
            ref_samples.push(format!("{}#{}", ref_raw.sample, ref_raw.haplotype));
        }

        let mut collapsed_non_ref: Vec<CollapsedWalk> = Vec::new();
        let mut step_index_map: HashMap<Vec<(u64, bool)>, usize> = HashMap::new();

        for (idx, w) in self.walks.iter().enumerate() {
            if idx == ref_idx {
                continue;
            }
            let w_weight = w.weight.unwrap_or(1).max(1);
            let sample_tag = if !w.sample.is_empty() && w.sample != "unknown" {
                Some(format!("{}#{}", w.sample, w.haplotype))
            } else {
                None
            };

            if w.steps == ref_raw.steps {
                ref_weight += w_weight;
                if let Some(st) = sample_tag
                    && !ref_samples.contains(&st)
                {
                    ref_samples.push(st);
                }
                continue;
            }

            if let Some(&existing_idx) = step_index_map.get(&w.steps) {
                let entry = &mut collapsed_non_ref[existing_idx];
                entry.weight += w_weight;
                if entry.cigar.is_none() && w.cigar.is_some() {
                    entry.cigar = w.cigar.clone();
                }
                if let Some(st) = sample_tag
                    && !entry.samples.contains(&st)
                {
                    entry.samples.push(st);
                }
            } else {
                let new_idx = collapsed_non_ref.len();
                step_index_map.insert(w.steps.clone(), new_idx);
                collapsed_non_ref.push(CollapsedWalk {
                    steps: w.steps.clone(),
                    weight: w_weight,
                    cigar: w.cigar.clone(),
                    samples: sample_tag.into_iter().collect(),
                });
            }
        }

        // Sort non-reference walks by descending weight (most common allele walk first).
        collapsed_non_ref
            .sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| a.steps.cmp(&b.steps)));

        let total_haplotypes: u32 =
            ref_weight + collapsed_non_ref.iter().map(|c| c.weight).sum::<u32>();
        let denom = (total_haplotypes.max(1)) as f64;

        let format_steps = |steps: &[(u64, bool)]| -> Vec<String> {
            steps
                .iter()
                .take(128)
                .map(|&(id, rev)| format!("{}{id}", if rev { '<' } else { '>' }))
                .collect()
        };

        let ref_display_name = if ref_raw.sample == "_gbwt_ref" || ref_raw.sample.is_empty() {
            format!("Ref ({})", ref_raw.contig)
        } else {
            format!("{}#{}#{}", ref_raw.sample, ref_raw.haplotype, ref_raw.contig)
        };

        let mut walks_out: Vec<PangenomeWalkRecord> =
            Vec::with_capacity(1 + collapsed_non_ref.len());

        let ref_cigar_ops = vec![(b'M', ref_seq_bytes.len())];
        let (r_pos, r_end, r_spans, r_mm, r_ins, r_del) = project_walk_to_reference(
            ref_start_0,
            &ref_seq_bytes,
            &ref_seq_bytes,
            &ref_cigar_ops,
            clip_start_0,
            clip_end_0,
        );

        walks_out.push(PangenomeWalkRecord {
            walk_id: "ref".to_string(),
            name: ref_display_name.clone(),
            samples: ref_samples,
            is_reference: true,
            pos: r_pos,
            end_pos: r_end,
            weight: ref_weight,
            total_haplotypes,
            frequency: (ref_weight as f64) / denom,
            cigar: format!("{}M", ref_seq_bytes.len()),
            seq_len: ref_seq_bytes.len() as u32,
            spans: r_spans,
            mismatches: r_mm,
            insertions: r_ins,
            deletions: r_del,
            node_steps: format_steps(&ref_raw.steps),
            row: 0,
        });

        let mut ref_nodes: Vec<PangenomeNodeSpan> = Vec::new();
        let mut cur_node_0 = ref_start_0;
        for &(node_id, is_rev) in &ref_raw.steps {
            let len = self.nodes.get(&node_id).map(|s| s.len() as u64).unwrap_or(0);
            let n_start = cur_node_0;
            let n_end = cur_node_0 + len;
            cur_node_0 = n_end;
            if n_end > clip_start_0 && n_start < clip_end_0 && ref_nodes.len() < 512 {
                ref_nodes.push(PangenomeNodeSpan {
                    node: format!("{}{node_id}", if is_rev { '<' } else { '>' }),
                    start: n_start,
                    end: n_end,
                });
            }
        }

        let non_ref_step_weights: Vec<(Vec<(u64, bool)>, u32)> =
            collapsed_non_ref.iter().map(|cw| (cw.steps.clone(), cw.weight)).collect();
        let walk_lcs_list: Vec<Vec<(usize, usize)>> = collapsed_non_ref
            .iter()
            .map(|cw| compute_step_lcs(&cw.steps, &ref_raw.steps, &self.nodes))
            .collect();
        let snarls_out = extract_snarl_bubbles_with_lcs(
            &ref_raw.steps,
            ref_start_0,
            ref_weight,
            &non_ref_step_weights,
            &walk_lcs_list,
            &self.nodes,
            clip_start_0,
            clip_end_0,
        );

        for (i, cw) in collapsed_non_ref.into_iter().enumerate() {
            let walk_num = i + 1;
            let walk_seq_bytes = self.assemble_steps_sequence(&cw.steps);
            let cigar_ops = if let Some(ref cg_str) = cw.cigar {
                parse_cigar_str(cg_str)
            } else {
                align_steps_to_reference_with_lcs(
                    &cw.steps,
                    &ref_raw.steps,
                    &self.nodes,
                    &walk_lcs_list[i],
                )
            };
            let cigar_str = cw.cigar.unwrap_or_else(|| format_cigar_ops(&cigar_ops));

            let (pos, end_pos, spans, mismatches, insertions, deletions) =
                project_walk_to_reference(
                    ref_start_0,
                    &ref_seq_bytes,
                    &walk_seq_bytes,
                    &cigar_ops,
                    clip_start_0,
                    clip_end_0,
                );

            let label = if cw.samples.len() == 1 {
                cw.samples[0].clone()
            } else if cw.samples.len() > 1 {
                format!("{} (+{} more)", cw.samples[0], cw.samples.len() - 1)
            } else {
                format!("Allele Walk #{walk_num}")
            };

            walks_out.push(PangenomeWalkRecord {
                walk_id: format!("walk_{walk_num}"),
                name: label,
                samples: cw.samples,
                is_reference: false,
                pos,
                end_pos,
                weight: cw.weight,
                total_haplotypes,
                frequency: (cw.weight as f64) / denom,
                cigar: cigar_str,
                seq_len: walk_seq_bytes.len() as u32,
                spans,
                mismatches,
                insertions,
                deletions,
                node_steps: format_steps(&cw.steps),
                row: walk_num,
            });
        }

        let distinct_walks = walks_out.len();
        PangenomeRegionResult {
            walks: walks_out,
            snarls: snarls_out,
            ref_nodes,
            total_haplotypes,
            distinct_walks,
            node_count: self.nodes.len(),
            edge_count: self.edges.len(),
            ref_path_name: ref_display_name,
            ref_start: clip_start_0,
            ref_end: clip_end_0,
            skipped_zoom: false,
        }
    }
}

#[cfg(feature = "native_backends")]
mod sqlite_remote_vfs {
    use crate::gcs_io::{CachedRandomAccessFile, IoStats};
    use libsqlite3_sys as ffi;
    use std::collections::hash_map::RandomState;
    use std::collections::HashMap;
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::hash::{BuildHasher, Hasher};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const VFS_NAME: &[u8] = b"spindle_remote\0";
    const SQLITE_REMOTE_PAGE_SIZE: u64 = 1024 * 1024; // 1 MiB range blocks
    /// Unix epoch (`1970-01-01T00:00:00Z`) as Julian Day Number * 86,400,000 ms.
    const UNIX_EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

    struct RegisteredVfsTarget {
        uri: String,
        stats: Arc<Mutex<IoStats>>,
    }

    struct SpindleVfsFileState {
        reader: CachedRandomAccessFile,
        shared_stats: Arc<Mutex<IoStats>>,
    }

    // Safety invariant:
    // - `#[repr(C)]` places `base: ffi::sqlite3_file` at offset 0 with alignment equal to
    //   `align_of::<ffi::sqlite3_file>()` (verified by compile-time assertions below), so any
    //   SQLite-allocated buffer of `szOsFile = size_of::<SpindleSqliteFile>()` bytes aligned for
    //   `ffi::sqlite3_file` can be accessed as `SpindleSqliteFile`.
    // - `state` is either null or a uniquely owned pointer obtained from
    //   `Box::into_raw(Box::new(SpindleVfsFileState { ... }))` in `vfs_open`. Once non-null, it is
    //   accessed sequentially under SQLite's per-file serialization and reclaimed at most once in
    //   `io_close`, which clears `state` back to null before dropping the `Box`.
    #[repr(C)]
    struct SpindleSqliteFile {
        // Safety invariant: always at offset 0; initialized by `vfs_open` to either null (on error
        // or after `io_close`) or `&SPINDLE_IO_METHODS` (on `SQLITE_OK`).
        base: ffi::sqlite3_file,
        // Safety invariant: null, or a uniquely owned pointer from
        // `Box::into_raw(Box<SpindleVfsFileState>)` reclaimed at most once in `io_close`.
        state: *mut SpindleVfsFileState,
    }

    const _: () = {
        assert!(std::mem::offset_of!(SpindleSqliteFile, base) == 0);
        assert!(
            std::mem::align_of::<SpindleSqliteFile>() == std::mem::align_of::<ffi::sqlite3_file>()
        );
        assert!(std::mem::size_of::<SpindleSqliteFile>() <= c_int::MAX as usize);
    };

    static VFS_TARGETS: OnceLock<Mutex<HashMap<String, RegisteredVfsTarget>>> = OnceLock::new();
    static NEXT_VFS_ID: AtomicU64 = AtomicU64::new(1);
    static VFS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

    static SPINDLE_IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
        iVersion: 1,
        xClose: Some(io_close),
        xRead: Some(io_read),
        xWrite: Some(io_write),
        xTruncate: Some(io_truncate),
        xSync: Some(io_sync),
        xFileSize: Some(io_file_size),
        xLock: Some(io_lock),
        xUnlock: Some(io_unlock),
        xCheckReservedLock: Some(io_check_reserved_lock),
        xFileControl: Some(io_file_control),
        xSectorSize: Some(io_sector_size),
        xDeviceCharacteristics: Some(io_device_characteristics),
        xShmMap: None,
        xShmLock: None,
        xShmBarrier: None,
        xShmUnmap: None,
        xFetch: None,
        xUnfetch: None,
    };

    /// Closes a SQLite remote VFS file handle and reclaims its owned `SpindleVfsFileState`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `p_file` is non-null:
    /// 1. `p_file` is aligned for `SpindleSqliteFile` (`align_of::<ffi::sqlite3_file>()`) and
    ///    points to a live, initialized `SpindleSqliteFile` allocation opened by `vfs_open`, with
    ///    `state` upholding `SpindleSqliteFile`'s safety invariant.
    /// 2. No other thread or alias reads or writes `p_file` or `*(*p_file).state` for the duration
    ///    of this call.
    /// 3. After `io_close` returns, no further `sqlite3_io_methods` callbacks access the reclaimed
    ///    `SpindleVfsFileState`.
    ///
    /// Postconditions: clears `(*p_file).state` and `(*p_file).base.pMethods` to null and drops
    /// any previously owned `Box<SpindleVfsFileState>` exactly once.
    unsafe extern "C" fn io_close(p_file: *mut ffi::sqlite3_file) -> c_int {
        if p_file.is_null() {
            return ffi::SQLITE_OK;
        }
        let f_ptr = p_file.cast::<SpindleSqliteFile>();
        // SAFETY:
        // - `p_file` is non-null (checked above).
        // - By `io_close`'s `# Safety` contract, `f_ptr` is aligned for `SpindleSqliteFile`, points
        //   to a live, initialized `SpindleSqliteFile` with `base` at offset 0 (asserted at compile
        //   time), and has exclusive access for this call.
        // - Reading `state` and writing null to `state` and `base.pMethods` through raw pointers
        //   transfers ownership of any non-null `state_ptr` out of `*f_ptr` before dropping it,
        //   maintaining `SpindleSqliteFile`'s invariant against double-free.
        let state_ptr = unsafe {
            let state_field = &raw mut (*f_ptr).state;
            let state_ptr = state_field.read();
            state_field.write(ptr::null_mut());
            (&raw mut (*f_ptr).base.pMethods).write(ptr::null());
            state_ptr
        };
        if !state_ptr.is_null() {
            // SAFETY:
            // - `state_ptr` is non-null (checked above).
            // - By `SpindleSqliteFile`'s safety invariant and `io_close`'s `# Safety` contract,
            //   `state_ptr` was created via `Box::into_raw(Box::new(SpindleVfsFileState { ... }))`
            //   in `vfs_open` using the global allocator, is exclusively owned, and
            //   `(*f_ptr).state` has already been cleared to null so it cannot be reclaimed again.
            let state = unsafe { Box::from_raw(state_ptr) };
            drop(state);
        }
        ffi::SQLITE_OK
    }

    /// Reads `i_amt` bytes at byte offset `i_ofst` into SQLite's destination buffer `z_buf`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `p_file` and `z_buf` are non-null,
    /// `i_amt > 0`, and `i_ofst >= 0`:
    /// 1. `p_file` is aligned for `SpindleSqliteFile` and points to a live, initialized
    ///    `SpindleSqliteFile` opened by `vfs_open` and not yet closed by `io_close`, upholding
    ///    `SpindleSqliteFile`'s safety invariant.
    /// 2. `z_buf` is valid for writes of `i_amt as usize` contiguous bytes within a single live
    ///    allocation (the bytes may be uninitialized on entry).
    /// 3. For the entire duration of this call, no other thread or alias accesses `p_file`,
    ///    `*(*p_file).state`, or `[z_buf, z_buf + i_amt)`, and `[z_buf, z_buf + i_amt)` does not
    ///    overlap `p_file` or its heap-allocated `SpindleVfsFileState`.
    ///
    /// Postconditions: initializes all `i_amt` bytes of `z_buf` (zero-filling any short-read tail)
    /// without reading prior uninitialized bytes from `z_buf`.
    unsafe extern "C" fn io_read(
        p_file: *mut ffi::sqlite3_file,
        z_buf: *mut c_void,
        i_amt: c_int,
        i_ofst: ffi::sqlite3_int64,
    ) -> c_int {
        if p_file.is_null() || z_buf.is_null() || i_amt <= 0 || i_ofst < 0 {
            return ffi::SQLITE_IOERR_READ;
        }
        let f_ptr = p_file.cast::<SpindleSqliteFile>();
        // SAFETY:
        // - `p_file` is non-null (checked above).
        // - By `io_read`'s `# Safety` contract and the compile-time layout assertions on
        //   `SpindleSqliteFile`, `f_ptr` is aligned and points to a live, initialized
        //   `SpindleSqliteFile` with no concurrent mutation during this call.
        let state_ptr = unsafe { (&raw const (*f_ptr).state).read() };
        if state_ptr.is_null() {
            return ffi::SQLITE_IOERR_READ;
        }
        // SAFETY:
        // - `state_ptr` is non-null (checked above).
        // - By `SpindleSqliteFile`'s safety invariant and `io_read`'s `# Safety` contract,
        //   `state_ptr` points to a live, initialized `SpindleVfsFileState` allocated via `Box` in
        //   `vfs_open`, has exclusive access for the duration of this call, and is not reclaimed
        //   until `io_close`.
        let state = unsafe { &mut *state_ptr };
        let amt = i_amt as usize;
        let dst = z_buf.cast::<u8>();
        // SAFETY:
        // - `dst` is non-null (`z_buf` checked non-null above) and aligned for `u8` (alignment 1).
        // - `i_amt > 0` (checked above), so `amt <= c_int::MAX as usize <= isize::MAX as usize`.
        // - By `io_read`'s `# Safety` contract, `dst` is valid for writes of `amt` contiguous bytes
        //   in a single live allocation, does not alias `state`, and is not concurrently accessed
        //   for the duration of this call.
        // - `ptr::write_bytes(dst, 0, amt)` initializes all `amt` bytes to `0u8` before creating
        //   `&mut [u8]`, discharging `slice::from_raw_parts_mut`'s initialization obligation even
        //   when SQLite passes an uninitialized caller buffer.
        let buf_slice = unsafe {
            ptr::write_bytes(dst, 0, amt);
            std::slice::from_raw_parts_mut(dst, amt)
        };

        let _ = state.reader.take_stats();
        match state.reader.read_at(i_ofst as u64, buf_slice) {
            Ok(n) => {
                let delta = state.reader.take_stats();
                if let Ok(mut guard) = state.shared_stats.lock() {
                    guard.merge(&delta);
                }
                if n < amt {
                    buf_slice[n..amt].fill(0);
                    ffi::SQLITE_IOERR_SHORT_READ
                } else {
                    ffi::SQLITE_OK
                }
            }
            Err(_) => ffi::SQLITE_IOERR_READ,
        }
    }

    extern "C" fn io_write(
        _p_file: *mut ffi::sqlite3_file,
        _z_buf: *const c_void,
        _i_amt: c_int,
        _i_ofst: ffi::sqlite3_int64,
    ) -> c_int {
        ffi::SQLITE_READONLY
    }

    extern "C" fn io_truncate(_p_file: *mut ffi::sqlite3_file, _size: ffi::sqlite3_int64) -> c_int {
        ffi::SQLITE_READONLY
    }

    extern "C" fn io_sync(_p_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
        ffi::SQLITE_OK
    }

    /// Writes the remote file's total byte size into `*p_size`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `p_file` and `p_size` are non-null:
    /// 1. `p_file` is aligned for `SpindleSqliteFile` and points to a live, initialized
    ///    `SpindleSqliteFile` opened by `vfs_open` and not yet closed by `io_close`, upholding
    ///    `SpindleSqliteFile`'s safety invariant.
    /// 2. `p_size` is properly aligned for `ffi::sqlite3_int64` and valid for writes of
    ///    `size_of::<ffi::sqlite3_int64>()` bytes within a live allocation (the pointee may be
    ///    uninitialized on entry).
    /// 3. For the duration of this call, no concurrent writes occur to `p_file` or
    ///    `*(*p_file).state`, no other thread or alias accesses `p_size`, and `p_size` does not
    ///    overlap `p_file` or `*(*p_file).state`.
    unsafe extern "C" fn io_file_size(
        p_file: *mut ffi::sqlite3_file,
        p_size: *mut ffi::sqlite3_int64,
    ) -> c_int {
        if p_file.is_null() || p_size.is_null() {
            return ffi::SQLITE_IOERR_FSTAT;
        }
        let f_ptr = p_file.cast::<SpindleSqliteFile>();
        // SAFETY:
        // - `p_file` is non-null (checked above).
        // - By `io_file_size`'s `# Safety` contract and the compile-time layout assertions on
        //   `SpindleSqliteFile`, `f_ptr` is aligned and points to a live, initialized
        //   `SpindleSqliteFile` with no concurrent mutation during this call.
        let state_ptr = unsafe { (&raw const (*f_ptr).state).read() };
        if state_ptr.is_null() {
            return ffi::SQLITE_IOERR_FSTAT;
        }
        // SAFETY:
        // - `state_ptr` is non-null (checked above).
        // - By `SpindleSqliteFile`'s safety invariant and `io_file_size`'s `# Safety` contract,
        //   `state_ptr` points to a live, initialized `SpindleVfsFileState` allocated via `Box` in
        //   `vfs_open`, and no concurrent mutation occurs during this call.
        let state = unsafe { &*state_ptr };
        let Ok(file_size) = ffi::sqlite3_int64::try_from(state.reader.file_size()) else {
            return ffi::SQLITE_IOERR_FSTAT;
        };
        // SAFETY:
        // - `p_size` is non-null (checked above).
        // - By `io_file_size`'s `# Safety` contract, `p_size` is aligned for `ffi::sqlite3_int64`,
        //   valid for writes of `size_of::<ffi::sqlite3_int64>()` bytes, and not concurrently
        //   accessed during this call. `ptr::write` does not read prior uninitialized contents.
        unsafe {
            p_size.write(file_size);
        }
        ffi::SQLITE_OK
    }

    extern "C" fn io_lock(_p_file: *mut ffi::sqlite3_file, _e_lock: c_int) -> c_int {
        ffi::SQLITE_OK
    }

    extern "C" fn io_unlock(_p_file: *mut ffi::sqlite3_file, _e_lock: c_int) -> c_int {
        ffi::SQLITE_OK
    }

    /// Reports that no reserved lock is held on this immutable remote database.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `p_res_out` is non-null, `p_res_out`
    /// is properly aligned for `c_int`, valid for writes of `size_of::<c_int>()` bytes within a
    /// live allocation (the pointee may be uninitialized on entry), and not concurrently accessed
    /// by another thread or alias for the duration of this call.
    unsafe extern "C" fn io_check_reserved_lock(
        _p_file: *mut ffi::sqlite3_file,
        p_res_out: *mut c_int,
    ) -> c_int {
        if !p_res_out.is_null() {
            // SAFETY:
            // - `p_res_out` is non-null (checked above).
            // - By `io_check_reserved_lock`'s `# Safety` contract, `p_res_out` is aligned for
            //   `c_int`, valid for writes, and exclusively accessed for this call. `ptr::write`
            //   does not read prior uninitialized contents.
            unsafe {
                p_res_out.write(0);
            }
        }
        ffi::SQLITE_OK
    }

    extern "C" fn io_file_control(
        _p_file: *mut ffi::sqlite3_file,
        _op: c_int,
        _p_arg: *mut c_void,
    ) -> c_int {
        ffi::SQLITE_NOTFOUND
    }

    extern "C" fn io_sector_size(_p_file: *mut ffi::sqlite3_file) -> c_int {
        4096
    }

    extern "C" fn io_device_characteristics(_p_file: *mut ffi::sqlite3_file) -> c_int {
        ffi::SQLITE_IOCAP_IMMUTABLE
    }

    /// Opens a registered remote URI target for read-only streaming access via SQLite.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that:
    /// 1. Whenever `p_file` is non-null, `p_file` is properly aligned for `SpindleSqliteFile`
    ///    (`align_of::<ffi::sqlite3_file>()`), points to at least `size_of::<SpindleSqliteFile>()`
    ///    writable bytes within a single live allocation (which may be uninitialized on entry), and
    ///    is not concurrently accessed by any other thread or alias for the duration of this call.
    /// 2. Whenever `z_name` is non-null, `z_name` points to a valid NUL-terminated C string within
    ///    a single live allocation of length `<= isize::MAX` that is not mutated for the duration
    ///    of this call.
    /// 3. Whenever `p_out_flags` is non-null, `p_out_flags` is properly aligned for `c_int`, valid
    ///    for writes of `size_of::<c_int>()` bytes within a live allocation (which may be
    ///    uninitialized), disjoint from `p_file` and `z_name`, and not concurrently accessed for
    ///    the duration of this call.
    ///
    /// Postconditions: whenever `p_file` is non-null, `(*p_file).base.pMethods` and
    /// `(*p_file).state` are always initialized before returning: to null on any error (including
    /// when `z_name` is null, as required by SQLite's `sqlite3_vfs::xOpen` contract), or to
    /// `&SPINDLE_IO_METHODS` and a uniquely owned `Box::into_raw(Box<SpindleVfsFileState>)` on
    /// `SQLITE_OK`.
    unsafe extern "C" fn vfs_open(
        _p_vfs: *mut ffi::sqlite3_vfs,
        z_name: ffi::sqlite3_filename,
        p_file: *mut ffi::sqlite3_file,
        _flags: c_int,
        p_out_flags: *mut c_int,
    ) -> c_int {
        if p_file.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        let f_ptr = p_file.cast::<SpindleSqliteFile>();
        // SAFETY:
        // - `p_file` is non-null (checked above).
        // - By `vfs_open`'s `# Safety` contract and the compile-time layout assertions on
        //   `SpindleSqliteFile`, `f_ptr` is properly aligned and valid for writes of
        //   `size_of::<SpindleSqliteFile>()` bytes, with exclusive access for this call.
        // - Raw pointer writes initialize both fields without creating a `&mut SpindleSqliteFile`
        //   over potentially uninitialized caller memory, satisfying SQLite's requirement that
        //   `pMethods` be set to NULL on every error path (including `z_name == NULL`).
        unsafe {
            (&raw mut (*f_ptr).base.pMethods).write(ptr::null());
            (&raw mut (*f_ptr).state).write(ptr::null_mut());
        }
        if z_name.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }

        // SAFETY:
        // - `z_name` is non-null (checked above).
        // - By `vfs_open`'s `# Safety` contract, `z_name` points to a valid NUL-terminated C string
        //   in a live allocation of length `<= isize::MAX` that is not mutated while borrowed by
        //   `CStr::from_ptr`. The returned `&CStr` is immediately copied into an owned `String` and
        //   dropped.
        let key = unsafe { CStr::from_ptr(z_name) }.to_string_lossy().into_owned();
        let (uri, shared_stats) = {
            let map_mutex = VFS_TARGETS.get_or_init(|| Mutex::new(HashMap::new()));
            let Ok(guard) = map_mutex.lock() else {
                return ffi::SQLITE_CANTOPEN;
            };
            let Some(target) = guard.get(&key) else {
                return ffi::SQLITE_CANTOPEN;
            };
            (target.uri.clone(), target.stats.clone())
        };

        let mut reader =
            match CachedRandomAccessFile::open_with_page_size(&uri, SQLITE_REMOTE_PAGE_SIZE) {
                Ok(r) => r,
                Err(_) => return ffi::SQLITE_CANTOPEN,
            };
        let init_stats = reader.take_stats();
        if let Ok(mut guard) = shared_stats.lock() {
            guard.merge(&init_stats);
        }

        let state_ptr = Box::into_raw(Box::new(SpindleVfsFileState { reader, shared_stats }));
        // SAFETY:
        // - `f_ptr` remains aligned, live, and exclusively accessible for this call per
        //   `vfs_open`'s `# Safety` contract, with no intervening invalidation.
        // - Writing `state_ptr` (from `Box::into_raw`) and `&raw const SPINDLE_IO_METHODS`
        //   (`'static` vtable) establishes `SpindleSqliteFile`'s safety invariant and transfers
        //   ownership of `state_ptr` to `*f_ptr` until reclaimed by `io_close`.
        unsafe {
            (&raw mut (*f_ptr).state).write(state_ptr);
            (&raw mut (*f_ptr).base.pMethods).write(&raw const SPINDLE_IO_METHODS);
        }
        if !p_out_flags.is_null() {
            // SAFETY:
            // - `p_out_flags` is non-null (checked above).
            // - By `vfs_open`'s `# Safety` contract, `p_out_flags` is aligned for `c_int`, valid
            //   for writes, disjoint from `p_file`, and not concurrently accessed. `ptr::write`
            //   does not read prior uninitialized contents.
            unsafe {
                p_out_flags.write(ffi::SQLITE_OPEN_READONLY);
            }
        }
        ffi::SQLITE_OK
    }

    extern "C" fn vfs_delete(
        _p_vfs: *mut ffi::sqlite3_vfs,
        _z_name: *const c_char,
        _sync_dir: c_int,
    ) -> c_int {
        ffi::SQLITE_READONLY
    }

    /// Reports that sidecar/journal paths are absent for read-only remote databases.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `p_res_out` is non-null, `p_res_out`
    /// is properly aligned for `c_int`, valid for writes of `size_of::<c_int>()` bytes within a
    /// live allocation (the pointee may be uninitialized on entry), and not concurrently accessed
    /// by another thread or alias for the duration of this call.
    unsafe extern "C" fn vfs_access(
        _p_vfs: *mut ffi::sqlite3_vfs,
        _z_name: *const c_char,
        _flags: c_int,
        p_res_out: *mut c_int,
    ) -> c_int {
        if !p_res_out.is_null() {
            // SAFETY:
            // - `p_res_out` is non-null (checked above).
            // - By `vfs_access`'s `# Safety` contract, `p_res_out` is aligned for `c_int`, valid
            //   for writes, and exclusively accessed for this call. `ptr::write` does not read
            //   prior uninitialized contents.
            unsafe {
                p_res_out.write(0);
            }
        }
        ffi::SQLITE_OK
    }

    /// Copies the virtual VFS path `z_name` unchanged into SQLite's output buffer `z_out`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `z_name` and `z_out` are non-null
    /// and `n_out > 0`:
    /// 1. `z_name` points to a valid NUL-terminated C string within a single live allocation of
    ///    length `<= isize::MAX` that is not mutated for the duration of this call.
    /// 2. `z_out` is valid for writes of `n_out as usize` contiguous bytes within a single live
    ///    allocation (the bytes may be uninitialized on entry).
    /// 3. The `[z_out, z_out + n_out)` byte range does not overlap `z_name` and is not concurrently
    ///    accessed by any other thread or alias for the duration of this call.
    unsafe extern "C" fn vfs_full_pathname(
        _p_vfs: *mut ffi::sqlite3_vfs,
        z_name: *const c_char,
        n_out: c_int,
        z_out: *mut c_char,
    ) -> c_int {
        if z_name.is_null() || z_out.is_null() || n_out <= 0 {
            return ffi::SQLITE_CANTOPEN;
        }
        // SAFETY:
        // - `z_name` is non-null (checked above).
        // - By `vfs_full_pathname`'s `# Safety` contract, `z_name` points to a valid NUL-terminated
        //   C string in a live allocation of length `<= isize::MAX` that is not mutated during this
        //   call.
        let bytes = unsafe { CStr::from_ptr(z_name) }.to_bytes_with_nul();
        if bytes.len() > n_out as usize {
            return ffi::SQLITE_CANTOPEN;
        }
        // SAFETY:
        // - `bytes.as_ptr()` is valid for reads of `bytes.len()` initialized bytes (`c_char` has
        //   alignment 1 and size 1).
        // - `z_out` is non-null, aligned for `c_char`, and valid for writes of `n_out as usize`
        //   bytes by `vfs_full_pathname`'s `# Safety` contract; `bytes.len() <= n_out as usize` was
        //   checked above.
        // - By `# Safety` precondition 3, `z_out` and `z_name` do not overlap and no concurrent
        //   access occurs during this call.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), z_out, bytes.len());
        }
        ffi::SQLITE_OK
    }

    /// Writes `n_byte` pseudo-random bytes seeded from the OS random source into `z_out`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `z_out` is non-null and `n_byte > 0`,
    /// `z_out` is valid for writes of `n_byte as usize` contiguous bytes within a single live
    /// allocation (the bytes may be uninitialized on entry) and is not concurrently accessed by
    /// any other thread or alias for the duration of this call.
    ///
    /// Postconditions: initializes all `n_byte` bytes of `z_out` and returns `n_byte`, or returns
    /// `0` without writing if `z_out` is null or `n_byte <= 0`.
    unsafe extern "C" fn vfs_randomness(
        _p_vfs: *mut ffi::sqlite3_vfs,
        n_byte: c_int,
        z_out: *mut c_char,
    ) -> c_int {
        if z_out.is_null() || n_byte <= 0 {
            return 0;
        }
        let n = n_byte as usize;
        let dst = z_out.cast::<u8>();
        let mut written = 0usize;
        while written < n {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_usize(written);
            let chunk = hasher.finish().to_le_bytes();
            let copy_len = (n - written).min(chunk.len());
            // SAFETY:
            // - `chunk` is a local `[u8; 8]` array, so `chunk.as_ptr()` is valid for reads of
            //   `copy_len <= 8` bytes and cannot overlap caller-owned `dst`.
            // - `written < n <= c_int::MAX as usize <= isize::MAX as usize` and `written + copy_len
            //   <= n`, so `dst.add(written)` stays within the single live allocation of `n`
            //   writable bytes guaranteed by `vfs_randomness`'s `# Safety` contract, with alignment
            //   1 (`u8`) and exclusive write access for this call.
            unsafe {
                ptr::copy_nonoverlapping(chunk.as_ptr(), dst.add(written), copy_len);
            }
            written += copy_len;
        }
        n_byte
    }

    extern "C" fn vfs_sleep(_p_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
        if microseconds > 0 {
            std::thread::sleep(Duration::from_micros(microseconds as u64));
            microseconds
        } else {
            0
        }
    }

    fn current_julian_ms() -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => UNIX_EPOCH_JULIAN_MS
                .saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
            Err(e) => UNIX_EPOCH_JULIAN_MS
                .saturating_sub(i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX)),
        }
    }

    /// Writes the current UTC time as a Julian Day Number (`f64`) into `*pr_now`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `pr_now` is non-null, `pr_now` is
    /// properly aligned for `f64`, valid for writes of `size_of::<f64>()` bytes within a live
    /// allocation (the pointee may be uninitialized on entry), and not concurrently accessed by
    /// another thread or alias for the duration of this call.
    unsafe extern "C" fn vfs_current_time(
        _p_vfs: *mut ffi::sqlite3_vfs,
        pr_now: *mut f64,
    ) -> c_int {
        if pr_now.is_null() {
            return ffi::SQLITE_ERROR;
        }
        let now_days = (current_julian_ms() as f64) / 86_400_000.0;
        // SAFETY:
        // - `pr_now` is non-null (checked above).
        // - By `vfs_current_time`'s `# Safety` contract, `pr_now` is aligned for `f64`, valid for
        //   writes, and exclusively accessed for this call. `ptr::write` does not read prior
        //   uninitialized contents.
        unsafe {
            pr_now.write(now_days);
        }
        ffi::SQLITE_OK
    }

    /// Writes an empty NUL-terminated error message into `z_buf` (if provided) and returns `0`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `z_buf` is non-null and `n_buf > 0`,
    /// `z_buf` is valid for writes of at least 1 byte (up to `n_buf as usize` bytes) within a
    /// live allocation (the bytes may be uninitialized on entry) and is not concurrently accessed
    /// by another thread or alias for the duration of this call.
    unsafe extern "C" fn vfs_get_last_error(
        _p_vfs: *mut ffi::sqlite3_vfs,
        n_buf: c_int,
        z_buf: *mut c_char,
    ) -> c_int {
        if !z_buf.is_null() && n_buf > 0 {
            // SAFETY:
            // - `z_buf` is non-null and `n_buf > 0` (checked above).
            // - By `vfs_get_last_error`'s `# Safety` contract, `z_buf` is valid for writes of at
            //   least 1 `c_char` byte and exclusively accessed for this call. `ptr::write` does not
            //   read prior uninitialized contents.
            unsafe {
                z_buf.write(0);
            }
        }
        0
    }

    /// Writes the current UTC time as a Julian Day Number multiplied by `86,400,000` into
    /// `*pi_now`.
    ///
    /// # Safety
    ///
    /// The foreign caller (SQLite) must ensure that whenever `pi_now` is non-null, `pi_now` is
    /// properly aligned for `ffi::sqlite3_int64`, valid for writes of
    /// `size_of::<ffi::sqlite3_int64>()` bytes within a live allocation (the pointee may be
    /// uninitialized on entry), and not concurrently accessed by another thread or alias for the
    /// duration of this call.
    unsafe extern "C" fn vfs_current_time_int64(
        _p_vfs: *mut ffi::sqlite3_vfs,
        pi_now: *mut ffi::sqlite3_int64,
    ) -> c_int {
        if pi_now.is_null() {
            return ffi::SQLITE_ERROR;
        }
        let now_ms = current_julian_ms();
        // SAFETY:
        // - `pi_now` is non-null (checked above).
        // - By `vfs_current_time_int64`'s `# Safety` contract, `pi_now` is aligned for
        //   `ffi::sqlite3_int64`, valid for writes, and exclusively accessed for this call.
        //   `ptr::write` does not read prior uninitialized contents.
        unsafe {
            pi_now.write(now_ms);
        }
        ffi::SQLITE_OK
    }

    fn ensure_vfs_registered() -> Result<(), String> {
        VFS_REGISTERED
            .get_or_init(|| {
                // SAFETY: `sqlite3_initialize` is thread-safe and idempotent per SQLite's C API
                // contract and takes no pointer arguments.
                let init_rc = unsafe { ffi::sqlite3_initialize() };
                if init_rc != ffi::SQLITE_OK {
                    return Err(format!("sqlite3_initialize failed with code {init_rc}"));
                }

                let vfs = Box::new(ffi::sqlite3_vfs {
                    iVersion: 2,
                    szOsFile: std::mem::size_of::<SpindleSqliteFile>() as c_int,
                    mxPathname: 1024,
                    pNext: ptr::null_mut(),
                    zName: VFS_NAME.as_ptr().cast::<c_char>(),
                    pAppData: ptr::null_mut(),
                    xOpen: Some(vfs_open),
                    xDelete: Some(vfs_delete),
                    xAccess: Some(vfs_access),
                    xFullPathname: Some(vfs_full_pathname),
                    xDlOpen: None,
                    xDlError: None,
                    xDlSym: None,
                    xDlClose: None,
                    xRandomness: Some(vfs_randomness),
                    xSleep: Some(vfs_sleep),
                    xCurrentTime: Some(vfs_current_time),
                    xGetLastError: Some(vfs_get_last_error),
                    xCurrentTimeInt64: Some(vfs_current_time_int64),
                    xSetSystemCall: None,
                    xGetSystemCall: None,
                    xNextSystemCall: None,
                });

                let vfs_ptr = Box::into_raw(vfs);
                // SAFETY:
                // - `vfs_ptr` is a non-null, aligned, uniquely owned `Box<ffi::sqlite3_vfs>`
                //   allocation with mutable provenance so SQLite may link `pNext` under
                //   `SQLITE_MUTEX_STATIC_MAIN`.
                // - `zName` points to the `'static` NUL-terminated byte string `VFS_NAME`.
                // - `szOsFile` equals `size_of::<SpindleSqliteFile>()` (verified at compile time to
                //   fit in `c_int`, with `base` at offset 0 and alignment matching
                //   `ffi::sqlite3_file`).
                // - `iVersion` is 2 and all v1/v2 callbacks are self-contained Rust functions whose
                //   `# Safety` preconditions match SQLite's VFS contract and whose postconditions
                //   satisfy SQLite's invariants (including initializing `pMethods = NULL` on every
                //   `xOpen` failure path); optional `xDl*` and v3 syscall hooks are `None`.
                // - On `SQLITE_OK`, ownership of `vfs_ptr` transfers permanently to SQLite for the
                //   lifetime of the process (`sqlite3_vfs_unregister` is never called).
                let rc = unsafe { ffi::sqlite3_vfs_register(vfs_ptr, 0) };
                if rc != ffi::SQLITE_OK {
                    // SAFETY: `sqlite3_vfs_register` returned an error without registering
                    // `vfs_ptr`, so this function retains unique ownership of the `Box::into_raw`
                    // allocation created above and may reclaim it once.
                    let _ = unsafe { Box::from_raw(vfs_ptr) };
                    return Err(format!("sqlite3_vfs_register failed with code {rc}"));
                }
                Ok(())
            })
            .clone()
    }

    pub fn register_vfs_uri(
        uri: &str,
        stats: Arc<Mutex<IoStats>>,
    ) -> Result<(String, String), String> {
        ensure_vfs_registered()?;
        let id = NEXT_VFS_ID.fetch_add(1, Ordering::Relaxed);
        let key = format!("/spindle_vfs/db_{id}.sqlite");
        let sqlite_uri = format!("file:{key}?vfs=spindle_remote&immutable=1");
        let map_mutex = VFS_TARGETS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map_mutex.lock().map_err(|_| "VFS target map lock poisoned".to_string())?;
        guard.insert(key.clone(), RegisteredVfsTarget { uri: uri.trim().to_string(), stats });
        Ok((key, sqlite_uri))
    }

    pub fn unregister_vfs_uri(key: &str) {
        if let Some(map_mutex) = VFS_TARGETS.get()
            && let Ok(mut guard) = map_mutex.lock()
        {
            guard.remove(key);
        }
    }

    #[cfg(test)]
    mod vfs_tests {
        use super::*;
        use googletest::gtest;
        use std::mem::MaybeUninit;

        #[gtest]
        fn test_vfs_open_null_name_initializes_p_methods_to_null() {
            // Fill a raw `SpindleSqliteFile` buffer with non-zero poison bytes to simulate
            // uninitialized memory allocated by SQLite before `xOpen`.
            let mut raw = MaybeUninit::<SpindleSqliteFile>::uninit();
            // SAFETY: `raw.as_mut_ptr()` points to `size_of::<SpindleSqliteFile>()` writable bytes
            // owned exclusively by this test.
            unsafe {
                ptr::write_bytes(
                    raw.as_mut_ptr().cast::<u8>(),
                    0xAA,
                    std::mem::size_of::<SpindleSqliteFile>(),
                );
            }
            let file_ptr = raw.as_mut_ptr().cast::<ffi::sqlite3_file>();
            // SAFETY: `file_ptr` is aligned and valid for writes of
            // `size_of::<SpindleSqliteFile>()` bytes; `z_name` and `p_out_flags` are null, which
            // `vfs_open` permits.
            let rc =
                unsafe { vfs_open(ptr::null_mut(), ptr::null(), file_ptr, 0, ptr::null_mut()) };
            assert_eq!(rc, ffi::SQLITE_CANTOPEN);
            // SAFETY: `vfs_open`'s postcondition guarantees both `base.pMethods` and `state` were
            // initialized before returning.
            let initialized = unsafe { raw.assume_init() };
            assert!(initialized.base.pMethods.is_null());
            assert!(initialized.state.is_null());

            // Null `p_file` must also fail cleanly without dereferencing.
            // SAFETY: Passing null pointers satisfies `vfs_open`'s `# Safety` contract.
            assert_eq!(
                unsafe {
                    vfs_open(ptr::null_mut(), ptr::null(), ptr::null_mut(), 0, ptr::null_mut())
                },
                ffi::SQLITE_CANTOPEN
            );
        }

        #[gtest]
        fn test_vfs_self_contained_callbacks_and_registration() {
            ensure_vfs_registered().unwrap();

            // Verify `vfs_randomness` fills the requested byte count and handles edge inputs.
            let mut rnd = [0u8; 19];
            // SAFETY: `rnd` is a live 19-byte stack buffer exclusively owned by this test.
            let got = unsafe {
                vfs_randomness(ptr::null_mut(), rnd.len() as c_int, rnd.as_mut_ptr().cast())
            };
            assert_eq!(got, 19);
            assert!(rnd.iter().any(|&b| b != 0));
            // SAFETY: Null pointer and non-positive length satisfy `vfs_randomness`'s contract.
            assert_eq!(unsafe { vfs_randomness(ptr::null_mut(), 0, ptr::null_mut()) }, 0);
            // SAFETY: Non-positive length causes immediate return without writing `rnd`.
            assert_eq!(unsafe { vfs_randomness(ptr::null_mut(), -5, rnd.as_mut_ptr().cast()) }, 0);

            // Verify `vfs_sleep` handles non-positive and tiny positive durations.
            assert_eq!(vfs_sleep(ptr::null_mut(), 0), 0);
            assert_eq!(vfs_sleep(ptr::null_mut(), -10), 0);
            assert_eq!(vfs_sleep(ptr::null_mut(), 1), 1);

            // Verify Julian time callbacks populate plausible post-1970 timestamps.
            let mut now_ms = MaybeUninit::<ffi::sqlite3_int64>::uninit();
            // SAFETY: `now_ms.as_mut_ptr()` is aligned and valid for writes of `sqlite3_int64`.
            assert_eq!(
                unsafe { vfs_current_time_int64(ptr::null_mut(), now_ms.as_mut_ptr()) },
                ffi::SQLITE_OK
            );
            // SAFETY: `vfs_current_time_int64` initialized `now_ms` on `SQLITE_OK`.
            let ms_val = unsafe { now_ms.assume_init() };
            assert!(ms_val > UNIX_EPOCH_JULIAN_MS);

            let mut now_days = MaybeUninit::<f64>::uninit();
            // SAFETY: `now_days.as_mut_ptr()` is aligned and valid for writes of `f64`.
            assert_eq!(
                unsafe { vfs_current_time(ptr::null_mut(), now_days.as_mut_ptr()) },
                ffi::SQLITE_OK
            );
            // SAFETY: `vfs_current_time` initialized `now_days` on `SQLITE_OK`.
            let days_val = unsafe { now_days.assume_init() };
            assert!(days_val > 2_440_587.5);

            // Verify `vfs_get_last_error` NUL-terminates a non-empty buffer and returns 0.
            let mut err_buf = [b'X' as c_char; 8];
            // SAFETY: `err_buf` is a live 8-byte buffer exclusively owned by this test.
            assert_eq!(
                unsafe {
                    vfs_get_last_error(
                        ptr::null_mut(),
                        err_buf.len() as c_int,
                        err_buf.as_mut_ptr(),
                    )
                },
                0
            );
            assert_eq!(err_buf[0], 0);
        }
    }
}

#[cfg(feature = "native_backends")]
fn candidate_matching_paths<'a>(
    indexed_paths: &'a [(FullPathName, u64)],
    reference_samples: &[String],
    query_contig: &str,
    uri_hint: &str,
) -> Vec<&'a FullPathName> {
    let q_trimmed = query_contig.trim();
    let q_norm = crate::bigwig::canonical_chrom_key(q_trimmed).to_ascii_uppercase();
    let prefer_chm13 = uri_hint.to_ascii_lowercase().contains("chm13")
        || uri_hint.to_ascii_lowercase().contains("hs1")
        || q_trimmed.to_ascii_lowercase().starts_with("chm13");

    let mut scored: Vec<(u8, usize, &FullPathName)> = Vec::new();
    for (rank, (path_name, _len)) in indexed_paths.iter().enumerate() {
        let exact_pansn = path_name.to_string() == q_trimmed
            || format!("{}#{}#{}", path_name.sample, path_name.haplotype, path_name.contig)
                == q_trimmed;
        let exact_contig = path_name.contig == q_trimmed;
        let norm_contig =
            crate::bigwig::canonical_chrom_key(&path_name.contig).eq_ignore_ascii_case(&q_norm);

        if !exact_pansn && !exact_contig && !norm_contig {
            continue;
        }

        let sample_tier = if exact_pansn {
            0u8
        } else if prefer_chm13 && path_name.sample.eq_ignore_ascii_case("CHM13") {
            1u8
        } else if !prefer_chm13 && path_name.sample.eq_ignore_ascii_case("GRCh38") {
            1u8
        } else if path_name.sample == GENERIC_SAMPLE {
            2u8
        } else if reference_samples.iter().any(|s| s.eq_ignore_ascii_case(&path_name.sample)) {
            3u8
        } else {
            4u8
        };
        let contig_tier = if exact_pansn || exact_contig { 0u8 } else { 10u8 };
        scored.push((sample_tier + contig_tier, rank, path_name));
    }

    scored.sort_by_key(|&(score, rank, _)| (score, rank));
    scored.into_iter().map(|(_, _, p)| p).collect()
}

#[cfg(feature = "native_backends")]
impl CachedGbzDb {
    /// Opens a `.gbz.db` SQLite database (either directly on the local filesystem or via the
    /// streaming `spindle_remote` SQLite VFS for `gs://`, `s3://`, and `https://`)
    /// without downloading the entire database file into memory.
    pub fn load_from_uri(uri: &str) -> Result<(Self, IoStats), String> {
        let trimmed = uri.trim();
        let after_local = trimmed.strip_prefix("local://").unwrap_or(trimmed);
        let direct_path = Path::new(after_local);
        let vfs_stats = Arc::new(Mutex::new(IoStats::default()));

        let is_remote_scheme = crate::gcs_io::to_https_remote_url(after_local).is_some()
            || after_local.starts_with("gs://")
            || after_local.starts_with("s3://");
        let allowed_direct_path = if !is_remote_scheme && direct_path.exists() {
            Some(crate::gcs_io::validate_local_file_path(after_local).map_err(|e| e.to_string())?)
        } else {
            None
        };

        let (db, vfs_key) = if let Some(ref verified_path) = allowed_direct_path {
            let db = if let Some(path_str) = verified_path.to_str().filter(|s| !s.is_empty()) {
                let sqlite_uri = if path_str.starts_with("file:") {
                    path_str.to_string()
                } else {
                    let escaped =
                        path_str.replace('%', "%25").replace('?', "%3f").replace('#', "%23");
                    format!("file:{escaped}?immutable=1")
                };
                GBZBase::open(Path::new(&sqlite_uri)).or_else(|_| GBZBase::open(verified_path))
            } else {
                GBZBase::open(verified_path)
            }
            .map_err(|e| format!("Failed to open GBZ-base SQLite database: {e}"))?;
            (db, None)
        } else {
            let (key, sqlite_uri) =
                sqlite_remote_vfs::register_vfs_uri(trimmed, vfs_stats.clone())?;
            match GBZBase::open(Path::new(&sqlite_uri)) {
                Ok(db) => (db, Some(key)),
                Err(e) => {
                    sqlite_remote_vfs::unregister_vfs_uri(&key);
                    return Err(format!("Failed to open remote GBZ-base SQLite database: {e}"));
                }
            }
        };

        let _ = db.execute_pragma(
            "PRAGMA mmap_size = 8589934592; PRAGMA cache_size = -65536; PRAGMA query_only = 1; PRAGMA temp_store = MEMORY;",
        );

        let mut reference_samples: Vec<String> = Vec::new();
        let mut indexed_paths: Vec<(FullPathName, u64)> = Vec::new();
        {
            let mut interface =
                GraphInterface::new(&db).map_err(|e| format!("GraphInterface error: {e}"))?;
            if let Ok(Some(tag)) = interface.get_gbwt_tag(REFERENCE_SAMPLES_KEY) {
                for s in tag.split_whitespace() {
                    if !s.is_empty() && !reference_samples.iter().any(|x| x == s) {
                        reference_samples.push(s.to_string());
                    }
                }
            }
            // Probe the first 128 path handles via INTEGER PRIMARY KEY (`WHERE handle = ?1`)
            // rather than running multiple full-table scans (`WHERE sample = ?1`) across a
            // multi-gigabyte remote `.gbz.db` file.
            for handle in 0..db.paths().min(128) {
                if let Ok(Some(p)) = interface.get_path(handle)
                    && p.is_indexed
                {
                    indexed_paths.push((p.name, 0));
                }
            }
        }

        let total_haplotypes = (db.haplotypes() as u32).max(1);
        let init_stats = vfs_stats.lock().map(|g| g.clone()).unwrap_or_default();
        Ok((
            Self {
                db: Mutex::new(db),
                cached_subgraph: Mutex::new(Subgraph::new()),
                resolved_contig_paths: Mutex::new(HashMap::new()),
                cached_last_result: Mutex::new(None),
                indexed_paths,
                reference_samples,
                total_haplotypes,
                temp_file_path: None,
                vfs_key,
                vfs_stats,
            },
            init_stats,
        ))
    }

    pub fn contig_lengths(&self) -> Vec<(String, u64)> {
        let mut map: BTreeMap<String, u64> = BTreeMap::new();
        for (p, len) in &self.indexed_paths {
            let entry = map.entry(p.contig.clone()).or_insert(0);
            *entry = (*entry).max(*len);
        }
        map.into_iter().collect()
    }

    pub fn take_stats(&self) -> IoStats {
        if let Ok(mut guard) = self.vfs_stats.lock() {
            std::mem::take(&mut *guard)
        } else {
            IoStats::default()
        }
    }

    pub fn query_region(
        &self,
        uri_hint: &str,
        query_contig: &str,
        start_0: u64,
        end_0: u64,
    ) -> Result<PangenomeRegionResult, String> {
        let span_bp = end_0.saturating_sub(start_0);
        if span_bp > MAX_PANGENOME_QUERY_BP {
            let db_guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(PangenomeRegionResult {
                skipped_zoom: true,
                total_haplotypes: self.total_haplotypes,
                node_count: db_guard.nodes(),
                ..Default::default()
            });
        }

        let (q_start_0, q_end_0) = (start_0, end_0);

        let q_trimmed = query_contig.trim();
        let q_norm = crate::bigwig::canonical_chrom_key(q_trimmed);
        let contig_cache_key = if q_norm.is_empty() {
            q_trimmed.to_ascii_uppercase()
        } else {
            q_norm.to_ascii_uppercase()
        };

        if let Ok(last_guard) = self.cached_last_result.lock()
            && let Some((ref last_key, last_s, last_e, ref last_res)) = *last_guard
            && last_key == &contig_cache_key
            && last_s == q_start_0
            && last_e == q_end_0
        {
            return Ok(last_res.clone());
        }

        let mut candidates: Vec<FullPathName> = Vec::new();
        if let Ok(res_guard) = self.resolved_contig_paths.lock()
            && let Some(cached_path) = res_guard.get(&contig_cache_key)
        {
            candidates.push(cached_path.clone());
        }

        for p in candidate_matching_paths(
            &self.indexed_paths,
            &self.reference_samples,
            query_contig,
            uri_hint,
        ) {
            if !candidates.iter().any(|ex| {
                ex.sample == p.sample && ex.contig == p.contig && ex.haplotype == p.haplotype
            }) {
                candidates.push(p.clone());
            }
        }

        // Also synthesize direct (sample, contig) candidates so contigs whose path handle was > 128
        // are resolved directly via `GraphInterface::find_path` without pre-scanning `Paths`.
        let mut contig_variants: Vec<String> = vec![q_trimmed.to_string()];
        if !q_norm.is_empty() {
            let chr_prefixed = format!("chr{q_norm}");
            if !contig_variants.iter().any(|c| c == &chr_prefixed) {
                contig_variants.push(chr_prefixed);
            }
            if !contig_variants.iter().any(|c| c == &q_norm) {
                contig_variants.push(q_norm);
            }
        }

        let prefer_chm13 = uri_hint.to_ascii_lowercase().contains("chm13")
            || uri_hint.to_ascii_lowercase().contains("hs1")
            || q_trimmed.to_ascii_lowercase().starts_with("chm13");
        let mut sample_order: Vec<String> = Vec::new();
        let preferred_defaults = if prefer_chm13 {
            ["CHM13", "GRCh38", GENERIC_SAMPLE]
        } else {
            ["GRCh38", "CHM13", GENERIC_SAMPLE]
        };
        for s in preferred_defaults {
            if self.reference_samples.is_empty()
                || s == GENERIC_SAMPLE
                || self.reference_samples.iter().any(|r| r.eq_ignore_ascii_case(s))
            {
                sample_order.push(s.to_string());
            }
        }
        for s in &self.reference_samples {
            if !sample_order.iter().any(|existing| existing == s) {
                sample_order.push(s.clone());
            }
        }
        for s in ["GRCh38", "CHM13", GENERIC_SAMPLE] {
            if !sample_order.iter().any(|existing| existing == s) {
                sample_order.push(s.to_string());
            }
        }
        for s in &sample_order {
            for c in &contig_variants {
                let synth = FullPathName {
                    sample: s.clone(),
                    contig: c.clone(),
                    haplotype: 0,
                    fragment: 0,
                };
                if !candidates.iter().any(|ex| {
                    ex.sample == synth.sample
                        && ex.contig == synth.contig
                        && ex.haplotype == synth.haplotype
                }) {
                    candidates.push(synth);
                }
            }
        }

        let start_usize = q_start_0 as usize;
        let end_usize = q_end_0.max(q_start_0 + 1) as usize;
        let interval_len = (end_usize - start_usize).max(1);
        let midpoint = start_usize + interval_len / 2;
        let half_span = (interval_len / 2).max(1);
        let context = 40usize;

        let mut extracted_gfa: Option<(Vec<u8>, FullPathName)> = None;
        {
            let db_guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let mut subgraph_guard = self.cached_subgraph.lock().unwrap_or_else(|e| e.into_inner());
            if subgraph_guard.nodes() > 24_000 {
                *subgraph_guard = Subgraph::new();
            }
            subgraph_guard.set_distance_mode(DistanceMode::Node);
            subgraph_guard.set_alignment_mode(AlignmentMode::Weighted);

            let mut interface =
                GraphInterface::new(&db_guard).map_err(|e| format!("GraphInterface error: {e}"))?;
            for candidate in &candidates {
                let mut query_pos = candidate.clone();
                query_pos.fragment = start_usize;

                // Extract directly via `path_pos_from_db` + `around_interval` + `extract_paths`
                // so we reuse `subgraph_guard`'s cached `GBZRecord`s across overlapping queries
                // and skip `Subgraph::from_db`'s redundant `pggname` SHA-256 subgraph hashing.
                let interval_ok = match subgraph_guard.path_pos_from_db(&mut interface, &query_pos)
                {
                    Ok(reference_path) => subgraph_guard
                        .around_interval(
                            GraphReference::Db(&mut interface),
                            reference_path.0,
                            interval_len,
                            context,
                        )
                        .and_then(|_| {
                            subgraph_guard
                                .extract_paths(Some(reference_path), HaplotypeOutput::Distinct)
                        })
                        .is_ok(),
                    Err(_) => false,
                };

                let extracted_ok = if interval_ok && subgraph_guard.paths() > 0 {
                    true
                } else {
                    let mut mid_pos = candidate.clone();
                    mid_pos.fragment = midpoint;
                    match subgraph_guard.path_pos_from_db(&mut interface, &mid_pos) {
                        Ok(mid_ref_path) => {
                            subgraph_guard
                                .around_position(
                                    GraphReference::Db(&mut interface),
                                    mid_ref_path.0.graph_pos(),
                                    half_span + context,
                                )
                                .and_then(|_| {
                                    subgraph_guard.extract_paths(
                                        Some(mid_ref_path),
                                        HaplotypeOutput::Distinct,
                                    )
                                })
                                .is_ok()
                                && subgraph_guard.paths() > 0
                        }
                        Err(_) => false,
                    }
                };

                if extracted_ok {
                    let mut gfa_buf = Vec::new();
                    // Pass `cigar = false` so `write_gfa` does not run a duplicate LCS alignment
                    // pass; `GfaInMemoryGraph::query_region` computes `compute_step_lcs` once
                    // per distinct walk for both snarl bubbles and CIGAR projection.
                    subgraph_guard
                        .write_gfa(&mut gfa_buf, false)
                        .map_err(|e| format!("Failed to serialize subgraph GFA: {e}"))?;
                    let mut matched_path = candidate.clone();
                    matched_path.fragment = 0;
                    extracted_gfa = Some((gfa_buf, matched_path));
                    break;
                }
            }
        }

        if let Some((gfa_buf, matched_path)) = extracted_gfa {
            if let Ok(mut res_guard) = self.resolved_contig_paths.lock() {
                res_guard.insert(contig_cache_key.clone(), matched_path.clone());
            }
            let gfa_graph = GfaInMemoryGraph::parse_from_bytes(&gfa_buf)?;
            let result = gfa_graph.query_region(&matched_path.contig, q_start_0, q_end_0);
            if let Ok(mut last_guard) = self.cached_last_result.lock() {
                *last_guard = Some((contig_cache_key, q_start_0, q_end_0, result.clone()));
            }
            return Ok(result);
        }

        Ok(PangenomeRegionResult::default())
    }
}

impl CachedPangenomeSource {
    /// Loads a `.gbz.db` (or `.gbz` auto-resolved to `.gbz.db`), `.gfa`, or `.gfa.gz` pangenome
    /// source from `uri`.
    pub fn load_from_uri(uri: &str) -> Result<(Self, IoStats), String> {
        let lower = uri.trim().split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();

        #[cfg(feature = "native_backends")]
        {
            if lower.ends_with(".gfa") || lower.ends_with(".gfa.gz") || lower.ends_with(".gfa.bgz")
            {
                let (gfa, stats) = GfaInMemoryGraph::load_from_uri(uri)?;
                return Ok((CachedPangenomeSource::Gfa(Arc::new(gfa)), stats));
            }
            if lower.ends_with(".gbz.db") || lower.ends_with(".db") {
                let (db, stats) = CachedGbzDb::load_from_uri(uri)?;
                return Ok((CachedPangenomeSource::GbzDb(Arc::new(db)), stats));
            }
            if lower.ends_with(".gbz") {
                let trimmed = uri.trim();
                let companion_db_uri = resolve_pangenome_uri(trimmed);
                let after_local =
                    companion_db_uri.strip_prefix("local://").unwrap_or(&companion_db_uri);
                let local_ok = Path::new(after_local).exists()
                    && crate::gcs_io::validate_local_file_path(after_local).is_ok();
                if local_ok || get_file_size(&companion_db_uri).is_ok() {
                    let (db, stats) = CachedGbzDb::load_from_uri(&companion_db_uri)?;
                    return Ok((CachedPangenomeSource::GbzDb(Arc::new(db)), stats));
                }
                return Err(format!(
                    "Pangenome .gbz file '{trimmed}' requires a companion SQLite database '{companion_db_uri}' (created with `gbz2db`) for streaming random access; Spindle does not load monolithic .gbz files into memory."
                ));
            }
        }

        #[cfg(not(feature = "native_backends"))]
        {
            if lower.ends_with(".gbz.db")
                || lower.ends_with(".gbz")
                || lower.ends_with(".gfa")
                || lower.ends_with(".gfa.gz")
                || lower.ends_with(".gfa.bgz")
            {
                return Err(
                    "Pangenome graph tracks (.gbz.db, .gfa) are not supported in standalone browser mode."
                        .to_string(),
                );
            }
        }

        Err(format!("Unsupported pangenome file extension for '{uri}'"))
    }

    pub fn contig_lengths(&self) -> Vec<(String, u64)> {
        match self {
            CachedPangenomeSource::Gfa(gfa) => gfa.contig_lengths.clone(),
            #[cfg(feature = "native_backends")]
            CachedPangenomeSource::GbzDb(db) => db.contig_lengths(),
        }
    }

    pub fn fai_records(&self) -> Vec<FaiRecord> {
        self.contig_lengths()
            .into_iter()
            .map(|(name, length)| FaiRecord {
                name,
                length: length.max(1),
                offset: 0,
                line_bases: 60,
                line_width: 61,
            })
            .collect()
    }

    pub fn query_region(
        &self,
        uri_hint: &str,
        contig: &str,
        start_0: u64,
        end_0: u64,
    ) -> Result<PangenomeRegionResult, String> {
        match self {
            CachedPangenomeSource::Gfa(gfa) => Ok(gfa.query_region(contig, start_0, end_0)),
            #[cfg(feature = "native_backends")]
            CachedPangenomeSource::GbzDb(db) => db.query_region(uri_hint, contig, start_0, end_0),
        }
    }

    pub fn take_stats(&self) -> IoStats {
        match self {
            CachedPangenomeSource::Gfa(_) => IoStats::default(),
            #[cfg(feature = "native_backends")]
            CachedPangenomeSource::GbzDb(db) => db.take_stats(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use googletest::gtest;

    #[gtest]
    fn test_project_walk_to_reference_snv_insertion_deletion() {
        let ref_seq = b"ACGTACGTACGT";
        // Walk has:
        // - 4M with mismatch at index 2 (G -> T, 0-based pos 102)
        // - 3I ("GGG" inserted at 0-based pos 104)
        // - 4D (4 bp deleted over 0-based [104, 108))
        // - 4M matching "ACGT" over 0-based [108, 112)
        let walk_seq = b"ACTTGGGACGT";
        let ops = parse_cigar_str("4M3I4D4M");
        let (pos, end_pos, spans, mismatches, insertions, deletions) =
            project_walk_to_reference(100, ref_seq, walk_seq, &ops, 100, 115);

        assert_eq!(pos, 100);
        assert_eq!(end_pos, 112);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0], AlignedSpan { start: 100, end: 104, read_start: 0 });
        assert_eq!(spans[1], AlignedSpan { start: 108, end: 112, read_start: 7 });

        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].pos, 102);
        assert_eq!(mismatches[0].read_base, 'T');
        assert_eq!(mismatches[0].ref_base, 'G');

        assert_eq!(insertions.len(), 1);
        assert_eq!(insertions[0].pos, 104);
        assert_eq!(insertions[0].length, 3);
        assert_eq!(insertions[0].bases, "GGG");

        assert_eq!(deletions.len(), 1);
        assert_eq!(deletions[0].start, 104);
        assert_eq!(deletions[0].end, 108);
        assert_eq!(deletions[0].length, 4);
    }

    #[gtest]
    fn test_parse_gfa_subgraph_and_collapse_walks() {
        let gfa_text = "\
H\tVN:Z:1.1\tRS:Z:GRCh38
S\t1\tACGT
S\t2\tC
S\t3\tT
S\t4\tGGGG
S\t5\tACGT
L\t1\t+\t2\t+\t0M
L\t1\t+\t3\t+\t0M
L\t1\t+\t4\t+\t0M
L\t2\t+\t5\t+\t0M
L\t3\t+\t5\t+\t0M
L\t4\t+\t5\t+\t0M
W\tGRCh38\t0\tchr20\t1000\t1009\t>1>2>5
W\tHG002\t1\tchr20\t0\t9\t>1>3>5
W\tHG002\t2\tchr20\t0\t9\t>1>3>5
W\tHG003\t1\tchr20\t0\t12\t>1>4>5
W\tHG003\t2\tchr20\t0\t9\t>1>2>5
";
        let gfa = GfaInMemoryGraph::parse_from_bytes(gfa_text.as_bytes()).unwrap();
        assert_eq!(gfa.nodes.len(), 5);
        assert_eq!(gfa.edges.len(), 6);

        let res = gfa.query_region("chr20", 1000, 1015);
        assert!(!res.skipped_zoom);
        assert_eq!(res.total_haplotypes, 5);
        assert_eq!(res.distinct_walks, 3);
        assert_eq!(res.walks.len(), 3);

        // Row 0: Reference walk (GRCh38#0 + HG003#2 -> weight 2)
        assert!(res.walks[0].is_reference);
        assert_eq!(res.walks[0].weight, 2);
        assert_eq!(res.walks[0].mismatches.len(), 0);

        // Row 1: SNP walk >1>3>5 (HG002#1 + HG002#2 -> weight 2, C->T at 0-based pos 1004)
        assert_eq!(res.walks[1].weight, 2);
        assert_eq!(res.walks[1].mismatches.len(), 1);
        assert_eq!(res.walks[1].mismatches[0].pos, 1004);
        assert_eq!(res.walks[1].mismatches[0].read_base, 'T');
        assert_eq!(res.walks[1].mismatches[0].ref_base, 'C');

        // Row 2: Insertion walk >1>4>5 (HG003#1 -> weight 1, C->G + 3bp insertion)
        assert_eq!(res.walks[2].weight, 1);
        assert_eq!(res.walks[2].insertions.len(), 1);
        assert_eq!(res.walks[2].insertions[0].length, 3);

        // Local snarl bubble anchored at >1 .. >5 over 0-based [1004, 1005) with 3 alleles
        assert_eq!(res.snarls.len(), 1);
        let snarl = &res.snarls[0];
        assert_eq!(snarl.start_node, ">1");
        assert_eq!(snarl.end_node, ">5");
        assert_eq!(snarl.start, 1004);
        assert_eq!(snarl.end, 1005);
        assert_eq!(snarl.ref_len, 1);
        assert_eq!(snarl.max_alt_len, 4);
        assert_eq!(snarl.allele_count, 3);
        assert_eq!(snarl.total_haplotypes, 5);
        assert_eq!(snarl.bubble_type, "Complex");
        assert_eq!(snarl.alleles[0].sequence, "C");
        assert_eq!(snarl.alleles[0].allele_label, "REF");
        assert_eq!(snarl.alleles[0].walk_ids, vec!["ref".to_string()]);
        assert_eq!(snarl.alleles[1].sequence, "T");
        assert_eq!(snarl.alleles[1].allele_label, "ALT1");
        assert_eq!(snarl.alleles[1].walk_ids, vec!["walk_1".to_string()]);
        assert_eq!(snarl.alleles[2].sequence, "GGGG");
        assert_eq!(snarl.alleles[2].allele_label, "ALT2");
        assert_eq!(snarl.alleles[2].walk_ids, vec!["walk_2".to_string()]);

        // Reference node intervals along `>1>2>5` over 0-based [1000, 1009)
        assert_eq!(res.ref_nodes.len(), 3);
        assert_eq!(
            res.ref_nodes[0],
            PangenomeNodeSpan { node: ">1".to_string(), start: 1000, end: 1004 }
        );
        assert_eq!(
            res.ref_nodes[1],
            PangenomeNodeSpan { node: ">2".to_string(), start: 1004, end: 1005 }
        );
        assert_eq!(
            res.ref_nodes[2],
            PangenomeNodeSpan { node: ">5".to_string(), start: 1005, end: 1009 }
        );
    }

    #[cfg(feature = "native_backends")]
    #[gtest]
    fn test_gbz_auto_resolves_to_gbz_db_and_rejects_standalone_gbz() {
        let test_gbz = "third_party/rust/gbz_base/v0_6/test-data/micb-kir3dl1.gbz";
        if !Path::new(test_gbz).exists() {
            return;
        }
        assert_eq!(
            resolve_pangenome_uri("gs://bucket/hprc-v1.1-mc-grch38.gbz"),
            "gs://bucket/hprc-v1.1-mc-grch38.gbz.db"
        );
        // Without a companion `.gbz.db`, loading a raw `.gbz` URI must fail rather than loading
        // the monolithic `.gbz` into memory.
        let err = CachedPangenomeSource::load_from_uri(test_gbz).err().unwrap();
        assert!(err.contains("requires a companion SQLite database"));

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let gbz_copy_path = PathBuf::from(&tmp_dir).join("spindle_test_micb.gbz");
        let db_path = PathBuf::from(&tmp_dir).join("spindle_test_micb.gbz.db");
        let _ = std::fs::remove_file(&gbz_copy_path);
        let _ = std::fs::remove_file(&db_path);
        std::fs::copy(test_gbz, &gbz_copy_path).unwrap();
        GBZBase::create_from_files(&gbz_copy_path, None, &db_path).unwrap();

        let db_uri = db_path.to_string_lossy().to_string();
        let (db_source, _) = CachedPangenomeSource::load_from_uri(&db_uri).unwrap();
        let db_res = db_source.query_region(&db_uri, "chr6", 31_498_200, 31_498_400).unwrap();
        assert!(!db_res.skipped_zoom);
        assert_eq!(db_res.total_haplotypes, 91);
        assert!(db_res.distinct_walks >= 2);
        assert!(db_res.walks[0].is_reference);
        assert!(db_res.node_count > 5);

        // Passing the `.gbz` URI auto-resolves to the companion `.gbz.db` SQLite database.
        let gbz_uri = gbz_copy_path.to_string_lossy().to_string();
        let (auto_source, _) = CachedPangenomeSource::load_from_uri(&gbz_uri).unwrap();
        let auto_res = auto_source.query_region(&gbz_uri, "chr6", 31_498_200, 31_498_400).unwrap();
        assert_eq!(auto_res.total_haplotypes, db_res.total_haplotypes);
        assert_eq!(auto_res.distinct_walks, db_res.distinct_walks);

        // Verify wide walk visibility (`200 kb`, <= 550 kb) extracts haplotype walks, while
        // zooming out beyond `MAX_PANGENOME_QUERY_BP` (`> 550 kb`) -> zooming back in cleanly
        // transitions from `skipped_zoom = true` back to `skipped_zoom = false` with walks.
        let wide_200kb = db_source.query_region(&db_uri, "chr6", 31_400_000, 31_600_000).unwrap();
        assert!(!wide_200kb.skipped_zoom);
        assert!(!wide_200kb.walks.is_empty());

        let zoomed_out = db_source.query_region(&db_uri, "chr6", 31_000_000, 31_600_000).unwrap();
        assert!(zoomed_out.skipped_zoom);
        assert!(zoomed_out.walks.is_empty());

        let overscan_65kb =
            db_source.query_region(&db_uri, "chr6", 31_470_000, 31_535_000).unwrap();
        assert!(!overscan_65kb.skipped_zoom);
        assert!(!overscan_65kb.walks.is_empty());
        assert!(overscan_65kb.ref_end > overscan_65kb.ref_start);

        let zoomed_in_again =
            db_source.query_region(&db_uri, "chr6", 31_498_200, 31_498_400).unwrap();
        assert!(!zoomed_in_again.skipped_zoom);
        assert_eq!(zoomed_in_again.distinct_walks, db_res.distinct_walks);

        // Verify contig path caching and exact-result caching in `CachedGbzDb`.
        if let CachedPangenomeSource::GbzDb(ref gbz_db) = db_source {
            assert!(gbz_db
                .resolved_contig_paths
                .lock()
                .unwrap()
                .contains_key(&crate::bigwig::canonical_chrom_key("chr6")));
            assert!(gbz_db.cached_subgraph.lock().unwrap().nodes() > 0);
            let repeat_hit =
                db_source.query_region(&db_uri, "chr6", 31_498_200, 31_498_400).unwrap();
            assert_eq!(repeat_hit.distinct_walks, zoomed_in_again.distinct_walks);
            assert_eq!(repeat_hit.node_count, zoomed_in_again.node_count);
        } else {
            panic!("Expected CachedPangenomeSource::GbzDb");
        }

        // Also verify streaming SQLite VFS (`spindle_remote`) over `CachedRandomAccessFile`.
        let vfs_stats = Arc::new(Mutex::new(IoStats::default()));
        let (vfs_key, sqlite_uri) =
            sqlite_remote_vfs::register_vfs_uri(&db_uri, vfs_stats.clone()).unwrap();
        let vfs_db = GBZBase::open(Path::new(&sqlite_uri)).unwrap();
        assert_eq!(vfs_db.haplotypes(), 90);
        drop(vfs_db);
        sqlite_remote_vfs::unregister_vfs_uri(&vfs_key);
        assert!(vfs_stats.lock().unwrap().bytes_fetched > 0);

        let _ = std::fs::remove_file(&gbz_copy_path);
        let _ = std::fs::remove_file(&db_path);
    }
}
