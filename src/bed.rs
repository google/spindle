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

//! BED (`.bed`, `.bed.gz`), GFF3 (`.gff`, `.gff3`, `.gff3.gz`), and GTF (`.gtf`, `.gtf.gz`)
//! genomic interval and hierarchical gene annotation reader with in-memory binary-search indexing
//! and Tabix (`.tbi`) / CSI (`.csi`) random-access support.

use crate::bgzf::BgzfReader;
use crate::gcs_io::{normalize_gcs_path, read_entire_file, IoStats};
use crate::vcf::TbiIndex;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};

/// Maximum file size on disk (64 MiB) for automatically loading a `.bed` or unindexed `.bed.gz`
/// file completely into memory (`BedInMemoryIndex`) to enable instant regional queries and feature
/// name search/autocomplete.
pub const MAX_IN_MEMORY_BED_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum file size on disk (4 MiB) for eagerly loading a Tabix-indexed `.bed.gz` file (such as
/// `gencode.v34.GRCh38.genes.bed.gz` or `refgene_exons.bed.gz`) into memory so gene/feature name
/// search and autocomplete work immediately, while larger `.bed.gz` files with a `.tbi` index use
/// fast Tabix random access.
pub const MAX_EAGER_IN_MEMORY_TABIX_BED_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum span (2.5 Mb) for merging consecutive BED intervals that share the same feature `name`
/// on the same chromosome (e.g., merging all exons of a gene in `refgene_exons.bed.gz` into a
/// single searchable gene locus).
const MAX_FEATURE_CLUSTER_SPAN_BP: u64 = 2_500_000;

/// Maximum number of distinct clusters retained per `(name, chrom)` so repetitive element names
/// (if present in a repeat BED) cannot flood the feature search table.
const MAX_CLUSTERS_PER_NAME_CHROM: usize = 8;

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false_bool(v: &bool) -> bool {
    !*v
}

fn is_zero_or_one_usize(v: &usize) -> bool {
    *v <= 1
}

/// Binned BED interval density and base-pair coverage over 0-based `[start, end)` for zoomed-out
/// histograms.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BedIntervalBin {
    /// 0-based inclusive start coordinate of the bin.
    pub start: u64,
    /// 0-based exclusive end coordinate of the bin.
    pub end: u64,
    /// Number of BED intervals overlapping this bin.
    pub count: u32,
    /// Number of base pairs in `[start, end)` covered by at least one BED interval (exact mode).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub covered_bp: u64,
    /// True when `count` is estimated from `.tbi` index virtual-offset deltas rather than exact
    /// BED record scanning.
    #[serde(default, skip_serializing_if = "is_false_bool")]
    pub is_approx: bool,
}

/// A single genomic interval or assembled transcript/gene record from a BED (3 to 12 columns),
/// GFF3, or GTF file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BedIntervalRecord {
    pub chrom: String,
    /// 0-based inclusive start coordinate.
    pub pos: u64,
    /// 0-based exclusive end coordinate.
    pub end_pos: u64,
    /// Optional 4th column feature name or assembled gene/transcript label.
    pub name: String,
    /// Optional 5th column score.
    pub score: Option<String>,
    /// Optional 6th column strand (`+`, `-`, or `.`).
    pub strand: Option<String>,
    /// Optional BED12 / GFF3 / GTF coding sequence (`CDS`) 0-based inclusive start (`thickStart`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thick_start: Option<u64>,
    /// Optional BED12 / GFF3 / GTF coding sequence (`CDS`) 0-based exclusive end (`thickEnd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thick_end: Option<u64>,
    /// Optional BED12 / GFF3 / GTF exon block `[start, end)` intervals in 0-based coordinates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<[u64; 2]>,
    /// Optional GFF3 / GTF feature type (e.g. `mRNA`, `transcript`, `lnc_RNA`, `gene`), or the
    /// bigGenePred `type` column exactly as the file gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_type: Option<String>,
    /// Optional GFF3 / GTF stable gene identifier (`gene_id` / `ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gene_id: Option<String>,
    /// Optional GFF3 / GTF stable transcript identifier (`transcript_id` / `ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_id: Option<String>,
    /// Optional GFF3 / GTF gene or transcript biotype (`protein_coding`, `lncRNA`, etc.), or the
    /// bigGenePred `geneType` column exactly as the file gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biotype: Option<String>,
    /// Number of raw intervals/isoforms merged into this record when collapsed by name (`0` or `1`
    /// for unmerged records).
    #[serde(default, skip_serializing_if = "is_zero_or_one_usize")]
    pub merged_count: usize,
}

/// A searchable named feature (or merged multi-interval gene/feature) indexed in memory from a BED,
/// GFF3, or GTF file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BedFeatureEntry {
    pub name: String,
    #[serde(skip)]
    pub name_lower: String,
    pub chrom: String,
    /// 0-based inclusive start coordinate.
    pub pos: u64,
    /// 0-based exclusive end coordinate.
    pub end_pos: u64,
    /// Number of BED intervals merged into this feature on `chrom` (e.g. exon count).
    pub interval_count: usize,
    pub strand: Option<String>,
}

fn is_primary_contig(chrom: &str) -> bool {
    !chrom.contains('_') && !chrom.starts_with("chrUn") && !chrom.starts_with("HLA-")
}

/// Percent-decodes GFF3 attribute values (e.g. `%3B` -> `;`, `%2C` -> `,`, `%20` -> ` `).
fn percent_decode_gff(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(d1), Some(d2)) = (h1, h2) {
                out.push(((d1 << 4) | d2) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parsed 9-column GFF3 or GTF feature row prior to hierarchical transcript assembly.
#[derive(Debug, Clone)]
pub struct RawGffFeature {
    pub chrom: String,
    pub feature_type: String,
    /// 0-based inclusive start coordinate (`start_1based - 1`).
    pub pos: u64,
    /// 0-based exclusive end coordinate (`end_1based`).
    pub end_pos: u64,
    pub score: Option<String>,
    pub strand: Option<String>,
    pub id: Option<String>,
    pub parents: Vec<String>,
    pub transcript_id: Option<String>,
    pub gene_id: Option<String>,
    pub gene_name: Option<String>,
    pub transcript_name: Option<String>,
    pub biotype: Option<String>,
}

fn strip_gff_id_prefix(s: &str) -> &str {
    for prefix in ["transcript:", "gene:", "CDS:", "exon:", "utr:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest;
        }
    }
    s
}

/// Returns true if `cols` (a 9-column tab-split line) has the structure of a GFF3 or GTF record
/// rather than a 9-column BED9 record.
fn is_gff_or_gtf_cols(cols: &[&str]) -> bool {
    if cols.len() != 9 {
        return false;
    }
    let c3_ok = cols[3].trim().parse::<u64>().is_ok();
    let c4_ok = cols[4].trim().parse::<u64>().is_ok();
    if !c3_ok || !c4_ok {
        return false;
    }
    // In BED9, cols[1] and cols[2] are 0-based start/end integers and cols[6]/cols[7] are
    // thickStart/thickEnd integers, whereas in GFF3/GTF cols[1] is `source`, cols[2] is `type`,
    // cols[6] is `strand` (`+`/`-`/`.`/`?`), cols[7] is `phase` (`.`, `0`, `1`, `2`), and cols[8]
    // is the `attributes` string (`key=val` or `key "val"`).
    cols[1].trim().parse::<u64>().is_err()
        || cols[2].trim().parse::<u64>().is_err()
        || cols[8].contains('=')
        || cols[8].contains('"')
        || matches!(cols[6].trim(), "+" | "-" | "." | "?")
}

/// Parses a 9-column GFF3 or GTF line into a `RawGffFeature`.
pub fn parse_gff_gtf_cols(cols: &[&str]) -> Option<RawGffFeature> {
    if !is_gff_or_gtf_cols(cols) {
        return None;
    }
    let chrom = cols[0].trim().to_string();
    let feature_type = cols[2].trim().to_string();
    let start_1: u64 = cols[3].trim().parse().ok()?;
    let end_1: u64 = cols[4].trim().parse().ok()?;
    if start_1 == 0 || end_1 < start_1 {
        return None;
    }
    let pos = start_1 - 1;
    let end_pos = end_1;
    let score =
        cols.get(5).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").map(|s| s.to_string());
    let strand = cols
        .get(6)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != "." && *s != "?")
        .map(|s| s.to_string());

    let mut id: Option<String> = None;
    let mut parents: Vec<String> = Vec::new();
    let mut transcript_id: Option<String> = None;
    let mut gene_id: Option<String> = None;
    let mut gene_name: Option<String> = None;
    let mut transcript_name: Option<String> = None;
    let mut biotype: Option<String> = None;

    let attr_str = cols[8].trim();
    if !attr_str.is_empty() && attr_str != "." {
        for raw_field in attr_str.split(';') {
            let field = raw_field.trim();
            if field.is_empty() {
                continue;
            }
            // Distinguish GFF3 `key=value` from GTF `key "value"`.
            let eq_pos = field.find('=');
            let quote_pos = field.find('"');
            let (key, val) = match (eq_pos, quote_pos) {
                (Some(eq), None) => {
                    let k = field[..eq].trim();
                    let v = percent_decode_gff(field[eq + 1..].trim().trim_matches('"'));
                    (k, v)
                }
                (Some(eq), Some(q)) if eq < q => {
                    let k = field[..eq].trim();
                    let v = percent_decode_gff(field[eq + 1..].trim().trim_matches('"'));
                    (k, v)
                }
                _ => {
                    let Some((k, rest)) = field.split_once(char::is_whitespace) else {
                        continue;
                    };
                    let v = rest.trim().trim_matches('"').to_string();
                    (k.trim(), v)
                }
            };
            if val.is_empty() {
                continue;
            }
            match key {
                "ID" => id = Some(val),
                "Parent" => {
                    for p in val.split(',') {
                        let pt = p.trim();
                        if !pt.is_empty() {
                            parents.push(pt.to_string());
                        }
                    }
                }
                "transcript_id" => transcript_id = Some(val),
                "gene_id" | "GeneID" => {
                    if gene_id.is_none() {
                        gene_id = Some(val);
                    }
                }
                "gene_name" | "Name" | "gene" | "gene_sym" | "locus_tag" => {
                    if gene_name.is_none() || key == "gene_name" || key == "Name" {
                        gene_name = Some(val);
                    }
                }
                "transcript_name" => transcript_name = Some(val),
                "gene_biotype" | "biotype" | "transcript_biotype" | "gene_type"
                | "transcript_type" => {
                    if biotype.is_none() || key == "gene_biotype" || key == "biotype" {
                        biotype = Some(val);
                    }
                }
                _ => {}
            }
        }
    }

    Some(RawGffFeature {
        chrom,
        feature_type,
        pos,
        end_pos,
        score,
        strand,
        id,
        parents,
        transcript_id,
        gene_id,
        gene_name,
        transcript_name,
        biotype,
    })
}

