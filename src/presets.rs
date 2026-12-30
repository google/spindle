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

//! Curated dataset presets and full-application YAML configuration (`meta`, `reference`, `view`,
//! `tracks`) with automatic file-extension track type inference and companion BAM Coverage track
//! generation.

use crate::gcs_io::read_entire_file;
use serde::{Deserialize, Serialize};

const EMBEDDED_PRESETS_YAML: &str = include_str!("../presets.yaml");

fn filter_internal_yaml_blocks(yaml_text: &str) -> String {
    #[allow(unreachable_code)]
    {
        let mut out = String::with_capacity(yaml_text.len());
        let mut in_internal = false;
        for line in yaml_text.lines() {
            let trimmed = line.trim();
            if trimmed == concat!("# copy", "bara:strip_begin") {
                in_internal = true;
                continue;
            }
            if trimmed == concat!("# copy", "bara:strip_end") {
                in_internal = false;
                continue;
            }
            if !in_internal {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }
}

/// Infers the track type (`"bam"`, `"vcf"`, `"bed"`, `"bigwig"`, `"pangenome"`, or `"unknown"`)
/// from a file path or URI's extension.
pub fn infer_track_type_from_uri(uri: &str) -> &'static str {
    let lower = uri.trim().split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if lower.ends_with(".bam") || lower.ends_with(".cram") {
        "bam"
    } else if lower.ends_with(".vcf")
        || lower.ends_with(".vcf.gz")
        || lower.ends_with(".vcf.bgz")
        || lower.ends_with(".bcf")
        || lower.ends_with(".bcf.gz")
        || lower.ends_with(".bcf.bgz")
    {
        "vcf"
    } else if lower.ends_with(".bedpe")
        || lower.ends_with(".bedpe.txt")
        || lower.ends_with(".bedpe.gz")
        || lower.ends_with(".bedpe.bgz")
    {
        "bedpe"
    } else if lower.ends_with(".seg")
        || lower.ends_with(".seg.txt")
        || lower.ends_with(".seg.gz")
        || lower.ends_with(".seg.bgz")
        || lower.ends_with(".seg.txt.gz")
        || lower.ends_with(".cbs")
    {
        "seg"
    } else if lower.ends_with(".bed")
        || lower.ends_with(".bed.gz")
        || lower.ends_with(".bed.bgz")
        || lower.ends_with(".bed12")
        || lower.ends_with(".bed12.gz")
        || lower.ends_with(".bed12.bgz")
        || lower.ends_with(".bb")
        || lower.ends_with(".bigbed")
        || lower.ends_with(".gff")
        || lower.ends_with(".gff.gz")
        || lower.ends_with(".gff.bgz")
        || lower.ends_with(".gff3")
        || lower.ends_with(".gff3.gz")
        || lower.ends_with(".gff3.bgz")
        || lower.ends_with(".gtf")
        || lower.ends_with(".gtf.gz")
        || lower.ends_with(".gtf.bgz")
        || lower.ends_with(".narrowpeak")
        || lower.ends_with(".narrowpeak.gz")
        || lower.ends_with(".broadpeak")
        || lower.ends_with(".broadpeak.gz")
        || lower.ends_with(".gappedpeak")
        || lower.ends_with(".gappedpeak.gz")
        || lower.ends_with(".psl")
        || lower.ends_with(".psl.gz")
    {
        "bed"
    } else if lower.ends_with(".bw")
        || lower.ends_with(".bigwig")
        || lower.ends_with(".bedgraph")
        || lower.ends_with(".bedgraph.gz")
        || lower.ends_with(".bedgraph.bgz")
        || lower.ends_with(".wig")
        || lower.ends_with(".wig.gz")
    {
        "bigwig"
    } else if lower.ends_with(".gbz.db")
        || lower.ends_with(".gbz")
        || lower.ends_with(".gfa")
        || lower.ends_with(".gfa.gz")
        || lower.ends_with(".gfa.bgz")
    {
        "pangenome"
    } else {
        "unknown"
    }
}

/// Normalizes a raw track type string (`"bed"`, `"bed12"`, `"gff3"`, `"gtf"`, `"cram"`,
/// `"vcf.gz"`, `"bedgraph"`, `"gbz"`, `"gbz.db"`, `"gfa"`, etc.) into one of the canonical Spindle
/// track types (`"bam"`, `"coverage"`, `"vcf"`, `"bed"`, `"bigwig"`, `"pangenome"`), falling back
/// to URI extension inference when needed.
pub fn normalize_track_type(raw_type: &str, path: &str, has_parent: bool) -> String {
    let rt = raw_type.trim().to_ascii_lowercase();
    match rt.as_str() {
        "bam" | "cram" => "bam".to_string(),
        "coverage" | "cov" => "coverage".to_string(),
        "vcf" | "vcf.gz" | "vcf.bgz" | "bcf" | "bcf.gz" | "bcf.bgz" => "vcf".to_string(),
        "bedpe" | "bedpe.txt" | "bedpe.gz" | "bedpe.bgz" => "bedpe".to_string(),
        "seg" | "seg.txt" | "seg.gz" | "seg.bgz" | "cbs" => "seg".to_string(),
        "bed" | "bed3" | "bed4" | "bed6" | "bed12" | "bed.gz" | "bed.bgz" | "bed12.gz" | "bb"
        | "bigbed" | "biggenepred" | "gff" | "gff.gz" | "gff.bgz" | "gff3" | "gff3.gz"
        | "gff3.bgz" | "gtf" | "gtf.gz" | "gtf.bgz" | "narrowpeak" | "broadpeak" | "gappedpeak"
        | "psl" | "psl.gz" => {
            "bed".to_string()
        }
        "bigwig" | "bw" | "bedgraph" | "bedgraph.gz" | "bedgraph.bgz" | "wig" | "wig.gz" => {
            "bigwig".to_string()
        }
        "pangenome" | "gbz" | "gbz.db" | "gbz_db" | "gfa" | "gfa.gz" | "gfa.bgz" => {
            "pangenome".to_string()
        }
        _ => {
            if has_parent && path.trim().is_empty() {
                "coverage".to_string()
            } else if !path.trim().is_empty() {
                let inferred = infer_track_type_from_uri(path);
                if inferred != "unknown" || rt.is_empty() || rt == "auto" {
                    inferred.to_string()
                } else {
                    rt
                }
            } else if rt.is_empty() || rt == "auto" {
                "unknown".to_string()
            } else {
                rt
            }
        }
    }
}

/// A named genomic region bookmark saved in a preset or YAML configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BookmarkEntry {
    pub name: String,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<YamlLocusPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sv_view: Option<bool>,
}

