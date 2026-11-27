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

//! BEDPE (`.bedpe`, `.bedpe.txt`, `.bedpe.gz`, `.bedpe.bgz`) paired-end genomic interaction and
//! structural variant reader supporting 3D chromatin loops (Hi-C, ChIA-PET, rE2G) and intra/inter-
//! chromosomal SV breakpoints, with in-memory interval indexing and Tabix (`.tbi`/`.csi`) support.

use crate::bgzf::BgzfReader;
use crate::bigwig::canonical_chrom_key;
use crate::gcs_io::{normalize_gcs_path, read_entire_file, IoStats};
use crate::vcf::TbiIndex;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};

/// Maximum compressed/uncompressed file size (64 MiB) to load into `BedpeInMemoryIndex`.
pub const MAX_IN_MEMORY_BEDPE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum cis loop span (`10 Mb`) indexed as a continuous spanning interval `[min_s, max_e)` so
/// overhead arcs remain visible when zoomed inside the interior of a loop or SV; wider cis/trans
/// pairs are indexed at each individual anchor footprint `[start1, end1)` and `[start2, end2)`.
const MAX_CIS_SPANNING_INDEX_BP: u64 = 10_000_000;

/// Maximum BEDPE records returned per regional query.
pub const MAX_BEDPE_RECORDS_PER_QUERY: usize = 1_200;

/// Single paired-end interaction or structural variant record parsed from a BEDPE file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BedpeRecord {
    pub record_id: u32,
    pub chrom1: String,
    /// 0-based inclusive start of anchor 1.
    pub start1: u64,
    /// 0-based exclusive end of anchor 1.
    pub end1: u64,
    pub chrom2: String,
    /// 0-based inclusive start of anchor 2.
    pub start2: u64,
    /// 0-based exclusive end of anchor 2.
    pub end2: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strand1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strand2: String,
    /// Optional SV or interaction class (`"DEL"`, `"DUP"`, `"INV"`, `"BND"`, `"LOOP"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sv_type: Option<String>,
    /// Optional explicit `"r,g,b"` color string from IGV `#columns color=...` or BEDPE columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_rgb: Option<String>,
    /// Concise summary of trailing BEDPE columns (columns 11+).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub extra_summary: String,
}

/// Regional BEDPE query payload returned inside `BedpeTrackData`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BedpeRegionResult {
    pub records: Vec<BedpeRecord>,
    pub total_in_file: usize,
    pub in_memory: bool,
    pub min_score: f64,
    pub max_score: f64,
    /// Whether `records` was cut down to the per-query record cap.
    #[serde(default)]
    pub truncated: bool,
    /// Number of records that matched the query before the cap was applied, or `0` when unknown
    /// (Tabix queries stop reading at the cap).
    #[serde(default)]
    pub matched_total: usize,
    /// How the kept records were chosen when `truncated`: `"span"`, `"score"`, or `"file_order"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rank_basis: String,
}

/// Returns the reference span (bp) covered by a cis BEDPE pair, from its leftmost anchor start
/// to its rightmost anchor end.
fn cis_pair_span_bp(rec: &BedpeRecord) -> u64 {
    rec.end1.max(rec.end2).saturating_sub(rec.start1.min(rec.start2))
}

#[derive(Debug, Clone, Copy, Default)]
struct BedpeHeaderDirectives {
    color_col_1based: Option<usize>,
}

fn parse_bedpe_directives(line: &str, directives: &mut BedpeHeaderDirectives) {
    if let Some(rest) = line.trim().strip_prefix("#columns") {
        for tok in rest.split([';', ' ', '\t']) {
            if let Some((k, v)) = tok.trim().split_once('=') {
                if k.trim().eq_ignore_ascii_case("color") {
                    if let Ok(col_idx) = v.trim().parse::<usize>() {
                        if col_idx >= 7 {
                            directives.color_col_1based = Some(col_idx);
                        }
                    }
                }
            }
        }
    }
}

