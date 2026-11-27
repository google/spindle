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

//! Segmented copy-number (`.seg`, `.seg.txt`, `.seg.gz`, `.seg.bgz`) reader supporting IGV,
//! cBioPortal, TCGA, and GDC CBS / GATK CNV segmentation cohorts with in-memory interval indexing
//! and Tabix (`.tbi` / `.csi`) streaming fallback.

use crate::bgzf::BgzfReader;
use crate::bigwig::canonical_chrom_key;
use crate::gcs_io::{normalize_gcs_path, read_entire_file, IoStats};
use crate::vcf::TbiIndex;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};

/// Maximum file size (`64 MiB`) loaded eagerly into `SegInMemoryIndex`.
pub const MAX_IN_MEMORY_SEG_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum `.seg` records returned per regional query.
pub const MAX_SEG_RECORDS_PER_QUERY: usize = 25_000;

/// Single segmented copy-number interval parsed from a `.seg` file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SegRecord {
    pub record_id: u32,
    pub sample: String,
    pub chrom: String,
    /// 0-based inclusive start coordinate.
    pub start: u64,
    /// 0-based exclusive end coordinate.
    pub end: u64,
    /// Optional number of array probes / bins supporting the segment (`num.mark` / `Num_Probes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_mark: Option<u32>,
    /// Segment $\log_2$ copy-number ratio (`seg.mean` / `Segment_Mean`, centered at `0.0`
    /// diploid).
    pub seg_mean: f64,
}

/// Regional `.seg` query payload returned inside `SegTrackData`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SegRegionResult {
    pub records: Vec<SegRecord>,
    /// Ordered cohort sample names across the dataset (preserving file order).
    pub samples: Vec<String>,
    pub total_samples: usize,
    pub total_segments: usize,
    pub in_memory: bool,
    pub min_value: f64,
    pub max_value: f64,
}

fn unquote_seg_token(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Parses a single non-header `.seg` line
/// (`Sample\tChromosome\tStart\tEnd[\tNum_Probes]\tSeg_Mean`).
pub fn parse_seg_line(line: &str, record_id: u32) -> Option<SegRecord> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.trim_start();
    if first.starts_with('#') || first.starts_with("browser ") || first.starts_with("track ") {
        return None;
    }
    let cols: Vec<&str> = trimmed.split('\t').collect();
    if cols.len() < 5 {
        return None;
    }
    let sample = unquote_seg_token(cols[0]).trim();
    let chrom = unquote_seg_token(cols[1]).trim();
    if sample.is_empty() || chrom.is_empty() {
        return None;
    }
    let raw_start: u64 = unquote_seg_token(cols[2]).trim().parse().ok()?;
    let raw_end: u64 = unquote_seg_token(cols[3]).trim().parse().ok()?;
    let start0 = raw_start.saturating_sub(1);
    let end0 = raw_end.max(start0 + 1);

    let (num_mark, seg_mean) = if cols.len() == 5 {
        let val: f64 = unquote_seg_token(cols[4]).trim().parse().ok()?;
        if !val.is_finite() {
            return None;
        }
        (None, val)
    } else {
        let nm = unquote_seg_token(cols[4]).trim().parse::<u32>().ok();
        let val_str = unquote_seg_token(cols[5]).trim();
        let val: f64 = val_str.parse().ok().or_else(|| {
            cols.last().and_then(|last| unquote_seg_token(last).trim().parse::<f64>().ok())
        })?;
        if !val.is_finite() {
            return None;
        }
        (nm, val)
    };

    Some(SegRecord {
        record_id,
        sample: sample.to_string(),
        chrom: chrom.to_string(),
        start: start0,
        end: end0,
        num_mark,
        seg_mean,
    })
}

#[derive(Debug, Clone)]
struct IndexedSegSpan {
    start: u64,
    end: u64,
    rec_idx: usize,
}

#[derive(Debug, Clone, Default)]
struct ContigSegIndex {
    spans: Vec<IndexedSegSpan>,
    prefix_max_end: Vec<u64>,
}