/// Parses a genomic locus string (`"chr20:10,002,130-10,002,360"`, chromosome-only `"chr1"`, or
/// whole-genome `"all"` / `"genome"`) into `(contig, start, end)`.
pub fn parse_region_str(region: &str) -> Option<(String, u64, u64)> {
    let cleaned = region.trim().replace(',', "");
    if cleaned.is_empty() {
        return None;
    }
    let lower_ws = cleaned.to_ascii_lowercase();
    if lower_ws == "whole genome" || lower_ws == "all chromosomes" {
        return Some(("all".to_string(), 1, 3_500_000_000));
    }
    let Some((contig_part, coords_part)) = cleaned.split_once(':') else {
        let raw_contig = cleaned.trim();
        if raw_contig.is_empty() || raw_contig.chars().any(char::is_whitespace) {
            return None;
        }
        if crate::is_whole_genome_contig(raw_contig) {
            return Some(("all".to_string(), 1, 3_500_000_000));
        }
        return Some((raw_contig.to_string(), 1, 250_000_000));
    };
    let raw_contig = contig_part.trim();
    if raw_contig.is_empty() {
        return None;
    }
    let is_wg = crate::is_whole_genome_contig(raw_contig);
    let contig = if is_wg { "all".to_string() } else { raw_contig.to_string() };
    let coords_trimmed = coords_part.trim();
    if coords_trimmed.is_empty() {
        return Some((contig, 1, if is_wg { 3_500_000_000 } else { 250_000_000 }));
    }
    if let Some((s_str, e_str)) = coords_trimmed.split_once('-') {
        let start: u64 = s_str.trim().parse().ok()?;
        let end: u64 = e_str.trim().parse().ok()?;
        Some((contig, start.max(1), end.max(start.max(1))))
    } else {
        let center: u64 = coords_trimmed.parse().ok()?;
        let start = center.saturating_sub(90).max(1);
        let end = start + 180;
        Some((contig, start, end))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YamlMetaSection {
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub contig: Option<String>,
    #[serde(default)]
    pub start: Option<u64>,
    #[serde(default)]
    pub end: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct YamlExpandedInsertion {
    pub contig: String,
    pub pos: u64,
    pub length: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct YamlLocusPane {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expanded_insertions: Vec<YamlExpandedInsertion>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YamlViewSection {
    #[serde(default)]
    pub color_mode: Option<String>,
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub sort_by: Option<String>,
    #[serde(default)]
    pub read_size: Option<String>,
    #[serde(default)]
    pub pair_reads: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_all_bases: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_soft_clips: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_splice_junctions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_splice_junction_reads: Option<u32>,
    #[serde(default, alias = "show_base_mods", skip_serializing_if = "Option::is_none")]
    pub base_mods: Option<String>,
    #[serde(default, alias = "show_unmodified_mods", skip_serializing_if = "Option::is_none")]
    pub base_mods_unmodified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_small_indels_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_consensus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_consensus_vaf: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_mapq: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_mapq_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_duplicates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicates_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplementary_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_reads_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reads: Option<usize>,
    #[serde(default, alias = "visibility_range_bp", skip_serializing_if = "Option::is_none")]
    pub read_visibility_bp: Option<u64>,
    #[serde(default, alias = "height", skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default)]
    pub sidebar_collapsed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_tab: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_strand: Option<String>,
    /// Whether cytoband staining is drawn on the ideogram and ruler (`None` keeps the user's
    /// choice).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_cytobands: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sv_view: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sv_normal_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<YamlLocusPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_pane: Option<usize>,
    #[serde(default)]
    pub expanded_insertions: Vec<YamlExpandedInsertion>,
}

/// Properties for a single track under `tracks: <TrackName>: { path, type, parent, hidden, ... }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RawTrackProperties {
    #[serde(default, alias = "uri", alias = "file", alias = "url")]
    path: String,
    #[serde(default, rename = "type")]
    track_type: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "color", skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_color: Option<String>,
    #[serde(default, alias = "group", skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    #[serde(default, alias = "sort", skip_serializing_if = "Option::is_none")]
    pub sort_by: Option<String>,
    #[serde(default, alias = "size", skip_serializing_if = "Option::is_none")]
    read_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pair_reads: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_all_bases: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_soft_clips: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_splice_junctions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_splice_junction_reads: Option<u32>,
    #[serde(default, alias = "show_base_mods", skip_serializing_if = "Option::is_none")]
    base_mods: Option<String>,
    #[serde(default, alias = "show_unmodified_mods", skip_serializing_if = "Option::is_none")]
    base_mods_unmodified: Option<bool>,
    #[serde(default, alias = "tag", skip_serializing_if = "Option::is_none")]
    custom_tag: Option<String>,
    #[serde(default, alias = "hide_indels_bp", skip_serializing_if = "Option::is_none")]
    hide_small_indels_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quick_consensus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quick_consensus_vaf: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_mapq: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_mapq_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hide_duplicates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duplicates_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hide_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplementary_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    normal_reads_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_reads: Option<usize>,
    #[serde(default, alias = "visibility_range_bp", skip_serializing_if = "Option::is_none")]
    read_visibility_bp: Option<u64>,
    #[serde(default, alias = "height", skip_serializing_if = "Option::is_none")]
    max_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_histogram_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_multiallelic_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_filter_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_filter_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_excluded_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_variant_types: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_genotype_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_min_qual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_min_af: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_max_af: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_min_dp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_min_gq: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_min_indel_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_max_indel_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_info_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_info_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcf_format_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bed_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bed_histogram_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bed_value_mode: Option<String>,
    #[serde(default, alias = "rolling_window", skip_serializing_if = "Option::is_none")]
    bed_rolling_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pangenome_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bedpe_arc_direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bedpe_color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seg_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seg_sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seg_scale_max: Option<f64>,
}

/// Ordered, normalized track entry used by the frontend and backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TrackSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub track_type: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default, alias = "color", skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_color: Option<String>,
    #[serde(default, alias = "group", skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    #[serde(default, alias = "sort", skip_serializing_if = "Option::is_none")]
    pub sort_by: Option<String>,
    #[serde(default, alias = "size", skip_serializing_if = "Option::is_none")]
    pub read_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_reads: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_all_bases: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_soft_clips: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_splice_junctions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_splice_junction_reads: Option<u32>,
    #[serde(default, alias = "show_base_mods", skip_serializing_if = "Option::is_none")]
    pub base_mods: Option<String>,
    #[serde(default, alias = "show_unmodified_mods", skip_serializing_if = "Option::is_none")]
    pub base_mods_unmodified: Option<bool>,
    #[serde(default, alias = "tag", skip_serializing_if = "Option::is_none")]
    pub custom_tag: Option<String>,
    #[serde(default, alias = "hide_indels_bp", skip_serializing_if = "Option::is_none")]
    pub hide_small_indels_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_consensus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_consensus_vaf: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_mapq: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_mapq_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_duplicates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicates_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_supplementary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplementary_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_reads_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reads: Option<usize>,
    #[serde(default, alias = "visibility_range_bp", skip_serializing_if = "Option::is_none")]
    pub read_visibility_bp: Option<u64>,
    #[serde(default, alias = "height", skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_histogram_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_multiallelic_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_filter_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_filter_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_excluded_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_variant_types: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_genotype_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_min_qual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_min_af: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_max_af: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_min_dp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_min_gq: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_min_indel_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_max_indel_bp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_info_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_info_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcf_format_filters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_histogram_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_value_mode: Option<String>,
    #[serde(default, alias = "rolling_window", skip_serializing_if = "Option::is_none")]
    pub bed_rolling_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pangenome_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedpe_arc_direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedpe_color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seg_display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seg_sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seg_scale_max: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DatasetPreset {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub badge: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub meta: Option<YamlMetaSection>,
    #[serde(default)]
    pub view: Option<YamlViewSection>,
    #[serde(default, alias = "reference", alias = "fasta")]
    pub fasta_uri: String,
    #[serde(
        default,
        alias = "cytoband",
        alias = "cytobands",
        skip_serializing_if = "Option::is_none"
    )]
    pub cytoband_uri: Option<String>,
    #[serde(default, rename = "tracks", skip_serializing)]
    raw_tracks: serde_yaml::Value,
    #[serde(default)]
    pub track_list: Vec<TrackSpec>,
    #[serde(default)]
    pub bam_uris: Vec<String>,
    #[serde(default)]
    pub bam_labels: Vec<String>,
    #[serde(default)]
    pub vcf_uris: Vec<String>,
    #[serde(default)]
    pub vcf_labels: Vec<String>,
    #[serde(default)]
    pub bed_uris: Vec<String>,
    #[serde(default)]
    pub bed_labels: Vec<String>,
    #[serde(default)]
    pub bigwig_uris: Vec<String>,
    #[serde(default)]
    pub bigwig_labels: Vec<String>,
    #[serde(default)]
    pub pangenome_uris: Vec<String>,
    #[serde(default)]
    pub pangenome_labels: Vec<String>,
    #[serde(default)]
    pub bedpe_uris: Vec<String>,
    #[serde(default)]
    pub bedpe_labels: Vec<String>,
    #[serde(default)]
    pub seg_uris: Vec<String>,
    #[serde(default)]
    pub seg_labels: Vec<String>,
    #[serde(default)]
    pub bookmarks: Vec<BookmarkEntry>,
    #[serde(default, alias = "contig")]
    pub default_contig: String,
    #[serde(default, alias = "start")]
    pub default_start: u64,
    #[serde(default, alias = "end")]
    pub default_end: u64,
}

/// Normalized response returned when loading a YAML configuration via the Tracks menu.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TracksYamlConfig {
    pub meta: YamlMetaSection,
    pub view: YamlViewSection,
    pub fasta_uri: String,
    #[serde(default, alias = "cytoband", skip_serializing_if = "Option::is_none")]
    pub cytoband_uri: Option<String>,
    pub track_list: Vec<TrackSpec>,
    #[serde(default)]
    pub bookmarks: Vec<BookmarkEntry>,
    pub presets: Vec<DatasetPreset>,
}

/// Validates and normalizes a `#rgb` or `#rrggbb` hex track color string to
/// lowercase `#rrggbb`. Returns `None` for empty or invalid values.
fn normalize_hex_track_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = String::with_capacity(7);
        out.push('#');
        for ch in hex.chars() {
            let lower = ch.to_ascii_lowercase();
            out.push(lower);
            out.push(lower);
        }
        return Some(out);
    }
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("#{}", hex.to_ascii_lowercase()));
    }
    None
}