fn looks_like_rgb_triplet(s: &str) -> bool {
    let mut parts = s.trim().split(',');
    let (Some(r), Some(g), Some(b), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    r.trim().parse::<u8>().is_ok()
        && g.trim().parse::<u8>().is_ok()
        && b.trim().parse::<u8>().is_ok()
}

fn infer_sv_type_token(
    extra_cols: &[&str],
    same_chrom: bool,
    s1: &str,
    s2: &str,
) -> Option<String> {
    if !same_chrom {
        return Some("BND".to_string());
    }
    for raw in extra_cols {
        let upper = raw.trim().to_ascii_uppercase();
        if upper.contains("DELETION") || upper == "DEL" || upper.contains("SVTYPE=DEL") {
            return Some("DEL".to_string());
        }
        if upper.contains("DUPLICATION")
            || upper == "DUP"
            || upper.contains("TANDEM")
            || upper.contains("SVTYPE=DUP")
        {
            return Some("DUP".to_string());
        }
        if upper.contains("INVERSION") || upper == "INV" || upper.contains("SVTYPE=INV") {
            return Some("INV".to_string());
        }
        if upper.contains("TRANSLOCATION")
            || upper == "TRA"
            || upper == "BND"
            || upper.contains("SVTYPE=BND")
        {
            return Some("BND".to_string());
        }
        if upper.contains("INSERTION") || upper == "INS" || upper.contains("SVTYPE=INS") {
            return Some("INS".to_string());
        }
    }
    if (s1 == "+" || s1 == "-") && (s2 == "+" || s2 == "-") && !extra_cols.is_empty() {
        match (s1, s2) {
            ("+", "+") | ("-", "-") => return Some("INV".to_string()),
            _ => {}
        }
    }
    None
}

/// Parses a single non-comment BEDPE data line into a `BedpeRecord`.
pub fn parse_bedpe_line(
    line: &str,
    record_id: u32,
    color_col_1based: Option<usize>,
) -> Option<BedpeRecord> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.trim_start();
    if first.starts_with('#') || first.starts_with("browser ") || first.starts_with("track ") {
        return None;
    }
    let cols: Vec<&str> = trimmed.split('\t').collect();
    if cols.len() < 6 {
        return None;
    }
    let chrom1 = cols[0].trim();
    let chrom2 = cols[3].trim();
    if chrom1.is_empty() || chrom2.is_empty() {
        return None;
    }
    let s1: u64 = cols[1].trim().parse().ok()?;
    let e1_raw: u64 = cols[2].trim().parse().ok()?;
    let s2: u64 = cols[4].trim().parse().ok()?;
    let e2_raw: u64 = cols[5].trim().parse().ok()?;

    let start1 = s1.min(e1_raw);
    let end1 = e1_raw.max(start1 + 1);
    let start2 = s2.min(e2_raw);
    let end2 = e2_raw.max(start2 + 1);

    let mut name = String::new();
    let mut score: Option<f64> = None;
    let mut strand1 = String::new();
    let mut strand2 = String::new();

    if cols.len() == 7 {
        // 7-column Hi-C / Juicer loop format puts numeric loop count/score in column 7.
        let c6 = cols[6].trim();
        if let Ok(val) = c6.parse::<f64>() {
            if val.is_finite() {
                score = Some(val);
            }
        } else if c6 != "." {
            name = c6.to_string();
        }
    } else if cols.len() >= 8 {
        let c6 = cols[6].trim();
        if c6 != "." && !c6.is_empty() {
            name = c6.to_string();
        }
        let c7 = cols[7].trim();
        if c7 != "." && !c7.is_empty() {
            if let Ok(val) = c7.parse::<f64>() {
                if val.is_finite() {
                    score = Some(val);
                }
            }
        }
        if cols.len() >= 9 {
            let st1 = cols[8].trim();
            if st1 == "+" || st1 == "-" {
                strand1 = st1.to_string();
            }
        }
        if cols.len() >= 10 {
            let st2 = cols[9].trim();
            if st2 == "+" || st2 == "-" {
                strand2 = st2.to_string();
            }
        }
    }

    let mut color_rgb: Option<String> = None;
    if let Some(col1) = color_col_1based {
        if let Some(raw_c) = cols.get(col1.saturating_sub(1)) {
            if looks_like_rgb_triplet(raw_c) {
                color_rgb = Some(raw_c.trim().to_string());
            }
        }
    }
    if color_rgb.is_none() && cols.len() > 10 {
        for raw_c in &cols[10..] {
            if looks_like_rgb_triplet(raw_c) {
                color_rgb = Some(raw_c.trim().to_string());
                break;
            }
        }
    }

    let extra_cols = if cols.len() > 10 { &cols[10..] } else { &[][..] };
    let same_chrom = canonical_chrom_key(chrom1) == canonical_chrom_key(chrom2);
    let sv_type = infer_sv_type_token(extra_cols, same_chrom, &strand1, &strand2);

    let mut extra_parts = Vec::new();
    for &c in extra_cols.iter().take(6) {
        let ct = c.trim();
        if !ct.is_empty() && ct != "." && Some(ct) != color_rgb.as_deref() {
            extra_parts.push(ct);
        }
    }
    let joined_extra = extra_parts.join(" · ");
    let extra_summary =
        if joined_extra.len() <= 96 { joined_extra } else { format!("{}...", &joined_extra[..96]) };

    Some(BedpeRecord {
        record_id,
        chrom1: chrom1.to_string(),
        start1,
        end1,
        chrom2: chrom2.to_string(),
        start2,
        end2,
        name,
        score,
        strand1,
        strand2,
        sv_type,
        color_rgb,
        extra_summary,
    })
}