fn is_ignored_gff_landmark(ft: &str) -> bool {
    matches!(
        ft,
        "region"
            | "chromosome"
            | "contig"
            | "scaffold"
            | "supercontig"
            | "biological_region"
            | "ultracontig"
    )
}

fn is_gff_gene_type(ft: &str) -> bool {
    matches!(ft, "gene" | "pseudogene" | "ncRNA_gene" | "protein_coding_gene" | "lncRNA_gene")
        || ft.ends_with("_gene")
}

fn is_gff_transcript_type(ft: &str) -> bool {
    matches!(
        ft,
        "transcript"
            | "mRNA"
            | "lnc_RNA"
            | "lncRNA"
            | "ncRNA"
            | "rRNA"
            | "tRNA"
            | "snRNA"
            | "snoRNA"
            | "miRNA"
            | "scRNA"
            | "pseudogenic_transcript"
            | "primary_transcript"
            | "processed_transcript"
            | "aberrant_processed_transcript"
            | "NMD_transcript_variant"
            | "V_gene_segment"
            | "D_gene_segment"
            | "J_gene_segment"
            | "C_gene_segment"
    ) || ft.ends_with("_transcript")
        || ft.ends_with("_RNA")
}

fn is_gff_exon_or_utr_type(ft: &str) -> bool {
    matches!(
        ft,
        "exon"
            | "pseudogenic_exon"
            | "UTR"
            | "five_prime_UTR"
            | "three_prime_UTR"
            | "5UTR"
            | "3UTR"
            | "five_prime_utr"
            | "three_prime_utr"
    )
}

fn is_gff_cds_type(ft: &str) -> bool {
    matches!(ft, "CDS" | "cds" | "start_codon" | "stop_codon")
}

fn merge_sorted_blocks(mut blocks: Vec<[u64; 2]>) -> Vec<[u64; 2]> {
    if blocks.is_empty() {
        return blocks;
    }
    blocks.sort_by(|a, b| a[0].cmp(&b[0]).then_with(|| a[1].cmp(&b[1])));
    let mut merged: Vec<[u64; 2]> = Vec::with_capacity(blocks.len());
    for blk in blocks {
        if blk[1] <= blk[0] {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if blk[0] <= last[1] {
                if blk[1] > last[1] {
                    last[1] = blk[1];
                }
                continue;
            }
        }
        merged.push(blk);
    }
    merged
}

#[derive(Debug, Clone)]
struct GffGeneMeta {
    gene_id: Option<String>,
    gene_name: Option<String>,
    biotype: Option<String>,
    raw_feature: RawGffFeature,
}

#[derive(Debug, Clone)]
struct GffTranscriptBuilder {
    chrom: String,
    pos: u64,
    end_pos: u64,
    score: Option<String>,
    strand: Option<String>,
    feature_type: String,
    transcript_id: Option<String>,
    gene_id: Option<String>,
    parent_keys: Vec<String>,
    gene_name: Option<String>,
    transcript_name: Option<String>,
    biotype: Option<String>,
    exon_blocks: Vec<[u64; 2]>,
    cds_blocks: Vec<[u64; 2]>,
    cds_start: Option<u64>,
    cds_end: Option<u64>,
}

/// Assembles a collection of parsed GFF3/GTF rows into hierarchical `BedIntervalRecord`s with
/// merged exon `blocks`, `[thick_start, thick_end)` CDS coordinates, and gene/transcript metadata.
pub fn assemble_gff_gtf_records(features: Vec<RawGffFeature>) -> Vec<BedIntervalRecord> {
    let mut gene_meta_by_key: HashMap<(String, String), usize> = HashMap::new();
    let mut gene_records: Vec<GffGeneMeta> = Vec::new();

    // Pass 1: Collect gene-level rows so child transcripts and exons can inherit gene symbol and
    // biotype metadata.
    for feat in &features {
        if is_ignored_gff_landmark(&feat.feature_type) {
            continue;
        }
        if is_gff_gene_type(&feat.feature_type) {
            let idx = gene_records.len();
            let gm = GffGeneMeta {
                gene_id: feat
                    .gene_id
                    .clone()
                    .or_else(|| feat.id.as_deref().map(|s| strip_gff_id_prefix(s).to_string())),
                gene_name: feat.gene_name.clone(),
                biotype: feat.biotype.clone(),
                raw_feature: feat.clone(),
            };
            if let Some(ref raw_id) = feat.id {
                gene_meta_by_key.insert((feat.chrom.clone(), raw_id.clone()), idx);
                let stripped = strip_gff_id_prefix(raw_id);
                if stripped != raw_id {
                    gene_meta_by_key.insert((feat.chrom.clone(), stripped.to_string()), idx);
                }
            }
            if let Some(ref gid) = feat.gene_id {
                gene_meta_by_key.insert((feat.chrom.clone(), gid.clone()), idx);
            }
            gene_records.push(gm);
        }
    }

    // Pass 2: Assemble transcript rows and child exon/CDS/UTR rows.
    let mut tx_index_by_key: HashMap<(String, String), usize> = HashMap::new();
    let mut tx_builders: Vec<GffTranscriptBuilder> = Vec::new();
    let mut standalone_records: Vec<BedIntervalRecord> = Vec::new();

    let register_tx_keys =
        |map: &mut HashMap<(String, String), usize>, chrom: &str, key: &str, idx: usize| {
            map.insert((chrom.to_string(), key.to_string()), idx);
            let stripped = strip_gff_id_prefix(key);
            if stripped != key {
                map.insert((chrom.to_string(), stripped.to_string()), idx);
            }
        };

    // First register explicit transcript/mRNA rows so child exons with matching `Parent` or
    // `transcript_id` attach cleanly.
    for feat in &features {
        if is_ignored_gff_landmark(&feat.feature_type) || is_gff_gene_type(&feat.feature_type) {
            continue;
        }
        if is_gff_transcript_type(&feat.feature_type) {
            let primary_key = feat
                .id
                .clone()
                .or_else(|| feat.transcript_id.clone())
                .or_else(|| feat.gene_name.clone())
                .unwrap_or_else(|| format!("{}:{}-{}", feat.chrom, feat.pos, feat.end_pos));
            if let Some(&existing_idx) =
                tx_index_by_key.get(&(feat.chrom.clone(), primary_key.clone()))
            {
                let b = &mut tx_builders[existing_idx];
                b.pos = b.pos.min(feat.pos);
                b.end_pos = b.end_pos.max(feat.end_pos);
                if b.feature_type == "transcript" && feat.feature_type != "transcript" {
                    b.feature_type = feat.feature_type.clone();
                }
                if b.gene_name.is_none() {
                    b.gene_name = feat.gene_name.clone();
                }
                if b.transcript_name.is_none() {
                    b.transcript_name = feat.transcript_name.clone();
                }
                if b.biotype.is_none() {
                    b.biotype = feat.biotype.clone();
                }
                if b.gene_id.is_none() {
                    b.gene_id = feat.gene_id.clone();
                }
                for p in &feat.parents {
                    if !b.parent_keys.contains(p) {
                        b.parent_keys.push(p.clone());
                    }
                }
            } else {
                let idx = tx_builders.len();
                let clean_tid = feat
                    .transcript_id
                    .clone()
                    .or_else(|| feat.id.as_deref().map(|s| strip_gff_id_prefix(s).to_string()));
                let mut parent_keys = feat.parents.clone();
                if let Some(ref gid) = feat.gene_id {
                    if !parent_keys.contains(gid) {
                        parent_keys.push(gid.clone());
                    }
                }
                register_tx_keys(&mut tx_index_by_key, &feat.chrom, &primary_key, idx);
                if let Some(ref tid) = feat.transcript_id {
                    register_tx_keys(&mut tx_index_by_key, &feat.chrom, tid, idx);
                }
                tx_builders.push(GffTranscriptBuilder {
                    chrom: feat.chrom.clone(),
                    pos: feat.pos,
                    end_pos: feat.end_pos,
                    score: feat.score.clone(),
                    strand: feat.strand.clone(),
                    feature_type: feat.feature_type.clone(),
                    transcript_id: clean_tid,
                    gene_id: feat.gene_id.clone(),
                    parent_keys,
                    gene_name: feat.gene_name.clone(),
                    transcript_name: feat.transcript_name.clone(),
                    biotype: feat.biotype.clone(),
                    exon_blocks: Vec::new(),
                    cds_blocks: Vec::new(),
                    cds_start: None,
                    cds_end: None,
                });
            }
        }
    }

    // Next attach exon / CDS / UTR rows (creating implicit transcript builders when needed, as is
    // common in GTF files that only contain `exon` and `CDS` rows), and collect standalone
    // features.
    for feat in features {
        if is_ignored_gff_landmark(&feat.feature_type)
            || is_gff_gene_type(&feat.feature_type)
            || is_gff_transcript_type(&feat.feature_type)
        {
            continue;
        }
        let is_exon_utr = is_gff_exon_or_utr_type(&feat.feature_type);
        let is_cds = is_gff_cds_type(&feat.feature_type);
        if is_exon_utr || is_cds {
            let mut target_keys: Vec<String> = if !feat.parents.is_empty() {
                feat.parents.clone()
            } else if let Some(ref tid) = feat.transcript_id {
                vec![tid.clone()]
            } else if let Some(ref gid) = feat.gene_id {
                vec![gid.clone()]
            } else if let Some(ref gname) = feat.gene_name {
                vec![gname.clone()]
            } else {
                vec![format!("{}:{}-{}", feat.chrom, feat.pos, feat.end_pos)]
            };
            target_keys.dedup();

            for tk in target_keys {
                let idx = if let Some(&existing) =
                    tx_index_by_key.get(&(feat.chrom.clone(), tk.clone())).or_else(|| {
                        tx_index_by_key
                            .get(&(feat.chrom.clone(), strip_gff_id_prefix(&tk).to_string()))
                    }) {
                    existing
                } else {
                    let new_idx = tx_builders.len();
                    let clean_tid = feat
                        .transcript_id
                        .clone()
                        .unwrap_or_else(|| strip_gff_id_prefix(&tk).to_string());
                    let mut parent_keys = vec![tk.clone()];
                    if let Some(ref gid) = feat.gene_id {
                        if !parent_keys.contains(gid) {
                            parent_keys.push(gid.clone());
                        }
                    }
                    register_tx_keys(&mut tx_index_by_key, &feat.chrom, &tk, new_idx);
                    tx_builders.push(GffTranscriptBuilder {
                        chrom: feat.chrom.clone(),
                        pos: feat.pos,
                        end_pos: feat.end_pos,
                        score: feat.score.clone(),
                        strand: feat.strand.clone(),
                        feature_type: "transcript".to_string(),
                        transcript_id: Some(clean_tid),
                        gene_id: feat.gene_id.clone(),
                        parent_keys,
                        gene_name: feat.gene_name.clone(),
                        transcript_name: feat.transcript_name.clone(),
                        biotype: feat.biotype.clone(),
                        exon_blocks: Vec::new(),
                        cds_blocks: Vec::new(),
                        cds_start: None,
                        cds_end: None,
                    });
                    new_idx
                };

                let b = &mut tx_builders[idx];
                b.pos = b.pos.min(feat.pos);
                b.end_pos = b.end_pos.max(feat.end_pos);
                if b.strand.is_none() && feat.strand.is_some() {
                    b.strand = feat.strand.clone();
                }
                if b.gene_id.is_none() && feat.gene_id.is_some() {
                    b.gene_id = feat.gene_id.clone();
                }
                if b.gene_name.is_none() && feat.gene_name.is_some() {
                    b.gene_name = feat.gene_name.clone();
                }
                if b.biotype.is_none() && feat.biotype.is_some() {
                    b.biotype = feat.biotype.clone();
                }
                if is_exon_utr {
                    b.exon_blocks.push([feat.pos, feat.end_pos]);
                }
                if is_cds {
                    b.cds_blocks.push([feat.pos, feat.end_pos]);
                    if feat.feature_type != "stop_codon" && feat.feature_type != "start_codon" {
                        b.cds_start = Some(b.cds_start.map_or(feat.pos, |s| s.min(feat.pos)));
                        b.cds_end = Some(b.cds_end.map_or(feat.end_pos, |e| e.max(feat.end_pos)));
                    } else {
                        b.cds_start = Some(b.cds_start.map_or(feat.pos, |s| s.min(feat.pos)));
                        b.cds_end = Some(b.cds_end.map_or(feat.end_pos, |e| e.max(feat.end_pos)));
                    }
                }
            }
        } else {
            let name = feat
                .gene_name
                .or(feat.transcript_name)
                .or(feat.transcript_id.clone())
                .or(feat.gene_id.clone())
                .or_else(|| feat.id.as_deref().map(|s| strip_gff_id_prefix(s).to_string()))
                .unwrap_or_else(|| feat.feature_type.clone());
            standalone_records.push(BedIntervalRecord {
                chrom: feat.chrom,
                pos: feat.pos,
                end_pos: feat.end_pos,
                name,
                score: feat.score,
                strand: feat.strand,
                thick_start: None,
                thick_end: None,
                blocks: Vec::new(),
                feature_type: Some(feat.feature_type),
                gene_id: feat.gene_id,
                transcript_id: feat.transcript_id,
                biotype: feat.biotype,
                merged_count: 1,
            });
        }
    }

    // Pass 3: Resolve parent gene metadata on transcripts and emit assembled `BedIntervalRecord`s.
    let mut covered_gene_indices: HashSet<usize> = HashSet::new();
    let mut out = Vec::with_capacity(tx_builders.len() + standalone_records.len());

    for mut b in tx_builders {
        for pk in &b.parent_keys {
            if let Some(&g_idx) =
                gene_meta_by_key.get(&(b.chrom.clone(), pk.clone())).or_else(|| {
                    gene_meta_by_key.get(&(b.chrom.clone(), strip_gff_id_prefix(pk).to_string()))
                })
            {
                covered_gene_indices.insert(g_idx);
                let gm = &gene_records[g_idx];
                if b.gene_name.is_none() {
                    b.gene_name = gm.gene_name.clone();
                }
                if b.gene_id.is_none() {
                    b.gene_id = gm.gene_id.clone();
                }
                if b.biotype.is_none() {
                    b.biotype = gm.biotype.clone();
                }
            }
        }

        let mut raw_blocks = b.exon_blocks;
        raw_blocks.extend(b.cds_blocks);
        let blocks = merge_sorted_blocks(raw_blocks);
        if let (Some(first_blk), Some(last_blk)) = (blocks.first(), blocks.last()) {
            b.pos = b.pos.min(first_blk[0]);
            b.end_pos = b.end_pos.max(last_blk[1]);
        }

        let name = b
            .gene_name
            .or(b.transcript_name)
            .or_else(|| b.transcript_id.clone())
            .or_else(|| b.gene_id.clone())
            .unwrap_or_default();

        out.push(BedIntervalRecord {
            chrom: b.chrom,
            pos: b.pos,
            end_pos: b.end_pos,
            name,
            score: b.score,
            strand: b.strand,
            thick_start: b.cds_start,
            thick_end: b.cds_end,
            blocks,
            feature_type: Some(b.feature_type),
            gene_id: b.gene_id,
            transcript_id: b.transcript_id,
            biotype: b.biotype,
            merged_count: 1,
        });
    }

    // Emit any `gene` rows that had no child transcripts/exons in the input.
    for (g_idx, gm) in gene_records.into_iter().enumerate() {
        if covered_gene_indices.contains(&g_idx) {
            continue;
        }
        let rf = gm.raw_feature;
        let name = gm
            .gene_name
            .or_else(|| gm.gene_id.clone())
            .or_else(|| rf.id.as_deref().map(|s| strip_gff_id_prefix(s).to_string()))
            .unwrap_or_default();
        out.push(BedIntervalRecord {
            chrom: rf.chrom,
            pos: rf.pos,
            end_pos: rf.end_pos,
            name,
            score: rf.score,
            strand: rf.strand,
            thick_start: None,
            thick_end: None,
            blocks: Vec::new(),
            feature_type: Some(rf.feature_type),
            gene_id: gm.gene_id,
            transcript_id: None,
            biotype: gm.biotype,
            merged_count: 1,
        });
    }

    out.extend(standalone_records);
    out.sort_by(|a, b| {
        a.chrom
            .cmp(&b.chrom)
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| a.end_pos.cmp(&b.end_pos))
    });
    out
}