impl RawTrackProperties {
    fn into_track_spec(self, explicit_name: Option<String>) -> TrackSpec {
        let path = self.path.trim().to_string();
        let name = explicit_name
            .or(self.name)
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_string());
        let track_type = normalize_track_type(&self.track_type, &path, self.parent.is_some());
        TrackSpec {
            name,
            track_type,
            path,
            parent: self.parent.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()),
            hidden: self.hidden,
            color_mode: self
                .color_mode
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty()),
            track_color: self.track_color.and_then(|c| normalize_hex_track_color(&c)),
            group_by: self
                .group_by
                .map(|g| g.trim().to_ascii_lowercase())
                .filter(|g| !g.is_empty()),
            sort_by: self.sort_by.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()),
            read_size: self
                .read_size
                .map(|r| r.trim().to_ascii_lowercase())
                .filter(|r| !r.is_empty()),
            pair_reads: self.pair_reads,
            link_supplementary: self.link_supplementary,
            show_all_bases: self.show_all_bases,
            show_soft_clips: self.show_soft_clips,
            show_splice_junctions: self.show_splice_junctions,
            min_splice_junction_reads: self.min_splice_junction_reads.map(|m| m.clamp(1, 100_000)),
            base_mods: self
                .base_mods
                .map(|b| b.trim().to_ascii_lowercase())
                .filter(|b| !b.is_empty()),
            base_mods_unmodified: self.base_mods_unmodified,
            custom_tag: self.custom_tag.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            hide_small_indels_bp: self.hide_small_indels_bp,
            quick_consensus: self.quick_consensus,
            quick_consensus_vaf: self.quick_consensus_vaf.map(|v| v.clamp(1, 100)),
            min_mapq: self.min_mapq,
            min_mapq_mode: self
                .min_mapq_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            hide_duplicates: self.hide_duplicates,
            duplicates_mode: self
                .duplicates_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            hide_supplementary: self.hide_supplementary,
            supplementary_mode: self
                .supplementary_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            normal_reads_mode: self
                .normal_reads_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            max_reads: self.max_reads.map(|m| m.clamp(10, 50_000)),
            read_visibility_bp: self
                .read_visibility_bp
                .filter(|&v| v > 0)
                .map(|v| v.clamp(10_000, 500_000)),
            max_height: self.max_height.filter(|&m| m > 0).map(|m| m.clamp(60, 4_000)),
            vcf_color_mode: self
                .vcf_color_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_display_mode: self
                .vcf_display_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_histogram_threshold: self
                .vcf_histogram_threshold
                .filter(|&v| v > 0)
                .map(|v| v.clamp(50, 4_000)),
            vcf_multiallelic_mode: self
                .vcf_multiallelic_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_sort_by: self
                .vcf_sort_by
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_filter_action: self
                .vcf_filter_action
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_filter_status: self
                .vcf_filter_status
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_excluded_filters: self
                .vcf_excluded_filters
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            vcf_variant_types: self
                .vcf_variant_types
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            vcf_genotype_filter: self
                .vcf_genotype_filter
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            vcf_min_qual: self.vcf_min_qual,
            vcf_min_af: self.vcf_min_af,
            vcf_max_af: self.vcf_max_af,
            vcf_min_dp: self.vcf_min_dp,
            vcf_min_gq: self.vcf_min_gq,
            vcf_min_indel_bp: self.vcf_min_indel_bp,
            vcf_max_indel_bp: self.vcf_max_indel_bp,
            vcf_info_type: self
                .vcf_info_type
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            vcf_info_filters: self
                .vcf_info_filters
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            vcf_format_filters: self
                .vcf_format_filters
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            bed_display_mode: self
                .bed_display_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            bed_histogram_threshold: self
                .bed_histogram_threshold
                .filter(|&v| v > 0)
                .map(|v| v.clamp(50, 4_000)),
            bed_value_mode: self
                .bed_value_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            bed_rolling_window: self
                .bed_rolling_window
                .filter(|&w| w >= 2)
                .map(|w| w.clamp(2, 500)),
            pangenome_display_mode: self
                .pangenome_display_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            bedpe_arc_direction: self
                .bedpe_arc_direction
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            bedpe_color_mode: self
                .bedpe_color_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            seg_display_mode: self
                .seg_display_mode
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            seg_sort_by: self
                .seg_sort_by
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty()),
            seg_scale_max: self
                .seg_scale_max
                .filter(|v| v.is_finite() && *v >= 0.1)
                .map(|v| v.clamp(0.1, 10.0)),
        }
    }
}