#[derive(Debug, Clone)]
struct IndexedAnchorSpan {
    start: u64,
    end: u64,
    rec_idx: usize,
}

#[derive(Debug, Clone, Default)]
struct ContigBedpeIndex {
    spans: Vec<IndexedAnchorSpan>,
    prefix_max_end: Vec<u64>,
}

impl ContigBedpeIndex {
    fn from_unsorted(mut spans: Vec<IndexedAnchorSpan>) -> Self {
        spans.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
        let mut prefix_max_end = Vec::with_capacity(spans.len());
        let mut cur_max = 0u64;
        for s in &spans {
            if s.end > cur_max {
                cur_max = s.end;
            }
            prefix_max_end.push(cur_max);
        }
        Self { spans, prefix_max_end }
    }

    fn collect_overlapping_indices(&self, start: u64, end: u64, out: &mut Vec<usize>) {
        if self.spans.is_empty() || end <= start {
            return;
        }
        let first_idx = self.prefix_max_end.partition_point(|&max_end| max_end <= start);
        let upper_idx = self.spans.partition_point(|s| s.start < end);
        if first_idx >= upper_idx {
            return;
        }
        for sp in &self.spans[first_idx..upper_idx] {
            if sp.end > start && sp.start < end {
                out.push(sp.rec_idx);
            }
        }
    }
}

/// In-memory indexed BEDPE interaction/SV dataset.
#[derive(Debug, Clone, Default)]
pub struct BedpeInMemoryIndex {
    pub records: Vec<BedpeRecord>,
    by_chrom_key: HashMap<String, ContigBedpeIndex>,
    pub min_score: f64,
    pub max_score: f64,
}

impl BedpeInMemoryIndex {
    pub fn from_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut buf = BufReader::with_capacity(64 * 1024, reader);
        let mut line = String::with_capacity(256);
        let mut directives = BedpeHeaderDirectives::default();
        let mut records = Vec::new();
        let mut spans_by_chrom: HashMap<String, Vec<IndexedAnchorSpan>> = HashMap::new();
        let mut min_score = f64::INFINITY;
        let mut max_score = f64::NEG_INFINITY;
        let mut next_id = 1u32;