/// Parses a single BED, GFF3, or GTF line into a `BedIntervalRecord`.
pub fn parse_bed_line(line: &str) -> Option<BedIntervalRecord> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("track ")
        || trimmed.starts_with("track\t")
        || trimmed.starts_with("browser ")
        || trimmed.starts_with("browser\t")
    {
        return None;
    }
    let cols: Vec<&str> = trimmed.split('\t').collect();
    if cols.len() == 9 && is_gff_or_gtf_cols(&cols) {
        let feat = parse_gff_gtf_cols(&cols)?;
        if is_ignored_gff_landmark(&feat.feature_type) {
            return None;
        }
        return assemble_gff_gtf_records(vec![feat]).into_iter().next();
    }
    if cols.len() < 3 {
        // Fallback to whitespace splitting if spaces were used instead of tabs.
        let ws_cols: Vec<&str> = trimmed.split_whitespace().collect();
        if ws_cols.len() < 3 {
            return None;
        }
        return parse_bed_cols(&ws_cols);
    }
    parse_bed_cols(&cols)
}

fn parse_psl_cols(cols: &[&str]) -> Option<BedIntervalRecord> {
    let strand_col = cols[8];
    let query_strand = strand_col.chars().next()?;
    if query_strand != '+' && query_strand != '-' {
        return None;
    }
    let target_minus = strand_col.chars().nth(1) == Some('-');
    let display_strand = if (query_strand == '-') != target_minus { '-' } else { '+' };

    let name = cols[9].to_string();
    let chrom = cols[13].to_string();
    let t_size = cols[14].parse::<u64>().ok()?;
    let pos = cols[15].parse::<u64>().ok()?;
    let end_pos: u64 = cols[16].parse().ok()?;
    let block_count: usize = cols[17].parse().ok()?;
    if end_pos <= pos {
        return None;
    }

    let parse_list = |s: &str| -> Option<Vec<u64>> {
        s.trim_end_matches(',')
            .split(',')
            .map(|x| x.parse().ok())
            .collect()
    };
    let sizes = parse_list(cols[18])?;
    let starts = parse_list(cols[20])?;
    if sizes.len() != block_count || starts.len() != block_count {
        return None;
    }
    // Protein queries count blockSizes in amino acids.
    let last_span_if_protein = sizes.last()?.saturating_mul(3);
    let last_end_if_protein = starts.last()?.saturating_add(last_span_if_protein);
    let is_protein = if target_minus {
        t_size.checked_sub(last_end_if_protein) == Some(pos)
    } else {
        last_end_if_protein == end_pos
    };
    let scale = if is_protein { 3 } else { 1 };

    let mut blocks: Vec<[u64; 2]> = sizes
        .iter()
        .zip(starts.iter())
        .map(|(&size, &start)| {
            let span = size.saturating_mul(scale);
            let s = if target_minus {
                t_size.saturating_sub(start.saturating_add(span))
            } else {
                start
            };
            [s, s.saturating_add(span)]
        })
        .collect();
    blocks.sort_unstable();

    Some(BedIntervalRecord {
        chrom,
        pos,
        end_pos,
        name,
        score: Some(cols[0].to_string()),
        strand: Some(display_strand.to_string()),
        blocks,
        merged_count: 1,
        ..Default::default()
    })
}

fn parse_bed_cols(cols: &[&str]) -> Option<BedIntervalRecord> {
    if cols.len() == 21
        && let Some(record) = parse_psl_cols(cols)
    {
        return Some(record);
    }
    let chrom = cols[0].trim().to_string();
    let pos: u64 = cols[1].trim().parse().ok()?;
    let end_pos: u64 = cols[2].trim().parse().ok()?;
    if end_pos <= pos {
        return None;
    }
    let name = cols
        .get(3)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != ".")
        .unwrap_or("")
        .to_string();
    let score =
        cols.get(4).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").map(|s| s.to_string());
    let strand =
        cols.get(5).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != ".").map(|s| s.to_string());

    let mut thick_start = None;
    let mut thick_end = None;
    if cols.len() >= 8 {
        if let (Ok(ts), Ok(te)) = (cols[6].trim().parse::<u64>(), cols[7].trim().parse::<u64>()) {
            if te > ts && ts >= pos && te <= end_pos {
                thick_start = Some(ts);
                thick_end = Some(te);
            }
        }
    }

    let mut blocks = Vec::new();
    if cols.len() >= 12 {
        let sizes: Vec<u64> = cols[10]
            .trim()
            .trim_end_matches(',')
            .split(',')
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .collect();
        let starts: Vec<u64> = cols[11]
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

    Some(BedIntervalRecord {
        chrom,
        pos,
        end_pos,
        name,
        score,
        strand,
        thick_start,
        thick_end,
        blocks,
        feature_type: None,
        gene_id: None,
        transcript_id: None,
        biotype: None,
        merged_count: 1,
    })
}

/// Sorted per-contig interval table with prefix-maximum end positions for $O(\log N + K)$ overlap
/// queries on plain `.bed` or unindexed `.bed.gz` files.
#[derive(Debug, Clone, Default)]
pub struct ContigBedIntervals {
    pub contig_name: String,
    pub intervals: Vec<BedIntervalRecord>,
    pub prefix_max_end: Vec<u64>,
}

impl ContigBedIntervals {
    pub fn from_records(contig_name: String, intervals: Vec<BedIntervalRecord>) -> Self {
        Self::from_unsorted(contig_name, intervals)
    }