fn parse_raw_tracks_value(val: &serde_yaml::Value) -> Vec<TrackSpec> {
    let mut specs = Vec::new();
    match val {
        serde_yaml::Value::Mapping(map) => {
            for (k, v) in map {
                let Some(name_str) = k.as_str() else {
                    continue;
                };
                let name = name_str.trim().to_string();
                if name.is_empty() {
                    continue;
                }
                if let Some(s) = v.as_str() {
                    let path = s.trim().to_string();
                    let track_type = infer_track_type_from_uri(&path).to_string();
                    specs.push(TrackSpec { name, track_type, path, ..Default::default() });
                } else if let Ok(props) = serde_yaml::from_value::<RawTrackProperties>(v.clone()) {
                    specs.push(props.into_track_spec(Some(name)));
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                if let serde_yaml::Value::Mapping(m) = item {
                    if m.len() == 1 {
                        if let Some((k, _v)) = m.iter().next() {
                            if k.as_str() != Some("name") && k.as_str() != Some("path") {
                                let sub = serde_yaml::Value::Mapping(m.clone());
                                specs.extend(parse_raw_tracks_value(&sub));
                                continue;
                            }
                        }
                    }
                }
                if let Ok(props) = serde_yaml::from_value::<RawTrackProperties>(item.clone()) {
                    specs.push(props.into_track_spec(None));
                }
            }
        }
        _ => {}
    }

    // Ensure every BAM track has a companion Coverage track (inserting one right below the BAM if
    // not explicitly present in the YAML), and ensure each Coverage track inherits its parent BAM's
    // path.
    let bam_specs: Vec<(String, String, Option<bool>, Option<u32>)> = specs
        .iter()
        .filter(|s| s.track_type == "bam" && !s.path.is_empty())
        .map(|s| {
            (s.name.clone(), s.path.clone(), s.show_splice_junctions, s.min_splice_junction_reads)
        })
        .collect();

    for spec in &mut specs {
        if spec.track_type == "coverage" {
            if let Some(ref p_name) = spec.parent {
                if let Some((_, p_path, p_sj, p_min_sj)) =
                    bam_specs.iter().find(|(n, _, _, _)| n == p_name)
                {
                    spec.path = p_path.clone();
                    if spec.show_splice_junctions.is_none() {
                        spec.show_splice_junctions = p_sj.or(Some(true));
                    }
                    if spec.min_splice_junction_reads.is_none() {
                        spec.min_splice_junction_reads = *p_min_sj;
                    }
                }
            }
        }
    }

    let mut with_coverage = Vec::with_capacity(specs.len() + bam_specs.len());
    for spec in specs {
        let is_bam = spec.track_type == "bam" && !spec.path.is_empty();
        let bam_name = spec.name.clone();
        let bam_path = spec.path.clone();
        let bam_show_sj = spec.show_splice_junctions.or(Some(true));
        let bam_min_sj = spec.min_splice_junction_reads;
        with_coverage.push(spec);
        if is_bam {
            let has_cov = val_has_coverage_for(&bam_name, &bam_path, val);
            if !has_cov {
                with_coverage.push(TrackSpec {
                    name: format!("{bam_name} Coverage"),
                    track_type: "coverage".to_string(),
                    path: bam_path,
                    parent: Some(bam_name),
                    show_splice_junctions: bam_show_sj,
                    min_splice_junction_reads: bam_min_sj,
                    ..Default::default()
                });
            }
        }
    }

    with_coverage
}

fn val_has_coverage_for(bam_name: &str, bam_path: &str, val: &serde_yaml::Value) -> bool {
    let check_props = |props: &RawTrackProperties| -> bool {
        let is_cov = props.track_type.trim().eq_ignore_ascii_case("coverage")
            || (props.parent.is_some() && props.path.trim().is_empty());
        if !is_cov {
            return false;
        }
        if let Some(ref p) = props.parent {
            if p.trim() == bam_name {
                return true;
            }
        }
        !bam_path.is_empty() && props.path.trim() == bam_path
    };

    match val {
        serde_yaml::Value::Mapping(map) => {
            for (_k, v) in map {
                if let Ok(props) = serde_yaml::from_value::<RawTrackProperties>(v.clone()) {
                    if check_props(&props) {
                        return true;
                    }
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                if let serde_yaml::Value::Mapping(m) = item {
                    if m.len() == 1 {
                        if let Some((_k, v)) = m.iter().next() {
                            if let Ok(props) =
                                serde_yaml::from_value::<RawTrackProperties>(v.clone())
                            {
                                if check_props(&props) {
                                    return true;
                                }
                            }
                        }
                    }
                }
                if let Ok(props) = serde_yaml::from_value::<RawTrackProperties>(item.clone()) {
                    if check_props(&props) {
                        return true;
                    }
                }
            }
        }
        _ => {}
    }
    false
}

impl DatasetPreset {
    /// Normalizes `track_list`, `bam_uris`, `vcf_uris`, `bed_uris`, `meta`, and default coordinates
    /// after YAML deserialization.
    pub fn normalize(&mut self) {
        if self.track_list.is_empty() && !self.raw_tracks.is_null() {
            self.track_list = parse_raw_tracks_value(&self.raw_tracks);
        }

        let default_color_mode = self
            .view
            .as_ref()
            .and_then(|v| v.color_mode.clone())
            .unwrap_or_else(|| "haplotype".to_string());
        let default_group_by = self
            .view
            .as_ref()
            .and_then(|v| v.group_by.clone())
            .unwrap_or_else(|| "haplotype".to_string());
        let default_sort_by = self
            .view
            .as_ref()
            .and_then(|v| v.sort_by.clone())
            .unwrap_or_else(|| "start".to_string());
        let default_read_size = self
            .view
            .as_ref()
            .and_then(|v| v.read_size.clone())
            .unwrap_or_else(|| "normal".to_string());
        let default_pair_reads = self.view.as_ref().and_then(|v| v.pair_reads).unwrap_or(false);
        let default_link_supplementary = self.view.as_ref().and_then(|v| v.link_supplementary);
        let default_show_all_bases = self.view.as_ref().and_then(|v| v.show_all_bases);
        let default_show_soft_clips = self.view.as_ref().and_then(|v| v.show_soft_clips);
        let default_show_splice_junctions =
            Some(self.view.as_ref().and_then(|v| v.show_splice_junctions).unwrap_or(true));
        let default_min_splice_junction_reads = self
            .view
            .as_ref()
            .and_then(|v| v.min_splice_junction_reads)
            .map(|m| m.clamp(1, 100_000));
        let default_base_mods = self
            .view
            .as_ref()
            .and_then(|v| v.base_mods.clone())
            .map(|b| b.trim().to_ascii_lowercase())
            .filter(|b| !b.is_empty());
        let default_base_mods_unmodified = self.view.as_ref().and_then(|v| v.base_mods_unmodified);
        let default_custom_tag =
            self.view.as_ref().and_then(|v| v.custom_tag.clone()).filter(|s| !s.trim().is_empty());
        let default_hide_small_indels_bp = self.view.as_ref().and_then(|v| v.hide_small_indels_bp);
        let default_quick_consensus = self.view.as_ref().and_then(|v| v.quick_consensus);
        let default_quick_consensus_vaf =
            self.view.as_ref().and_then(|v| v.quick_consensus_vaf).map(|v| v.clamp(1, 100));
        let default_min_mapq = self.view.as_ref().and_then(|v| v.min_mapq);
        let default_min_mapq_mode = self
            .view
            .as_ref()
            .and_then(|v| v.min_mapq_mode.clone())
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty());
        let default_hide_duplicates = self.view.as_ref().and_then(|v| v.hide_duplicates);
        let default_duplicates_mode = self
            .view
            .as_ref()
            .and_then(|v| v.duplicates_mode.clone())
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty());
        let default_hide_supplementary = self.view.as_ref().and_then(|v| v.hide_supplementary);
        let default_supplementary_mode = self
            .view
            .as_ref()
            .and_then(|v| v.supplementary_mode.clone())
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty());
        let default_normal_reads_mode = self
            .view
            .as_ref()
            .and_then(|v| v.normal_reads_mode.clone())
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty());
        let default_max_reads =
            self.view.as_ref().and_then(|v| v.max_reads).map(|m| m.clamp(10, 50_000));
        let default_read_visibility_bp = self
            .view
            .as_ref()
            .and_then(|v| v.read_visibility_bp)
            .filter(|&v| v > 0)
            .map(|v| v.clamp(10_000, 500_000));
        let default_max_height = self
            .view
            .as_ref()
            .and_then(|v| v.max_height)
            .filter(|&m| m > 0)
            .map(|m| m.clamp(60, 4_000));

        if !self.track_list.is_empty() {
            self.bam_uris.clear();
            self.bam_labels.clear();
            self.vcf_uris.clear();
            self.vcf_labels.clear();
            self.bed_uris.clear();
            self.bed_labels.clear();
            self.bigwig_uris.clear();
            self.bigwig_labels.clear();
            self.pangenome_uris.clear();
            self.pangenome_labels.clear();
            self.bedpe_uris.clear();
            self.bedpe_labels.clear();
            self.seg_uris.clear();
            self.seg_labels.clear();

            for t in &mut self.track_list {
                t.track_type = normalize_track_type(&t.track_type, &t.path, t.parent.is_some());
                if t.track_type == "bam" {
                    if t.color_mode.is_none() {
                        t.color_mode = Some(default_color_mode.clone());
                    }
                    if t.group_by.is_none() {
                        t.group_by = Some(default_group_by.clone());
                    }
                    if t.sort_by.is_none() {
                        t.sort_by = Some(default_sort_by.clone());
                    }
                    if t.read_size.is_none() {
                        t.read_size = Some(default_read_size.clone());
                    }
                    if t.pair_reads.is_none() {
                        t.pair_reads = Some(default_pair_reads);
                    }
                    if t.link_supplementary.is_none() {
                        t.link_supplementary = default_link_supplementary;
                    }
                    if t.show_all_bases.is_none() {
                        t.show_all_bases = default_show_all_bases;
                    }
                    if t.show_soft_clips.is_none() {
                        t.show_soft_clips = default_show_soft_clips;
                    }
                    if t.show_splice_junctions.is_none() {
                        t.show_splice_junctions = default_show_splice_junctions;
                    }
                    if t.min_splice_junction_reads.is_none() {
                        t.min_splice_junction_reads = default_min_splice_junction_reads;
                    }
                    if t.color_mode.as_deref() == Some("methylation") {
                        t.color_mode = Some("haplotype".to_string());
                        if t.base_mods.is_none() {
                            t.base_mods = Some("all".to_string());
                        }
                    }
                    if t.base_mods.is_none() {
                        t.base_mods = default_base_mods.clone();
                    }
                    if t.base_mods_unmodified.is_none() {
                        t.base_mods_unmodified = default_base_mods_unmodified;
                    }
                    if t.custom_tag.is_none() {
                        t.custom_tag = default_custom_tag.clone();
                    }
                    if t.hide_small_indels_bp.is_none() {
                        t.hide_small_indels_bp = default_hide_small_indels_bp;
                    }
                    if t.quick_consensus.is_none() {
                        t.quick_consensus = default_quick_consensus;
                    }
                    if t.quick_consensus_vaf.is_none() {
                        t.quick_consensus_vaf = default_quick_consensus_vaf;
                    }
                    if t.min_mapq.is_none() {
                        t.min_mapq = default_min_mapq;
                    }
                    if t.min_mapq_mode.is_none() {
                        t.min_mapq_mode = default_min_mapq_mode.clone();
                    }
                    if t.hide_duplicates.is_none() {
                        t.hide_duplicates = default_hide_duplicates;
                    }
                    if t.duplicates_mode.is_none() {
                        t.duplicates_mode = default_duplicates_mode.clone();
                    }
                    if t.hide_supplementary.is_none() {
                        t.hide_supplementary = default_hide_supplementary;
                    }
                    if t.supplementary_mode.is_none() {
                        t.supplementary_mode = default_supplementary_mode.clone();
                    }
                    if t.normal_reads_mode.is_none() {
                        t.normal_reads_mode = default_normal_reads_mode.clone();
                    }
                    if t.max_reads.is_none() {
                        t.max_reads = default_max_reads;
                    }
                    if t.read_visibility_bp.is_none() {
                        t.read_visibility_bp = default_read_visibility_bp;
                    } else {
                        t.read_visibility_bp = t
                            .read_visibility_bp
                            .filter(|&v| v > 0)
                            .map(|v| v.clamp(10_000, 500_000));
                    }
                    if t.max_height.is_none() {
                        t.max_height = default_max_height;
                    } else {
                        t.max_height = t.max_height.filter(|&m| m > 0).map(|m| m.clamp(60, 4_000));
                    }
                } else if t.track_type == "coverage" {
                    if t.show_splice_junctions.is_none() {
                        t.show_splice_junctions = default_show_splice_junctions;
                    }
                    if t.min_splice_junction_reads.is_none() {
                        t.min_splice_junction_reads = default_min_splice_junction_reads;
                    }
                } else if t.track_type == "pangenome" {
                    if t.read_visibility_bp.is_none() {
                        t.read_visibility_bp = default_read_visibility_bp;
                    } else {
                        t.read_visibility_bp = t
                            .read_visibility_bp
                            .filter(|&v| v > 0)
                            .map(|v| v.clamp(10_000, 500_000));
                    }
                } else if t.track_type == "vcf" {
                    t.vcf_histogram_threshold =
                        t.vcf_histogram_threshold.filter(|&v| v > 0).map(|v| v.clamp(50, 4_000));
                } else if t.track_type == "bed" {
                    t.bed_histogram_threshold =
                        t.bed_histogram_threshold.filter(|&v| v > 0).map(|v| v.clamp(50, 4_000));
                }
                if t.path.is_empty() {
                    continue;
                }
                match t.track_type.as_str() {
                    "bam" => {
                        self.bam_uris.push(t.path.clone());
                        self.bam_labels.push(t.name.clone());
                    }
                    "vcf" => {
                        self.vcf_uris.push(t.path.clone());
                        self.vcf_labels.push(t.name.clone());
                    }
                    "bed" => {
                        self.bed_uris.push(t.path.clone());
                        self.bed_labels.push(t.name.clone());
                    }
                    "bigwig" => {
                        self.bigwig_uris.push(t.path.clone());
                        self.bigwig_labels.push(t.name.clone());
                    }
                    "pangenome" => {
                        self.pangenome_uris.push(t.path.clone());
                        self.pangenome_labels.push(t.name.clone());
                    }
                    "bedpe" => {
                        self.bedpe_uris.push(t.path.clone());
                        self.bedpe_labels.push(t.name.clone());
                    }
                    "seg" => {
                        self.seg_uris.push(t.path.clone());
                        self.seg_labels.push(t.name.clone());
                    }
                    _ => {}
                }
            }
        }

        if let Some(ref meta) = self.meta {
            if let Some(ref sub) = meta.subtitle {
                if !sub.trim().is_empty() {
                    self.description = sub.trim().to_string();
                }
            }
            if let Some(ref reg) = meta.region {
                if let Some((c, s, e)) = parse_region_str(reg) {
                    if self.default_contig.is_empty() {
                        self.default_contig = c;
                    }
                    if self.default_start == 0 {
                        self.default_start = s;
                    }
                    if self.default_end == 0 {
                        self.default_end = e;
                    }
                }
            }
            if self.default_contig.is_empty() {
                if let Some(ref c) = meta.contig {
                    self.default_contig = c.trim().to_string();
                }
            }
            if self.default_start == 0 {
                if let Some(s) = meta.start {
                    self.default_start = s;
                }
            }
            if self.default_end == 0 {
                if let Some(e) = meta.end {
                    self.default_end = e;
                }
            }
        }
    }

    pub fn to_tracks_yaml_config(&self) -> TracksYamlConfig {
        let mut meta = self.meta.clone().unwrap_or_default();
        if meta.subtitle.is_none() && !self.description.trim().is_empty() {
            meta.subtitle = Some(self.description.trim().to_string());
        }
        if meta.contig.is_none() && !self.default_contig.trim().is_empty() {
            meta.contig = Some(self.default_contig.trim().to_string());
        }
        if meta.start.is_none() && self.default_start > 0 {
            meta.start = Some(self.default_start);
        }
        if meta.end.is_none() && self.default_end > 0 {
            meta.end = Some(self.default_end);
        }

        TracksYamlConfig {
            meta,
            view: self.view.clone().unwrap_or_default(),
            fasta_uri: self.fasta_uri.clone(),
            cytoband_uri: self
                .cytoband_uri
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            track_list: self.track_list.clone(),
            bookmarks: self.bookmarks.clone(),
            presets: Vec::new(),
        }
    }
}