        loop {
            line.clear();
            let n = buf.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if line.trim_start().starts_with("#columns") {
                parse_bedpe_directives(&line, &mut directives);
                continue;
            }
            let Some(rec) = parse_bedpe_line(&line, next_id, directives.color_col_1based) else {
                continue;
            };
            next_id = next_id.saturating_add(1);
            if let Some(sc) = rec.score {
                if sc < min_score {
                    min_score = sc;
                }
                if sc > max_score {
                    max_score = sc;
                }
            }
            let rec_idx = records.len();
            let k1 = canonical_chrom_key(&rec.chrom1);
            let k2 = canonical_chrom_key(&rec.chrom2);
            if k1 == k2 {
                let span_s = rec.start1.min(rec.start2);
                let span_e = rec.end1.max(rec.end2);
                if span_e.saturating_sub(span_s) <= MAX_CIS_SPANNING_INDEX_BP {
                    spans_by_chrom.entry(k1).or_default().push(IndexedAnchorSpan {
                        start: span_s,
                        end: span_e,
                        rec_idx,
                    });
                } else {
                    let entry = spans_by_chrom.entry(k1).or_default();
                    entry.push(IndexedAnchorSpan { start: rec.start1, end: rec.end1, rec_idx });
                    entry.push(IndexedAnchorSpan { start: rec.start2, end: rec.end2, rec_idx });
                }
            } else {
                spans_by_chrom.entry(k1).or_default().push(IndexedAnchorSpan {
                    start: rec.start1,
                    end: rec.end1,
                    rec_idx,
                });
                spans_by_chrom.entry(k2).or_default().push(IndexedAnchorSpan {
                    start: rec.start2,
                    end: rec.end2,
                    rec_idx,
                });
            }
            records.push(rec);
        }

        if !min_score.is_finite() {
            min_score = 0.0;
            max_score = 1.0;
        } else if (max_score - min_score).abs() < 1e-9 {
            max_score = min_score + 1.0;
        }

        let by_chrom_key = spans_by_chrom
            .into_iter()
            .map(|(k, v)| (k, ContigBedpeIndex::from_unsorted(v)))
            .collect();