impl ContigSegIndex {
    fn from_unsorted(mut spans: Vec<IndexedSegSpan>) -> Self {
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

/// In-memory indexed `.seg` copy-number dataset.
#[derive(Debug, Clone, Default)]
pub struct SegInMemoryIndex {
    pub records: Vec<SegRecord>,
    pub samples: Vec<String>,
    by_chrom_key: HashMap<String, ContigSegIndex>,
    pub min_value: f64,
    pub max_value: f64,
}

impl SegInMemoryIndex {
    pub fn from_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut buf = BufReader::with_capacity(64 * 1024, reader);
        let mut line = String::with_capacity(256);
        let mut records = Vec::new();
        let mut samples = Vec::new();
        let mut seen_samples = HashSet::new();
        let mut spans_by_chrom: HashMap<String, Vec<IndexedSegSpan>> = HashMap::new();
        let mut min_value = f64::INFINITY;
        let mut max_value = f64::NEG_INFINITY;
        let mut next_id = 1u32;

        loop {
            line.clear();
            let n = buf.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let Some(rec) = parse_seg_line(&line, next_id) else {
                continue;
            };
            next_id = next_id.saturating_add(1);
            if seen_samples.insert(rec.sample.clone()) {
                samples.push(rec.sample.clone());
            }
            if rec.seg_mean < min_value {
                min_value = rec.seg_mean;
            }
            if rec.seg_mean > max_value {
                max_value = rec.seg_mean;
            }
            let rec_idx = records.len();
            let c_key = canonical_chrom_key(&rec.chrom);
            spans_by_chrom.entry(c_key).or_default().push(IndexedSegSpan {
                start: rec.start,
                end: rec.end,
                rec_idx,
            });
            records.push(rec);
        }

        if !min_value.is_finite() {
            min_value = -1.5;
            max_value = 1.5;
        } else if (max_value - min_value).abs() < 1e-9 {
            min_value -= 0.5;
            max_value += 0.5;
        }

        let by_chrom_key = spans_by_chrom
            .into_iter()
            .map(|(k, v)| (k, ContigSegIndex::from_unsorted(v)))
            .collect();

        Ok(Self { records, samples, by_chrom_key, min_value, max_value })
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
    ) -> SegRegionResult {
        let key = canonical_chrom_key(contig);
        let mut hit_indices = Vec::new();
        if let Some(c_idx) = self.by_chrom_key.get(&key) {
            c_idx.collect_overlapping_indices(start, end, &mut hit_indices);
        }
        let mut matched = Vec::with_capacity(hit_indices.len().min(max_records));
        for idx in hit_indices.into_iter().take(max_records) {
            if let Some(rec) = self.records.get(idx) {
                matched.push(rec.clone());
            }
        }
        SegRegionResult {
            records: matched,
            samples: self.samples.clone(),
            total_samples: self.samples.len(),
            total_segments: self.records.len(),
            in_memory: true,
            min_value: self.min_value,
            max_value: self.max_value,
        }
    }

    /// Returns observed `(chrom, max_end_bp)` pairs across all in-memory `.seg` records so
    /// Genome-Wide View can infer chromosome bounds even when no FASTA or BAM is loaded.
    pub fn observed_chrom_max_ends(&self) -> Vec<(String, u64)> {
        let mut order: Vec<String> = Vec::new();
        let mut max_by_key: HashMap<String, (String, u64)> = HashMap::new();
        for rec in &self.records {
            let k = canonical_chrom_key(&rec.chrom);
            let padded_end = rec.end.saturating_add((rec.end / 20).max(1_000));
            match max_by_key.get_mut(&k) {
                Some((_, prev)) => {
                    if padded_end > *prev {
                        *prev = padded_end;
                    }
                }
                None => {
                    order.push(k.clone());
                    max_by_key.insert(k, (rec.chrom.clone(), padded_end));
                }
            }
        }
        order.into_iter().filter_map(|k| max_by_key.remove(&k)).collect()
    }

    /// Queries all segments across `chroms`, projecting each segment onto `[chrom.offset + start,
    /// chrom.offset + end)` along the whole-genome axis.
    pub fn query_whole_genome(
        &self,
        chroms: &[crate::GenomeChromSpan],
        max_records: usize,
    ) -> SegRegionResult {
        let mut per_chrom_hits: Vec<(&crate::GenomeChromSpan, Vec<usize>)> =
            Vec::with_capacity(chroms.len());
        let mut total_hits = 0usize;
        for chrom in chroms {
            let key = canonical_chrom_key(&chrom.name);
            let mut hit_indices = Vec::new();
            if let Some(c_idx) = self.by_chrom_key.get(&key) {
                c_idx.collect_overlapping_indices(0, chrom.length, &mut hit_indices);
            }
            total_hits += hit_indices.len();
            per_chrom_hits.push((chrom, hit_indices));
        }

        let mut matched = Vec::with_capacity(total_hits.min(max_records));
        let downsample = total_hits > max_records && max_records > 0;
        for (chrom, mut hit_indices) in per_chrom_hits {
            if downsample && !hit_indices.is_empty() {
                let keep = (((hit_indices.len() as u128 * max_records as u128)
                    + (total_hits as u128 / 2))
                    / (total_hits.max(1) as u128)) as usize;
                let cap = keep.max(1);
                if hit_indices.len() > cap {
                    hit_indices.sort_by(|&ia, &ib| {
                        let a = &self.records[ia];
                        let b = &self.records[ib];
                        let score_a =
                            (a.end.saturating_sub(a.start) as f64) * (1.0 + a.seg_mean.abs() * 4.0);
                        let score_b =
                            (b.end.saturating_sub(b.start) as f64) * (1.0 + b.seg_mean.abs() * 4.0);
                        score_b
                            .partial_cmp(&score_a)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.start.cmp(&b.start))
                    });
                    hit_indices.truncate(cap);
                    hit_indices.sort_unstable();
                }
            }
            for idx in hit_indices {
                if matched.len() >= max_records {
                    break;
                }
                if let Some(rec) = self.records.get(idx) {
                    let s0 = rec.start.min(chrom.length.saturating_sub(1));
                    let e0 = rec.end.min(chrom.length).max(s0 + 1);
                    let mut shifted = rec.clone();
                    shifted.chrom = chrom.name.clone();
                    shifted.start = chrom.offset.saturating_add(s0);
                    shifted.end = chrom.offset.saturating_add(e0);
                    matched.push(shifted);
                }
            }
        }

        SegRegionResult {
            records: matched,
            samples: self.samples.clone(),
            total_samples: self.samples.len(),
            total_segments: self.records.len(),
            in_memory: true,
            min_value: self.min_value,
            max_value: self.max_value,
        }
    }
}