/// Parses either a single-config Tracks YAML document (with `meta`, `reference`, `view`, `tracks`)
/// or a list of `DatasetPreset` entries from `yaml_text`.
pub fn parse_tracks_yaml_str(yaml_text: &str) -> Result<TracksYamlConfig, String> {
    let trimmed = yaml_text.trim();
    if trimmed.is_empty() {
        return Err("YAML content is empty".to_string());
    }

    // 1. Try parsing as a list of DatasetPreset entries (e.g. presets.yaml format)
    if let Ok(mut presets) = serde_yaml::from_str::<Vec<DatasetPreset>>(trimmed) {
        if let Some(first) = presets.first_mut() {
            first.normalize();
            let mut cfg = first.to_tracks_yaml_config();
            for p in &mut presets {
                p.normalize();
            }
            cfg.presets = presets;
            return Ok(cfg);
        }
    }

    // 2. Try parsing as a single track configuration / preset mapping
    let mut single: DatasetPreset =
        serde_yaml::from_str(trimmed).map_err(|e| format!("Invalid tracks YAML: {e}"))?;
    single.normalize();
    let mut cfg = single.to_tracks_yaml_config();
    if !single.name.is_empty() {
        cfg.presets = vec![single];
    }
    Ok(cfg)
}

/// Loads and parses a Tracks YAML file from `gs://`, `s3://`, `local://`, or local disk.
pub fn load_tracks_yaml_from_uri(uri: &str) -> Result<TracksYamlConfig, String> {
    let (bytes, _stats) = read_entire_file(uri).map_err(|e| e.to_string())?;
    let text =
        String::from_utf8(bytes).map_err(|e| format!("YAML file is not valid UTF-8: {e}"))?;
    parse_tracks_yaml_str(&text)
}