        Ok(Self { records, by_chrom_key, min_score, max_score })
    }

    pub fn load_from_uri(uri: &str) -> io::Result<(Self, IoStats)> {
        let resolved = normalize_gcs_path(uri).to_ascii_lowercase();
        let (raw_bytes, stats) = read_entire_file(uri)?;
        let is_gz = resolved.ends_with(".gz")
            || resolved.ends_with(".bgz")
            || (raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b);
        let idx = if is_gz {
            Self::from_reader(MultiGzDecoder::new(&raw_bytes[..]))?
        } else {
            Self::from_reader(&raw_bytes[..])?
        };
        Ok((idx, stats))
    }

    pub fn query_region(
        &self,
        contig: &str,
        start: u64,
        end: u64,
        max_records: usize,
    ) -> BedpeRegionResult {
        let key = canonical_chrom_key(contig);
        let mut hit_indices = Vec::new();
        if let Some(c_idx) = self.by_chrom_key.get(&key) {
            c_idx.collect_overlapping_indices(start, end, &mut hit_indices);
        }
        let mut seen = HashSet::with_capacity(hit_indices.len());
        let mut matched: Vec<BedpeRecord> = Vec::with_capacity(hit_indices.len().min(max_records));
        for idx in hit_indices {
            if seen.insert(idx) {
                if let Some(rec) = self.records.get(idx) {
                    matched.push(rec.clone());
                }
            }
        }
        let matched_total = matched.len();
        let truncated = matched_total > max_records;
        if truncated {
            matched.sort_by(|a, b| {
                let sa = a.score.unwrap_or(0.0);
                let sb = b.score.unwrap_or(0.0);
                sb.partial_cmp(&sa)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.start1.cmp(&b.start1))
            });
            matched.truncate(max_records);
            matched.sort_by_key(|r| (r.start1, r.start2));
        }
        BedpeRegionResult {
            records: matched,
            total_in_file: self.records.len(),
            in_memory: true,
            min_score: self.min_score,
            max_score: self.max_score,
            truncated,
            matched_total,
            rank_basis: if truncated { "score".to_string() } else { String::new() },
        }
    }

    /// Returns observed `(chrom, max_end_bp)` pairs across all in-memory BEDPE anchors so
    /// Genome-Wide View can infer chromosome bounds when no FASTA or BAM is loaded.
    pub fn observed_chrom_max_ends(&self) -> Vec<(String, u64)> {
        let mut order: Vec<String> = Vec::new();
        let mut max_by_key: HashMap<String, (String, u64)> = HashMap::new();
        for rec in &self.records {
            for (c_name, end_bp) in [(&rec.chrom1, rec.end1), (&rec.chrom2, rec.end2)] {
                let k = canonical_chrom_key(c_name);
                let padded = end_bp.saturating_add((end_bp / 20).max(1_000));
                match max_by_key.get_mut(&k) {
                    Some((_, prev)) => {
                        if padded > *prev {
                            *prev = padded;
                        }
                    }
                    None => {
                        order.push(k.clone());
                        max_by_key.insert(k, (c_name.clone(), padded));
                    }
                }
            }
        }
        order.into_iter().filter_map(|k| max_by_key.remove(&k)).collect()
    }

    /// Queries all cis and inter-chromosomal BEDPE interactions across `chroms`, keeping local
    /// anchor coordinates intact so the frontend projects `(offset(chrom1) + start1) <->
    /// (offset(chrom2) + start2)` directly into end-to-end Bézier arcs while preserving local
    /// coordinates for tooltips, Inspector cards, and split-pane navigation.
    pub fn query_whole_genome(
        &self,
        chroms: &[crate::GenomeChromSpan],
        max_records: usize,
    ) -> BedpeRegionResult {
        let valid_keys: HashSet<String> =
            chroms.iter().map(|c| canonical_chrom_key(&c.name)).collect();
        let mut matched: Vec<BedpeRecord> = self
            .records
            .iter()
            .filter(|rec| {
                valid_keys.contains(&canonical_chrom_key(&rec.chrom1))
                    || valid_keys.contains(&canonical_chrom_key(&rec.chrom2))
            })
            .cloned()
            .collect();

        let matched_total = matched.len();
        let truncated = matched_total > max_records;
        if truncated {
            // At genome scale only long-range pairs draw as visible arcs, so keep
            // inter-chromosomal pairs first, then the widest cis pairs, breaking ties by score.
            matched.sort_by(|a, b| {
                let trans_a = canonical_chrom_key(&a.chrom1) != canonical_chrom_key(&a.chrom2);
                let trans_b = canonical_chrom_key(&b.chrom1) != canonical_chrom_key(&b.chrom2);
                let span_a = if trans_a { u64::MAX } else { cis_pair_span_bp(a) };
                let span_b = if trans_b { u64::MAX } else { cis_pair_span_bp(b) };
                let sa = a.score.unwrap_or(0.0);
                let sb = b.score.unwrap_or(0.0);
                span_b
                    .cmp(&span_a)
                    .then_with(|| sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal))
                    .then_with(|| a.record_id.cmp(&b.record_id))
            });
            matched.truncate(max_records);
            matched.sort_by_key(|r| r.record_id);
        }

        BedpeRegionResult {
            records: matched,
            total_in_file: self.records.len(),
            in_memory: true,
            min_score: self.min_score,
            max_score: self.max_score,
            truncated,
            matched_total,
            rank_basis: if truncated { "span".to_string() } else { String::new() },
        }
    }
}