/// Queries a Tabix-indexed `.seg.gz` file across all primary chromosomes in `chroms`.
pub fn query_seg_tabix_whole_genome(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    max_records: usize,
) -> io::Result<SegRegionResult> {
    let per_chrom_cap = (max_records / chroms.len().max(1)).max(64);
    let mut all_records = Vec::new();
    let mut samples = Vec::new();
    let mut seen_samples = HashSet::new();
    let mut min_value = f64::INFINITY;
    let mut max_value = f64::NEG_INFINITY;
    let mut next_id = 1u32;

    for chrom in chroms {
        if all_records.len() >= max_records {
            break;
        }
        let sub = query_seg_tabix_region(
            reader,
            tbi,
            &chrom.name,
            0,
            chrom.length,
            per_chrom_cap.min(max_records - all_records.len()),
        )?;
        for s in sub.samples {
            if seen_samples.insert(s.clone()) {
                samples.push(s);
            }
        }
        for mut rec in sub.records {
            rec.record_id = next_id;
            next_id = next_id.saturating_add(1);
            if rec.seg_mean < min_value {
                min_value = rec.seg_mean;
            }
            if rec.seg_mean > max_value {
                max_value = rec.seg_mean;
            }
            let s0 = rec.start.min(chrom.length.saturating_sub(1));
            let e0 = rec.end.min(chrom.length).max(s0 + 1);
            rec.chrom = chrom.name.clone();
            rec.start = chrom.offset.saturating_add(s0);
            rec.end = chrom.offset.saturating_add(e0);
            all_records.push(rec);
        }
    }

    if !min_value.is_finite() {
        min_value = -1.5;
        max_value = 1.5;
    } else if (max_value - min_value).abs() < 1e-9 {
        min_value -= 0.5;
        max_value += 0.5;
    }

    Ok(SegRegionResult {
        total_samples: samples.len(),
        total_segments: all_records.len(),
        records: all_records,
        samples,
        in_memory: false,
        min_value,
        max_value,
    })
}

/// Queries a Tabix-indexed `.seg.gz` file (`> 64 MiB`) over 0-based `[start, end)`.
pub fn query_seg_tabix_region(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_records: usize,
) -> io::Result<SegRegionResult> {
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(SegRegionResult::default());
    };
    let chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    let mut records = Vec::new();
    let mut samples = Vec::new();
    let mut seen_samples = HashSet::new();
    let mut min_value = f64::INFINITY;
    let mut max_value = f64::NEG_INFINITY;
    let mut next_id = 1u32;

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
            if let Some(rec) = parse_seg_line(&line, next_id) {
                next_id = next_id.saturating_add(1);
                if rec.start >= end {
                    break 'chunk_loop;
                }
                if rec.end > start && rec.start < end {
                    if seen_samples.insert(rec.sample.clone()) {
                        samples.push(rec.sample.clone());
                    }
                    if rec.seg_mean < min_value {
                        min_value = rec.seg_mean;
                    }
                    if rec.seg_mean > max_value {
                        max_value = rec.seg_mean;
                    }
                    records.push(rec);
                    if records.len() >= max_records {
                        break 'chunk_loop;
                    }
                }
            }
            if n == 0 {
                break;
            }
        }
    }

    if !min_value.is_finite() {
        min_value = -1.5;
        max_value = 1.5;
    } else if (max_value - min_value).abs() < 1e-9 {
        min_value -= 0.5;
        max_value += 0.5;
    }

    Ok(SegRegionResult {
        total_samples: samples.len(),
        total_segments: records.len(),
        records,
        samples,
        in_memory: false,
        min_value,
        max_value,
    })
}