    fn from_unsorted(contig_name: String, mut intervals: Vec<BedIntervalRecord>) -> Self {
        intervals.shrink_to_fit();
        intervals.sort_by(|a, b| a.pos.cmp(&b.pos).then_with(|| a.end_pos.cmp(&b.end_pos)));
        let mut prefix_max_end = Vec::with_capacity(intervals.len());
        let mut cur_max = 0u64;
        for iv in &intervals {
            if iv.end_pos > cur_max {
                cur_max = iv.end_pos;
            }
            prefix_max_end.push(cur_max);
        }
        Self { contig_name, intervals, prefix_max_end }
    }

    /// Queries all intervals overlapping `[start, end)` in 0-based half-open coordinates.
    pub fn query(&self, start: u64, end: u64, max_intervals: usize) -> Vec<BedIntervalRecord> {
        if self.intervals.is_empty() || end <= start {
            return Vec::new();
        }
        // First index where `prefix_max_end[idx] > start`. All earlier intervals have `end_pos <=
        // start`.
        let first_idx = self.prefix_max_end.partition_point(|&max_end| max_end <= start);
        // First index where `interval.pos >= end`. No interval at or after `upper_idx` can overlap.
        let upper_idx = self.intervals.partition_point(|iv| iv.pos < end);

        let mut out = Vec::new();
        if first_idx >= upper_idx {
            return out;
        }
        for iv in &self.intervals[first_idx..upper_idx] {
            if iv.end_pos > start && iv.pos < end {
                let mut cloned = iv.clone();
                if cloned.chrom.is_empty() {
                    cloned.chrom = self.contig_name.clone();
                }
                out.push(cloned);
                if out.len() >= max_intervals {
                    break;
                }
            }
        }
        out
    }

    /// Aggregates overlapping BED intervals across `num_bins` over 0-based `[start, end)`,
    /// computing exact per-bin interval counts and union base-pair coverage (`covered_bp`).
    pub fn query_bins(&self, start: u64, end: u64, num_bins: usize) -> Vec<BedIntervalBin> {
        let num_bins = num_bins.max(1);
        let span = end.saturating_sub(start).max(1);
        let mut bins = Vec::with_capacity(num_bins);
        let mut last_cov_end = Vec::with_capacity(num_bins);
        for i in 0..num_bins {
            let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
            let b_end = (start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64)
                .max(b_start + 1);
            bins.push(BedIntervalBin {
                start: b_start,
                end: b_end,
                count: 0,
                covered_bp: 0,
                is_approx: false,
            });
            last_cov_end.push(b_start);
        }
        if self.intervals.is_empty() || end <= start {
            return bins;
        }
        let first_idx = self.prefix_max_end.partition_point(|&max_end| max_end <= start);
        let upper_idx = self.intervals.partition_point(|iv| iv.pos < end);
        if first_idx >= upper_idx {
            return bins;
        }
        for iv in &self.intervals[first_idx..upper_idx] {
            if iv.end_pos <= start || iv.pos >= end {
                continue;
            }
            let c_start = iv.pos.max(start);
            let c_end = iv.end_pos.min(end);
            let b0 = (((c_start - start) as u128 * num_bins as u128) / span as u128)
                .min((num_bins - 1) as u128) as usize;
            let b1 = (((c_end.saturating_sub(1) - start) as u128 * num_bins as u128) / span as u128)
                .min((num_bins - 1) as u128) as usize;
            let loop_start = b0.saturating_sub(1);
            let loop_end = (b1 + 1).min(num_bins - 1);
            for b_idx in loop_start..=loop_end {
                let b = &mut bins[b_idx];
                if iv.end_pos > b.start && iv.pos < b.end {
                    b.count += 1;
                    let ov_start = iv.pos.max(b.start);
                    let ov_end = iv.end_pos.min(b.end);
                    let eff_start = ov_start.max(last_cov_end[b_idx]);
                    if ov_end > eff_start {
                        b.covered_bp += ov_end - eff_start;
                        last_cov_end[b_idx] = ov_end;
                    }
                }
            }
        }
        bins
    }
}

/// In-memory indexed BED dataset keyed by contig name, with a searchable feature name table.
#[derive(Debug, Clone, Default)]
pub struct BedInMemoryIndex {
    pub by_contig: HashMap<String, ContigBedIntervals>,
    pub features: Vec<BedFeatureEntry>,
}

impl BedInMemoryIndex {
    /// Parses a BED, GFF3, or GTF byte stream into a sorted, binary-searchable `BedInMemoryIndex`
    /// along with a merged feature name search table.
    pub fn from_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut buf = BufReader::with_capacity(64 * 1024, reader);
        let mut raw_map: HashMap<String, Vec<BedIntervalRecord>> = HashMap::new();
        let mut gff_features: Vec<RawGffFeature> = Vec::new();
        let mut line = String::with_capacity(256);
        loop {
            line.clear();
            let n = buf.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.starts_with("track ")
                || trimmed.starts_with("track\t")
                || trimmed.starts_with("browser ")
                || trimmed.starts_with("browser\t")
            {
                continue;
            }
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() == 9 && is_gff_or_gtf_cols(&cols) {
                if let Some(feat) = parse_gff_gtf_cols(&cols) {
                    gff_features.push(feat);
                }
                continue;
            }
            let rec_opt = if cols.len() < 3 {
                let ws_cols: Vec<&str> = trimmed.split_whitespace().collect();
                if ws_cols.len() >= 3 {
                    parse_bed_cols(&ws_cols)
                } else {
                    None
                }
            } else {
                parse_bed_cols(&cols)
            };
            if let Some(mut rec) = rec_opt {
                let chrom_key = std::mem::take(&mut rec.chrom);
                if let Some(vec) = raw_map.get_mut(&chrom_key) {
                    vec.push(rec);
                } else {
                    raw_map.insert(chrom_key, vec![rec]);
                }
            }
        }
        if !gff_features.is_empty() {
            for mut rec in assemble_gff_gtf_records(gff_features) {
                let chrom_key = std::mem::take(&mut rec.chrom);
                if let Some(vec) = raw_map.get_mut(&chrom_key) {
                    vec.push(rec);
                } else {
                    raw_map.insert(chrom_key, vec![rec]);
                }
            }
        }
        let by_contig: HashMap<String, ContigBedIntervals> = raw_map
            .into_iter()
            .map(|(k, v)| {
                let table = ContigBedIntervals::from_unsorted(k.clone(), v);
                (k, table)
            })
            .collect();

        // Build searchable feature entries by grouping named intervals (and GFF3/GTF gene_id /
        // transcript_id aliases) per contig.
        let features = Self::build_features_from_contig_tables(&by_contig);