/// Queries a Tabix-indexed `.bedpe.gz` file across all primary chromosomes in `chroms`.
pub fn query_bedpe_tabix_whole_genome(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    max_records: usize,
) -> io::Result<BedpeRegionResult> {
    let per_chrom_cap = (max_records / chroms.len().max(1)).max(32);
    let mut all_records = Vec::new();
    let mut seen_keys: HashSet<(String, u64, u64, String, u64, u64, String)> = HashSet::new();
    let mut min_score = f64::INFINITY;
    let mut max_score = f64::NEG_INFINITY;
    let mut next_id = 1u32;
    let mut truncated = false;

    for chrom in chroms {
        if all_records.len() >= max_records {
            truncated = true;
            break;
        }
        let sub = query_bedpe_tabix_region(
            reader,
            tbi,
            &chrom.name,
            0,
            chrom.length,
            per_chrom_cap.min(max_records - all_records.len()),
        )?;
        truncated = truncated || sub.truncated;
        for mut rec in sub.records {
            let dedup_key = (
                canonical_chrom_key(&rec.chrom1),
                rec.start1,
                rec.end1,
                canonical_chrom_key(&rec.chrom2),
                rec.start2,
                rec.end2,
                rec.name.clone(),
            );
            if !seen_keys.insert(dedup_key) {
                continue;
            }
            rec.record_id = next_id;
            next_id = next_id.saturating_add(1);
            if let Some(sc) = rec.score {
                if sc < min_score {
                    min_score = sc;
                }
                if sc > max_score {
                    max_score = sc;
                }
            }
            all_records.push(rec);
            if all_records.len() >= max_records {
                break;
            }
        }
    }

    if !min_score.is_finite() {
        min_score = 0.0;
        max_score = 1.0;
    } else if (max_score - min_score).abs() < 1e-9 {
        max_score = min_score + 1.0;
    }

    Ok(BedpeRegionResult {
        total_in_file: all_records.len(),
        records: all_records,
        in_memory: false,
        min_score,
        max_score,
        truncated,
        matched_total: 0,
        rank_basis: if truncated { "file_order".to_string() } else { String::new() },
    })
}

/// Queries a Tabix-indexed `.bedpe.gz` file (`> 64 MiB`) over 0-based `[start, end)`.
pub fn query_bedpe_tabix_region(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_records: usize,
) -> io::Result<BedpeRegionResult> {
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(BedpeRegionResult::default());
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    let mut records = Vec::new();
    let mut min_score = f64::INFINITY;
    let mut max_score = f64::NEG_INFINITY;
    let mut next_id = 1u32;
    let mut truncated = false;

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
            if let Some(rec) = parse_bedpe_line(&line, next_id, None) {
                next_id = next_id.saturating_add(1);
                if rec.start1 >= end && rec.start2 >= end {
                    break 'chunk_loop;
                }
                let overlaps_a1 = rec.end1 > start && rec.start1 < end;
                let overlaps_a2 = canonical_chrom_key(&rec.chrom1)
                    == canonical_chrom_key(&rec.chrom2)
                    && rec.end2 > start
                    && rec.start2 < end;
                let spans_view = canonical_chrom_key(&rec.chrom1)
                    == canonical_chrom_key(&rec.chrom2)
                    && rec.start1.min(rec.start2) < end
                    && rec.end1.max(rec.end2) > start;
                if overlaps_a1 || overlaps_a2 || spans_view {
                    if let Some(sc) = rec.score {
                        if sc < min_score {
                            min_score = sc;
                        }
                        if sc > max_score {
                            max_score = sc;
                        }
                    }
                    records.push(rec);
                    if records.len() >= max_records {
                        truncated = true;
                        break 'chunk_loop;
                    }
                }
            }
            if n == 0 {
                break;
            }
        }
    }

    if !min_score.is_finite() {
        min_score = 0.0;
        max_score = 1.0;
    } else if (max_score - min_score).abs() < 1e-9 {
        max_score = min_score + 1.0;
    }

    Ok(BedpeRegionResult {
        total_in_file: records.len(),
        records,
        in_memory: false,
        min_score,
        max_score,
        truncated,
        matched_total: 0,
        rank_basis: if truncated { "file_order".to_string() } else { String::new() },
    })
}