/// Splits a comma-, newline-, or semicolon-separated URI string into individual URIs.
pub fn split_uri_list(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ';']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Parses a JSON array of strings (or comma-separated fallback) for optional track nicknames.
pub fn parse_labels_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
            return parsed.into_iter().map(|s| s.trim().to_string()).collect();
        }
    }
    trimmed.split([',', '\n', ';']).map(|s| s.trim().to_string()).collect()
}

/// Parses a JSON array of positive integers (or comma-separated fallback) for per-track numeric
/// options (such as per-BAM `max_reads`).
pub fn parse_usize_list(raw: &str) -> Vec<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<usize>>(trimmed) {
            return parsed;
        }
    }
    trimmed.split([',', '\n', ';']).filter_map(|s| s.trim().parse::<usize>().ok()).collect()
}

/// Parses a JSON array of booleans (or comma-separated `true`/`false`/`1`/`0` fallback) for
/// per-track boolean options (such as per-BAM or per-Pangenome `skip_reads`).
pub fn parse_bool_list(raw: &str) -> Vec<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<bool>>(trimmed) {
            return parsed;
        }
    }
    trimmed
        .split([',', '\n', ';'])
        .filter_map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        })
        .collect()
}

/// Parses a list of `DatasetPreset` entries from a YAML string.
pub fn load_presets_from_yaml_str(yaml_text: &str) -> Result<Vec<DatasetPreset>, String> {
    let filtered = filter_internal_yaml_blocks(yaml_text);
    let mut presets: Vec<DatasetPreset> = serde_yaml::from_str(&filtered)
        .map_err(|e| format!("Failed to parse presets YAML: {e}"))?;
    for preset in &mut presets {
        preset.normalize();
    }
    Ok(presets)
}

/// Loads `DatasetPreset` entries from a YAML file on disk, falling back to the embedded
/// `presets.yaml` if `path` is empty.
pub fn load_presets_from_yaml_file(path: &str) -> Result<Vec<DatasetPreset>, String> {
    if path.trim().is_empty() {
        return load_presets_from_yaml_str(EMBEDDED_PRESETS_YAML);
    }
    let contents = std::fs::read_to_string(path.trim())
        .map_err(|e| format!("Failed to read presets YAML '{}': {e}", path.trim()))?;
    load_presets_from_yaml_str(&contents)
}

/// Returns the default curated dataset presets from the embedded `presets.yaml`.
pub fn default_presets() -> Vec<DatasetPreset> {
    load_presets_from_yaml_str(EMBEDDED_PRESETS_YAML).unwrap_or_default()
}