        Ok(Self { by_contig, features })
    }

    /// Builds a lightweight feature-search-only `BedInMemoryIndex` (`by_contig` left empty to save
    /// memory) from grouped `BedIntervalRecord` lists (such as decoded BigBed gene blocks).
    pub fn from_records_for_search_only(raw_map: HashMap<String, Vec<BedIntervalRecord>>) -> Self {
        let mut sorted_map: HashMap<String, ContigBedIntervals> = raw_map
            .into_iter()
            .map(|(k, mut recs)| {
                recs.sort_by(|a, b| a.pos.cmp(&b.pos).then_with(|| a.end_pos.cmp(&b.end_pos)));
                (
                    k.clone(),
                    ContigBedIntervals {
                        contig_name: k,
                        intervals: recs,
                        prefix_max_end: Vec::new(),
                    },
                )
            })
            .collect();
        let features = Self::build_features_from_contig_tables(&sorted_map);
        sorted_map.clear();
        Self { by_contig: HashMap::new(), features }
    }

    fn build_features_from_contig_tables(
        by_contig: &HashMap<String, ContigBedIntervals>,
    ) -> Vec<BedFeatureEntry> {
        let mut features = Vec::new();
        let mut contig_names: Vec<&String> = by_contig.keys().collect();
        contig_names
            .sort_by(|a, b| is_primary_contig(b).cmp(&is_primary_contig(a)).then_with(|| a.cmp(b)));

        for chrom in contig_names {
            let Some(table) = by_contig.get(chrom) else {
                continue;
            };
            let mut clusters_by_name: HashMap<String, Vec<BedFeatureEntry>> = HashMap::new();
            for iv in &table.intervals {
                let mut search_keys: Vec<&str> = Vec::with_capacity(3);
                if !iv.name.is_empty() && !is_pure_numeric_bed_name(&iv.name) {
                    search_keys.push(&iv.name);
                }
                if let Some(ref gid) = iv.gene_id {
                    if !gid.is_empty() && !search_keys.contains(&gid.as_str()) {
                        search_keys.push(gid);
                    }
                }
                if let Some(ref tid) = iv.transcript_id {
                    if !tid.is_empty() && !search_keys.contains(&tid.as_str()) {
                        search_keys.push(tid);
                    }
                }
                for key in search_keys {
                    let list = clusters_by_name.entry(key.to_string()).or_default();
                    if let Some(last) = list.last_mut() {
                        if iv.pos.saturating_sub(last.pos) <= MAX_FEATURE_CLUSTER_SPAN_BP {
                            if iv.end_pos > last.end_pos {
                                last.end_pos = iv.end_pos;
                            }
                            last.interval_count = last.interval_count.max(iv.blocks.len().max(1));
                            if last.strand.is_none() && iv.strand.is_some() {
                                last.strand = iv.strand.clone();
                            }
                            continue;
                        }
                    }
                    if list.len() < MAX_CLUSTERS_PER_NAME_CHROM {
                        list.push(BedFeatureEntry {
                            name: key.to_string(),
                            name_lower: key.to_ascii_lowercase(),
                            chrom: chrom.clone(),
                            pos: iv.pos,
                            end_pos: iv.end_pos,
                            interval_count: iv.blocks.len().max(1),
                            strand: iv.strand.clone(),
                        });
                    }
                }
            }
            for (_name, entries) in clusters_by_name {
                features.extend(entries);
            }
        }

        features.sort_by(|a, b| {
            is_primary_contig(&b.chrom)
                .cmp(&is_primary_contig(&a.chrom))
                .then_with(|| a.name_lower.len().cmp(&b.name_lower.len()))
                .then_with(|| a.name_lower.cmp(&b.name_lower))
                .then_with(|| a.chrom.cmp(&b.chrom))
                .then_with(|| a.pos.cmp(&b.pos))
        });
        features
    }

    /// Searches named BED features by case-insensitive exact, prefix, or substring match,
    /// prioritizing features on `active_contig` (if provided) within each match tier.
    pub fn search_features(
        &self,
        query: &str,
        active_contig: &str,
        limit: usize,
    ) -> Vec<BedFeatureEntry> {
        let q = query.trim().to_ascii_lowercase();
        let cap = limit.clamp(1, 100);
        let pref_contig = active_contig.trim();
        let pref_alt = if let Some(stripped) = pref_contig.strip_prefix("chr") {
            stripped.to_string()
        } else if !pref_contig.is_empty() {
            format!("chr{pref_contig}")
        } else {
            String::new()
        };
        let pref_canon = if !pref_contig.is_empty() {
            crate::bigwig::canonical_chrom_key(pref_contig)
        } else {
            String::new()
        };
        let is_active_chrom = |chrom: &str| -> bool {
            !pref_contig.is_empty()
                && (chrom == pref_contig
                    || chrom == pref_alt
                    || crate::bigwig::canonical_chrom_key(chrom) == pref_canon)
        };

        if q.is_empty() {
            let mut out: Vec<&BedFeatureEntry> = self.features.iter().collect();
            out.sort_by(|a, b| {
                is_active_chrom(&b.chrom)
                    .cmp(&is_active_chrom(&a.chrom))
                    .then_with(|| is_primary_contig(&b.chrom).cmp(&is_primary_contig(&a.chrom)))
                    .then_with(|| a.name_lower.len().cmp(&b.name_lower.len()))
                    .then_with(|| a.name_lower.cmp(&b.name_lower))
            });
            return out.into_iter().take(cap).cloned().collect();
        }

        let mut scored: Vec<(u8, bool, usize, &BedFeatureEntry)> = Vec::new();
        for (idx, entry) in self.features.iter().enumerate() {
            let tier = if entry.name_lower == q {
                0u8
            } else if entry.name_lower.starts_with(&q) {
                1u8
            } else if entry.name_lower.contains(&q) {
                2u8
            } else {
                continue;
            };
            scored.push((tier, is_active_chrom(&entry.chrom), idx, entry));
        }

        scored.sort_by(|(t_a, c_a, i_a, a), (t_b, c_b, i_b, b)| {
            t_a.cmp(t_b)
                .then_with(|| c_b.cmp(c_a))
                .then_with(|| is_primary_contig(&b.chrom).cmp(&is_primary_contig(&a.chrom)))
                .then_with(|| a.name_lower.len().cmp(&b.name_lower.len()))
                .then_with(|| i_a.cmp(i_b))
        });

        scored.into_iter().take(cap).map(|(_, _, _, e)| e.clone()).collect()
    }

    /// Loads a `.bed` or `.bed.gz` file from cloud storage or local disk into memory.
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

    /// Queries intervals overlapping `[start, end)` on `contig` (matching `chr20` <-> `20` and
    /// RefSeq chromosome accessions).
    pub fn query_region(
        &self,
        contig: &str,
        start: u64,
        end: u64,
        max_intervals: usize,
    ) -> Vec<BedIntervalRecord> {
        let q = contig.trim();
        if let Some(table) = self.by_contig.get(q) {
            return table.query(start, end, max_intervals);
        }
        let alt = if let Some(stripped) = q.strip_prefix("chr") {
            stripped.to_string()
        } else {
            format!("chr{q}")
        };
        if let Some(table) = self.by_contig.get(&alt) {
            return table.query(start, end, max_intervals);
        }
        let target_key = crate::bigwig::canonical_chrom_key(q);
        for (name, table) in &self.by_contig {
            if crate::bigwig::canonical_chrom_key(name) == target_key {
                return table.query(start, end, max_intervals);
            }
        }
        Vec::new()
    }

    /// Aggregates overlapping BED intervals into `num_bins` across 0-based `[start, end)` on
    /// `contig` (matching `chr20` <-> `20` and RefSeq chromosome accessions).
    pub fn query_bins(
        &self,
        contig: &str,
        start: u64,
        end: u64,
        num_bins: usize,
    ) -> Vec<BedIntervalBin> {
        if let Some(table) = self.find_contig_table(contig) {
            return table.query_bins(start, end, num_bins);
        }
        ContigBedIntervals::default().query_bins(start, end, num_bins)
    }

    fn find_contig_table(&self, contig: &str) -> Option<&ContigBedIntervals> {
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

    /// Returns observed `(chrom, max_end_bp)` pairs across all in-memory BED contigs so
    /// Genome-Wide View can infer chromosome bounds when no FASTA or BAM is loaded.
    pub fn observed_chrom_max_ends(&self) -> Vec<(String, u64)> {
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

    /// Queries an in-memory BED track across all primary chromosomes in `chroms` for Genome-Wide
    /// View, returning exact shifted intervals when total count `<= max_compact_intervals` plus
    /// proportional `BedIntervalBin`s shifted onto `[0, total_genome_bp)`.
    pub fn query_whole_genome(
        &self,
        chroms: &[crate::GenomeChromSpan],
        max_compact_intervals: usize,
        target_bins: usize,
    ) -> (Vec<BedIntervalRecord>, Vec<BedIntervalBin>) {
        if chroms.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let total_count: usize = chroms
            .iter()
            .map(|c| self.find_contig_table(&c.name).map_or(0, |t| t.intervals.len()))
            .sum();
        let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);

        let build_bins = || -> Vec<BedIntervalBin> {
            let mut all_bins = Vec::with_capacity(alloc.iter().sum());
            for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
                let local_bins = if let Some(table) = self.find_contig_table(&chrom.name) {
                    table.query_bins(0, chrom.length, n_bins)
                } else {
                    ContigBedIntervals::default().query_bins(0, chrom.length, n_bins)
                };
                for mut b in local_bins {
                    b.start = chrom.offset.saturating_add(b.start);
                    b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                    all_bins.push(b);
                }
            }
            all_bins
        };

        if total_count <= max_compact_intervals {
            let mut shifted = Vec::with_capacity(total_count);
            for chrom in chroms {
                if let Some(table) = self.find_contig_table(&chrom.name) {
                    for iv in &table.intervals {
                        if iv.end_pos > 0 && iv.pos < chrom.length {
                            shifted.push(shift_bed_interval_to_genome(iv.clone(), chrom));
                        }
                    }
                }
            }
            let bins = if shifted.len() > 12 { build_bins() } else { Vec::new() };
            (shifted, bins)
        } else {
            (Vec::new(), build_bins())
        }
    }
}

/// Shifts a chromosome-local `BedIntervalRecord` onto `[chrom.offset, chrom.offset + chrom.length)`
/// while preserving `iv.chrom = chrom.name` so tooltips, Inspector cards, and double-click zoom
/// retain exact local chromosome coordinates.
pub fn shift_bed_interval_to_genome(
    mut iv: BedIntervalRecord,
    chrom: &crate::GenomeChromSpan,
) -> BedIntervalRecord {
    let max_bp = chrom.length.max(1);
    let s0 = iv.pos.min(max_bp.saturating_sub(1));
    let e0 = iv.end_pos.min(max_bp).max(s0 + 1);
    iv.chrom = chrom.name.clone();
    iv.pos = chrom.offset.saturating_add(s0);
    iv.end_pos = chrom.offset.saturating_add(e0);
    if let (Some(ts), Some(te)) = (iv.thick_start, iv.thick_end) {
        let ts_c = ts.clamp(s0, e0);
        let te_c = te.clamp(ts_c, e0);
        if te_c > ts_c {
            iv.thick_start = Some(chrom.offset.saturating_add(ts_c));
            iv.thick_end = Some(chrom.offset.saturating_add(te_c));
        } else {
            iv.thick_start = None;
            iv.thick_end = None;
        }
    }
    if !iv.blocks.is_empty() {
        let mut shifted_blocks = Vec::with_capacity(iv.blocks.len());
        for blk in iv.blocks {
            let bs = blk[0].clamp(s0, e0);
            let be = blk[1].clamp(bs, e0);
            if be > bs {
                shifted_blocks
                    .push([chrom.offset.saturating_add(bs), chrom.offset.saturating_add(be)]);
            }
        }
        iv.blocks = shifted_blocks;
    }
    iv
}

/// Queries a Tabix/CSI-indexed BED/GFF/GTF file across all primary chromosomes in `chroms` for
/// Genome-Wide View (`contig == "all"`), returning exact shifted intervals on compact files and
/// zero-I/O Tabix virtual-offset density bins on larger files.
pub fn query_tabix_bed_whole_genome(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    chroms: &[crate::GenomeChromSpan],
    max_compact_intervals: usize,
    target_bins: usize,
) -> io::Result<(Vec<BedIntervalRecord>, Vec<BedIntervalBin>)> {
    if chroms.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let alloc = crate::allocate_proportional_chrom_bins(chroms, target_bins, 2);

    if tbi.vcf_file_size > 0 && tbi.vcf_file_size <= 256 * 1024 && max_compact_intervals > 0 {
        let mut per_chrom_ivs: Vec<Vec<BedIntervalRecord>> = Vec::with_capacity(chroms.len());
        let mut total_ivs = 0usize;
        let mut fits_compact = true;
        for chrom in chroms {
            let rem = max_compact_intervals.saturating_add(1).saturating_sub(total_ivs);
            match query_tabix_bed_region_if_compact(
                reader,
                tbi,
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
                    let table = ContigBedIntervals::from_records(chrom.name.clone(), ivs.clone());
                    for mut b in table.query_bins(0, chrom.length, n_bins) {
                        b.start = chrom.offset.saturating_add(b.start);
                        b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                        all_bins.push(b);
                    }
                }
                for iv in ivs {
                    all_shifted.push(shift_bed_interval_to_genome(iv, chrom));
                }
            }
            return Ok((all_shifted, all_bins));
        }
    }

    let mut all_bins = Vec::with_capacity(alloc.iter().sum());
    for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
        let est = tbi.estimate_region_bins(&chrom.name, chrom.length, 0, chrom.length, n_bins);
        for b in est {
            let b_s = chrom.offset.saturating_add(b.start);
            let b_e = chrom.offset.saturating_add(b.end).max(b_s + 1);
            all_bins.push(BedIntervalBin {
                start: b_s,
                end: b_e,
                count: b.count,
                covered_bp: 0,
                is_approx: true,
            });
        }
    }
    Ok((Vec::new(), all_bins))
}

/// Calibrates `tbi.vcf_file_size` and `tbi.calibrated_bytes_per_variant` using up to 64 initial
/// BED lines in the first BGZF block of a Tabix-indexed `.bed.gz` file.
pub fn calibrate_tabix_bed_index(reader: &mut BgzfReader, tbi: &mut TbiIndex, bed_file_size: u64) {
    tbi.vcf_file_size = bed_file_size;
    tbi.calibrated_bytes_per_variant = 14.0;
    let _ = reader.seek_virtual(0);
    let mut line_bytes = Vec::with_capacity(256);

    // Skip optional header/comment lines (`#`, `track`, `browser`).
    let mut start_vo = reader.virtual_offset();
    let mut interval_count = 0u64;
    let mut total_uncompressed_bytes = 0u64;

    for _ in 0..80 {
        let line_vo = reader.virtual_offset();
        line_bytes.clear();
        let Ok(n) = reader.read_line_bytes(&mut line_bytes) else {
            break;
        };
        if n == 0 && line_bytes.is_empty() {
            break;
        }
        if parse_bed_pos_and_end(&line_bytes).is_some() {
            if interval_count == 0 {
                start_vo = line_vo;
            }
            interval_count += 1;
            total_uncompressed_bytes += line_bytes.len() as u64;
            if interval_count >= 64 {
                break;
            }
        }
        if (reader.virtual_offset() >> 16) > (start_vo >> 16) + 32_768 {
            break;
        }
    }
    let end_vo = reader.virtual_offset();
    if interval_count >= 8 {
        let b0 = (start_vo >> 16) as f64 + ((start_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
        let b1 = (end_vo >> 16) as f64 + ((end_vo & 0xFFFF) as f64 / 65536.0) * 18_000.0;
        let compressed_delta = (b1 - b0).max(0.0);
        if compressed_delta >= 48.0 {
            tbi.calibrated_bytes_per_variant =
                (compressed_delta / interval_count as f64).clamp(6.0, 300.0);
        } else {
            let avg_uncompressed = total_uncompressed_bytes as f64 / interval_count as f64;
            tbi.calibrated_bytes_per_variant = (avg_uncompressed / 3.8).clamp(6.0, 300.0);
        }
    }
}

/// Fast zero-allocation parser for `(pos_0, end_0)` from a raw BED, GFF3, or GTF line.
fn parse_bed_pos_and_end(line: &[u8]) -> Option<(u64, u64)> {
    let mut s = line;
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    if s.is_empty()
        || s[0] == b'#'
        || s.starts_with(b"track ")
        || s.starts_with(b"track\t")
        || s.starts_with(b"browser ")
        || s.starts_with(b"browser\t")
    {
        return None;
    }

    let parse_u64 = |bytes: &[u8]| -> Option<u64> {
        let mut val = 0u64;
        let mut saw_digit = false;
        for &b in bytes {
            if b.is_ascii_digit() {
                saw_digit = true;
                val = val.saturating_mul(10).saturating_add((b - b'0') as u64);
            } else if !b.is_ascii_whitespace() {
                return None;
            }
        }
        saw_digit.then_some(val)
    };

    let mut tab_it = s.split(|&b| b == b'\t');
    let _chrom = tab_it.next()?;
    if let (Some(col1), Some(col2)) = (tab_it.next(), tab_it.next()) {
        if let (Some(pos), Some(end_pos)) = (parse_u64(col1), parse_u64(col2)) {
            if end_pos > pos {
                return Some((pos, end_pos));
            }
            return None;
        }
        // Check for 9-column GFF3/GTF (`seqid\tsource\ttype\tstart_1\tend_1\t...`).
        // Skip whole-chromosome landmark rows and redundant sub-exon (`CDS`/`UTR`/`codon`) rows.
        let ft = std::str::from_utf8(col2).unwrap_or("").trim();
        if is_ignored_gff_landmark(ft)
            || is_gff_cds_type(ft)
            || matches!(
                ft,
                "UTR"
                    | "five_prime_UTR"
                    | "three_prime_UTR"
                    | "5UTR"
                    | "3UTR"
                    | "five_prime_utr"
                    | "three_prime_utr"
            )
        {
            return None;
        }
        if let (Some(col3), Some(col4)) = (tab_it.next(), tab_it.next()) {
            let start_1 = parse_u64(col3)?;
            let end_1 = parse_u64(col4)?;
            if start_1 >= 1 && end_1 >= start_1 {
                return Some((start_1 - 1, end_1));
            }
        }
        return None;
    }

    let mut ws_it = s.split(|b| b.is_ascii_whitespace()).filter(|tok| !tok.is_empty());
    let _chrom_ws = ws_it.next()?;
    let pos = parse_u64(ws_it.next()?)?;
    let end_pos = parse_u64(ws_it.next()?)?;
    (end_pos > pos).then_some((pos, end_pos))
}

/// Computes binned BED interval counts and union base-pair coverage across `num_bins` over
/// 0-based `[start, end)`.
///
/// If the Tabix chunks covering `[start, end)` span at most 256 KiB of compressed BGZF data
/// (and at most 12 coalesced chunks), scans the BED records directly for exact interval counts
/// and union base coverage (`covered_bp`); otherwise falls back to zero-I/O `.tbi`
/// virtual-offset estimation.
pub fn query_tabix_bed_bins_or_estimate(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    contig_length: u64,
    start: u64,
    end: u64,
    num_bins: usize,
) -> io::Result<Vec<BedIntervalBin>> {
    let num_bins = num_bins.max(1);
    let span = end.saturating_sub(start).max(1);
    let mut bins = Vec::with_capacity(num_bins);
    let mut last_cov_end = Vec::with_capacity(num_bins);
    for i in 0..num_bins {
        let b_start = start + ((i as u128 * span as u128) / num_bins as u128) as u64;
        let b_end =
            (start + (((i + 1) as u128 * span as u128) / num_bins as u128) as u64).max(b_start + 1);
        bins.push(BedIntervalBin {
            start: b_start,
            end: b_end,
            count: 0,
            covered_bp: 0,
            is_approx: false,
        });
        last_cov_end.push(b_start);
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

    let to_approx_bed_bins = |est: Vec<crate::vcf::VcfCallBin>| -> Vec<BedIntervalBin> {
        est.into_iter()
            .map(|b| BedIntervalBin {
                start: b.start,
                end: b.end,
                count: b.count,
                covered_bp: 0,
                is_approx: true,
            })
            .collect()
    };

    if chunks.len() > 12 || total_compressed_span > 256 * 1024 {
        return Ok(to_approx_bed_bins(tbi.estimate_region_bins(
            contig,
            contig_length,
            start,
            end,
            num_bins,
        )));
    }

    let mut scanned_records = 0usize;
    let mut last_pos_end: Option<(u64, u64)> = None;
    'chunk_loop: for chunk in chunks {
        reader.seek_virtual(chunk.cnk_beg)?;
        let mut line_bytes = Vec::with_capacity(256);
        while reader.virtual_offset() < chunk.cnk_end {
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            if let Some((pos, end_pos)) = parse_bed_pos_and_end(&line_bytes) {
                if pos >= end {
                    break 'chunk_loop;
                }
                if end_pos > start && pos < end {
                    let key = (pos, end_pos);
                    if last_pos_end != Some(key) {
                        last_pos_end = Some(key);
                        let c_start = pos.max(start);
                        let c_end = end_pos.min(end);
                        let b0 = (((c_start - start) as u128 * num_bins as u128) / span as u128)
                            .min((num_bins - 1) as u128) as usize;
                        let b1 = (((c_end.saturating_sub(1) - start) as u128 * num_bins as u128)
                            / span as u128)
                            .min((num_bins - 1) as u128) as usize;
                        let loop_start = b0.saturating_sub(1);
                        let loop_end = (b1 + 1).min(num_bins - 1);
                        for b_idx in loop_start..=loop_end {
                            let b = &mut bins[b_idx];
                            if end_pos > b.start && pos < b.end {
                                b.count += 1;
                                let ov_start = pos.max(b.start);
                                let ov_end = end_pos.min(b.end);
                                let eff_start = ov_start.max(last_cov_end[b_idx]);
                                if ov_end > eff_start {
                                    b.covered_bp += ov_end - eff_start;
                                    last_cov_end[b_idx] = ov_end;
                                }
                            }
                        }
                    }
                    scanned_records += 1;
                    if scanned_records >= 50_000 {
                        return Ok(to_approx_bed_bins(tbi.estimate_region_bins(
                            contig,
                            contig_length,
                            start,
                            end,
                            num_bins,
                        )));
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

/// Queries a Tabix/CSI-indexed BED/GFF/GTF file over `contig:start-end` (`[start, end)`) only when
/// overlapping compressed BGZF chunks span at most `max_compressed_bytes` and the decoded record
/// count does not exceed `max_intervals` (returning `Ok(None)` when too dense so callers can fall
/// back to whole-window density bins instead of rendering a truncated slice).
pub fn query_tabix_bed_region_if_compact(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_intervals: usize,
    max_compressed_bytes: u64,
) -> io::Result<Option<Vec<BedIntervalRecord>>> {
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(Some(Vec::new()));
    };
    if start >= end {
        return Ok(Some(Vec::new()));
    }
    if max_intervals == 0 {
        return Ok(None);
    }
    let primary_chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    if primary_chunks.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let total_compressed_span: u64 = primary_chunks
        .iter()
        .map(|c| (c.cnk_end >> 16).saturating_sub(c.cnk_beg >> 16) + 16_384)
        .sum();
    if primary_chunks.len() > 32 || total_compressed_span > max_compressed_bytes {
        return Ok(None);
    }
    let ivs =
        query_tabix_bed_region(reader, tbi, contig, start, end, max_intervals.saturating_add(1))?;
    if ivs.len() > max_intervals {
        Ok(None)
    } else {
        Ok(Some(ivs))
    }
}

/// Queries a Tabix/CSI-indexed `.bed.gz`, `.gff.gz`, `.gff3.gz`, or `.gtf.gz` file using its
/// `.tbi`/`.csi` index for intervals or assembled transcript models overlapping 0-based
/// `[start, end)`.
pub fn query_tabix_bed_region(
    reader: &mut BgzfReader,
    tbi: &TbiIndex,
    contig: &str,
    start: u64,
    end: u64,
    max_intervals: usize,
) -> io::Result<Vec<BedIntervalRecord>> {
    let Some(ref_id) = tbi.find_contig_id(contig) else {
        return Ok(Vec::new());
    };
    let requested_chrom = contig.trim().to_string();
    // For GTF / GFF3 files where transcripts may be represented solely by child `exon` and `CDS`
    // rows without a parent `transcript` span row, include a +/- 64 kb flanking window when
    // querying Tabix chunks so sibling exons upstream of `start` and downstream of `end` are
    // assembled into complete multi-exon transcript models with continuous introns across the
    // viewport boundaries.
    const GFF_FLANK_BP: u64 = 65_536;
    let gff_start = start.saturating_sub(GFF_FLANK_BP);
    let gff_end = end.saturating_add(GFF_FLANK_BP);

    let primary_chunks = tbi.bai_like.query_chunks(ref_id, start, end);
    let primary_min_beg = primary_chunks.first().map(|c| c.cnk_beg);
    let primary_max_end = primary_chunks.last().map(|c| c.cnk_end);
    let chunks_to_scan = tbi.bai_like.query_chunks(ref_id, gff_start, gff_end);

    let mut intervals = Vec::new();
    let mut gff_features = Vec::new();
    let mut saw_bed_only = false;

    'chunk_loop: for chunk in chunks_to_scan {
        // If we already know this file is plain BED (not 9-column GFF/GTF), restrict scanning to
        // the `[primary_min_beg, primary_max_end)` virtual offset bounds of `[start, end)`.
        if saw_bed_only {
            let (Some(p_beg), Some(p_end)) = (primary_min_beg, primary_max_end) else {
                break 'chunk_loop;
            };
            if chunk.cnk_end <= p_beg {
                continue;
            }
            if chunk.cnk_beg >= p_end {
                break 'chunk_loop;
            }
        }
        let seek_beg = if saw_bed_only {
            chunk.cnk_beg.max(primary_min_beg.unwrap_or(chunk.cnk_beg))
        } else {
            chunk.cnk_beg
        };
        reader.seek_virtual(seek_beg)?;
        let mut line_bytes = Vec::with_capacity(256);
        loop {
            let effective_cnk_end = if saw_bed_only {
                chunk.cnk_end.min(primary_max_end.unwrap_or(0))
            } else {
                chunk.cnk_end
            };
            if reader.virtual_offset() >= effective_cnk_end {
                break;
            }
            line_bytes.clear();
            let n = reader.read_line_bytes(&mut line_bytes)?;
            if n == 0 && line_bytes.is_empty() {
                break;
            }
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.starts_with("track ")
                || trimmed.starts_with("track\t")
                || trimmed.starts_with("browser ")
                || trimmed.starts_with("browser\t")
            {
                if n == 0 {
                    break;
                }
                continue;
            }
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() == 9 && is_gff_or_gtf_cols(&cols) {
                if let Some(mut feat) = parse_gff_gtf_cols(&cols) {
                    feat.chrom = requested_chrom.clone();
                    if feat.pos >= gff_end {
                        break 'chunk_loop;
                    }
                    if feat.end_pos > gff_start && feat.pos < gff_end {
                        gff_features.push(feat);
                        if gff_features.len() >= max_intervals.saturating_mul(24).max(6000) {
                            break 'chunk_loop;
                        }
                    }
                }
            } else {
                let first_bed_detection = !saw_bed_only && gff_features.is_empty();
                if first_bed_detection {
                    saw_bed_only = true;
                }
                let rec_opt = if cols.len() < 3 {
                    let ws_cols: Vec<&str> = trimmed.split_whitespace().collect();
                    if ws_cols.len() >= 3 {
                        parse_bed_cols(&ws_cols)
                    } else {
                        None
                    }
                } else {
                    parse_bed_cols(&cols)
                };
                if let Some(mut rec) = rec_opt {
                    rec.chrom = requested_chrom.clone();
                    if rec.pos >= end {
                        break 'chunk_loop;
                    }
                    if rec.end_pos > start && rec.pos < end {
                        intervals.push(rec);
                        if intervals.len() >= max_intervals {
                            break 'chunk_loop;
                        }
                    }
                }
                if first_bed_detection {
                    let Some(p_beg) = primary_min_beg else {
                        break 'chunk_loop;
                    };
                    if reader.virtual_offset() < p_beg {
                        reader.seek_virtual(p_beg)?;
                        continue;
                    }
                }
            }
            if n == 0 {
                break;
            }
        }
    }

    if !gff_features.is_empty() {
        for mut rec in assemble_gff_gtf_records(gff_features) {
            rec.chrom = requested_chrom.clone();
            if rec.end_pos > start && rec.pos < end {
                intervals.push(rec);
                if intervals.len() >= max_intervals {
                    break;
                }
            }
        }
    }

    intervals.dedup_by(|a, b| {
        a.pos == b.pos
            && a.end_pos == b.end_pos
            && a.name == b.name
            && a.transcript_id == b.transcript_id
    });
    Ok(intervals)
}

fn normalized_strand_dir(s: &Option<String>) -> Option<&str> {
    match s.as_deref().map(str::trim) {
        Some("+") => Some("+"),
        Some("-") => Some("-"),
        _ => None,
    }
}

fn is_pure_numeric_bed_name(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.parse::<f64>().is_ok()
}

/// Collapses BED / GFF3 / GTF intervals that share the same non-empty `name`, chromosome, and
/// compatible strand within the same gene/locus into a single merged `BedIntervalRecord` with
/// unioned exon `blocks`, `[thick_start, thick_end)` CDS bounds, and `merged_count` (representing
/// the number of collapsed isoforms / overlapping records).
///
/// To ensure repetitive element tracks (e.g. `AluY` in RepeatMasker) are never joined across
/// unrelated genomic loci, two same-name intervals are merged only when:
/// 1. They overlap or touch (`b.pos <= cluster.end_pos`), OR
/// 2. They share the same non-empty `gene_id` within `MAX_FEATURE_CLUSTER_SPAN_BP`, OR
/// 3. Both originate from blockless intervals (e.g. multi-exon BED4/BED6 rows in
///    `refgene_exons.bed.gz`) within `<= 250_000 bp` and no differently-named interval lies
///    strictly between `cluster.end_pos` and `b.pos`.
pub fn collapse_bed_intervals_by_name(intervals: &[BedIntervalRecord]) -> Vec<BedIntervalRecord> {
    if intervals.len() <= 1 {
        return intervals.to_vec();
    }

    let mut sorted: Vec<BedIntervalRecord> = intervals.to_vec();
    sorted.sort_by(|a, b| {
        a.chrom
            .cmp(&b.chrom)
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| a.end_pos.cmp(&b.end_pos))
    });

    struct ClusterState {
        rec: BedIntervalRecord,
        all_originally_blockless: bool,
        blockless_chain_ends: Vec<u64>,
    }

    let mut out: Vec<BedIntervalRecord> = Vec::with_capacity(sorted.len());
    let mut clusters_by_name: HashMap<(String, String), Vec<ClusterState>> = HashMap::new();

    for (idx, iv) in sorted.iter().enumerate() {
        let name_trimmed = iv.name.trim();
        if name_trimmed.is_empty() || name_trimmed == "." || is_pure_numeric_bed_name(name_trimmed)
        {
            let mut single = iv.clone();
            single.merged_count = single.merged_count.max(1);
            out.push(single);
            continue;
        }

        let key = (iv.chrom.clone(), name_trimmed.to_string());
        let iv_strand = normalized_strand_dir(&iv.strand);
        let iv_was_blockless = iv.blocks.is_empty();
        let clusters = clusters_by_name.entry(key).or_default();

        let mut matched_cluster_idx: Option<usize> = None;
        for (c_idx, c) in clusters.iter().enumerate().rev() {
            let c_strand = normalized_strand_dir(&c.rec.strand);
            let strand_ok = c_strand == iv_strand || c_strand.is_none() || iv_strand.is_none();
            if !strand_ok {
                continue;
            }
            let overlaps = iv.pos <= c.rec.end_pos;
            let same_gene_id = match (
                c.rec.gene_id.as_deref().map(str::trim),
                iv.gene_id.as_deref().map(str::trim),
            ) {
                (Some(g1), Some(g2)) if !g1.is_empty() && g1 != "." && g1 == g2 => {
                    iv.pos.saturating_sub(c.rec.end_pos) <= MAX_FEATURE_CLUSTER_SPAN_BP
                }
                _ => false,
            };
            let adjacent_blockless_exons = if !overlaps
                && !same_gene_id
                && c.all_originally_blockless
                && iv_was_blockless
                && iv.pos.saturating_sub(c.rec.end_pos) <= 250_000
                && iv.end_pos.max(c.rec.end_pos).saturating_sub(c.rec.pos)
                    <= MAX_FEATURE_CLUSTER_SPAN_BP
            {
                let gap_start = c.rec.end_pos;
                let gap_end = iv.pos;
                let mut intervening_other = false;
                for prev in sorted[..idx].iter().rev() {
                    if prev.chrom != iv.chrom || prev.end_pos <= gap_start {
                        if prev.pos < c.rec.pos {
                            break;
                        }
                        continue;
                    }
                    let p_name = prev.name.trim();
                    if !p_name.is_empty()
                        && p_name != "."
                        && p_name != name_trimmed
                        && prev.pos >= gap_start
                        && prev.end_pos <= gap_end
                    {
                        intervening_other = true;
                        break;
                    }
                }
                !intervening_other
            } else {
                false
            };

            if overlaps || same_gene_id || adjacent_blockless_exons {
                matched_cluster_idx = Some(c_idx);
                break;
            }
        }

        if let Some(c_idx) = matched_cluster_idx {
            let c = &mut clusters[c_idx];
            if c.rec.blocks.is_empty() {
                c.rec.blocks.push([c.rec.pos, c.rec.end_pos]);
            }
            if iv.blocks.is_empty() {
                c.rec.blocks.push([iv.pos, iv.end_pos]);
            } else {
                c.rec.blocks.extend_from_slice(&iv.blocks);
                c.all_originally_blockless = false;
            }
            c.rec.pos = c.rec.pos.min(iv.pos);
            c.rec.end_pos = c.rec.end_pos.max(iv.end_pos);
            if let (Some(ts), Some(te)) = (iv.thick_start, iv.thick_end) {
                if te > ts {
                    c.rec.thick_start = Some(c.rec.thick_start.map_or(ts, |cur| cur.min(ts)));
                    c.rec.thick_end = Some(c.rec.thick_end.map_or(te, |cur| cur.max(te)));
                }
            }
            if normalized_strand_dir(&c.rec.strand).is_none() && iv_strand.is_some() {
                c.rec.strand = iv.strand.clone();
            }
            if c.rec.gene_id.is_none() && iv.gene_id.is_some() {
                c.rec.gene_id = iv.gene_id.clone();
            }
            if c.rec.biotype.is_none() && iv.biotype.is_some() {
                c.rec.biotype = iv.biotype.clone();
            }
            if c.rec.feature_type.is_none() && iv.feature_type.is_some() {
                c.rec.feature_type = iv.feature_type.clone();
            }
            if c.all_originally_blockless && iv_was_blockless {
                if let Some(chain_end) =
                    c.blockless_chain_ends.iter_mut().find(|&&mut end| iv.pos >= end)
                {
                    *chain_end = iv.end_pos;
                } else {
                    c.blockless_chain_ends.push(iv.end_pos);
                }
                c.rec.merged_count = c.blockless_chain_ends.len().max(1);
            } else {
                c.rec.merged_count = c.rec.merged_count.max(1) + iv.merged_count.max(1);
            }
        } else {
            let mut rec = iv.clone();
            rec.merged_count = rec.merged_count.max(1);
            let blockless_chain_ends = if iv_was_blockless { vec![iv.end_pos] } else { Vec::new() };
            clusters.push(ClusterState {
                rec,
                all_originally_blockless: iv_was_blockless,
                blockless_chain_ends,
            });
        }
    }

    for (_, clusters) in clusters_by_name {
        for mut c in clusters {
            if c.rec.blocks.len() > 1 {
                c.rec.blocks = merge_sorted_blocks(c.rec.blocks);
            }
            out.push(c.rec);
        }
    }

    out.sort_by(|a, b| {
        a.chrom
            .cmp(&b.chrom)
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| a.end_pos.cmp(&b.end_pos))
    });
    out
}

/// Parses 5-column UCSC cytogenetic band text or gzipped bytes
/// (`chrom\tstart\tend\tname\tgieStain`) into a chromosome-keyed map (`canonical_chrom_key(chrom)
/// -> Vec<CytobandRecord>`).
pub fn parse_cytoband_bytes(
    raw: &[u8],
) -> Result<HashMap<String, Vec<crate::CytobandRecord>>, String> {
    let text = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut dec = MultiGzDecoder::new(raw);
        let mut s = String::new();
        dec.read_to_string(&mut s).map_err(|e| format!("Invalid gzipped cytoband file: {e}"))?;
        s
    } else {
        String::from_utf8(raw.to_vec()).map_err(|e| format!("Invalid UTF-8 cytoband file: {e}"))?
    };

    let mut by_chrom: HashMap<String, Vec<crate::CytobandRecord>> = HashMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("track ")
            || line.starts_with("browser ")
        {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 4 {
            continue;
        }
        let chrom = cols[0].trim();
        let Ok(start) = cols[1].trim().parse::<u64>() else {
            continue;
        };
        let Ok(end) = cols[2].trim().parse::<u64>() else {
            continue;
        };
        if end <= start {
            continue;
        }
        let name = cols[3].trim().to_string();
        let stain = cols.get(4).map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("gneg");
        let key = crate::bigwig::canonical_chrom_key(chrom);
        by_chrom.entry(key).or_default().push(crate::CytobandRecord {
            chrom: chrom.to_string(),
            start,
            end,
            name,
            stain: stain.to_string(),
        });
    }
    for bands in by_chrom.values_mut() {
        bands.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
    }
    Ok(by_chrom)
}

/// Loads and parses a 5-column UCSC cytoband `.txt`, `.txt.gz`, `.bed`, or `.bed.gz` URI.
pub fn load_cytoband_table_from_uri(
    uri: &str,
) -> Result<(HashMap<String, Vec<crate::CytobandRecord>>, IoStats), String> {
    let key = normalize_gcs_path(uri);
    let (bytes, stats) = read_entire_file(&key).map_err(|e| e.to_string())?;
    let table = parse_cytoband_bytes(&bytes)?;
    Ok((table, stats))
}

#[cfg(test)]
mod collapse_tests {
    use super::*;
    use googletest::gtest;

    #[gtest]
    fn test_collapse_overlapping_gene_isoforms_merges_exons_and_cds() {
        let isoforms = vec![
            BedIntervalRecord {
                chrom: "chr17".to_string(),
                pos: 43_044_294,
                end_pos: 43_125_483,
                name: "BRCA1".to_string(),
                score: None,
                strand: Some("-".to_string()),
                thick_start: Some(43_045_677),
                thick_end: Some(43_124_096),
                blocks: vec![[43_044_294, 43_045_802], [43_047_642, 43_047_703]],
                feature_type: Some("mRNA".to_string()),
                gene_id: Some("ENSG00000012048".to_string()),
                transcript_id: Some("ENST00000357654".to_string()),
                biotype: Some("protein_coding".to_string()),
                merged_count: 1,
            },
            BedIntervalRecord {
                chrom: "chr17".to_string(),
                pos: 43_044_294,
                end_pos: 43_170_245,
                name: "BRCA1".to_string(),
                score: None,
                strand: Some("-".to_string()),
                thick_start: Some(43_045_677),
                thick_end: Some(43_168_900),
                blocks: vec![
                    [43_044_294, 43_045_900],
                    [43_047_642, 43_047_703],
                    [43_168_800, 43_170_245],
                ],
                feature_type: Some("mRNA".to_string()),
                gene_id: Some("ENSG00000012048".to_string()),
                transcript_id: Some("ENST00000471181".to_string()),
                biotype: Some("protein_coding".to_string()),
                merged_count: 1,
            },
        ];

        let collapsed = collapse_bed_intervals_by_name(&isoforms);
        assert_eq!(collapsed.len(), 1);
        let g = &collapsed[0];
        assert_eq!(g.name, "BRCA1");
        assert_eq!(g.pos, 43_044_294);
        assert_eq!(g.end_pos, 43_170_245);
        assert_eq!(g.thick_start, Some(43_045_677));
        assert_eq!(g.thick_end, Some(43_168_900));
        assert_eq!(g.merged_count, 2);
        assert_eq!(
            g.blocks,
            vec![[43_044_294, 43_045_900], [43_047_642, 43_047_703], [43_168_800, 43_170_245],]
        );
    }

    #[gtest]
    fn test_collapse_blockless_exon_bed_rows_into_multi_block_gene() {
        let exons = vec![
            BedIntervalRecord {
                chrom: "chr20".to_string(),
                pos: 10_637_683,
                end_pos: 10_639_156,
                name: "JAG1".to_string(),
                strand: Some("-".to_string()),
                merged_count: 1,
                ..Default::default()
            },
            BedIntervalRecord {
                chrom: "chr20".to_string(),
                pos: 10_640_010,
                end_pos: 10_640_220,
                name: "JAG1".to_string(),
                strand: Some("-".to_string()),
                merged_count: 1,
                ..Default::default()
            },
        ];
        let collapsed = collapse_bed_intervals_by_name(&exons);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].pos, 10_637_683);
        assert_eq!(collapsed[0].end_pos, 10_640_220);
        // Non-overlapping exons belong to 1 isoform chain (not 2 isoforms).
        assert_eq!(collapsed[0].merged_count, 1);
        assert_eq!(collapsed[0].blocks, vec![[10_637_683, 10_639_156], [10_640_010, 10_640_220]]);

        // Adding an overlapping alternative exon creates a 2nd isoform chain (`merged_count == 2`).
        let mut with_alt_exon = exons;
        with_alt_exon.push(BedIntervalRecord {
            chrom: "chr20".to_string(),
            pos: 10_640_050,
            end_pos: 10_640_300,
            name: "JAG1".to_string(),
            strand: Some("-".to_string()),
            merged_count: 1,
            ..Default::default()
        });
        let collapsed_alt = collapse_bed_intervals_by_name(&with_alt_exon);
        assert_eq!(collapsed_alt.len(), 1);
        assert_eq!(collapsed_alt[0].merged_count, 2);
        assert_eq!(
            collapsed_alt[0].blocks,
            vec![[10_637_683, 10_639_156], [10_640_010, 10_640_300]]
        );
    }

    #[gtest]
    fn test_collapse_preserves_distinct_repeat_loci_separated_by_other_features() {
        let repeats = vec![
            BedIntervalRecord {
                chrom: "chr1".to_string(),
                pos: 10_000,
                end_pos: 10_300,
                name: "AluY".to_string(),
                strand: Some("+".to_string()),
                merged_count: 1,
                ..Default::default()
            },
            BedIntervalRecord {
                chrom: "chr1".to_string(),
                pos: 12_000,
                end_pos: 12_500,
                name: "L1MC4".to_string(),
                strand: Some("-".to_string()),
                merged_count: 1,
                ..Default::default()
            },
            BedIntervalRecord {
                chrom: "chr1".to_string(),
                pos: 15_000,
                end_pos: 15_300,
                name: "AluY".to_string(),
                strand: Some("+".to_string()),
                merged_count: 1,
                ..Default::default()
            },
        ];
        let collapsed = collapse_bed_intervals_by_name(&repeats);
        assert_eq!(collapsed.len(), 3);
    }
}

#[cfg(test)]
mod psl_tests {
    use super::*;
    use googletest::gtest;

    #[gtest]
    fn parses_psl_line_into_blocks() {
        let line = "100\t0\t0\t0\t0\t0\t1\t150\t+\tread1\t100\t0\t100\tchr1\t1000\t100\t350\t2\t50,50,\t0,50,\t100,300,";
        let rec = parse_bed_line(line).expect("PSL line should parse");
        assert_eq!(rec.chrom, "chr1");
        assert_eq!((rec.pos, rec.end_pos), (100, 350));
        assert_eq!(rec.name, "read1");
        assert_eq!(rec.strand.as_deref(), Some("+"));
        assert_eq!(rec.blocks, vec![[100, 150], [300, 350]]);
    }

    #[gtest]
    fn skips_psl_header_lines() {
        assert!(parse_bed_line("psLayout version 3").is_none());
        assert!(parse_bed_line("match\tmis- \trep. \tN's").is_none());
    }

    #[gtest]
    fn in_memory_loader_reads_psl_file() {
        let text = "psLayout version 3\n\
                    650\t0\t0\t0\t0\t0\t1\t3600\t-\tmrna_minus\t650\t0\t650\tchr20\t64444167\t10004000\t10008250\t2\t400,250,\t0,400,\t10004000,10008000,\n";
        let idx = BedInMemoryIndex::from_reader(text.as_bytes()).expect("PSL file should load");
        let recs = idx.query_region("chr20", 10_000_000, 10_009_000, 100);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].blocks, vec![[10_004_000, 10_004_400], [10_008_000, 10_008_250]]);
    }

    #[gtest]
    fn flips_blocks_for_translated_minus_target() {
        let line = "100\t0\t0\t0\t0\t0\t1\t150\t+-\ttx1\t100\t0\t100\tchr1\t1000\t100\t350\t2\t50,50,\t0,50,\t650,850,";
        let rec = parse_bed_line(line).expect("translated PSL line should parse");
        assert_eq!((rec.pos, rec.end_pos), (100, 350));
        assert_eq!(rec.blocks, vec![[100, 150], [300, 350]]);
        assert_eq!(rec.strand.as_deref(), Some("-"));
    }

    #[gtest]
    fn scales_protein_blocks_to_bases() {
        let line = "30\t0\t0\t0\t0\t0\t1\t270\t+-\tprot1\t30\t0\t30\tchr1\t1000\t100\t460\t2\t20,10,\t0,20,\t540,870,";
        let rec = parse_bed_line(line).expect("protein PSL line should parse");
        assert_eq!((rec.pos, rec.end_pos), (100, 460));
        assert_eq!(rec.blocks, vec![[100, 130], [400, 460]]);
        assert_eq!(rec.strand.as_deref(), Some("-"));
    }

    #[gtest]
    fn scales_protein_blocks_on_forward_target() {
        let line = "30\t0\t0\t0\t0\t0\t1\t270\t++\tprot2\t30\t0\t30\tchr1\t1000\t100\t460\t2\t10,20,\t0,10,\t100,400,";
        let rec = parse_bed_line(line).expect("protein PSL line should parse");
        assert_eq!((rec.pos, rec.end_pos), (100, 460));
        assert_eq!(rec.blocks, vec![[100, 130], [400, 460]]);
        assert_eq!(rec.strand.as_deref(), Some("+"));
    }

    #[gtest]
    fn oversized_psl_blocks_do_not_overflow() {
        for strand in ["+", "+-"] {
            let line = format!(
                "1\t0\t0\t0\t0\t0\t0\t0\t{strand}\tbad\t1\t0\t1\tchr1\t1000\t100\t350\t1\t50,\t0,\t{},",
                u64::MAX
            );
            assert!(parse_bed_line(&line).is_some());
        }
    }
}
