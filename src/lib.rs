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

//! Rust + HTML5 Canvas + WebAssembly Genome Browser engine supporting Google Cloud Storage
//! (`gs://`), AWS S3 (`s3://`), HTTPS URLs, and local files (`local://`).

pub mod bam;
pub mod bed;
pub mod bedpe;
pub mod bgzf;
pub mod bigwig;
pub mod cram;
pub mod engine;
pub mod fasta;
pub mod gcs_io;
pub mod http_util;
pub mod pangenome;
pub mod presets;
pub mod seg;
pub mod vcf;
#[cfg(target_arch = "wasm32")]
pub mod wasm_api;

use crate::bam::{pack_reads_into_rows, spatially_downsample_reads, BamRegionResult};
use crate::bed::{BedIntervalBin, BedIntervalRecord};
use crate::bedpe::BedpeRegionResult;
use crate::bigwig::BigWigRegionResult;
use crate::fasta::FaiRecord;
use crate::gcs_io::IoStats;
use crate::pangenome::PangenomeRegionResult;
use crate::seg::SegRegionResult;
use crate::vcf::{VcfCallBin, VcfInfoFieldMeta, VcfVariantRecord};
use serde::Serialize;

/// Semantic version of Spindle Genome Browser.
pub const SPINDLE_VERSION: &str = "0.2.0";

/// Default maximum safe `/api/region` JSON response payload size (`24 MiB`), leaving 8 MiB of
/// headroom below Cloud Run's 32 MiB (`33,554,432` byte) HTTP/1.1 response size limit.
pub const MAX_SAFE_REGION_RESPONSE_BYTES: usize = 24 * 1024 * 1024;

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Per-BAM/CRAM track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct BamTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub rg_headers: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pg_headers: std::collections::BTreeMap<String, String>,
    pub data: BamRegionResult,
}

/// Per-VCF track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct VcfTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    pub variants: Vec<VcfVariantRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bins: Vec<VcfCallBin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub info_schema: Vec<VcfInfoFieldMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub format_schema: Vec<VcfInfoFieldMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_qual: bool,
    /// Per-class record counts for the queried region. Present only for benchmark scans
    /// (`RegionQuery::vcf_bench_classes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bench_counts: Option<crate::vcf::VcfBenchCounts>,
    /// True when a benchmark scan found more matching records than it returned.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bench_truncated: bool,
}

/// Per-BED track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct BedTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    pub in_memory: bool,
    pub feature_count: usize,
    pub intervals: Vec<BedIntervalRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bins: Vec<BedIntervalBin>,
}

/// Per-BigWig / bedGraph track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct BigWigTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    #[serde(flatten)]
    pub data: BigWigRegionResult,
}

/// Per-Pangenome (`.gbz.db`, `.gbz`, `.gfa`) track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct PangenomeTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    #[serde(flatten)]
    pub data: PangenomeRegionResult,
}

/// Per-BEDPE (`.bedpe`, `.bedpe.gz`) interaction / structural variant track payload.
#[derive(Debug, Clone, Serialize)]
pub struct BedpeTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    #[serde(flatten)]
    pub data: BedpeRegionResult,
}

/// Per-segmented-copy-number (`.seg` / `.seg.gz`) track payload returned by `/api/region`.
#[derive(Debug, Clone, Serialize)]
pub struct SegTrackData {
    pub track_index: usize,
    pub uri: String,
    pub resolved_path: String,
    pub file_name: String,
    pub sample_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_contig_length: Option<u64>,
    #[serde(flatten)]
    pub data: SegRegionResult,
}

/// Request timing and I/O telemetry returned by `/api/region`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TelemetrySummary {
    pub elapsed_ms: f64,
    pub fasta_ms: f64,
    pub bam_ms: f64,
    pub vcf_ms: f64,
    pub bed_ms: f64,
    pub bigwig_ms: f64,
    #[serde(default)]
    pub pangenome_ms: f64,
    #[serde(default)]
    pub bedpe_ms: f64,
    #[serde(default)]
    pub seg_ms: f64,
    pub io_stats: IoStats,
    pub index_cache_hit: bool,
    pub resolved_fasta: String,
    pub resolved_bam: String,
    pub resolved_vcf: String,
    pub resolved_bed: String,
    pub resolved_bigwig: String,
    #[serde(default)]
    pub resolved_pangenome: String,
    #[serde(default)]
    pub resolved_bedpe: String,
    #[serde(default)]
    pub resolved_seg: String,
}

/// A single 5-column UCSC cytogenetic band interval (`chrom`, `start`, `end`, `name`, `gieStain`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct CytobandRecord {
    pub chrom: String,
    pub start: u64,
    pub end: u64,
    pub name: String,
    pub stain: String,
}

/// A single primary chromosome span along the concatenated `[0, total_genome_bp)` whole-genome axis
/// when `contig == "all"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GenomeChromSpan {
    pub name: String,
    pub short_name: String,
    pub length: u64,
    pub offset: u64,
}

/// Full regional query response returned by `GET /api/region`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RegionResponse {
    pub contig: String,
    pub contig_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cytobands: Vec<CytobandRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genome_chroms: Vec<GenomeChromSpan>,
    /// 1-based inclusive start coordinate.
    pub start: u64,
    /// 1-based inclusive end coordinate.
    pub end: u64,
    /// 0-based half-open start coordinate.
    pub start_0based: u64,
    /// 0-based half-open end coordinate.
    pub end_0based: u64,
    pub window_bp: u64,
    pub ref_seq: String,
    pub contigs: Vec<FaiRecord>,
    pub bam: BamRegionResult,
    pub bam_tracks: Vec<BamTrackData>,
    pub variants: Vec<VcfVariantRecord>,
    pub vcf_tracks: Vec<VcfTrackData>,
    pub bed_tracks: Vec<BedTrackData>,
    pub bigwig_tracks: Vec<BigWigTrackData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pangenome_tracks: Vec<PangenomeTrackData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bedpe_tracks: Vec<BedpeTrackData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seg_tracks: Vec<SegTrackData>,
    pub warnings: Vec<String>,
    pub telemetry: TelemetrySummary,
    #[serde(default, skip_serializing_if = "is_false")]
    pub response_stripped: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub original_response_bytes: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub final_response_bytes: usize,
}

const GRCH38_CHROM_LENGTHS: &[(&str, u64)] = &[
    ("1", 248_956_422),
    ("2", 242_193_529),
    ("3", 198_295_559),
    ("4", 190_214_555),
    ("5", 181_538_259),
    ("6", 170_805_979),
    ("7", 159_345_973),
    ("8", 145_138_636),
    ("9", 138_394_717),
    ("10", 133_797_422),
    ("11", 135_086_622),
    ("12", 133_275_309),
    ("13", 114_364_328),
    ("14", 107_043_718),
    ("15", 101_991_189),
    ("16", 90_338_345),
    ("17", 83_257_441),
    ("18", 80_373_285),
    ("19", 58_617_616),
    ("20", 64_444_167),
    ("21", 46_709_983),
    ("22", 50_818_468),
    ("X", 156_040_895),
    ("Y", 57_227_415),
];

const GRCH37_CHROM_LENGTHS: &[(&str, u64)] = &[
    ("1", 249_250_621),
    ("2", 243_199_373),
    ("3", 198_022_430),
    ("4", 191_154_276),
    ("5", 180_915_260),
    ("6", 171_115_067),
    ("7", 159_138_663),
    ("8", 146_364_022),
    ("9", 141_213_431),
    ("10", 135_534_747),
    ("11", 135_006_516),
    ("12", 133_851_895),
    ("13", 115_169_878),
    ("14", 107_349_540),
    ("15", 102_531_392),
    ("16", 90_354_753),
    ("17", 81_195_210),
    ("18", 78_077_248),
    ("19", 59_128_983),
    ("20", 63_025_520),
    ("21", 48_129_895),
    ("22", 51_304_566),
    ("X", 155_270_560),
    ("Y", 59_373_566),
];

const CHM13V2_CHROM_LENGTHS: &[(&str, u64)] = &[
    ("1", 248_387_328),
    ("2", 242_696_752),
    ("3", 201_105_948),
    ("4", 193_574_945),
    ("5", 182_045_439),
    ("6", 172_126_628),
    ("7", 160_567_428),
    ("8", 146_259_331),
    ("9", 150_617_247),
    ("10", 134_758_134),
    ("11", 135_127_769),
    ("12", 133_324_548),
    ("13", 113_566_686),
    ("14", 101_161_492),
    ("15", 99_753_195),
    ("16", 96_330_374),
    ("17", 84_276_897),
    ("18", 80_542_538),
    ("19", 61_707_364),
    ("20", 66_210_255),
    ("21", 45_090_682),
    ("22", 51_324_926),
    ("X", 154_259_566),
    ("Y", 62_460_029),
];

const GRCM39_CHROM_LENGTHS: &[(&str, u64)] = &[("1", 195_154_279), ("2", 181_755_017)];
const GRCM38_CHROM_LENGTHS: &[(&str, u64)] = &[("1", 195_471_971), ("2", 182_113_224)];
const WBCEL235_CHROM_LENGTHS: &[(&str, u64)] = &[
    ("I", 15_072_434),
    ("II", 15_279_421),
    ("III", 13_783_801),
    ("IV", 17_493_829),
    ("V", 20_924_180),
    ("X", 17_718_942),
];
const CE10_CHROM_LENGTHS: &[(&str, u64)] = &[("I", 15_072_423)];
const DM6_CHROM_LENGTHS: &[(&str, u64)] = &[("2L", 23_513_712), ("2R", 25_286_936)];
const SACCER3_CHROM_LENGTHS: &[(&str, u64)] = &[("I", 230_218)];
const TAIR10_CHROM_LENGTHS: &[(&str, u64)] = &[("1", 30_427_671)];

const GRCM39_FULL_CHROMS: &[(&str, u64)] = &[
    ("1", 195_154_279),
    ("2", 181_755_017),
    ("3", 159_745_316),
    ("4", 156_860_686),
    ("5", 151_758_149),
    ("6", 149_588_044),
    ("7", 144_995_196),
    ("8", 130_127_694),
    ("9", 124_359_700),
    ("10", 130_530_862),
    ("11", 121_973_369),
    ("12", 120_092_757),
    ("13", 120_883_175),
    ("14", 125_139_656),
    ("15", 104_073_951),
    ("16", 98_008_968),
    ("17", 95_294_699),
    ("18", 90_720_763),
    ("19", 61_420_004),
    ("X", 169_476_592),
    ("Y", 91_455_967),
];

const GRCM38_FULL_CHROMS: &[(&str, u64)] = &[
    ("1", 195_471_971),
    ("2", 182_113_224),
    ("3", 160_039_680),
    ("4", 156_508_116),
    ("5", 151_834_684),
    ("6", 149_736_546),
    ("7", 145_441_459),
    ("8", 129_401_213),
    ("9", 124_595_110),
    ("10", 130_694_993),
    ("11", 122_082_543),
    ("12", 120_129_022),
    ("13", 120_421_639),
    ("14", 124_902_244),
    ("15", 104_043_685),
    ("16", 98_207_768),
    ("17", 94_987_271),
    ("18", 90_702_639),
    ("19", 61_431_566),
    ("X", 171_031_299),
    ("Y", 91_744_698),
];

const DM6_FULL_CHROMS: &[(&str, u64)] = &[
    ("2L", 23_513_712),
    ("2R", 25_286_936),
    ("3L", 28_110_227),
    ("3R", 32_079_331),
    ("4", 1_348_131),
    ("X", 23_542_271),
    ("Y", 3_667_352),
];

const TAIR10_FULL_CHROMS: &[(&str, u64)] = &[
    ("1", 30_427_671),
    ("2", 19_698_289),
    ("3", 23_459_830),
    ("4", 18_585_056),
    ("5", 26_975_502),
];

/// Returns `true` when `contig` requests the concatenated whole-genome view (`"all"` / `"genome"`).
pub fn is_whole_genome_contig(contig: &str) -> bool {
    matches!(
        contig.trim().to_ascii_lowercase().as_str(),
        "all" | "genome" | "whole_genome" | "whole-genome"
    )
}

fn roman_chrom_rank(upper: &str) -> Option<u32> {
    match upper {
        "I" => Some(1),
        "II" => Some(2),
        "III" => Some(3),
        "IV" => Some(4),
        "V" => Some(5),
        "VI" => Some(6),
        "VII" => Some(7),
        "VIII" => Some(8),
        "IX" => Some(9),
        "X" => None, // Handled as sex chromosome unless Roman autosomes exist
        "XI" => Some(11),
        "XII" => Some(12),
        "XIII" => Some(13),
        "XIV" => Some(14),
        "XV" => Some(15),
        "XVI" => Some(16),
        _ => None,
    }
}

fn is_secondary_or_organelle_contig(raw_name: &str, canon_upper: &str) -> bool {
    if matches!(canon_upper, "MT" | "M" | "PT" | "CHRM" | "MTDNA") {
        return true;
    }
    let trimmed = raw_name.trim();
    let after_pansn =
        if let Some(idx) = trimmed.rfind('#') { &trimmed[idx + 1..] } else { trimmed };
    let lower = after_pansn.to_ascii_lowercase();
    if lower.starts_with("chrun")
        || lower.starts_with("un_")
        || lower.starts_with("hla-")
        || lower.starts_with("chrebv")
        || lower == "ebv"
        || lower.starts_with("hs37d5")
        || lower.starts_with("hs38d1")
        || lower.starts_with("nc_007605")
        || lower.starts_with("nc_012920")
        || lower.starts_with("gi|")
        || lower.contains("_random")
        || lower.contains("_alt")
        || lower.contains("_decoy")
        || lower.contains("_fix")
        || lower.contains("_hap")
        || lower.contains("scaffold")
        || lower.contains("unplaced")
    {
        return true;
    }
    // Exclude non-RefSeq underscore-suffixed patch/decoy contigs (`chr1_KI270706v1`).
    if lower.contains('_') && !lower.starts_with("nc_") && !lower.starts_with("nt_") {
        return true;
    }
    false
}

fn primary_nuclear_karyotype_rank(
    canon_upper: &str,
    has_roman_autosomes: bool,
) -> Option<(u8, u32, String)> {
    // Numbered chromosomes rank as `number * 10` so chromosome arms (`2L`, `2R`, `3L`, `3R` in
    // Drosophila) sort in karyotype order next to their number: 2L, 2R, 3L, 3R, 4.
    if let Ok(num) = canon_upper.parse::<u32>() {
        if (1..=99).contains(&num) {
            return Some((0, num * 10, num.to_string()));
        }
    }
    match canon_upper {
        "2L" => return Some((0, 21, "2L".to_string())),
        "2R" => return Some((0, 22, "2R".to_string())),
        "3L" => return Some((0, 31, "3L".to_string())),
        "3R" => return Some((0, 32, "3R".to_string())),
        _ => {}
    }
    if canon_upper == "X" && has_roman_autosomes {
        // In Yeast (`I..XVI`), `X` is chromosome 10 (`IX, X, XI`); in C. elegans (`I..V, X`), `X`
        // still lands cleanly at the end (`rank 10 > 5`).
        return Some((2, 10, "X".to_string()));
    }
    if let Some(r_idx) = roman_chrom_rank(canon_upper) {
        return Some((2, r_idx, canon_upper.to_string()));
    }
    match canon_upper {
        "X" => Some((3, 1, "X".to_string())),
        "Y" => Some((3, 2, "Y".to_string())),
        "W" => Some((3, 3, "W".to_string())),
        "Z" => Some((3, 4, "Z".to_string())),
        _ => None,
    }
}

fn assembly_full_chrom_table(assembly: &str) -> Option<&'static [(&'static str, u64)]> {
    match assembly.trim() {
        "GRCh38" => Some(GRCH38_CHROM_LENGTHS),
        "GRCh37" => Some(GRCH37_CHROM_LENGTHS),
        "CHM13v2.0" => Some(CHM13V2_CHROM_LENGTHS),
        "GRCm39" => Some(GRCM39_FULL_CHROMS),
        "GRCm38" => Some(GRCM38_FULL_CHROMS),
        "WBcel235" | "ce10" => Some(WBCEL235_CHROM_LENGTHS),
        "dm6" => Some(DM6_FULL_CHROMS),
        "TAIR10" => Some(TAIR10_FULL_CHROMS),
        _ => None,
    }
}

/// Selects and orders primary nuclear chromosomes (`chr1..chr22, chrX, chrY`, `I..V, X`, `2L..Y`,
/// or up to 30 primary scaffolds for custom assemblies), computing cumulative `[offset, offset +
/// length)` spans for Genome-Wide View (`contig == "all"`).
pub fn select_primary_genome_chroms(
    contigs: &[(String, u64)],
    fallback_assembly: Option<&str>,
    prefer_chr_prefix: bool,
) -> Vec<GenomeChromSpan> {
    let mut working: Vec<(String, u64)> =
        contigs.iter().filter(|(n, len)| !n.trim().is_empty() && *len > 0).cloned().collect();

    if working.is_empty() {
        if let Some(asm) = fallback_assembly {
            if let Some(tbl) = assembly_full_chrom_table(asm) {
                working = tbl
                    .iter()
                    .map(|&(short, len)| {
                        let name = if prefer_chr_prefix {
                            format!("chr{short}")
                        } else {
                            short.to_string()
                        };
                        (name, len)
                    })
                    .collect();
            }
        }
    }
    if working.is_empty() {
        return Vec::new();
    }

    let has_roman_autosomes = working.iter().any(|(n, _)| {
        let cu = normalize_primary_chrom_key(n);
        matches!(cu.as_str(), "I" | "II" | "III" | "IV" | "V")
    });

    // Pass 1: Look for canonical nuclear chromosomes (filtering out decoys/alt/random/chrM).
    let mut ranked: Vec<((u8, u32), usize, String, String, u64)> = Vec::new();
    for (idx, (raw_name, len)) in working.iter().enumerate() {
        let cu = normalize_primary_chrom_key(raw_name);
        if is_secondary_or_organelle_contig(raw_name, &cu) {
            continue;
        }
        if let Some((grp, ord, short_name)) =
            primary_nuclear_karyotype_rank(&cu, has_roman_autosomes)
        {
            ranked.push(((grp, ord), idx, raw_name.clone(), short_name, *len));
        }
    }

    let mut chosen: Vec<(String, String, u64)> = Vec::new();
    if !ranked.is_empty() {
        ranked
            .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.4.cmp(&a.4)).then_with(|| a.1.cmp(&b.1)));
        let mut seen_short = std::collections::HashSet::new();
        for (_rk, _idx, name, short_name, len) in ranked {
            if seen_short.insert(short_name.clone()) {
                chosen.push((name, short_name, len));
            }
        }
    } else {
        // Fallback for custom/synthetic assemblies: keep primary non-organelle scaffolds in file
        // order (up to 30 contigs), or all contigs if everything was filtered.
        for (raw_name, len) in &working {
            let cu = normalize_primary_chrom_key(raw_name);
            if !is_secondary_or_organelle_contig(raw_name, &cu) {
                let short = raw_name
                    .trim()
                    .strip_prefix("chr")
                    .or_else(|| raw_name.trim().strip_prefix("Chr"))
                    .unwrap_or(raw_name.trim())
                    .to_string();
                chosen.push((raw_name.clone(), short, *len));
                if chosen.len() >= 30 {
                    break;
                }
            }
        }
        if chosen.is_empty() {
            for (raw_name, len) in working.iter().take(30) {
                let short =
                    raw_name.trim().strip_prefix("chr").unwrap_or(raw_name.trim()).to_string();
                chosen.push((raw_name.clone(), short, *len));
            }
        }
    }

    let mut offset = 0u64;
    let mut out = Vec::with_capacity(chosen.len());
    for (name, short_name, length) in chosen {
        out.push(GenomeChromSpan { name, short_name, length, offset });
        offset = offset.saturating_add(length);
    }
    out
}

/// Allocates bin counts across `chroms` proportionally to chromosome length (with at least
/// `min_per_chrom` bins per chromosome).
pub fn allocate_proportional_chrom_bins(
    chroms: &[GenomeChromSpan],
    target_total_bins: usize,
    min_per_chrom: usize,
) -> Vec<usize> {
    if chroms.is_empty() {
        return Vec::new();
    }
    let min_b = min_per_chrom.max(1);
    let total_bp: u128 = chroms.iter().map(|c| c.length.max(1) as u128).sum();
    let eff_total = target_total_bins.max(chroms.len() * min_b);
    chroms
        .iter()
        .map(|c| {
            let raw =
                ((c.length.max(1) as u128 * eff_total as u128) + (total_bp / 2)) / total_bp.max(1);
            (raw as usize).max(min_b)
        })
        .collect()
}

fn normalize_primary_chrom_key(name: &str) -> String {
    let trimmed = name.trim();
    // Strip optional PanSN prefix (`sample#hap#chr1` -> `chr1`).
    let after_pansn =
        if let Some(idx) = trimmed.rfind('#') { &trimmed[idx + 1..] } else { trimmed };
    crate::bigwig::canonical_chrom_key(after_pansn).to_ascii_uppercase()
}

/// Finds the declared length of `query_contig` in `(name, length)` pairs (matching `chr20` <->
/// `20`).
pub fn find_contig_length_in_pairs(contigs: &[(String, u64)], query_contig: &str) -> Option<u64> {
    let q = query_contig.trim();
    if q.is_empty() {
        return None;
    }
    if let Some((_, len)) = contigs.iter().find(|(n, _)| n == q) {
        return Some(*len);
    }
    let q_norm = normalize_primary_chrom_key(q);
    contigs.iter().find(|(n, _)| normalize_primary_chrom_key(n) == q_norm).map(|(_, len)| *len)
}

/// Infers a standard reference genome assembly name (`"GRCh38"`, `"GRCh37"`, `"CHM13v2.0"`,
/// `"GRCm39"`, `"GRCm38"`, `"WBcel235"`, `"ce10"`, `"dm6"`, `"sacCer3"`, `"TAIR10"`) from contig
/// lengths (`(name, length)`), optional header text hints, and URI/filename tokens.
pub fn infer_reference_assembly(
    uri: &str,
    contigs: &[(String, u64)],
    header_hint: Option<&str>,
) -> Option<String> {
    if !contigs.is_empty() {
        let candidates: &[(&str, &[(&str, u64)])] = &[
            ("GRCh38", GRCH38_CHROM_LENGTHS),
            ("GRCh37", GRCH37_CHROM_LENGTHS),
            ("CHM13v2.0", CHM13V2_CHROM_LENGTHS),
            ("GRCm39", GRCM39_CHROM_LENGTHS),
            ("GRCm38", GRCM38_CHROM_LENGTHS),
            ("WBcel235", WBCEL235_CHROM_LENGTHS),
            ("ce10", CE10_CHROM_LENGTHS),
            ("dm6", DM6_CHROM_LENGTHS),
            ("sacCer3", SACCER3_CHROM_LENGTHS),
            ("TAIR10", TAIR10_CHROM_LENGTHS),
        ];
        let mut matched_builds: Vec<&str> = Vec::new();
        for &(build_name, table) in candidates {
            let mut hits = 0usize;
            let mut conflicts = 0usize;
            for (c_name, c_len) in contigs {
                if *c_len == 0 {
                    continue;
                }
                let key = normalize_primary_chrom_key(c_name);
                if let Some(&(_, expected_len)) = table.iter().find(|&&(k, _)| k == key) {
                    if *c_len == expected_len {
                        hits += 1;
                    } else {
                        conflicts += 1;
                    }
                }
            }
            if hits > 0 && conflicts == 0 {
                matched_builds.push(build_name);
            }
        }
        if matched_builds.len() == 1 {
            return Some(matched_builds[0].to_string());
        }
    }

    if let Some(hint) = header_hint {
        if let Some(asm) = infer_assembly_from_text(hint) {
            return Some(asm);
        }
    }

    infer_assembly_from_text(uri)
}

/// Infers a reference genome build from a URI, filename, or header text string.
pub fn infer_assembly_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("grch38")
        || lower.contains("hg38")
        || lower.contains("hs38")
        || lower.contains("gca_000001405.15")
    {
        return Some("GRCh38".to_string());
    }
    if lower.contains("grch37")
        || lower.contains("hg37")
        || lower.contains("hg19")
        || lower.contains("hs37d5")
        || lower.contains("hs37")
        || lower.contains("gca_000001405.1_")
        || lower.contains("human_g1k_v37")
        || lower.contains(".b37.")
        || lower.contains("_b37_")
        || lower.contains("/b37/")
    {
        return Some("GRCh37".to_string());
    }
    if lower.contains("chm13")
        || lower.contains("gca_009914755")
        || lower.contains(".hs1.")
        || lower.contains("_hs1_")
        || lower.contains("/hs1/")
        || lower.ends_with(".hs1.fa")
        || lower.ends_with(".hs1.fasta")
        || lower.ends_with(".hs1.2bit")
        || lower.ends_with("/hs1.2bit")
    {
        return Some("CHM13v2.0".to_string());
    }
    if lower.contains("ce10") || lower.contains("ws220") {
        return Some("ce10".to_string());
    }
    if lower.contains("wbcel235")
        || lower.contains("ce11")
        || lower.contains("ws283")
        || lower.contains("ws276")
        || lower.contains("ws245")
        || lower.contains("c_elegans")
        || lower.contains("caenorhabditis_elegans")
        || lower.contains("gca_000002985")
        || lower.contains("gcf_000002985")
    {
        return Some("WBcel235".to_string());
    }
    if lower.contains("dm6") || lower.contains("bdgp6") || lower.contains("drosophila_melanogaster")
    {
        return Some("dm6".to_string());
    }
    if lower.contains("saccer3")
        || lower.contains("r64-1-1")
        || lower.contains("saccharomyces_cerevisiae")
    {
        return Some("sacCer3".to_string());
    }
    if lower.contains("grcm39") || lower.contains("mm39") {
        return Some("GRCm39".to_string());
    }
    if lower.contains("grcm38") || lower.contains("mm10") {
        return Some("GRCm38".to_string());
    }
    if lower.contains("tair10")
        || lower.contains("araport11")
        || lower.contains("arabidopsis_thaliana")
    {
        return Some("TAIR10".to_string());
    }
    None
}

/// Serializes `resp` to JSON and verifies that its payload size does not exceed `max_bytes`
/// (e.g. `MAX_SAFE_REGION_RESPONSE_BYTES` = 24 MiB, well below Cloud Run's 32 MiB HTTP/1.1 limit).
///
/// If the serialized payload exceeds `max_bytes`, this function progressively strips auxiliary
/// heavy fields and downsamples BAM reads / intervals in stages until the serialized JSON fits
/// within `max_bytes`, setting `resp.response_stripped = true` and prepending a clear
/// human-readable warning to `resp.warnings`.
pub fn enforce_region_response_budget(
    resp: &mut RegionResponse,
    max_bytes: usize,
) -> Result<Vec<u8>, serde_json::Error> {
    let initial_bytes = serde_json::to_vec(resp)?;
    let original_len = initial_bytes.len();
    if original_len <= max_bytes {
        return Ok(initial_bytes);
    }

    resp.original_response_bytes = original_len;
    let target_bytes = max_bytes.saturating_sub(4_096).max(512);
    let mut actions: Vec<String> = Vec::new();

    // Ensure legacy top-level duplicate fields are empty.
    resp.variants.clear();
    resp.bam = BamRegionResult::default();

    let mut cur_bytes = serde_json::to_vec(resp)?;

    // Stage 1: Strip per-read auxiliary sequence strings (`aligned_bases`, `aligned_quals`, and
    // soft-clip sequences). The pileup canvas still renders every read and mismatch/indel from
    // `spans`, `mismatches`, `insertions`, `deletions`, and `ref_seq`.
    if cur_bytes.len() > target_bytes {
        let mut stripped_seq = false;
        for track in &mut resp.bam_tracks {
            for r in &mut track.data.reads {
                if r.aligned_bases.is_some()
                    || r.aligned_quals.is_some()
                    || !r.left_soft_clip_bases.is_empty()
                    || !r.right_soft_clip_bases.is_empty()
                {
                    r.aligned_bases = None;
                    r.aligned_quals = None;
                    r.left_soft_clip_bases.clear();
                    r.right_soft_clip_bases.clear();
                    stripped_seq = true;
                }
            }
        }
        if stripped_seq {
            actions.push("stripped per-read base/quality sequences".to_string());
            cur_bytes = serde_json::to_vec(resp)?;
        }
    }

    // Stage 2: Proportionally downsample BAM reads across tracks (`spatially_downsample_reads` +
    // `pack_reads_into_rows`) so reads remain spatially uniform across `[start_0based, end_0based)`
    // and paired mates stay together.
    if cur_bytes.len() > target_bytes {
        let mut downsampled_any = false;
        let mut max_kept = 0usize;
        for _pass in 0..4 {
            if cur_bytes.len() <= target_bytes {
                break;
            }
            let any_above_min = resp.bam_tracks.iter().any(|t| t.data.reads.len() > 50);
            if !any_above_min {
                break;
            }
            let ratio = ((target_bytes as f64 / cur_bytes.len() as f64) * 0.80).clamp(0.15, 0.70);
            max_kept = 0;
            for track in &mut resp.bam_tracks {
                if track.data.reads.len() > 50 {
                    let next_cap = ((track.data.reads.len() as f64 * ratio).floor() as usize)
                        .clamp(50, track.data.reads.len().saturating_sub(1).max(50));
                    let prev_reads = std::mem::take(&mut track.data.reads);
                    track.data.reads = spatially_downsample_reads(
                        prev_reads,
                        resp.start_0based,
                        resp.end_0based,
                        next_cap,
                    );
                    track.data.max_row = pack_reads_into_rows(&mut track.data.reads);
                    track.data.sampled = true;
                    downsampled_any = true;
                }
                max_kept = max_kept.max(track.data.reads.len());
            }
            cur_bytes = serde_json::to_vec(resp)?;
        }
        if downsampled_any {
            actions.push(format!("downsampled BAM tracks to <={max_kept} reads/track"));
        }
    }

    // Stage 3: Strip per-read `base_mods` (MM/ML methylation call arrays) if still over budget.
    // Note that locus-level CpG/5mC methylation counts in the coverage track
    // (`track.data.coverage`) are preserved.
    if cur_bytes.len() > target_bytes {
        let mut stripped_mods = false;
        for track in &mut resp.bam_tracks {
            for r in &mut track.data.reads {
                if !r.base_mods.is_empty() {
                    r.base_mods.clear();
                    stripped_mods = true;
                }
            }
        }
        if stripped_mods {
            actions.push(
                "stripped per-read MM/ML base modifications (coverage methylation retained)"
                    .to_string(),
            );
            cur_bytes = serde_json::to_vec(resp)?;
        }
    }

    // Stage 4: Emergency truncation of reads, per-read mismatches/indels, and VCF/BED/BigWig
    // intervals if still over budget.
    if cur_bytes.len() > target_bytes {
        for track in &mut resp.bam_tracks {
            if track.data.reads.len() > 20 {
                let prev_reads = std::mem::take(&mut track.data.reads);
                track.data.reads =
                    spatially_downsample_reads(prev_reads, resp.start_0based, resp.end_0based, 20);
                track.data.max_row = pack_reads_into_rows(&mut track.data.reads);
                track.data.sampled = true;
            }
            for r in &mut track.data.reads {
                r.mismatches.clear();
                r.insertions.clear();
                r.deletions.clear();
            }
        }
        for bt in &mut resp.bed_tracks {
            bt.intervals.truncate(500);
        }
        for vt in &mut resp.vcf_tracks {
            vt.variants.truncate(500);
        }
        for bwt in &mut resp.bigwig_tracks {
            bwt.data.intervals.truncate(1_000);
        }
        for pt in &mut resp.pangenome_tracks {
            pt.data.walks.truncate(200);
        }
        for bpt in &mut resp.bedpe_tracks {
            bpt.data.records.truncate(300);
        }
        for st in &mut resp.seg_tracks {
            st.data.records.truncate(1_000);
        }
        actions.push("truncated track intervals/mismatches to fit response budget".to_string());
        cur_bytes = serde_json::to_vec(resp)?;
    }

    resp.response_stripped = true;
    resp.final_response_bytes = cur_bytes.len();
    let summary = if actions.is_empty() {
        "trimmed auxiliary payload".to_string()
    } else {
        actions.join("; ")
    };
    let warning_msg = if max_bytes >= 1024 * 1024 {
        let orig_mb = original_len as f64 / (1024.0 * 1024.0);
        let limit_mb = max_bytes as f64 / (1024.0 * 1024.0);
        let final_mb = cur_bytes.len() as f64 / (1024.0 * 1024.0);
        format!(
            "Response size ({orig_mb:.1} MB) exceeded the {limit_mb:.1} MB transfer limit and was automatically reduced to {final_mb:.1} MB ({summary}). Zoom in or lower Max Reads for full detail."
        )
    } else {
        format!(
            "Response size ({original_len} B) exceeded the {max_bytes} B transfer limit and was automatically reduced to {} B ({summary}). Zoom in or lower Max Reads for full detail.",
            cur_bytes.len()
        )
    };
    resp.warnings.insert(0, warning_msg);

    let final_bytes = serde_json::to_vec(resp)?;
    resp.final_response_bytes = final_bytes.len();
    Ok(final_bytes)
}

#[cfg(test)]
mod tests {
    use crate::bam::{
        accumulate_base_mod_in_coverage, decode_base_modifications, pack_reads_into_rows, reg2bins,
        AlignedSpan, BamHeader, BamReadRecord, BamRegionResult, BaseCoverageBin, ReadDeletion,
        ReadMismatch,
    };
    use crate::bed::BedInMemoryIndex;
    use crate::bigwig::{build_minimal_bigwig_bytes, BedGraphInMemoryIndex, BigWigHeaderIndex};
    use crate::cram::{
        build_minimal_cram_and_crai_bytes, query_cram_region, read_cram_header, CraiIndex,
    };
    use crate::engine::{ContigsQuery, RegionQuery, SpindleEngine};
    use crate::fasta::FastaIndex;
    use crate::gcs_io::{
        get_runtime_gcs_access_token, is_direct_http_uri, is_local_browser_uri, normalize_gcs_path,
        set_runtime_gcs_access_token, to_display_uri, to_https_gcs_json_api_url,
        to_https_remote_url, to_https_s3_url, CachedRandomAccessFile,
    };
    use crate::presets::{
        default_presets, infer_track_type_from_uri, load_presets_from_yaml_str,
        normalize_track_type, parse_labels_list, parse_region_str, parse_tracks_yaml_str,
        parse_usize_list, split_uri_list,
    };
    use crate::vcf::{parse_plain_vcf_region, VcfInMemoryIndex};
    use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
    use googletest::prelude::*;
    use std::io::{Cursor, Write};

    #[gtest]
    fn test_yaml_presets_and_sample_extraction() {
        let presets = default_presets();
        expect_that!(presets.len(), ge(5));
        expect_that!(presets[0].bam_uris.is_empty(), eq(false));
        expect_that!(presets[0].bed_uris.is_empty(), eq(false));

        let multi = presets.iter().find(|p| p.id == "hg002_multi_bam_pacbio_plus_illumina");
        expect_that!(multi.is_some(), eq(true));
        expect_that!(multi.unwrap().bam_uris.len(), eq(2));

        let grch38 = presets.iter().find(|p| p.id == "grch38_hg38");
        expect_that!(grch38.is_some(), eq(true));
        expect_that!(grch38.unwrap().bed_uris.is_empty(), eq(false));
        let tutorial = presets.iter().find(|p| p.id == "interactive_tutorial");
        expect_that!(tutorial.is_some(), eq(true));

        let custom_yaml = r#"
- id: test_preset
  name: "Test Preset"
  platform: "Illumina"
  badge: "PE"
  meta:
    subtitle: "Test Subtitle"
    region: "chr20:100-200"
  reference: "gs://bucket/ref.fa"
  view:
    color_mode: "strand"
    read_size: "condensed"
    pair_reads: true
    max_reads: 5000
  tracks:
    Tumor:
      path: "gs://bucket/a.bam"
      hidden: false
      color_mode: "mapq"
      group_by: "strand"
      sort_by: "mapq"
      read_size: "normal"
      pair_reads: false
      max_reads: 10000
    Normal:
      path: "gs://bucket/b.bam"
      hidden: true
    Truth VCF:
      path: "gs://bucket/v.vcf.gz"
    Confident BED:
      path: "gs://bucket/regions.bed"
"#;
        let parsed = load_presets_from_yaml_str(custom_yaml).unwrap();
        expect_that!(parsed.len(), eq(1));
        expect_that!(parsed[0].bam_uris.len(), eq(2));
        expect_that!(parsed[0].bam_labels.len(), eq(2));
        expect_that!(parsed[0].bed_uris.len(), eq(1));
        // 2 BAMs + 2 auto-synthesized Coverage tracks + 1 VCF + 1 BED = 6 tracks
        expect_that!(parsed[0].track_list.len(), eq(6));
        expect_that!(parsed[0].track_list[0].name, eq("Tumor"));
        expect_that!(parsed[0].track_list[0].track_type, eq("bam"));
        expect_that!(parsed[0].track_list[0].color_mode.as_deref(), eq(Some("mapq")));
        expect_that!(parsed[0].track_list[0].group_by.as_deref(), eq(Some("strand")));
        expect_that!(parsed[0].track_list[0].sort_by.as_deref(), eq(Some("mapq")));
        expect_that!(parsed[0].track_list[0].read_size.as_deref(), eq(Some("normal")));
        expect_that!(parsed[0].track_list[0].pair_reads, eq(Some(false)));
        expect_that!(parsed[0].track_list[0].max_reads, eq(Some(10000)));
        expect_that!(parsed[0].track_list[1].name, eq("Tumor Coverage"));
        expect_that!(parsed[0].track_list[1].track_type, eq("coverage"));
        // Normal inherits defaults from `view:` when omitted on the track
        expect_that!(parsed[0].track_list[2].name, eq("Normal"));
        expect_that!(parsed[0].track_list[2].color_mode.as_deref(), eq(Some("strand")));
        expect_that!(parsed[0].track_list[2].group_by.as_deref(), eq(Some("haplotype")));
        expect_that!(parsed[0].track_list[2].sort_by.as_deref(), eq(Some("start")));
        expect_that!(parsed[0].track_list[2].read_size.as_deref(), eq(Some("condensed")));
        expect_that!(parsed[0].track_list[2].pair_reads, eq(Some(true)));
        expect_that!(parsed[0].track_list[2].max_reads, eq(Some(5000)));
        expect_that!(parse_usize_list("[10000, 5000]"), eq(&vec![10000usize, 5000]));
        expect_that!(parse_usize_list("2500,5000"), eq(&vec![2500usize, 5000]));
        expect_that!(
            parse_region_str("chr1"),
            eq(&Some(("chr1".to_string(), 1u64, 250_000_000u64)))
        );
        expect_that!(
            parse_region_str("chr1:"),
            eq(&Some(("chr1".to_string(), 1u64, 250_000_000u64)))
        );
        expect_that!(parsed[0].default_contig, eq("chr20"));
        expect_that!(parsed[0].default_start, eq(100));
        expect_that!(parsed[0].default_end, eq(200));

        // The same preset as a single top-level mapping: drop the list dash and the two-space
        // indentation of the lines under it.
        let single_yaml: String = custom_yaml
            .lines()
            .map(|l| l.strip_prefix("- ").or_else(|| l.strip_prefix("  ")).unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        let single_cfg = parse_tracks_yaml_str(&single_yaml).unwrap();
        expect_that!(single_cfg.meta.subtitle.as_deref(), eq(Some("Test Subtitle")));
        expect_that!(single_cfg.view.color_mode.as_deref(), eq(Some("strand")));
        expect_that!(single_cfg.track_list.len(), eq(6));

        expect_that!(infer_track_type_from_uri("gs://a/b.bam"), eq("bam"));
        expect_that!(infer_track_type_from_uri("gs://a/b.vcf.gz"), eq("vcf"));
        expect_that!(infer_track_type_from_uri("gs://a/b.bed.gz"), eq("bed"));
        expect_that!(infer_track_type_from_uri("gs://a/b.PSL"), eq("bed"));
        expect_that!(infer_track_type_from_uri("gs://a/b.txt"), eq("unknown"));
        expect_that!(split_uri_list("gs://a.bam, gs://b.bam").len(), eq(2));
        expect_that!(parse_labels_list(r#"["Tumor", "Normal"]"#).len(), eq(2));

        let hdr = "@HD\tVN:1.6\tSO:coordinate\n@RG\tID:rg1\tSM:HG002\tPL:PACBIO\n";
        expect_that!(BamHeader::extract_sample_from_header_text(hdr).as_deref(), eq(Some("HG002")));
    }

    #[gtest]
    fn test_bed_parsing_and_binary_search_query() {
        let bed_data = "\
# comment line
track name=\"confident\"
chr20\t1000\t2000\tregion_a\t500\t+
chr20\t2500\t3500\tregion_b\t800\t-\t2500\t3500\t0\t2\t200,300,\t0,700,
chr20\t5000\t6000
";
        let index = BedInMemoryIndex::from_reader(Cursor::new(bed_data.as_bytes())).unwrap();
        let hits = index.query_region("chr20", 1500, 3000, 100);
        expect_that!(hits.len(), eq(2));
        expect_that!(hits[0].name, eq("region_a"));
        expect_that!(hits[0].pos, eq(1000));
        expect_that!(hits[0].end_pos, eq(2000));
        expect_that!(hits[0].blocks.is_empty(), eq(true));
        expect_that!(hits[1].name, eq("region_b"));
        expect_that!(hits[1].strand.as_deref(), eq(Some("-")));
        expect_that!(hits[1].blocks, eq(&vec![[2500u64, 2700u64], [3200u64, 3500u64]]));

        // Alias query ("20" -> "chr20")
        let alias_hits = index.query_region("20", 5100, 5200, 100);
        expect_that!(alias_hits.len(), eq(1));
        expect_that!(alias_hits[0].pos, eq(5000));
    }


    #[gtest]
    fn test_fasta_index_and_random_access_slice() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let fasta_path = format!("{tmp_dir}/test_ref.fa");
        let fasta_contents = b">chr20\nACGTACGTAC\nGTTGCATGCA\nTTAA\n";
        std::fs::write(&fasta_path, fasta_contents).unwrap();

        // >chr20\n is 7 bytes; 10 bases per line, 11 bytes per line (with \n), total 24 bases.
        let fai_text = "chr20\t24\t7\t10\t11\n";
        let index = FastaIndex::parse(fai_text).unwrap();
        expect_that!(index.records.len(), eq(1));

        let mut reader = CachedRandomAccessFile::open(&fasta_path).unwrap();
        // Slice across line boundary: [8, 15) -> "ACGTTGC"
        let seq = index.fetch_sequence(&mut reader, "chr20", 8, 15).unwrap();
        expect_that!(seq, eq("ACGTTGC"));

        // Also test alias lookup ("20" -> "chr20")
        let seq_alias = index.fetch_sequence(&mut reader, "20", 0, 6).unwrap();
        expect_that!(seq_alias, eq("ACGTAC"));
    }

    #[gtest]
    fn test_bgzf_fasta_gzi_random_access() {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;

        fn bgzf_block(payload: &[u8]) -> Vec<u8> {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            let deflated = enc.finish().unwrap();
            let bsize = (18 + deflated.len() + 8 - 1) as u16;
            let mut block = Vec::with_capacity(bsize as usize + 1);
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, 66, 67, 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&deflated);
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            block
        }

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let fa_gz_path = format!("{tmp_dir}/test_bgzf_ref.fasta.gz");
        let fai_path = format!("{fa_gz_path}.fai");
        let gzi_path = format!("{fa_gz_path}.gzi");

        // Split the uncompressed FASTA across 3 BGZF blocks so slices test block 0,
        // cross-block boundaries (block 0 -> 1 -> 2), and later blocks via `.gzi`.
        let chunk0 = b">chr1\nACGTACGTAC\n"; // 17 bytes uncompressed (offset 0..17)
        let chunk1 = b"GTTGCATGCA\nTTAA"; // 15 bytes uncompressed (offset 17..32)
        let chunk2 = b"GGCCGG\n>chr2\nccggttaa\n"; // 22 bytes uncompressed (offset 32..54)

        let b0 = bgzf_block(chunk0);
        let b1 = bgzf_block(chunk1);
        let b2 = bgzf_block(chunk2);
        let eof = bgzf_block(b"");

        let mut gz_bytes = Vec::new();
        gz_bytes.extend_from_slice(&b0);
        let c1 = gz_bytes.len() as u64;
        gz_bytes.extend_from_slice(&b1);
        let c2 = gz_bytes.len() as u64;
        gz_bytes.extend_from_slice(&b2);
        gz_bytes.extend_from_slice(&eof);
        std::fs::write(&fa_gz_path, &gz_bytes).unwrap();

        // chr1: 30 bases starting at uncompressed offset 6, 10 bases/line, 11 bytes/line
        // chr2: 8 bases starting at uncompressed offset 45, 8 bases/line, 9 bytes/line
        std::fs::write(&fai_path, "chr1\t30\t6\t10\t11\nchr2\t8\t45\t8\t9\n").unwrap();

        // Missing `.gzi` must fail with a clear error before writing `.gzi`.
        let _ = std::fs::remove_file(&gzi_path);
        let missing_err = FastaIndex::load_for_fasta(&fa_gz_path).unwrap_err();
        expect_that!(
            missing_err.to_string(),
            googletest::prelude::contains_substring("requires a BGZF .gzi index")
        );

        // Write standard htslib `.gzi` (2 explicit entries; (0, 0) is implicit).
        let mut gzi_bytes = Vec::new();
        gzi_bytes.extend_from_slice(&2u64.to_le_bytes());
        gzi_bytes.extend_from_slice(&c1.to_le_bytes());
        gzi_bytes.extend_from_slice(&(chunk0.len() as u64).to_le_bytes());
        gzi_bytes.extend_from_slice(&c2.to_le_bytes());
        gzi_bytes.extend_from_slice(&((chunk0.len() + chunk1.len()) as u64).to_le_bytes());
        std::fs::write(&gzi_path, &gzi_bytes).unwrap();

        let (index, _stats) = FastaIndex::load_for_fasta(&fa_gz_path).unwrap();
        expect_that!(index.gzi.as_ref().map(|v| v.len()), eq(Some(2)));

        let mut reader = CachedRandomAccessFile::open(&fa_gz_path).unwrap();
        // Within block 0:
        expect_that!(index.fetch_sequence(&mut reader, "chr1", 0, 6).unwrap(), eq("ACGTAC"));
        // Spanning block 0 -> block 1 -> block 2:
        expect_that!(
            index.fetch_sequence(&mut reader, "chr1", 8, 28).unwrap(),
            eq("ACGTTGCATGCATTAAGGCC")
        );
        // Contig in block 2 (also uppercased from lowercase):
        expect_that!(index.fetch_sequence(&mut reader, "chr2", 0, 8).unwrap(), eq("CCGGTTAA"));
    }

    #[gtest]
    fn test_read_bgzf_block_at_validates_isize_and_stream_end() {
        use crate::bgzf::read_bgzf_block_at;
        use flate2::write::DeflateEncoder;
        use flate2::{Compression, Decompress};
        use std::io::Write;

        fn make_bgzf_block_with_isize(payload: &[u8], declared_isize: u32) -> Vec<u8> {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            let deflated = enc.finish().unwrap();
            let bsize = (18 + deflated.len() + 8 - 1) as u16;
            let mut block = Vec::with_capacity(bsize as usize + 1);
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, 66, 67, 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&deflated);
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&declared_isize.to_le_bytes());
            block
        }

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let mut decompressor = Decompress::new(false);

        // 1. Reject crafted 4 GiB ISIZE before allocating.
        let path_huge = format!("{tmp_dir}/test_bgzf_huge_isize.bgz");
        std::fs::write(&path_huge, make_bgzf_block_with_isize(b"ACGT", u32::MAX)).unwrap();
        let mut f_huge = CachedRandomAccessFile::open(&path_huge).unwrap();
        let err_huge = read_bgzf_block_at(&mut f_huge, &mut decompressor, 0).unwrap_err();
        expect_that!(err_huge.kind(), eq(std::io::ErrorKind::InvalidData));

        // 2. Reject ISIZE just above the 64 KiB BGZF limit (65,537 bytes).
        let path_over = format!("{tmp_dir}/test_bgzf_over_64k.bgz");
        std::fs::write(&path_over, make_bgzf_block_with_isize(b"ACGT", 65_537)).unwrap();
        let mut f_over = CachedRandomAccessFile::open(&path_over).unwrap();
        let err_over = read_bgzf_block_at(&mut f_over, &mut decompressor, 0).unwrap_err();
        expect_that!(err_over.kind(), eq(std::io::ErrorKind::InvalidData));

        // 3. Reject understated ISIZE where deflate stream does not reach StreamEnd.
        let path_under = format!("{tmp_dir}/test_bgzf_understated_isize.bgz");
        std::fs::write(&path_under, make_bgzf_block_with_isize(b"ACGTACGTACGTACGTACGT", 4))
            .unwrap();
        let mut f_under = CachedRandomAccessFile::open(&path_under).unwrap();
        let err_under = read_bgzf_block_at(&mut f_under, &mut decompressor, 0).unwrap_err();
        expect_that!(err_under.kind(), eq(std::io::ErrorKind::InvalidData));

        // 4. Reject overstated ISIZE where actual inflated length differs from ISIZE.
        let path_mismatch = format!("{tmp_dir}/test_bgzf_overstated_isize.bgz");
        std::fs::write(&path_mismatch, make_bgzf_block_with_isize(b"ACGTACGT", 32)).unwrap();
        let mut f_mismatch = CachedRandomAccessFile::open(&path_mismatch).unwrap();
        let err_mismatch = read_bgzf_block_at(&mut f_mismatch, &mut decompressor, 0).unwrap_err();
        expect_that!(err_mismatch.kind(), eq(std::io::ErrorKind::InvalidData));

        // 5. Accept exact 64 KiB (65,536-byte) valid BGZF block.
        let max_payload = vec![b'A'; 65_536];
        let path_max = format!("{tmp_dir}/test_bgzf_exact_64k.bgz");
        std::fs::write(&path_max, make_bgzf_block_with_isize(&max_payload, 65_536)).unwrap();
        let mut f_max = CachedRandomAccessFile::open(&path_max).unwrap();
        let (decoded, _) = read_bgzf_block_at(&mut f_max, &mut decompressor, 0).unwrap();
        expect_that!(decoded.len(), eq(65_536));
    }

    #[gtest]
    fn test_parse_gzi_rejects_large_and_truncated_counts() {
        use crate::fasta::parse_gzi;

        // 0x1_0000_0000 would truncate to 0 on 32-bit wasm32 if cast via `as usize`.
        let err_u32_wrap = parse_gzi(&0x1_0000_0000u64.to_le_bytes()).unwrap_err();
        expect_that!(err_u32_wrap.kind(), eq(std::io::ErrorKind::InvalidData));

        let err_max = parse_gzi(&u64::MAX.to_le_bytes()).unwrap_err();
        expect_that!(err_max.kind(), eq(std::io::ErrorKind::InvalidData));

        let err_trunc = parse_gzi(&1u64.to_le_bytes()).unwrap_err();
        expect_that!(err_trunc.kind(), eq(std::io::ErrorKind::InvalidData));

        let empty = parse_gzi(&0u64.to_le_bytes()).unwrap();
        expect_that!(empty.len(), eq(0));
    }

    #[gtest]
    fn test_validate_fasta_uri_rejects_bam_and_track_files() {
        let bam_err =
            FastaIndex::load_for_fasta("gs://bucket/path/to/HG002.haplotagged.bam").unwrap_err();
        expect_that!(bam_err.kind(), eq(std::io::ErrorKind::InvalidInput));
        expect_that!(
            bam_err.to_string(),
            googletest::prelude::contains_substring(
                "It looks like you pasted an alignment file ('HG002.haplotagged.bam') into the Reference FASTA field"
            )
        );

        let vcf_err = FastaIndex::validate_fasta_uri("https://example.org/calls.vcf.gz?token=abc")
            .unwrap_err();
        expect_that!(vcf_err.kind(), eq(std::io::ErrorKind::InvalidInput));
        expect_that!(
            vcf_err.to_string(),
            googletest::prelude::contains_substring("variant file ('calls.vcf.gz')")
        );

        let bai_err = FastaIndex::validate_fasta_uri("gs://bucket/sample.bam.bai").unwrap_err();
        expect_that!(bai_err.kind(), eq(std::io::ErrorKind::InvalidInput));
        expect_that!(
            bai_err.to_string(),
            googletest::prelude::contains_substring("index file ('sample.bam.bai')")
        );

        expect_that!(FastaIndex::validate_fasta_uri("gs://bucket/GRCh38.fa").is_ok(), eq(true));
    }

    #[gtest]
    fn test_reg2bins_and_row_packing() {
        let bins = reg2bins(10_000_000, 10_000_200);
        expect_that!(bins.contains(&0), eq(true));
        expect_that!(bins.len(), gt(5));

        let make_dummy_read = |name: &str, pos: u64, end_pos: u64, hp: Option<u8>| BamReadRecord {
            read_name: name.to_string(),
            flag: 0,
            pos,
            end_pos,
            mapq: 60,
            is_reverse: false,
            is_paired: true,
            is_proper_pair: true,
            is_duplicate: false,
            is_supplementary: false,
            mate_pos: None,
            mate_ref_id: None,
            mate_contig: None,
            insert_size: 300,
            haplotype: hp,
            phase_set: None,
            edit_distance: Some(0),
            read_group: None,
            sa_tag: None,
            aux_tags: Default::default(),
            has_methylation: false,
            base_mods: Vec::new(),
            cigar_summary: "100M".to_string(),
            read_len: 100,
            left_soft_clip: 0,
            left_soft_clip_bases: String::new(),
            right_soft_clip: 0,
            right_soft_clip_bases: String::new(),
            spans: vec![AlignedSpan { start: pos, end: end_pos, read_start: 0 }],
            mismatches: Vec::new(),
            insertions: Vec::new(),
            deletions: Vec::new(),
            ref_skips: Vec::new(),
            aligned_bases: None,
            aligned_quals: None,
            mean_base_qual: 30,
            row: 0,
        };

        let mut reads = vec![
            make_dummy_read("r1_hp2", 100, 200, Some(2)),
            make_dummy_read("r2_hp1", 100, 200, Some(1)),
            make_dummy_read("r3_hp1_non_overlap", 210, 300, Some(1)),
        ];
        let rows = pack_reads_into_rows(&mut reads);
        // r2_hp1 and r3_hp1_non_overlap share row 0 (HP=1), while r1_hp2 gets row 1 (HP=2).
        expect_that!(rows, eq(2));
        expect_that!(reads[0].haplotype, eq(Some(1)));
        expect_that!(reads[0].row, eq(0));
        expect_that!(reads[1].haplotype, eq(Some(1)));
        expect_that!(reads[1].row, eq(0));
        expect_that!(reads[2].haplotype, eq(Some(2)));
        expect_that!(reads[2].row, eq(1));

        // Verify apply_reference populates deleted bases on ReadDeletion and filters mismatches.
        let mut r = make_dummy_read("r_del", 100, 110, Some(1));
        r.deletions.push(ReadDeletion { start: 102, end: 106, length: 4, bases: String::new() });
        r.mismatches.push(ReadMismatch { pos: 101, read_base: 'T', ref_base: 'N', qual: 35 });
        let mut region_res = BamRegionResult {
            reads: vec![r],
            coverage: Vec::new(),
            approx_coverage: Vec::new(),
            splice_junctions: Vec::new(),
            total_reads_in_region: 1,
            sampled: false,
            reads_skipped_zoom: false,
            max_row: 1,
        };
        region_res.apply_reference(100, "ACGTACGTAC");
        expect_that!(region_res.reads[0].deletions[0].bases, eq("GTAC"));
        expect_that!(region_res.reads[0].mismatches.len(), eq(1));
        expect_that!(region_res.reads[0].mismatches[0].ref_base, eq('C'));
    }

    #[gtest]
    fn test_vcf_parsing() {
        let vcf_data = "\
##fileformat=VCFv4.2
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tHG002
chr20\t10000117\t.\tC\tT\t50.0\tPASS\tDP=38\tGT:GQ:DP:AD:VAF\t0/1:50:38:19,19:0.5
chr20\t10000150\t.\tA\tATTG\t48.2\tPASS\tDP=36\tGT:GQ:DP:AD\t1/1:48:36:0,36
";
        let records = parse_plain_vcf_region(
            Cursor::new(vcf_data.as_bytes()),
            "chr20",
            10_000_100,
            10_000_200,
        )
        .unwrap();
        expect_that!(records.len(), eq(2));
        expect_that!(records[0].vcf_pos, eq(10_000_117));
        expect_that!(records[0].pos, eq(10_000_116));
        expect_that!(records[0].variant_type, eq("SNV"));
        expect_that!(records[0].genotype.as_deref(), eq(Some("0/1")));
        expect_that!(records[1].variant_type, eq("Insertion"));
    }

    #[gtest]
    fn test_base_modifications_mm_ml_decoding() {
        // Forward-strand read: "ACGTCGACGT" (10 bp, aligned at ref 1000..1010)
        // Cytosines ('C') are at query indices 1, 4, 7 -> ref positions 1001, 1004, 1007.
        // MM: "C+m.,0,1;" -> 1st C (delta=0 -> q=1 -> ref=1001), skip 1 C (q=4) -> 3rd C (q=7 ->
        // ref=1007).
        let seq_fwd = b"ACGTCGACGT";
        let spans_fwd = vec![AlignedSpan { start: 1000, end: 1010, read_start: 0 }];
        let mods_fwd = decode_base_modifications(
            seq_fwd,
            false,
            &spans_fwd,
            1000,
            1010,
            "C+m.,0,1;",
            &[240, 12],
            Some(10),
        );
        expect_that!(mods_fwd.len(), eq(2));
        expect_that!(mods_fwd[0].pos, eq(1001));
        expect_that!(mods_fwd[0].canonical_base, eq('C'));
        expect_that!(mods_fwd[0].mod_code, eq("m"));
        expect_that!(mods_fwd[0].prob, eq(240));
        expect_that!(mods_fwd[1].pos, eq(1007));
        expect_that!(mods_fwd[1].prob, eq(12));

        // Reverse-strand read:
        // Suppose original sequenced read is 5'-ACGTT-3' ('C' at sequenced index 1, delta=0).
        // Stored in BAM SEQ as reverse-complement: "AACGT" (length 5, 'G' at q_pos=3 -> ref=2003).
        let seq_rev = b"AACGT";
        let spans_rev = vec![AlignedSpan { start: 2000, end: 2005, read_start: 0 }];
        let mods_rev = decode_base_modifications(
            seq_rev,
            true,
            &spans_rev,
            2000,
            2005,
            "C+m?,0;",
            &[250],
            None,
        );
        expect_that!(mods_rev.len(), eq(1));
        expect_that!(mods_rev[0].pos, eq(2003));
        expect_that!(mods_rev[0].canonical_base, eq('C'));
        expect_that!(mods_rev[0].prob, eq(250));

        // Dual ONT Dorado 5mC + 5hmC series at the same cytosine coalesces without low 5hmC
        // probability overwriting high 5mC probability:
        let mods_dual = decode_base_modifications(
            seq_fwd,
            false,
            &spans_fwd,
            1000,
            1010,
            "C+h?,0,0;C+m?,0,0;",
            &[4, 220, 242, 8],
            None,
        );
        expect_that!(mods_dual.len(), eq(2));
        // At ref 1001 (q=1): h=4, m=242 -> dominant is 'm' with prob 242
        expect_that!(mods_dual[0].pos, eq(1001));
        expect_that!(mods_dual[0].mod_code, eq("m"));
        expect_that!(mods_dual[0].prob, eq(242));
        // At ref 1004 (q=4): h=220, m=8 -> dominant is 'h' with prob 220
        expect_that!(mods_dual[1].pos, eq(1004));
        expect_that!(mods_dual[1].mod_code, eq("h"));
        expect_that!(mods_dual[1].prob, eq(220));

        // Option A CpG strand combination in coverage bins:
        // Forward-strand C+m at ref 2002 ('C' of CpG) + reverse-strand C+m at ref 2003 ('G' of CpG)
        // both accumulate onto ref 2002 ('C') while leaving ref 2003 ('G') with 0 mod counts.
        let mut cov: Vec<BaseCoverageBin> = (2000..2005)
            .map(|p| BaseCoverageBin { pos: p, depth: 10, ..Default::default() })
            .collect();
        let fwd_cpg = decode_base_modifications(
            seq_rev,
            false,
            &spans_rev,
            2000,
            2005,
            "C+m?,0;",
            &[200],
            None,
        );
        expect_that!(fwd_cpg.len(), eq(1));
        expect_that!(fwd_cpg[0].pos, eq(2002));
        accumulate_base_mod_in_coverage(&mut cov, 2000, 2005, false, Some(1), &fwd_cpg[0]);
        accumulate_base_mod_in_coverage(&mut cov, 2000, 2005, true, Some(2), &mods_rev[0]);

        expect_that!(cov[2].pos, eq(2002));
        expect_that!(cov[2].cpg_combined, eq(true));
        expect_that!(cov[2].meth_count, eq(2));
        expect_that!(cov[2].meth_fwd, eq(1));
        expect_that!(cov[2].meth_rev, eq(1));
        expect_that!(cov[2].hp1_meth, eq(1));
        expect_that!(cov[2].hp2_meth, eq(1));
        expect_that!(cov[3].pos, eq(2003));
        expect_that!(cov[3].meth_count, eq(0));
        expect_that!(cov[3].unmeth_count, eq(0));

        // 6mA (`A+a` and ChEBI `A+21839`) decoding and coverage accumulation:
        // seq_fwd = b"ACGTCGACGT": 'A' at q=0 (ref 1000) and q=6 (ref 1006)
        let mods_6ma = decode_base_modifications(
            seq_fwd,
            false,
            &spans_fwd,
            1000,
            1010,
            "A+21839?,0,0;",
            &[230, 40],
            None,
        );
        expect_that!(mods_6ma.len(), eq(2));
        expect_that!(mods_6ma[0].pos, eq(1000));
        expect_that!(mods_6ma[0].canonical_base, eq('A'));
        expect_that!(mods_6ma[0].mod_code, eq("a"));
        expect_that!(mods_6ma[0].prob, eq(230));
        expect_that!(mods_6ma[1].pos, eq(1006));
        expect_that!(mods_6ma[1].mod_code, eq("a"));
        expect_that!(mods_6ma[1].prob, eq(40));

        let mut cov_6ma: Vec<BaseCoverageBin> = (1000..1008)
            .map(|p| BaseCoverageBin { pos: p, depth: 10, ..Default::default() })
            .collect();
        accumulate_base_mod_in_coverage(&mut cov_6ma, 1000, 1008, false, Some(1), &mods_6ma[0]);
        accumulate_base_mod_in_coverage(&mut cov_6ma, 1000, 1008, false, Some(2), &mods_6ma[1]);
        expect_that!(cov_6ma[0].m6a_count, eq(1));
        expect_that!(cov_6ma[0].hp1_m6a, eq(1));
        expect_that!(cov_6ma[0].meth_count, eq(0));
        expect_that!(cov_6ma[6].unm6a_count, eq(1));
        expect_that!(cov_6ma[6].hp2_unm6a, eq(1));
    }

    #[gtest]
    fn test_bigwig_and_bedgraph_query() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let bw_path = format!("{tmp_dir}/test_signal.bw");
        let bw_bytes = build_minimal_bigwig_bytes(
            "chr20",
            64_444_167,
            &[(1000, 1050, 12.5), (1050, 1100, 42.0), (1200, 1250, 5.25)],
        );
        std::fs::write(&bw_path, &bw_bytes).unwrap();

        let mut reader = CachedRandomAccessFile::open(&bw_path).unwrap();
        let idx = BigWigHeaderIndex::read_from_file(&mut reader).unwrap();
        let res = idx.query_region(&mut reader, "chr20", 1020, 1150).unwrap();
        expect_that!(res.intervals.len(), eq(2));
        // Intervals overlapping the query are returned whole (not clipped to the query start).
        expect_that!(res.intervals[0].start, eq(1000));
        expect_that!(res.intervals[0].end, eq(1050));
        expect_that!(res.intervals[0].value, eq(12.5));
        expect_that!(res.intervals[1].start, eq(1050));
        expect_that!(res.intervals[1].end, eq(1100));
        expect_that!(res.intervals[1].value, eq(42.0));
        expect_that!(res.min_value, eq(12.5));
        expect_that!(res.max_value, eq(42.0));

        // Alias lookup ("20" -> "chr20")
        let res_alias = idx.query_region(&mut reader, "20", 1200, 1250).unwrap();
        expect_that!(res_alias.intervals.len(), eq(1));
        expect_that!(res_alias.intervals[0].value, eq(5.25));

        // Also test bedGraph + fixedStep Wiggle in-memory index
        let bg_text = "\
track type=bedGraph name=\"signal\"
chr20\t2000\t2100\t15.0
chr20\t2100\t2200\t30.5
fixedStep chrom=chr20 start=2301 step=10 span=10
8.0
16.0
";
        let bg_idx = BedGraphInMemoryIndex::from_reader(Cursor::new(bg_text.as_bytes())).unwrap();
        let bg_res = bg_idx.query_region("chr20", 2050, 2325);
        expect_that!(bg_res.intervals.len(), eq(4));
        expect_that!(bg_res.intervals[0].value, eq(15.0));
        expect_that!(bg_res.intervals[3].value, eq(16.0));
    }

    #[gtest]
    fn test_cram_and_crai_query() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let cram_path = format!("{tmp_dir}/test_sample.cram");
        let crai_path = format!("{tmp_dir}/test_sample.cram.crai");

        let ref_seq = "ACGTACGTACGTTGCATGCATTAA";
        let (cram_bytes, crai_text) =
            build_minimal_cram_and_crai_bytes("chr20", 1000, "HG002", "read_cram_1", 3, 10);
        std::fs::write(&cram_path, &cram_bytes).unwrap();
        std::fs::write(&crai_path, crai_text.as_bytes()).unwrap();

        let mut reader = CachedRandomAccessFile::open(&cram_path).unwrap();
        let (header, major) = read_cram_header(&mut reader).unwrap();
        expect_that!(major, eq(3));
        expect_that!(header.sample_name.as_deref(), eq(Some("HG002")));
        let crai = CraiIndex::parse(crai_text.as_bytes()).unwrap();

        let mut res =
            query_cram_region(&mut reader, &crai, major, 0, 0, 20, 0, ref_seq, 500).unwrap();
        res.apply_reference(0, ref_seq);
        expect_that!(res.reads.len(), eq(1));
        expect_that!(res.reads[0].read_name, eq("read_cram_1"));
        expect_that!(res.reads[0].pos, eq(2));
        expect_that!(res.reads[0].end_pos, eq(12));
        expect_that!(res.reads[0].haplotype, eq(Some(1)));
        // Verify haplotype-partitioned coverage bin at pos 4 (index 4, where ref is 'A'):
        expect_that!(res.coverage[4].depth, eq(1));
        expect_that!(res.coverage[4].hp1_depth, eq(1));
        expect_that!(res.coverage[4].hp1_a, eq(1));
        expect_that!(res.coverage[4].hp2_depth, eq(0));
    }


    #[gtest]
    fn test_compact_coverage_and_coalesced_spans_serialization() {
        let bin = BaseCoverageBin {
            pos: 10007557,
            depth: 55,
            a: 55,
            hp1_depth: 28,
            hp1_a: 28,
            hp2_depth: 27,
            hp2_a: 27,
            ..Default::default()
        };
        let json = serde_json::to_string(&bin).unwrap();
        // Zero-valued allele/methylation fields should be omitted from JSON
        expect_that!(json.contains("\"c\":"), eq(false));
        expect_that!(json.contains("\"meth_count\":"), eq(false));
        expect_that!(json.contains("\"cpg_combined\":"), eq(false));
        expect_that!(json.contains("\"a\":55"), eq(true));

        let mut spans = vec![
            AlignedSpan { start: 100, end: 150, read_start: 0 },
            AlignedSpan { start: 150, end: 200, read_start: 52 },
            AlignedSpan { start: 210, end: 250, read_start: 102 },
        ];
        crate::bam::coalesce_reference_spans(&mut spans);
        expect_that!(spans.len(), eq(2));
        expect_that!(spans[0].start, eq(100));
        expect_that!(spans[0].end, eq(200));
        expect_that!(spans[1].start, eq(210));
        expect_that!(spans[1].end, eq(250));
        let span_json = serde_json::to_string(&spans[0]).unwrap();
        expect_that!(span_json.contains("read_start"), eq(false));
    }

    #[gtest]
    fn test_bed12_track_normalization_and_gzip_bgzip_bed_vcf() {
        expect_that!(
            normalize_track_type("bed12", "gs://bucket/gencode.v34.GRCh38.genes.bed.gz", false),
            eq("bed")
        );
        expect_that!(
            normalize_track_type("bed.gz", "gs://bucket/repeats.bed.gz", false),
            eq("bed")
        );
        expect_that!(normalize_track_type("vcf.gz", "gs://bucket/calls.vcf.gz", false), eq("vcf"));

        let yaml = r#"
meta:
  title: Obscured Repeats
  region: chr1:200917797-200917897
reference: gs://bucket/GRCh38.fa
view:
  max_height: 240
tracks:
  Tumor BAM:
    path: gs://bucket/tumor.bam
    max_height: 320
  Normal BAM:
    path: gs://bucket/normal.bam
  GENCODE v34 Genes:
    path: gs://bucket/gencode.v34.GRCh38.genes.bed.gz
    type: bed12
"#;
        let parsed = parse_tracks_yaml_str(yaml).unwrap();
        // 2 BAMs + 2 auto-synthesized Coverage tracks + 1 BED12 track = 5 tracks
        expect_that!(parsed.track_list.len(), eq(5));
        expect_that!(parsed.track_list[0].track_type, eq("bam"));
        expect_that!(parsed.track_list[0].max_height, eq(Some(320)));
        expect_that!(parsed.track_list[0].show_splice_junctions, eq(Some(true)));
        expect_that!(parsed.track_list[1].track_type, eq("coverage"));
        expect_that!(parsed.track_list[1].show_splice_junctions, eq(Some(true)));
        expect_that!(parsed.track_list[2].track_type, eq("bam"));
        expect_that!(parsed.track_list[2].max_height, eq(Some(240)));
        expect_that!(parsed.track_list[2].show_splice_junctions, eq(Some(true)));
        expect_that!(parsed.track_list[3].track_type, eq("coverage"));
        expect_that!(parsed.track_list[3].show_splice_junctions, eq(Some(true)));
        expect_that!(parsed.track_list[4].track_type, eq("bed"));

        // Multi-member gzip (bgzip-style concatenated gzip members) BED12 + BED4
        let mut bgz_bytes = Vec::new();
        {
            let mut enc1 = GzEncoder::new(&mut bgz_bytes, Compression::default());
            enc1.write_all(b"chr1\t200899838\t200926606\tKIF21B\t0\t-\t200899838\t200926606\t0\t2\t500,600,\t0,26168,\n")
                .unwrap();
            enc1.finish().unwrap();
        }
        {
            let mut enc2 = GzEncoder::new(&mut bgz_bytes, Compression::default());
            enc2.write_all(b"chr1\t200917800\t200917860\tSimpleRepeat\t10\t+\n").unwrap();
            enc2.finish().unwrap();
        }

        let bed_idx = BedInMemoryIndex::from_reader(MultiGzDecoder::new(&bgz_bytes[..])).unwrap();
        let hits = bed_idx.query_region("chr1", 200917797, 200917897, 100);
        expect_that!(hits.len(), eq(2));
        expect_that!(hits[0].chrom, eq("chr1"));
        expect_that!(hits[0].name, eq("KIF21B"));
        expect_that!(hits[0].blocks.len(), eq(2));
        expect_that!(hits[1].chrom, eq("chr1"));
        expect_that!(hits[1].name, eq("SimpleRepeat"));

        let feat_matches = bed_idx.search_features("KIF21B", "chr1", 10);
        expect_that!(feat_matches.len(), eq(1));
        expect_that!(feat_matches[0].chrom, eq("chr1"));

        // Gzipped unindexed VCF
        let mut vcf_gz = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut vcf_gz, Compression::default());
            enc.write_all(
                b"##fileformat=VCFv4.2\n\
                  #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tHG008_N\n\
                  chr1\t200917847\t.\tG\tGA\t42\tPASS\t.\tGT:DP\t0/1:35\n",
            )
            .unwrap();
            enc.finish().unwrap();
        }
        let vcf_idx = VcfInMemoryIndex::from_reader(MultiGzDecoder::new(&vcf_gz[..])).unwrap();
        expect_that!(vcf_idx.sample_name.as_deref(), eq(Some("HG008_N")));
        let vcf_hits = vcf_idx.query_region("chr1", 200917800, 200917900, 100);
        expect_that!(vcf_hits.len(), eq(1));
        expect_that!(vcf_hits[0].chrom, eq("chr1"));
        expect_that!(vcf_hits[0].vcf_pos, eq(200917847));
    }

    #[gtest]
    fn test_enforce_region_response_budget_progressive_stripping() {
        use crate::bam::ReadBaseModification;
        use crate::{enforce_region_response_budget, BamTrackData, RegionResponse};

        let make_heavy_read = |idx: usize, pos: u64| BamReadRecord {
            read_name: format!("read_{idx:05}"),
            flag: 0,
            pos,
            end_pos: pos + 150,
            mapq: 60,
            is_reverse: idx % 2 == 1,
            is_paired: true,
            is_proper_pair: true,
            is_duplicate: false,
            is_supplementary: false,
            mate_pos: Some(pos + 300),
            mate_ref_id: None,
            mate_contig: None,
            insert_size: 450,
            haplotype: Some(((idx % 2) + 1) as u8),
            phase_set: None,
            edit_distance: Some(1),
            read_group: Some("rg1".to_string()),
            sa_tag: None,
            aux_tags: Default::default(),
            has_methylation: true,
            base_mods: (0..20)
                .map(|m| ReadBaseModification {
                    pos: pos + m * 5,
                    canonical_base: 'C',
                    mod_code: "m".to_string(),
                    strand: '+',
                    prob: 240,
                })
                .collect(),
            cigar_summary: "150M".to_string(),
            read_len: 150,
            left_soft_clip: 10,
            left_soft_clip_bases: "ACGTACGTAC".to_string(),
            right_soft_clip: 10,
            right_soft_clip_bases: "TGCATGCATG".to_string(),
            spans: vec![AlignedSpan { start: pos, end: pos + 150, read_start: 0 }],
            mismatches: vec![ReadMismatch {
                pos: pos + 10,
                read_base: 'A',
                ref_base: 'G',
                qual: 35,
            }],
            insertions: Vec::new(),
            deletions: Vec::new(),
            ref_skips: Vec::new(),
            aligned_bases: Some("A".repeat(150)),
            aligned_quals: Some(vec![35u8; 150]),
            mean_base_qual: 35,
            row: 0,
        };

        let reads: Vec<BamReadRecord> =
            (0..300).map(|i| make_heavy_read(i, 1_000 + (i as u64) * 3)).collect();
        let mut resp = RegionResponse {
            contig: "chr1".to_string(),
            contig_length: 248_956_422,
            start: 1_001,
            end: 2_500,
            start_0based: 1_000,
            end_0based: 2_500,
            window_bp: 1_500,
            bam_tracks: vec![BamTrackData {
                track_index: 0,
                uri: "gs://bucket/heavy.bam".to_string(),
                resolved_path: "gs://bucket/heavy.bam".to_string(),
                file_name: "heavy.bam".to_string(),
                sample_name: "HG008".to_string(),
                inferred_assembly: Some("GRCh38".to_string()),
                track_contig_length: Some(248_956_422),
                rg_headers: std::collections::BTreeMap::new(),
                pg_headers: std::collections::BTreeMap::new(),
                data: BamRegionResult {
                    reads,
                    coverage: Vec::new(),
                    approx_coverage: Vec::new(),
                    splice_junctions: Vec::new(),
                    total_reads_in_region: 300,
                    sampled: false,
                    max_row: 30,
                    reads_skipped_zoom: false,
                },
            }],
            ..Default::default()
        };

        // 1. When max_bytes is generous (10 MiB), response is untouched.
        let unstripped = enforce_region_response_budget(&mut resp, 10 * 1024 * 1024).unwrap();
        expect_that!(resp.response_stripped, eq(false));
        expect_that!(resp.warnings.is_empty(), eq(true));
        expect_that!(resp.bam_tracks[0].data.reads.len(), eq(300));
        let full_size = unstripped.len();
        expect_that!(full_size, gt(200_000));

        // 2. Enforce a strict 60 KB budget: should strip sequences, downsample reads, set `sampled
        //    = true` and `response_stripped = true`, and prepend a warning.
        let budget = 60_000usize;
        let stripped_bytes = enforce_region_response_budget(&mut resp, budget).unwrap();
        expect_that!(stripped_bytes.len(), le(budget));
        expect_that!(resp.response_stripped, eq(true));
        expect_that!(resp.original_response_bytes, eq(full_size));
        expect_that!(resp.final_response_bytes, eq(stripped_bytes.len()));
        expect_that!(resp.bam_tracks[0].data.sampled, eq(true));
        expect_that!(resp.bam_tracks[0].data.reads.len(), lt(300));
        expect_that!(resp.bam_tracks[0].data.reads[0].aligned_bases.is_none(), eq(true));
        expect_that!(resp.warnings.is_empty(), eq(false));
        expect_that!(resp.warnings[0].contains("exceeded the"), eq(true));
    }

    #[gtest]
    fn test_bai_and_crai_approximate_coverage_estimation() {
        use crate::bam::{BaiChunk, BaiIndex, BaiRefIndex};

        // Construct a synthetic 4-tile chromosome (65,536 bp = 4 * 16,384 bp):
        // Tile 0 (0..16384): ~30x depth (~256 KB compressed at 0.52 B/bp)
        // Tile 1 (16384..32768): 0x centromere gap (intervals[1] == 0)
        // Tile 2 (32768..49152): ~60x CN=4 amplification (~512 KB compressed)
        // Tile 3 (49152..65536): ~30x depth (~256 KB compressed)
        let v0 = 10_000u64 << 16;
        let v0_end = (10_000u64 + 256_000) << 16;
        let v2 = v0_end;
        let v3 = (10_000u64 + 256_000 + 512_000) << 16;
        let v_end = (10_000u64 + 256_000 + 512_000 + 256_000) << 16;

        let bai = BaiIndex {
            refs: vec![BaiRefIndex {
                bins: vec![
                    (4681, vec![BaiChunk { cnk_beg: v0, cnk_end: v0_end }]),
                    (4683, vec![BaiChunk { cnk_beg: v2, cnk_end: v3 }]),
                    (4684, vec![BaiChunk { cnk_beg: v3, cnk_end: v_end }]),
                ],
                intervals: vec![v0, 0, v2, v3],
                meta_beg_vo: v0,
                meta_end_vo: v_end,
                n_mapped: 0,
                n_unmapped: 0,
                ..Default::default()
            }],
            bam_file_size: 1_200_000,
            calibrated_avg_read_bp: 150.0,
            calibrated_bytes_per_bp: 0.50,
        };

        let bins = bai.estimate_region_coverage(0, 65_536, 0, 65_536, 16);
        expect_that!(bins.len(), eq(4));
        // Tile 0: ~31.3x
        expect_that!(bins[0].start, eq(0));
        expect_that!(bins[0].end, eq(16_384));
        expect_that!(bins[0].depth, gt(25.0));
        expect_that!(bins[0].depth, lt(38.0));
        // Tile 1 (gap): 0x
        expect_that!(bins[1].depth, eq(0.0));
        // Tile 2 (amplification): ~2x Tile 0 (~62.5x)
        expect_that!(bins[2].depth, gt(55.0));
        expect_that!(bins[2].depth, lt(70.0));
        // Tile 3: ~31.3x
        expect_that!(bins[3].depth, gt(25.0));
        expect_that!(bins[3].depth, lt(38.0));
    }

    #[gtest]
    fn test_bam_extract_rg_and_pg_headers() {
        use crate::bam::BamHeader;

        let header_text = "\
@HD\tVN:1.6\tSO:coordinate\n\
@SQ\tSN:chr20\tLN:64444167\n\
@RG\tID:rg_revio_1\tSM:HG002\tPL:PACBIO\tPM:REVIO\tLB:libA\tDS:HiFi 5mC\n\
@PG\tID:pbmm2\tPN:pbmm2\tVN:1.13.1\tCL:pbmm2 align ref.fa in.bam out.bam --preset HIFI\n";
        let (rg_map, pg_map) = BamHeader::extract_rg_and_pg_headers(header_text);
        expect_that!(rg_map.len(), eq(1));
        expect_that!(pg_map.len(), eq(1));
        let rg_summary = rg_map.get("rg_revio_1").cloned().unwrap_or_default();
        expect_that!(rg_summary.contains("SM=HG002"), eq(true));
        expect_that!(rg_summary.contains("PL=PACBIO"), eq(true));
        expect_that!(rg_summary.contains("PM=REVIO"), eq(true));
        expect_that!(rg_summary.contains("DS=HiFi 5mC"), eq(true));

        let pg_summary = pg_map.get("pbmm2").cloned().unwrap_or_default();
        expect_that!(pg_summary.contains("PN=pbmm2"), eq(true));
        expect_that!(pg_summary.contains("VN=1.13.1"), eq(true));
        expect_that!(pg_summary.contains("CL=pbmm2 align"), eq(true));
    }

    #[gtest]
    fn test_tier1_aux_tags_and_track_spec_options() {
        use crate::bam::parse_aux_tags;
        use crate::presets::parse_tracks_yaml_str;

        // Build raw BAM auxiliary tags: SA:Z:chr20,10050000,+,80M40S,60,1;\0 + YC:Z:blue\0 +
        // AS:i:142
        let mut raw_aux = Vec::new();
        raw_aux.extend_from_slice(b"SAZchr20,10050000,+,80M40S,60,1;\0");
        raw_aux.extend_from_slice(b"YCZblue\0");
        raw_aux.extend_from_slice(b"ASi");
        raw_aux.extend_from_slice(&142i32.to_le_bytes());
        raw_aux.extend_from_slice(b"tpAP");

        let parsed = parse_aux_tags(&raw_aux);
        expect_that!(parsed.sa_tag.as_deref(), eq(Some("chr20,10050000,+,80M40S,60,1;")));
        expect_that!(parsed.aux_tags.get("YC").map(String::as_str), eq(Some("blue")));
        expect_that!(parsed.aux_tags.get("AS").map(String::as_str), eq(Some("142")));
        expect_that!(parsed.aux_tags.get("tp").map(String::as_str), eq(Some("P")));

        let yaml = r#"
meta:
  title: Tier 1 Options Test
  region: chr20:10,000,000-10,000,500
reference: gs://bucket/ref.fa
tracks:
  Tumor HiFi:
    path: gs://bucket/tumor.bam
    color: tag
    group: base
    tag: YC
    hide_small_indels_bp: 5
    quick_consensus: true
    quick_consensus_vaf: 25
    min_mapq: 20
    min_mapq_mode: dim
    hide_duplicates: true
    duplicates_mode: dim
    hide_supplementary: false
    supplementary_mode: hide
    link_supplementary: true
    show_all_bases: true
    show_soft_clips: true
    show_splice_junctions: true
"#;
        let cfg = parse_tracks_yaml_str(yaml).unwrap();
        let bam_spec = cfg.track_list.iter().find(|t| t.track_type == "bam").unwrap();
        expect_that!(bam_spec.color_mode.as_deref(), eq(Some("tag")));
        expect_that!(bam_spec.group_by.as_deref(), eq(Some("base")));
        expect_that!(bam_spec.custom_tag.as_deref(), eq(Some("YC")));
        expect_that!(bam_spec.hide_small_indels_bp, eq(Some(5)));
        expect_that!(bam_spec.quick_consensus, eq(Some(true)));
        expect_that!(bam_spec.quick_consensus_vaf, eq(Some(25)));
        expect_that!(bam_spec.min_mapq, eq(Some(20)));
        expect_that!(bam_spec.min_mapq_mode.as_deref(), eq(Some("dim")));
        expect_that!(bam_spec.hide_duplicates, eq(Some(true)));
        expect_that!(bam_spec.duplicates_mode.as_deref(), eq(Some("dim")));
        expect_that!(bam_spec.hide_supplementary, eq(Some(false)));
        expect_that!(bam_spec.supplementary_mode.as_deref(), eq(Some("hide")));
        expect_that!(bam_spec.link_supplementary, eq(Some(true)));
        expect_that!(bam_spec.show_all_bases, eq(Some(true)));
        expect_that!(bam_spec.show_soft_clips, eq(Some(true)));
        expect_that!(bam_spec.show_splice_junctions, eq(Some(true)));

        let multi_yaml = r#"
meta:
  subtitle: "BCR-ABL1 Split View"
  region: "chr9:130854000-130854400"
reference: gs://bucket/ref.fa
view:
  active_pane: 1
  panes:
    - region: "chr9:130854000-130854400"
      width_weight: 1.2
    - contig: "chr22"
      start: 23289000
      end: 23289400
      width_weight: 0.8
tracks:
  Tumor HiFi:
    path: gs://bucket/tumor.bam
"#;
        let multi_cfg = parse_tracks_yaml_str(multi_yaml).unwrap();
        expect_that!(multi_cfg.view.active_pane, eq(Some(1)));
        expect_that!(multi_cfg.view.panes.len(), eq(2));
        expect_that!(multi_cfg.view.panes[0].region.as_str(), eq("chr9:130854000-130854400"));
        expect_that!(multi_cfg.view.panes[1].contig.as_deref(), eq(Some("chr22")));
        expect_that!(multi_cfg.view.panes[1].start, eq(Some(23_289_000)));
        expect_that!(multi_cfg.view.panes[1].end, eq(Some(23_289_400)));
    }

    #[gtest]
    fn test_vcf_binned_call_density_in_memory_and_tbi_estimate() {
        use crate::bam::{BaiChunk, BaiIndex, BaiRefIndex};
        use crate::vcf::{TbiIndex, VcfInMemoryIndex};

        let raw_vcf = b"##fileformat=VCFv4.2\n\
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tHG008\n\
chr20\t100\t.\tA\tG\t50\tPASS\t.\tGT\t0/1\n\
chr20\t250\t.\tC\tCTAG\t50\tPASS\t.\tGT\t0/1\n\
chr20\t350\t.\tGTTA\tG\t50\tPASS\t.\tGT\t1/1\n\
chr20\t1200\t.\tT\tC\t50\tPASS\t.\tGT\t0/1\n";

        let idx = VcfInMemoryIndex::from_reader(&raw_vcf[..]).unwrap();
        let bins = idx.query_bins("chr20", 0, 2_000, 4);
        expect_that!(bins.len(), eq(4));
        // Bin 0: [0, 500) -> 3 calls (1 SNV at 99, 1 Ins at 249, 1 Del at 349)
        expect_that!(bins[0].start, eq(0));
        expect_that!(bins[0].end, eq(500));
        expect_that!(bins[0].count, eq(3));
        expect_that!(bins[0].snv_count, eq(1));
        expect_that!(bins[0].ins_count, eq(1));
        expect_that!(bins[0].del_count, eq(1));
        expect_that!(bins[0].is_approx, eq(false));
        // Bin 1: [500, 1000) -> 0 calls
        expect_that!(bins[1].count, eq(0));
        // Bin 2: [1000, 1500) -> 1 SNV at 1199
        expect_that!(bins[2].count, eq(1));
        expect_that!(bins[2].snv_count, eq(1));
        // Bin 3: [1500, 2000) -> 0 calls
        expect_that!(bins[3].count, eq(0));

        // Also verify TbiIndex::estimate_region_bins across a 65,536 bp synthetic contig
        let v0 = 1_000u64 << 16;
        let v1 = (1_000u64 + 4_200) << 16; // ~100 variants at 42 B/variant
        let v2 = v1; // 0 variants in tile 1
        let v3 = (1_000u64 + 4_200 + 8_400) << 16; // ~200 variants in tile 2
        let tbi = TbiIndex {
            names: vec!["chr20".to_string()],
            bai_like: BaiIndex {
                refs: vec![BaiRefIndex {
                    bins: vec![
                        (4681, vec![BaiChunk { cnk_beg: v0, cnk_end: v1 }]),
                        (4683, vec![BaiChunk { cnk_beg: v2, cnk_end: v3 }]),
                    ],
                    intervals: vec![v0, v1, v2, v3],
                    meta_beg_vo: 0,
                    meta_end_vo: 0,
                    n_mapped: 0,
                    n_unmapped: 0,
                    ..Default::default()
                }],
                bam_file_size: 0,
                calibrated_avg_read_bp: 150.0,
                calibrated_bytes_per_bp: 0.75,
            },
            vcf_file_size: 13_600,
            calibrated_bytes_per_variant: 42.0,
            ..Default::default()
        };
        let est_bins = tbi.estimate_region_bins("chr20", 65_536, 0, 65_536, 4);
        expect_that!(est_bins.len(), eq(4));
        expect_that!(est_bins[0].is_approx, eq(true));
        expect_that!(est_bins[0].count, eq(100));
        expect_that!(est_bins[1].count, eq(0));
        expect_that!(est_bins[2].count, eq(200));
        expect_that!(est_bins[3].count, eq(0));
    }

    #[gtest]
    fn test_bed_binned_density_and_coverage_in_memory_and_tbi_estimate() {
        let raw_bed = b"# header\n\
chr20\t100\t300\tiv1\n\
chr20\t200\t400\tiv2_overlapping\n\
chr20\t450\t600\tiv3_spanning_bins_0_and_1\n\
chr20\t1200\t1300\tiv4\n";

        let idx = BedInMemoryIndex::from_reader(&raw_bed[..]).unwrap();
        let bins = idx.query_bins("chr20", 0, 2_000, 4);
        expect_that!(bins.len(), eq(4));
        // Bin 0: [0, 500) -> overlapped by iv1 [100, 300), iv2 [200, 400), and iv3 [450, 500)
        // Union covered bases in [0, 500): [100, 400) (300 bp) + [450, 500) (50 bp) = 350 bp
        expect_that!(bins[0].start, eq(0));
        expect_that!(bins[0].end, eq(500));
        expect_that!(bins[0].count, eq(3));
        expect_that!(bins[0].covered_bp, eq(350));
        expect_that!(bins[0].is_approx, eq(false));
        // Bin 1: [500, 1000) -> overlapped by iv3 [500, 600) (100 bp)
        expect_that!(bins[1].count, eq(1));
        expect_that!(bins[1].covered_bp, eq(100));
        // Bin 2: [1000, 1500) -> overlapped by iv4 [1200, 1300) (100 bp)
        expect_that!(bins[2].count, eq(1));
        expect_that!(bins[2].covered_bp, eq(100));
        // Bin 3: [1500, 2000) -> 0 intervals
        expect_that!(bins[3].count, eq(0));
        expect_that!(bins[3].covered_bp, eq(0));
    }

    #[gtest]
    fn test_gff3_and_gtf_hierarchical_gene_assembly_and_search() {
        expect_that!(
            infer_track_type_from_uri("gs://bucket/gencode.v44.annotation.gff3.gz"),
            eq("bed")
        );
        expect_that!(infer_track_type_from_uri("gs://bucket/genes.gtf.gz"), eq("bed"));
        expect_that!(normalize_track_type("gff3", "gs://bucket/annot.gff3.gz", false), eq("bed"));
        expect_that!(normalize_track_type("gtf", "gs://bucket/annot.gtf", false), eq("bed"));

        // GFF3 with chromosome landmark (ignored), gene, mRNA, 3 exons, and CDS sub-intervals
        let gff3_data = b"##gff-version 3\n\
chr17\tGRCh38\tchromosome\t1\t83257441\t.\t.\t.\tID=chromosome:chr17\n\
chr17\tHAVANA\tgene\t7661779\t7687550\t.\t-\t.\tID=gene:ENSG00000141510;Name=TP53;biotype=protein_coding\n\
chr17\tHAVANA\tmRNA\t7661779\t7687550\t.\t-\t.\tID=transcript:ENST00000269305;Parent=gene:ENSG00000141510;transcript_name=TP53-201\n\
chr17\tHAVANA\texon\t7661779\t7669690\t.\t-\t.\tID=exon:1;Parent=transcript:ENST00000269305\n\
chr17\tHAVANA\tCDS\t7668402\t7669690\t.\t-\t0\tID=cds:1;Parent=transcript:ENST00000269305\n\
chr17\tHAVANA\texon\t7673535\t7673608\t.\t-\t.\tID=exon:2;Parent=transcript:ENST00000269305\n\
chr17\tHAVANA\tCDS\t7673535\t7673608\t.\t-\t0\tID=cds:2;Parent=transcript:ENST00000269305\n\
chr17\tHAVANA\texon\t7687377\t7687550\t.\t-\t.\tID=exon:3;Parent=transcript:ENST00000269305\n\
chr17\tHAVANA\tCDS\t7687377\t7687490\t.\t-\t0\tID=cds:3;Parent=transcript:ENST00000269305\n";

        let gff_idx = BedInMemoryIndex::from_reader(&gff3_data[..]).unwrap();
        let gff_hits = gff_idx.query_region("chr17", 7_660_000, 7_690_000, 50);
        expect_that!(gff_hits.len(), eq(1));
        expect_that!(gff_hits[0].name, eq("TP53"));
        expect_that!(gff_hits[0].pos, eq(7_661_778));
        expect_that!(gff_hits[0].end_pos, eq(7_687_550));
        expect_that!(gff_hits[0].strand.as_deref(), eq(Some("-")));
        expect_that!(gff_hits[0].feature_type.as_deref(), eq(Some("mRNA")));
        expect_that!(gff_hits[0].gene_id.as_deref(), eq(Some("ENSG00000141510")));
        expect_that!(gff_hits[0].transcript_id.as_deref(), eq(Some("ENST00000269305")));
        expect_that!(gff_hits[0].biotype.as_deref(), eq(Some("protein_coding")));
        expect_that!(gff_hits[0].thick_start, eq(Some(7_668_401)));
        expect_that!(gff_hits[0].thick_end, eq(Some(7_687_490)));
        expect_that!(
            gff_hits[0].blocks,
            eq(&vec![
                [7_661_778u64, 7_669_690u64],
                [7_673_534u64, 7_673_608u64],
                [7_687_376u64, 7_687_550u64],
            ])
        );

        // Search works by gene symbol, gene_id, and transcript_id
        expect_that!(gff_idx.search_features("TP53", "chr17", 10).len(), eq(1));
        expect_that!(gff_idx.search_features("ENSG00000141510", "chr17", 10).len(), eq(1));
        expect_that!(gff_idx.search_features("ENST00000269305", "chr17", 10).len(), eq(1));

        // GTF format with only `exon` and `CDS` rows (implicit transcript assembly)
        let gtf_data = b"chr20\tENSEMBL\texon\t1001\t1200\t.\t+\t.\tgene_id \"ENSG000001\"; transcript_id \"ENST000001\"; gene_name \"JAG1\"; gene_biotype \"protein_coding\";\n\
chr20\tENSEMBL\tCDS\t1051\t1200\t.\t+\t0\tgene_id \"ENSG000001\"; transcript_id \"ENST000001\"; gene_name \"JAG1\";\n\
chr20\tENSEMBL\texon\t1501\t1800\t.\t+\t.\tgene_id \"ENSG000001\"; transcript_id \"ENST000001\"; gene_name \"JAG1\";\n\
chr20\tENSEMBL\tCDS\t1501\t1700\t.\t+\t0\tgene_id \"ENSG000001\"; transcript_id \"ENST000001\"; gene_name \"JAG1\";\n";

        let gtf_idx = BedInMemoryIndex::from_reader(&gtf_data[..]).unwrap();
        let gtf_hits = gtf_idx.query_region("chr20", 900, 2000, 50);
        expect_that!(gtf_hits.len(), eq(1));
        expect_that!(gtf_hits[0].name, eq("JAG1"));
        expect_that!(gtf_hits[0].pos, eq(1000));
        expect_that!(gtf_hits[0].end_pos, eq(1800));
        expect_that!(gtf_hits[0].thick_start, eq(Some(1050)));
        expect_that!(gtf_hits[0].thick_end, eq(Some(1700)));
        expect_that!(gtf_hits[0].blocks, eq(&vec![[1000u64, 1200u64], [1500u64, 1800u64]]));
    }

    #[gtest]
    fn test_csi_index_for_bam_and_tabix_including_large_chromosomes() {
        use crate::bam::{reg2bins, reg2bins_csi, BaiIndex};
        use crate::vcf::TbiIndex;
        use byteorder::{LittleEndian, WriteBytesExt};

        // Verify reg2bins_csi(14, 5) matches reg2bins exactly
        expect_that!(
            reg2bins_csi(10_000_000, 10_050_000, 14, 5),
            eq(&reg2bins(10_000_000, 10_050_000))
        );

        // Build a synthetic CSIv1 index with depth=6 (supports chromosomes up to 4 Gb > 512 Mb!)
        // and Tabix aux metadata containing contig name "chr1_large\0".
        let min_shift: i32 = 14;
        let depth: i32 = 6;
        let mut aux = Vec::new();
        let contig_names_bytes = b"chr1_large\0";
        aux.write_i32::<LittleEndian>(2).unwrap(); // format = generic/VCF
        aux.write_i32::<LittleEndian>(1).unwrap(); // col_seq
        aux.write_i32::<LittleEndian>(4).unwrap(); // col_beg
        aux.write_i32::<LittleEndian>(5).unwrap(); // col_end
        aux.write_i32::<LittleEndian>(b'#' as i32).unwrap(); // meta
        aux.write_i32::<LittleEndian>(0).unwrap(); // skip
        aux.write_i32::<LittleEndian>(contig_names_bytes.len() as i32).unwrap(); // l_nm
        aux.extend_from_slice(contig_names_bytes);

        // Leaf bin for coordinate 600,000,000 (> 512 Mb!) at min_shift=14, depth=6:
        // csi_bin_first(6) = ((1 << 18) - 1) / 7 = 37449
        let target_coord: u64 = 600_000_000;
        let leaf_bin: u32 = 37449 + ((target_coord >> 14) as u32);
        let cnk_beg: u64 = 5_000 << 16;
        let cnk_end: u64 = 6_200 << 16;

        let mut csi_raw = Vec::new();
        csi_raw.extend_from_slice(b"CSI\x01");
        csi_raw.write_i32::<LittleEndian>(min_shift).unwrap();
        csi_raw.write_i32::<LittleEndian>(depth).unwrap();
        csi_raw.write_i32::<LittleEndian>(aux.len() as i32).unwrap();
        csi_raw.extend_from_slice(&aux);
        csi_raw.write_i32::<LittleEndian>(1).unwrap(); // n_ref = 1
        csi_raw.write_i32::<LittleEndian>(1).unwrap(); // n_bin = 1
        csi_raw.write_u32::<LittleEndian>(leaf_bin).unwrap();
        csi_raw.write_u64::<LittleEndian>(cnk_beg).unwrap(); // loffset
        csi_raw.write_i32::<LittleEndian>(1).unwrap(); // n_chunk = 1
        csi_raw.write_u64::<LittleEndian>(cnk_beg).unwrap();
        csi_raw.write_u64::<LittleEndian>(cnk_end).unwrap();

        // Compress with gzip (as CSI files are BGZF/gzip compressed on disk)
        let mut csi_gz = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut csi_gz, Compression::default());
            enc.write_all(&csi_raw).unwrap();
            enc.finish().unwrap();
        }

        // 1. Parse via BaiIndex::parse (BAM CSI path)
        let bai_csi = BaiIndex::parse(&csi_gz).unwrap();
        expect_that!(bai_csi.refs.len(), eq(1));
        expect_that!(bai_csi.refs[0].min_shift, eq(14));
        expect_that!(bai_csi.refs[0].depth, eq(6));
        let chunks = bai_csi.query_chunks(0, 600_000_100, 600_005_000);
        expect_that!(chunks.len(), eq(1));
        expect_that!(chunks[0].cnk_beg, eq(cnk_beg));
        expect_that!(chunks[0].cnk_end, eq(cnk_end));

        // 2. Parse via TbiIndex::parse_bytes (VCF / BED / GFF3 / GTF CSI path)
        let tbi_csi = TbiIndex::parse_bytes(&csi_gz).unwrap();
        expect_that!(tbi_csi.names, eq(&vec!["chr1_large".to_string()]));
        expect_that!(tbi_csi.find_contig_id("chr1_large"), eq(Some(0)));
        let tbi_chunks = tbi_csi.bai_like.query_chunks(0, 600_000_100, 600_005_000);
        expect_that!(tbi_chunks.len(), eq(1));
        expect_that!(tbi_chunks[0].cnk_beg, eq(cnk_beg));
    }

    #[gtest]
    fn test_vcf_info_schema_and_deepsomatic_type_filtering_metadata() {
        use crate::presets::parse_tracks_yaml_str;
        use crate::vcf::{parse_vcf_info_header_line, VcfInMemoryIndex};

        let header_meta = parse_vcf_info_header_line(
            "##INFO=<ID=AF,Number=A,Type=Float,Description=\"Allele Frequency\">",
        )
        .unwrap();
        expect_that!(header_meta.id, eq("AF"));
        expect_that!(header_meta.number, eq("A"));
        expect_that!(header_meta.field_type, eq("Float"));
        expect_that!(header_meta.description, eq("Allele Frequency"));

        // VCF with declared ##INFO lines plus undeclared DeepSomatic `type=somatic|germline|ref`
        let vcf_bytes = b"##fileformat=VCFv4.2\n\
##INFO=<ID=AF,Number=A,Type=Float,Description=\"Allele Frequency\">\n\
##INFO=<ID=TLOD,Number=1,Type=Float,Description=\"Log odds of tumor variant\">\n\
##INFO=<ID=SOMATIC,Number=0,Type=Flag,Description=\"Somatic mutation\">\n\
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tHG008_T\n\
chr20\t1000\t.\tA\tG\t62.5\tPASS\ttype=somatic;AF=0.32;TLOD=18.4;DP=58;SOMATIC\tGT:GQ:AD:VAF\t0/1:60:39,19:0.327\n\
chr20\t1100\t.\tC\tT\t99.0\tPASS\ttype=germline;AF=0.51;DP=64\tGT:DP:GQ\t0/1:64:99\n\
chr20\t1200\t.\tG\tT\t12.0\tRefCall\ttype=ref;AF=0.02;DP=40\tGT:DP:GQ\t0/0:40:15\n";

        let idx = VcfInMemoryIndex::from_reader(&vcf_bytes[..]).unwrap();
        // `type` should be placed first in `info_schema` with its observed values
        expect_that!(idx.info_schema.is_empty(), eq(false));
        expect_that!(idx.info_schema[0].id, eq("type"));
        expect_that!(idx.info_schema[0].field_type, eq("String"));
        expect_that!(
            idx.info_schema[0].observed_values,
            eq(&vec!["somatic".to_string(), "germline".to_string(), "ref".to_string()])
        );
        expect_that!(idx.has_qual, eq(true));
        // `PASS` is not listed: the frontend always offers it alongside these IDs.
        expect_that!(idx.filter_ids, eq(&vec!["RefCall".to_string()]));
        expect_that!(idx.format_schema.iter().any(|m| m.id == "GT"), eq(true));
        expect_that!(idx.format_schema.iter().any(|m| m.id == "GQ"), eq(true));
        expect_that!(idx.format_schema.iter().any(|m| m.id == "DP"), eq(true));
        expect_that!(idx.format_schema.iter().any(|m| m.id == "AD"), eq(true));

        // Sites-only PoN VCF with QUAL=. and FILTER=. and only INFO/AF
        let pon_vcf = b"##fileformat=VCFv4.2\n\
##INFO=<ID=AF,Number=A,Type=Float,Description=\"Allele Frequency\">\n\
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
chr20\t2000\t.\tA\tG\t.\t.\tAF=0.12\n";
        let pon_idx = VcfInMemoryIndex::from_reader(&pon_vcf[..]).unwrap();
        expect_that!(pon_idx.has_qual, eq(false));
        expect_that!(pon_idx.format_schema.is_empty(), eq(true));
        expect_that!(pon_idx.filter_ids.is_empty(), eq(true));
        expect_that!(pon_idx.info_schema.len(), eq(1));
        expect_that!(pon_idx.info_schema[0].id, eq("AF"));

        let variants = idx.query_region("chr20", 900, 1300, 50);
        expect_that!(variants.len(), eq(3));
        expect_that!(variants[0].info_fields.get("type").map(String::as_str), eq(Some("somatic")));
        expect_that!(variants[0].info_fields.get("AF").map(String::as_str), eq(Some("0.32")));
        expect_that!(variants[0].info_fields.get("TLOD").map(String::as_str), eq(Some("18.4")));
        expect_that!(variants[0].info_fields.get("SOMATIC").map(String::as_str), eq(Some("true")));
        expect_that!(variants[0].format_fields.get("GT").map(String::as_str), eq(Some("0/1")));
        expect_that!(variants[0].format_fields.get("GQ").map(String::as_str), eq(Some("60")));
        expect_that!(variants[0].format_fields.get("AD").map(String::as_str), eq(Some("39,19")));
        expect_that!(variants[0].format_fields.get("VAF").map(String::as_str), eq(Some("0.327")));
        // Fallback INFO/DP when FORMAT/DP is absent:
        expect_that!(variants[0].dp.as_deref(), eq(Some("58")));
        expect_that!(variants[1].info_fields.get("type").map(String::as_str), eq(Some("germline")));
        expect_that!(variants[2].info_fields.get("type").map(String::as_str), eq(Some("ref")));

        // Verify YAML TrackSpec round-tripping for VCF filtering options
        let yaml = r#"
meta:
  title: DeepSomatic Training Truth
  region: chr20:1000-2000
reference: gs://bucket/GRCh38.fa
tracks:
  DeepSomatic Truth VCF:
    path: gs://bucket/HG008_truth.vcf.gz
    vcf_color_mode: info_type
    vcf_filter_action: dim
    vcf_filter_status: pass
    vcf_variant_types: "SNV,Insertion"
    vcf_genotype_filter: het
    vcf_min_qual: 30
    vcf_min_af: 0.05
    vcf_max_af: 0.95
    vcf_min_dp: 20
    vcf_min_gq: 25
    vcf_min_indel_bp: 1
    vcf_max_indel_bp: 50
    vcf_info_type: "somatic,germline"
    vcf_info_filters: '[{"id":"TLOD","mode":"numeric","min":6.3,"max":null}]'
    vcf_format_filters: '[{"id":"GQ","mode":"numeric","min":30,"max":null}]'
"#;
        let parsed = parse_tracks_yaml_str(yaml).unwrap();
        expect_that!(parsed.track_list.len(), eq(1));
        let spec = &parsed.track_list[0];
        expect_that!(spec.vcf_color_mode.as_deref(), eq(Some("info_type")));
        expect_that!(spec.vcf_filter_action.as_deref(), eq(Some("dim")));
        expect_that!(spec.vcf_filter_status.as_deref(), eq(Some("pass")));
        expect_that!(spec.vcf_variant_types.as_deref(), eq(Some("SNV,Insertion")));
        expect_that!(spec.vcf_genotype_filter.as_deref(), eq(Some("het")));
        expect_that!(spec.vcf_min_qual, eq(Some(30.0)));
        expect_that!(spec.vcf_min_af, eq(Some(0.05)));
        expect_that!(spec.vcf_max_af, eq(Some(0.95)));
        expect_that!(spec.vcf_min_dp, eq(Some(20)));
        expect_that!(spec.vcf_min_gq, eq(Some(25)));
        expect_that!(spec.vcf_min_indel_bp, eq(Some(1)));
        expect_that!(spec.vcf_max_indel_bp, eq(Some(50)));
        expect_that!(spec.vcf_info_type.as_deref(), eq(Some("somatic,germline")));
        expect_that!(
            spec.vcf_info_filters.as_deref(),
            eq(Some(r#"[{"id":"TLOD","mode":"numeric","min":6.3,"max":null}]"#))
        );
        expect_that!(
            spec.vcf_format_filters.as_deref(),
            eq(Some(r#"[{"id":"GQ","mode":"numeric","min":30,"max":null}]"#))
        );
    }

    #[gtest]
    fn test_rnaseq_spliced_intron_not_counted_as_deletion() {
        use flate2::write::DeflateEncoder;

        let build_bgzf_block = |uncompressed: &[u8]| -> Vec<u8> {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(uncompressed).unwrap();
            let cdata = enc.finish().unwrap();
            let total_block_len = 18 + cdata.len() + 8;
            let bsize = (total_block_len - 1) as u16;
            let mut block = Vec::with_capacity(total_block_len);
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&cdata);
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&(uncompressed.len() as u32).to_le_bytes());
            block
        };

        let mut uncomp = Vec::new();
        uncomp.extend_from_slice(b"BAM\x01");
        let hdr_text = b"@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr20\tLN:1000\n";
        uncomp.extend_from_slice(&(hdr_text.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(hdr_text);
        uncomp.extend_from_slice(&1i32.to_le_bytes());
        let cname = b"chr20\0";
        uncomp.extend_from_slice(&(cname.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(cname);
        uncomp.extend_from_slice(&1000i32.to_le_bytes());

        // Construct a single spliced RNA-seq read at pos=0 (0-based):
        // CIGAR: 4M 2D 4M 10N 4M
        // - [0, 4): 4M (match)
        // - [4, 6): 2D (true deletion -> counted in `deletions` and `coverage[i].del`)
        // - [6, 10): 4M (match)
        // - [10, 20): 10N (spliced intron -> recorded in `ref_skips` & `splice_junctions`, NOT in
        //   `deletions` or `coverage[i].del`)
        // - [20, 24): 4M (match)
        let rname = b"rnaseq_read\0";
        let cigar_ops: [u32; 5] = [
            (4 << 4) | 0,  // 4M
            (2 << 4) | 2,  // 2D
            (4 << 4) | 0,  // 4M
            (10 << 4) | 3, // 10N
            (4 << 4) | 0,  // 4M
        ];
        let l_seq: i32 = 12; // 4 + 4 + 4 = 12 bases ("ACGTACGTACGT")
        let packed_seq: [u8; 6] = [0x12, 0x48, 0x12, 0x48, 0x12, 0x48];
        let quals: [u8; 12] = [30; 12];
        let mut rec = Vec::new();
        rec.extend_from_slice(&0i32.to_le_bytes()); // refID = 0
        rec.extend_from_slice(&0i32.to_le_bytes()); // pos = 0
        rec.push(rname.len() as u8);
        rec.push(60u8); // mapq = 60
        rec.extend_from_slice(&4681u16.to_le_bytes()); // bin
        rec.extend_from_slice(&(cigar_ops.len() as u16).to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes()); // flag = 0
        rec.extend_from_slice(&l_seq.to_le_bytes());
        rec.extend_from_slice(&(-1i32).to_le_bytes()); // next_refID
        rec.extend_from_slice(&(-1i32).to_le_bytes()); // next_pos
        rec.extend_from_slice(&0i32.to_le_bytes()); // tlen
        rec.extend_from_slice(rname);
        for op in cigar_ops {
            rec.extend_from_slice(&op.to_le_bytes());
        }
        rec.extend_from_slice(&packed_seq);
        rec.extend_from_slice(&quals);

        let rec_uncomp_offset = uncomp.len();
        uncomp.extend_from_slice(&(rec.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(&rec);

        let mut bgzf_bytes = build_bgzf_block(&uncomp);
        bgzf_bytes.extend_from_slice(&build_bgzf_block(&[]));

        let mut bai_bytes = Vec::new();
        bai_bytes.extend_from_slice(b"BAI\x01");
        bai_bytes.extend_from_slice(&1i32.to_le_bytes()); // n_ref = 1
        bai_bytes.extend_from_slice(&1i32.to_le_bytes()); // n_bin = 1
        bai_bytes.extend_from_slice(&4681u32.to_le_bytes()); // bin 4681
        bai_bytes.extend_from_slice(&1i32.to_le_bytes()); // n_chunk = 1
        bai_bytes.extend_from_slice(&(rec_uncomp_offset as u64).to_le_bytes()); // cnk_beg
        bai_bytes.extend_from_slice(&(uncomp.len() as u64).to_le_bytes()); // cnk_end
        bai_bytes.extend_from_slice(&0i32.to_le_bytes()); // n_intv = 0

        let tmp_dir = std::env::temp_dir();
        let bam_path = tmp_dir.join("test_rnaseq_intron.bam");
        std::fs::write(&bam_path, &bgzf_bytes).unwrap();
        let bam_uri = bam_path.to_str().unwrap();

        let mut reader = crate::bgzf::BgzfReader::open(bam_uri).unwrap();
        let hdr = crate::bam::read_bam_header(&mut reader).unwrap();
        expect_that!(hdr.contigs.len(), eq(1));
        let bai = crate::bam::BaiIndex::parse(&bai_bytes).unwrap();
        let ref_seq = "ACGTACGTACGTACGTACGTACGTACGT";

        let res = crate::bam::query_bam_region(&mut reader, &bai, 0, 0, 24, ref_seq, 100).unwrap();
        expect_that!(res.reads.len(), eq(1));
        let read = &res.reads[0];
        expect_that!(read.spans.len(), eq(3));
        expect_that!(read.deletions.len(), eq(1));
        expect_that!(read.deletions[0].start, eq(4));
        expect_that!(read.deletions[0].end, eq(6));
        expect_that!(read.ref_skips.len(), eq(1));
        expect_that!(read.ref_skips[0].start, eq(10));
        expect_that!(read.ref_skips[0].end, eq(20));
        expect_that!(res.splice_junctions.len(), eq(1));
        expect_that!(res.splice_junctions[0].start, eq(10));
        expect_that!(res.splice_junctions[0].end, eq(20));
        expect_that!(res.splice_junctions[0].count, eq(1));

        // Verify that the 2D region [4, 6) has del=1. `depth` counts aligned bases only, so a read
        // spanning the position with a deletion adds to `del` and not to `depth`.
        for pos in 4..6usize {
            expect_that!(res.coverage[pos].del, eq(1));
            expect_that!(res.coverage[pos].depth, eq(0));
            expect_that!(res.coverage[pos].mean_qual, eq(0));
        }
        // Verify that the 10N intron region [10, 20) has del=0 and depth=0
        for pos in 10..20usize {
            expect_that!(res.coverage[pos].del, eq(0));
            expect_that!(res.coverage[pos].depth, eq(0));
            expect_that!(res.coverage[pos].mean_qual, eq(0));
        }
        // Verify that aligned match positions have mean_qual=30 and window-clipped aligned_quals
        for pos in (0..4usize).chain(6..10usize).chain(20..24usize) {
            expect_that!(res.coverage[pos].mean_qual, eq(30));
        }
        expect_that!(read.aligned_bases.is_none(), eq(true));
        expect_that!(
            read.aligned_quals.as_ref(),
            eq(Some(&vec![
                30, 30, 30, 30, 0xFF, 0xFF, 30, 30, 30, 30, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0xFF, 0xFF, 30, 30, 30, 30
            ]))
        );

        // Verify sub-window [2, 8) clips aligned_quals strictly to the 6-bp viewport overlap
        let sub_res =
            crate::bam::query_bam_region(&mut reader, &bai, 0, 2, 8, &ref_seq[2..8], 100).unwrap();
        expect_that!(sub_res.reads.len(), eq(1));
        expect_that!(
            sub_res.reads[0].aligned_quals.as_ref(),
            eq(Some(&vec![30, 30, 0xFF, 0xFF, 30, 30]))
        );

        let _ = std::fs::remove_file(&bam_path);
    }

    #[gtest]
    fn test_s3_uri_resolution_and_rnaseq_preset() {
        expect_that!(
            to_https_s3_url(
                "s3://giab/release/AshkenazimTrio/HG002_NA24385_son/NISTv4.2.1/GRCh38/HG002.vcf.gz"
            )
            .as_deref(),
            eq(Some(
                "https://giab.s3.amazonaws.com/release/AshkenazimTrio/HG002_NA24385_son/NISTv4.2.1/GRCh38/HG002.vcf.gz"
            ))
        );
        expect_that!(
            to_https_s3_url("s3://my.dotted.bucket/path/to/file.bam").as_deref(),
            eq(Some("https://s3.amazonaws.com/my.dotted.bucket/path/to/file.bam"))
        );
        expect_that!(
            to_https_s3_url("https://ngi-igenomes.s3.eu-west-1.amazonaws.com/igenomes/test.vcf.gz")
                .as_deref(),
            eq(Some("https://ngi-igenomes.s3.eu-west-1.amazonaws.com/igenomes/test.vcf.gz"))
        );
        expect_that!(to_https_s3_url("gs://deepvariant/file.bam").is_none(), eq(true));

        expect_that!(
            to_https_remote_url("gs://deepvariant/file.bam"),
            eq(&Some(("https://storage.googleapis.com/deepvariant/file.bam".to_string(), true)))
        );
        expect_that!(
            to_https_remote_url("s3://1000genomes/data/NA12878.cram"),
            eq(&Some((
                "https://1000genomes.s3.amazonaws.com/data/NA12878.cram".to_string(),
                false
            )))
        );
        expect_that!(is_direct_http_uri("s3://1000genomes/data/NA12878.cram"), eq(true));
        expect_that!(is_direct_http_uri("gs://deepvariant/file.bam"), eq(false));
        expect_that!(to_https_remote_url("http://example.com/file.bam").is_none(), eq(true));
        expect_that!(
            to_https_remote_url("https://example.com/file.bam"),
            eq(&Some(("https://example.com/file.bam".to_string(), false)))
        );
        expect_that!(
            normalize_gcs_path("s3://1000genomes/data/NA12878.cram"),
            eq("s3://1000genomes/data/NA12878.cram")
        );
        expect_that!(
            to_display_uri("s3://1000genomes/data/NA12878.cram"),
            eq("s3://1000genomes/data/NA12878.cram")
        );

        // SSRF URL validation tests.
        expect_that!(
            crate::gcs_io::validate_remote_https_url("http://8.8.8.8/file.bam").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://localhost/file.bam").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://127.0.0.1/file.bam").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://169.254.169.254/computeMetadata/v1/")
                .is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://10.0.0.1/secret").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://[::1]/secret").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://[::ffff:127.0.0.1]/secret").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://metadata.google.internal/v1")
                .is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://user@8.8.8.8/file.bam").is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_remote_https_url("https://8.8.8.8/file.bam").is_ok(),
            eq(true)
        );

        // Local file access policy tests.
        let tmp_dir = std::env::temp_dir().join("spindle_local_policy_test");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let allowed_file = tmp_dir.join("ok.txt");
        std::fs::write(&allowed_file, b"ok").unwrap();
        let allowed_str = allowed_file.to_string_lossy().to_string();
        expect_that!(
            crate::gcs_io::validate_local_file_path_with_policy(
                &allowed_str,
                &crate::gcs_io::LocalFileAccessPolicy::DenyAll,
            )
            .is_err(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_local_file_path_with_policy(
                &allowed_str,
                &crate::gcs_io::LocalFileAccessPolicy::AllowDir(tmp_dir.clone()),
            )
            .is_ok(),
            eq(true)
        );
        expect_that!(
            crate::gcs_io::validate_local_file_path_with_policy(
                "/etc/passwd",
                &crate::gcs_io::LocalFileAccessPolicy::AllowDir(tmp_dir.clone()),
            )
            .is_err(),
            eq(true)
        );
        let _ = std::fs::remove_file(&allowed_file);
        let _ = std::fs::remove_dir(&tmp_dir);

        let presets = default_presets();
        let rnaseq = presets.iter().find(|p| p.id == "hg005_illumina_rnaseq_grch38");
        expect_that!(rnaseq.is_some(), eq(true));
        let rnaseq = rnaseq.unwrap();
        expect_that!(
            rnaseq.bam_uris,
            eq(&vec![
                "gs://deepvariant/case_studies/alignments/linear/HG005/HG005.illumina_mrna.grch38.bam"
                    .to_string()
            ])
        );
        expect_that!(rnaseq.default_contig, eq("chr20"));
        expect_that!(rnaseq.default_start, eq(408400));
        expect_that!(rnaseq.default_end, eq(411000));

        let tutorial = presets.iter().find(|p| p.id == "interactive_tutorial");
        expect_that!(tutorial.is_some(), eq(true));
        let tutorial = tutorial.unwrap();
        expect_that!(tutorial.bookmarks.len(), eq(7));
        expect_that!(tutorial.bookmarks[2].sv_view, eq(Some(true)));
        expect_that!(tutorial.bookmarks[2].panes.len(), eq(2));
        expect_that!(
            tutorial.view.as_ref().and_then(|v| v.sidebar_tab.as_deref()),
            eq(Some("bookmarks"))
        );
        expect_that!(tutorial.bam_uris.len(), eq(3));
        expect_that!(tutorial.bigwig_uris.len(), eq(1));
        expect_that!(tutorial.vcf_uris.len(), eq(1));
        expect_that!(tutorial.bed_uris.len(), eq(2));
    }

    #[gtest]
    fn test_parse_yaml_min_splice_junction_reads_propagation() {
        let yaml = r#"
meta:
  subtitle: "RNA-seq test"
  region: "chr20:408400-411000"
reference: "gs://deepvariant/case_studies/references/GRCh38.no_alt_analysis_set.fa"
view:
  min_splice_junction_reads: 5
  ref_strand: "-"
  show_cytobands: false
tracks:
  "HG005 RNA-seq":
    path: "gs://deepvariant/case_studies/alignments/linear/HG005/HG005.illumina_mrna.grch38.bam"
    type: "bam"
    min_splice_junction_reads: 10
"#;
        let cfg = parse_tracks_yaml_str(yaml).expect("parse YAML");
        expect_that!(cfg.view.min_splice_junction_reads, eq(Some(5)));
        expect_that!(cfg.view.ref_strand.as_deref(), eq(Some("-")));
        expect_that!(cfg.view.show_cytobands, eq(Some(false)));
        expect_that!(cfg.track_list.len(), eq(2));
        expect_that!(
            cfg.track_list.iter().all(|t| t.min_splice_junction_reads == Some(10)),
            eq(true)
        );
    }

    #[gtest]
    fn test_wasm_gcs_json_api_url_and_local_uri_and_engine() {
        expect_that!(
            to_https_gcs_json_api_url(
                "gs://deepvariant/pacbio-case-study-testdata/HG002.pfda_challenge.bam"
            )
            .as_deref(),
            eq(Some(
                "https://storage.googleapis.com/storage/v1/b/deepvariant/o/pacbio-case-study-testdata%2FHG002.pfda_challenge.bam?alt=media"
            ))
        );
        expect_that!(is_local_browser_uri("local://HG002.chr20.bam"), eq(true));
        expect_that!(is_local_browser_uri("gs://deepvariant/HG002.chr20.bam"), eq(false));
        expect_that!(normalize_gcs_path("local://HG002.chr20.bam"), eq("local://HG002.chr20.bam"));

        set_runtime_gcs_access_token(Some("  Bearer fake_token_123  ".to_string()));
        expect_that!(get_runtime_gcs_access_token().as_deref(), eq(Some("fake_token_123")));
        set_runtime_gcs_access_token(None);
        expect_that!(get_runtime_gcs_access_token().is_none(), eq(true));

        // Verify SpindleEngine synchronous query execution on local files
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let fa_path = format!("{tmp_dir}/engine_test_ref.fa");
        let fai_path = format!("{tmp_dir}/engine_test_ref.fa.fai");
        std::fs::write(&fa_path, b">chr20\nACGTACGTAC\nGTTGCATGCA\nTTAA\n").unwrap();
        std::fs::write(&fai_path, b"chr20\t24\t7\t10\t11\n").unwrap();

        let engine = SpindleEngine::new();
        let contigs_resp = engine
            .query_contigs(&ContigsQuery {
                fasta: fa_path.clone(),
                bam: String::new(),
                pangenome: String::new(),
            })
            .unwrap();
        expect_that!(contigs_resp.contigs.len(), eq(1));
        expect_that!(contigs_resp.contigs[0].name, eq("chr20"));
        expect_that!(contigs_resp.contigs[0].length, eq(24));

        let region_resp = engine.query_region_sync(&RegionQuery {
            fasta: fa_path,
            contig: "chr20".to_string(),
            start: 1,
            end: 10,
            max_reads: 500,
            ..Default::default()
        });
        expect_that!(region_resp.ref_seq, eq("ACGTACGTAC"));
        expect_that!(region_resp.telemetry.index_cache_hit, eq(true));
    }

    #[gtest]
    fn reference_assembly_inference_matches_contig_lengths_headers_and_uris() {
        use crate::{
            find_contig_length_in_pairs, infer_reference_assembly,
            vcf::parse_vcf_contig_header_line,
        };

        // 1. Exact contig-length fingerprinting (even when URI has no assembly name or misleading
        //    name)
        expect_that!(
            infer_reference_assembly(
                "gs://bucket/sample.bam",
                &[("chr20".to_string(), 64_444_167)],
                None
            )
            .as_deref(),
            eq(Some("GRCh38"))
        );
        expect_that!(
            infer_reference_assembly(
                "gs://bucket/sample.bam",
                &[("20".to_string(), 63_025_520)],
                None
            )
            .as_deref(),
            eq(Some("GRCh37"))
        );
        expect_that!(
            infer_reference_assembly(
                "gs://bucket/sample.bam",
                &[("chr20".to_string(), 66_210_255)],
                None
            )
            .as_deref(),
            eq(Some("CHM13v2.0"))
        );

        // 2. VCF ##contig header parsing & assembly hint
        let parsed =
            parse_vcf_contig_header_line("##contig=<ID=chr20,length=63025520,assembly=b37>")
                .unwrap();
        expect_that!(parsed.0, eq("chr20"));
        expect_that!(parsed.1, eq(Some(63_025_520)));
        expect_that!(parsed.2.as_deref(), eq(Some("b37")));

        // 3. URI fallback when no contig lengths are available (e.g. BED track)
        expect_that!(
            infer_reference_assembly(
                "gs://deepvariant/case-study-testdata/GRCh38_HG2-T2TQ100-V1.1_smvar.benchmark.bed",
                &[],
                None
            )
            .as_deref(),
            eq(Some("GRCh38"))
        );
        expect_that!(
            infer_reference_assembly("gs://bucket/hs37d5_confident.bed.gz", &[], None).as_deref(),
            eq(Some("GRCh37"))
        );
        expect_that!(
            infer_reference_assembly("gs://bucket/chm13v2.0_genes.bed.gz", &[], None).as_deref(),
            eq(Some("CHM13v2.0"))
        );

        // 4. Contig length lookup with chr20 <-> 20 normalization
        expect_that!(
            find_contig_length_in_pairs(&[("20".to_string(), 63_025_520)], "chr20"),
            eq(Some(63_025_520))
        );
    }

    #[gtest]
    fn test_vcf_multi_filter_header_and_semicolon_tokens_and_yaml() {
        use crate::presets::parse_tracks_yaml_str;
        use crate::vcf::{
            parse_vcf_filter_header_id, parse_vcf_format_header_line, VcfInMemoryIndex,
        };

        // 1. ##FILTER=<ID=...,Description="..."> header parsing (including commas and escaped
        //    quotes)
        expect_that!(
            parse_vcf_filter_header_id(
                r#"##FILTER=<ID=PON,Description="Panel of Normals, \"somatic\" filter">"#
            )
            .as_deref(),
            eq(Some("PON"))
        );
        // `PASS` parses (BCF needs it in its string dictionary) but is left out of `filter_ids`.
        expect_that!(
            parse_vcf_filter_header_id("##FILTER=<ID=PASS,Description=\"All filters passed\">")
                .as_deref(),
            eq(Some("PASS"))
        );
        expect_that!(
            parse_vcf_filter_header_id("##FILTER=<ID=.,Description=\"Missing\">").is_none(),
            eq(true)
        );

        // 2. ##FORMAT=<ID=...,Number=...,Type=...,Description="..."> header parsing
        let fmt_meta = parse_vcf_format_header_line(
            "##FORMAT=<ID=VAF,Number=A,Type=Float,Description=\"Variant Allele Frequency\">",
        )
        .unwrap();
        expect_that!(fmt_meta.id, eq("VAF"));
        expect_that!(fmt_meta.number, eq("A"));
        expect_that!(fmt_meta.field_type, eq("Float"));
        expect_that!(fmt_meta.description, eq("Variant Allele Frequency"));

        // 3. VcfInMemoryIndex preserves declared ##FILTER IDs (even if unseen in records) AND
        //    splits semicolon-delimited record FILTER values (e.g. `PON;GERMLINE`, `RefCall;LowGQ`)
        let vcf_bytes = b"##fileformat=VCFv4.2\n\
##FILTER=<ID=PON,Description=\"Panel of Normals\">\n\
##FILTER=<ID=GERMLINE,Description=\"Germline variant\">\n\
##FILTER=<ID=UNSEEN_HEADER_FILTER,Description=\"Declared in header only\">\n\
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE1\n\
chr20\t1000\t.\tA\tG\t80.0\tPASS\t.\tGT:GQ\t0/1:60\n\
chr20\t1100\t.\tC\tT\t25.0\tPON;GERMLINE\t.\tGT:GQ\t0/1:30\n\
chr20\t1200\t.\tG\tA\t10.0\tRefCall;LowGQ\t.\tGT:GQ\t0/0:12\n\
chr20\t1300\t.\tT\tC\t.\t.\t.\tGT:GQ\t0/1:40\n";

        let idx = VcfInMemoryIndex::from_reader(&vcf_bytes[..]).unwrap();
        expect_that!(
            idx.filter_ids,
            eq(&vec![
                "PON".to_string(),
                "GERMLINE".to_string(),
                "UNSEEN_HEADER_FILTER".to_string(),
                "RefCall".to_string(),
                "LowGQ".to_string(),
            ])
        );

        // 4. YAML TrackSpec parsing for `vcf_excluded_filters`
        let yaml = r#"
meta:
  title: VCF Excluded Filters Test
  region: chr20:1000-2000
reference: gs://bucket/GRCh38.fa
tracks:
  Somatic Calls:
    path: gs://bucket/somatic.vcf.gz
    vcf_excluded_filters: "PON,RefCall"
"#;
        let parsed = parse_tracks_yaml_str(yaml).unwrap();
        expect_that!(parsed.track_list.len(), eq(1));
        expect_that!(parsed.track_list[0].vcf_excluded_filters.as_deref(), eq(Some("PON,RefCall")));
    }

    #[gtest]
    fn test_engine_partial_track_errors_do_not_block_valid_tracks_and_bed_search() {
        use crate::engine::{BedSearchQuery, RegionQuery, SpindleEngine};

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let fa_path = format!("{tmp_dir}/partial_err_ref.fa");
        let fai_path = format!("{tmp_dir}/partial_err_ref.fa.fai");
        let bed_path = format!("{tmp_dir}/partial_err_genes.bed");
        let vcf_path = format!("{tmp_dir}/partial_err_calls.vcf");
        let bw_path = format!("{tmp_dir}/partial_err_signal.bw");

        std::fs::write(&fa_path, b">chr20\nACGTACGTAC\nGTTGCATGCA\nTTAA\n").unwrap();
        std::fs::write(&fai_path, b"chr20\t24\t7\t10\t11\n").unwrap();
        std::fs::write(&bed_path, b"chr20\t2\t18\tTP53_TEST\t900\t+\t4\t16\t0\t2\t4,6,\t0,10,\n")
            .unwrap();
        std::fs::write(
            &vcf_path,
            b"##fileformat=VCFv4.2\n\
##FILTER=<ID=PON,Description=\"Panel of Normals\">\n\
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE1\n\
chr20\t5\t.\tA\tG\t55.0\tPON\tDP=30\tGT:DP\t0/1:30\n",
        )
        .unwrap();
        let bw_bytes = build_minimal_bigwig_bytes("chr20", 24, &[(0, 12, 18.5), (12, 24, 42.0)]);
        std::fs::write(&bw_path, &bw_bytes).unwrap();

        let missing_bam = format!("{tmp_dir}/nonexistent_missing_track.bam");
        let missing_vcf = format!("{tmp_dir}/nonexistent_missing_track.vcf.gz");
        let missing_bed = format!("{tmp_dir}/nonexistent_missing_track.bed.gz");
        let missing_bw = format!("{tmp_dir}/nonexistent_missing_track.bw");

        let engine = SpindleEngine::new();
        let resp = engine.query_region_sync(&RegionQuery {
            fasta: fa_path.clone(),
            bam: missing_bam,
            bam_labels: r#"["Broken BAM"]"#.to_string(),
            vcf: format!("{missing_vcf}, {vcf_path}"),
            vcf_labels: r#"["Broken VCF", "Valid VCF"]"#.to_string(),
            bed: format!("{missing_bed}, {bed_path}"),
            bed_labels: r#"["Broken BED", "Valid BED"]"#.to_string(),
            bigwig: format!("{missing_bw}, {bw_path}"),
            bigwig_labels: r#"["Broken BigWig", "Valid BigWig"]"#.to_string(),
            contig: "chr20".to_string(),
            start: 1,
            end: 24,
            max_reads: 500,
            ..Default::default()
        });

        // Reference FASTA and all valid tracks must still return data even when sibling tracks fail
        expect_that!(resp.ref_seq, eq("ACGTACGTACGTTGCATGCATTAA"));
        expect_that!(resp.vcf_tracks.len(), eq(1));
        expect_that!(resp.vcf_tracks[0].track_index, eq(1));
        expect_that!(resp.vcf_tracks[0].variants.len(), eq(1));
        expect_that!(resp.vcf_tracks[0].variants[0].vcf_pos, eq(5));
        expect_that!(resp.vcf_tracks[0].filter_ids, eq(&vec!["PON".to_string()]));

        expect_that!(resp.bed_tracks.len(), eq(1));
        expect_that!(resp.bed_tracks[0].track_index, eq(1));
        expect_that!(resp.bed_tracks[0].intervals.len(), eq(1));
        expect_that!(resp.bed_tracks[0].intervals[0].name, eq("TP53_TEST"));

        expect_that!(resp.bigwig_tracks.len(), eq(1));
        expect_that!(resp.bigwig_tracks[0].track_index, eq(1));
        expect_that!(resp.bigwig_tracks[0].data.intervals.len(), eq(2));

        // All 4 broken tracks should be reported in `resp.warnings`
        expect_that!(resp.warnings.len(), eq(4));

        // Feature search across mixed broken + valid BED URIs should still return matches from the
        // valid BED track
        let search_resp = engine.query_bed_search(&BedSearchQuery {
            bed: format!("{missing_bed}, {bed_path}"),
            bed_labels: String::new(),
            q: "TP53".to_string(),
            contig: "chr20".to_string(),
            limit: 10,
        });
        expect_that!(search_resp.matches.len(), eq(1));
        expect_that!(search_resp.matches[0].name, eq("TP53_TEST"));

        engine.clear_cache();
    }

    #[gtest]
    fn test_bam_paired_template_downsampling_and_coverage_decoupling() {
        use crate::bam::spatially_downsample_reads;

        let make_mate = |name: &str, pos: u64, end_pos: u64, mate_pos: u64, first_in_pair: bool| {
            BamReadRecord {
                read_name: name.to_string(),
                flag: if first_in_pair { 0x1 | 0x2 | 0x40 } else { 0x1 | 0x2 | 0x80 },
                pos,
                end_pos,
                mapq: 60,
                is_reverse: !first_in_pair,
                is_paired: true,
                is_proper_pair: true,
                is_duplicate: false,
                is_supplementary: false,
                mate_pos: Some(mate_pos),
                mate_ref_id: None,
                mate_contig: None,
                insert_size: if first_in_pair { 300 } else { -300 },
                haplotype: Some(1),
                phase_set: None,
                edit_distance: Some(0),
                read_group: None,
                sa_tag: None,
                aux_tags: Default::default(),
                has_methylation: false,
                base_mods: Vec::new(),
                cigar_summary: "100M".to_string(),
                read_len: 100,
                left_soft_clip: 0,
                left_soft_clip_bases: String::new(),
                right_soft_clip: 0,
                right_soft_clip_bases: String::new(),
                spans: vec![AlignedSpan { start: pos, end: end_pos, read_start: 0 }],
                mismatches: Vec::new(),
                insertions: Vec::new(),
                deletions: Vec::new(),
                ref_skips: Vec::new(),
                aligned_bases: None,
                aligned_quals: None,
                mean_base_qual: 35,
                row: 0,
            }
        };

        // Create 20 paired-end templates (40 reads total) across [1000, 2000)
        let mut reads = Vec::new();
        for i in 0..20u64 {
            let name = format!("template_pair_{i:02}");
            let r1_pos = 1000 + i * 10;
            let r2_pos = 1400 + i * 10;
            reads.push(make_mate(&name, r1_pos, r1_pos + 100, r2_pos, true));
            reads.push(make_mate(&name, r2_pos, r2_pos + 100, r1_pos, false));
        }

        // Downsample to 10 reads (5 pairs): every surviving template must have both mates kept
        // (except at the exact odd boundary, which here is even: 10)
        let sampled = spatially_downsample_reads(reads, 1000, 2000, 10);
        expect_that!(sampled.len(), eq(10));
        let mut counts_by_name = std::collections::HashMap::<String, usize>::new();
        for r in &sampled {
            *counts_by_name.entry(r.read_name.clone()).or_insert(0) += 1;
        }
        expect_that!(counts_by_name.len(), eq(5));
        expect_that!(counts_by_name.values().all(|&c| c == 2), eq(true));
    }

    #[gtest]
    fn twobit_reference_and_model_organism_assembly_inference() {
        use crate::fasta::FastaIndex;
        use crate::infer_reference_assembly;

        expect_that!(
            infer_reference_assembly(
                "https://example.org/worm.bam",
                &[("I".to_string(), 15_072_434), ("IV".to_string(), 17_493_829)],
                None
            )
            .as_deref(),
            eq(Some("WBcel235"))
        );
        expect_that!(
            infer_reference_assembly(
                "s3://ngi-igenomes/igenomes/Drosophila_melanogaster/UCSC/dm6/Sequence/WholeGenomeFasta/genome.fa",
                &[("chr2L".to_string(), 23_513_712)],
                None
            )
            .as_deref(),
            eq(Some("dm6"))
        );
        expect_that!(
            infer_reference_assembly(
                "s3://ngi-igenomes/igenomes/Saccharomyces_cerevisiae/UCSC/sacCer3/Sequence/WholeGenomeFasta/genome.fa",
                &[("chrI".to_string(), 230_218)],
                None
            )
            .as_deref(),
            eq(Some("sacCer3"))
        );
        expect_that!(
            infer_reference_assembly(
                "s3://ngi-igenomes/igenomes/Arabidopsis_thaliana/Ensembl/TAIR10/Sequence/WholeGenomeFasta/genome.fa",
                &[("1".to_string(), 30_427_671)],
                None
            )
            .as_deref(),
            eq(Some("TAIR10"))
        );

        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&0x1A41_2743u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        let name = b"chrI";
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(name);
        let seq_offset = (16 + 1 + name.len() + 4) as u32;
        bytes.extend_from_slice(&seq_offset.to_le_bytes());

        bytes.extend_from_slice(&12u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&[0x1B, 0x00, 0x9C]);

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let uri = format!("{tmp_dir}/test_ce11_synth.2bit");
        std::fs::write(&uri, &bytes).unwrap();
        let (idx, _stats) = FastaIndex::load_for_fasta(&uri).unwrap();
        expect_that!(idx.is_twobit, eq(true));
        expect_that!(idx.records.len(), eq(1));
        expect_that!(idx.records[0].name, eq("chrI"));
        expect_that!(idx.records[0].length, eq(12));

        let mut file = crate::gcs_io::CachedRandomAccessFile::open(&uri).unwrap();
        let seq = idx.fetch_sequence(&mut file, "I", 0, 12).unwrap();
        expect_that!(seq, eq("TCAGNNNNACGT"));
        let sub = idx.fetch_sequence(&mut file, "chrI", 2, 10).unwrap();
        expect_that!(sub, eq("AGNNNNAC"));

        // Verify Arabidopsis TAIR10 RefSeq accession aliasing (e.g. UCSC
        // GCF_000001735.4_TAIR10.1.gc5Base.bw uses NC_003070.9..NC_003076.8 while Ensembl
        // TAIR10 FASTA uses 1..5)
        let bw_tair10 = build_minimal_bigwig_bytes(
            "NC_003070.9",
            30_427_671,
            &[(0, 100, 42.0), (100, 200, 38.0)],
        );
        let bw_uri = format!("{tmp_dir}/test_tair10_gc5base.bw");
        std::fs::write(&bw_uri, &bw_tair10).unwrap();
        let mut bw_file = crate::gcs_io::CachedRandomAccessFile::open(&bw_uri).unwrap();
        let bw_idx = crate::bigwig::BigWigHeaderIndex::read_from_file(&mut bw_file).unwrap();
        let bw_res = bw_idx.query_region(&mut bw_file, "1", 0, 200).unwrap();
        expect_that!(bw_res.intervals.len(), eq(2));
        expect_that!(bw_idx.find_chrom("1"), eq(Some((0, 30_427_671))));
        expect_that!(bw_idx.find_chrom("Chr1"), eq(Some((0, 30_427_671))));
    }

    #[gtest]
    fn test_bigbed_binary_parsing_biggenepred_and_refseq_chrom_aliasing() {
        use crate::bigwig::{build_minimal_bigbed_bytes, canonical_chrom_key, BigWigHeaderIndex};
        use crate::presets::{infer_track_type_from_uri, normalize_track_type};

        expect_that!(
            infer_track_type_from_uri("https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb"),
            eq("bed")
        );
        expect_that!(infer_track_type_from_uri("local://gencodeV47.bigBed"), eq("bed"));
        expect_that!(normalize_track_type("bb", "https://example.org/genes.bb", false), eq("bed"));
        expect_that!(
            normalize_track_type("bigGenePred", "https://example.org/mane.bb", false),
            eq("bed")
        );

        // Verify RefSeq chromosome accession aliasing. Keys are lowercase with no `chr` prefix,
        // and Roman-numeral chromosomes keep their numerals (`chrI` and `NC_003279.8` are both
        // `i`).
        expect_that!(canonical_chrom_key("NC_000020.11"), eq("20")); // GRCh38 chr20
        expect_that!(canonical_chrom_key("NC_000023.11"), eq("x")); // GRCh38 chrX
        expect_that!(canonical_chrom_key("NC_012920.1"), eq("mt")); // human mitochondrion
        expect_that!(canonical_chrom_key("chrI"), eq("i"));
        expect_that!(canonical_chrom_key("NC_003279.8"), eq("i")); // ce11 I
        expect_that!(canonical_chrom_key("NC_003284.9"), eq("x")); // ce11 X
        expect_that!(canonical_chrom_key("NT_033779.5"), eq("2l")); // dm6 chr2L
        expect_that!(canonical_chrom_key("NT_037436.4"), eq("3l")); // dm6 chr3L
        expect_that!(canonical_chrom_key("NC_001133.9"), eq("i")); // sacCer3 chrI
        expect_that!(canonical_chrom_key("NC_001148.4"), eq("xvi")); // sacCer3 chrXVI
        expect_that!(canonical_chrom_key("NC_000067.7"), eq("1")); // mm39 chr1
        expect_that!(canonical_chrom_key("NC_000086.8"), eq("x")); // mm39 chrX
        expect_that!(canonical_chrom_key("NC_003070.9"), eq("1")); // TAIR10 Chr1
        expect_that!(canonical_chrom_key("NC_003076.8"), eq("5")); // TAIR10 Chr5

        // Build a synthetic BigBed (.bb) file containing:
        // 1) A UCSC `bigGenePred` record (`ENST00000641515.2` with symbol `OR4F5` in col 18,
        //    `ENSG00000186092.7` in col 17, `protein_coding` in col 19, and 3 exons)
        // 2) A standard BED12 record (`JAG1` with 2 exons)
        let bgp_rest = concat!(
            "ENST00000641515.2\t",
            "1000\t",
            "+\t",
            "65564\t",
            "70008\t",
            "255,0,0\t",
            "3\t",
            "54,109,1092,\t",
            "0,761,4491,\t",
            "OR4F5\t",
            "cmpl\t",
            "cmpl\t",
            "0,0,0,\t",
            "protein_coding\t",
            "ENSG00000186092.7\t",
            "OR4F5\t",
            "protein_coding"
        );
        let bed12_rest = concat!(
            "JAG1\t",
            "900\t",
            "-\t",
            "71050\t",
            "71900\t",
            "0\t",
            "2\t",
            "200,300,\t",
            "0,700,"
        );
        let bb_bytes = build_minimal_bigbed_bytes(
            "NC_000067.7",
            195_154_279,
            &[(65418, 71585, bgp_rest), (71000, 72000, bed12_rest)],
        );

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let bb_uri = format!("{tmp_dir}/test_mane_select.bb");
        std::fs::write(&bb_uri, &bb_bytes).unwrap();

        let mut bb_file = crate::gcs_io::CachedRandomAccessFile::open(&bb_uri).unwrap();
        let bb_idx = BigWigHeaderIndex::read_bigbed_from_file(&mut bb_file).unwrap();
        expect_that!(bb_idx.is_bigbed, eq(true));
        expect_that!(bb_idx.find_chrom("chr1"), eq(Some((0, 195_154_279))));

        let hits = bb_idx.query_bigbed_region(&mut bb_file, "chr1", 65000, 73000, 100).unwrap();
        expect_that!(hits.len(), eq(2));

        // Verify `bigGenePred` symbol & metadata extraction
        expect_that!(hits[0].chrom, eq("chr1"));
        expect_that!(hits[0].pos, eq(65418));
        expect_that!(hits[0].end_pos, eq(71585));
        expect_that!(hits[0].name, eq("OR4F5"));
        expect_that!(hits[0].strand.as_deref(), eq(Some("+")));
        expect_that!(hits[0].thick_start, eq(Some(65564)));
        expect_that!(hits[0].thick_end, eq(Some(70008)));
        expect_that!(hits[0].blocks.len(), eq(3));
        expect_that!(hits[0].blocks[0], eq([65418, 65472]));
        expect_that!(hits[0].blocks[2], eq([69909, 71001]));
        expect_that!(hits[0].gene_id.as_deref(), eq(Some("ENSG00000186092.7")));
        expect_that!(hits[0].transcript_id.as_deref(), eq(Some("ENST00000641515.2")));
        expect_that!(hits[0].biotype.as_deref(), eq(Some("protein_coding")));
        // `feature_type` is the `type` column and `biotype` is the `geneType` column, as written
        // in the file. This record has `protein_coding` in both.
        expect_that!(hits[0].feature_type.as_deref(), eq(Some("protein_coding")));

        // MANE-style record: `type` is `protein_coding` and `geneType` is `mRNA`. The two are
        // reported as the file gives them, not swapped.
        let mane_rec = crate::bigwig::parse_bigbed_rest_fields(
            "chr1",
            65418,
            71585,
            &bgp_rest.replace("OR4F5\tprotein_coding", "OR4F5\tmRNA"),
        );
        expect_that!(mane_rec.feature_type.as_deref(), eq(Some("protein_coding")));
        expect_that!(mane_rec.biotype.as_deref(), eq(Some("mRNA")));

        // Verify standard BED12 record extraction
        expect_that!(hits[1].name, eq("JAG1"));
        expect_that!(hits[1].strand.as_deref(), eq(Some("-")));
        expect_that!(hits[1].blocks.len(), eq(2));

        // Verify zoomed-out density bins
        let bins = bb_idx.query_bigbed_bins(&mut bb_file, "chr1", 60000, 80000, 10).unwrap();
        expect_that!(bins.is_empty(), eq(false));
        expect_that!(bb_idx.is_gene_table, eq(true));

        // Verify `SpindleEngine::query_bed_search` indexes BigBed (.bb) gene symbols,
        // transcript accessions, and RefSeq chromosome aliases (`NC_000067.7` -> `chr1`).
        let engine = crate::engine::SpindleEngine::new();
        let search_sym = engine.query_bed_search(&crate::engine::BedSearchQuery {
            bed: bb_uri.clone(),
            bed_labels: "[\"MANE Select Genes (v1.0)\"]".to_string(),
            contig: "chr1".to_string(),
            q: "OR4F5".to_string(),
            limit: 10,
        });
        expect_that!(search_sym.total_indexed_features, eq(4));
        expect_that!(search_sym.matches.len(), eq(1));
        expect_that!(search_sym.matches[0].name, eq("OR4F5"));
        // Search results carry the canonical chromosome key; the frontend maps it to the loaded
        // contig name (`1` to `chr1`).
        expect_that!(search_sym.matches[0].chrom, eq("1"));
        expect_that!(search_sym.matches[0].start, eq(65419));
        expect_that!(search_sym.matches[0].end, eq(71585));
        expect_that!(search_sym.matches[0].interval_count, eq(3));
        expect_that!(search_sym.matches[0].track_name, eq("MANE Select Genes (v1.0)"));

        let search_tx = engine.query_bed_search(&crate::engine::BedSearchQuery {
            bed: bb_uri.clone(),
            bed_labels: "[\"MANE Select Genes (v1.0)\"]".to_string(),
            contig: "chr1".to_string(),
            q: "ENST00000641515".to_string(),
            limit: 10,
        });
        expect_that!(search_tx.matches.len(), eq(1));
        expect_that!(search_tx.matches[0].name, eq("ENST00000641515.2"));
        expect_that!(search_tx.matches[0].chrom, eq("1"));

        let search_jag1 = engine.query_bed_search(&crate::engine::BedSearchQuery {
            bed: bb_uri.clone(),
            bed_labels: "[\"MANE Select Genes (v1.0)\"]".to_string(),
            contig: "chr1".to_string(),
            q: "JAG1".to_string(),
            limit: 10,
        });
        expect_that!(search_jag1.matches.len(), eq(1));
        expect_that!(search_jag1.matches[0].name, eq("JAG1"));
        expect_that!(search_jag1.matches[0].start, eq(71001));
        expect_that!(search_jag1.matches[0].end, eq(72000));

        // Verify whole-chromosome (`> 5 Mb`) BigBed queries return exact intervals when leaf
        // blocks and interval count fit within compact macro-zoom budgets, and return `None` when
        // exceeding either budget.
        let compact_ok = bb_idx
            .query_bigbed_region_if_compact(&mut bb_file, "chr1", 0, 195_154_279, 4_000, 768 * 1024)
            .unwrap();
        expect_that!(compact_ok.as_ref().map(Vec::len), eq(Some(2)));
        let compact_over_iv = bb_idx
            .query_bigbed_region_if_compact(&mut bb_file, "chr1", 0, 195_154_279, 1, 768 * 1024)
            .unwrap();
        expect_that!(compact_over_iv.is_none(), eq(true));
        let compact_over_bytes = bb_idx
            .query_bigbed_region_if_compact(&mut bb_file, "chr1", 0, 195_154_279, 4_000, 1)
            .unwrap();
        expect_that!(compact_over_bytes.is_none(), eq(true));

        let (macro_bb_track, _, _, _) = engine
            .fetch_bed_track(
                0,
                &bb_uri,
                "chr1",
                Some("MANE Select Genes (v1.0)".to_string()),
                0,
                195_154_279,
                true,
            )
            .unwrap();
        expect_that!(macro_bb_track.intervals.len(), eq(2));

        // Verify whole-chromosome (`138.4 Mb > 5 Mb`) InMemory BED (like `H1437.normal_loh.bed`)
        // returns exact LOH intervals instead of an empty interval vector.
        let loh_uri = format!("{tmp_dir}/H1437.normal_loh.bed");
        std::fs::write(
            &loh_uri,
            concat!(
                "chr9\t66750000\t138394717\n",
                "chr14\t105750000\t106500000\n",
                "chr22\t22250000\t23000000\n",
            ),
        )
        .unwrap();
        let (loh_track, _, _, _) =
            engine.fetch_bed_track(0, &loh_uri, "chr9", None, 0, 138_394_717, true).unwrap();
        expect_that!(loh_track.intervals.len(), eq(1));
        expect_that!(loh_track.intervals[0].pos, eq(66_750_000));
        expect_that!(loh_track.intervals[0].end_pos, eq(138_394_717));
        expect_that!(loh_track.bins.is_empty(), eq(true));
    }

    #[gtest]
    fn test_tabix_gtf_gff3_refseq_chrom_aliasing_and_intron_sibling_exon_continuity() {
        use crate::bam::{BaiChunk, BaiIndex, BaiRefIndex};
        use crate::bed::query_tabix_bed_region;
        use crate::bgzf::BgzfReader;
        use crate::vcf::TbiIndex;
        use flate2::write::DeflateEncoder;

        // Build a single BGZF block containing an exon-only GTF on RefSeq accession `NC_000020.11`
        // (`chr20`) with Exon 1 at `[10000, 10200]` (0-based `[9999, 10200)`) and Exon 2 at
        // `[15001, 15300]` (0-based `[15000, 15300)`), and no explicit `transcript` row.
        let gtf_uncompressed = concat!(
            "##description: synthetic exon-only GTF on RefSeq chr20\n",
            "NC_000020.11\tENSEMBL\texon\t10000\t10200\t.\t+\t.\t",
            "gene_id \"ENSG00000101384\"; transcript_id \"ENST00000254958\"; gene_name \"JAG1\"; gene_biotype \"protein_coding\";\n",
            "NC_000020.11\tENSEMBL\tCDS\t10051\t10200\t.\t+\t0\t",
            "gene_id \"ENSG00000101384\"; transcript_id \"ENST00000254958\"; gene_name \"JAG1\"; gene_biotype \"protein_coding\";\n",
            "NC_000020.11\tENSEMBL\texon\t15001\t15300\t.\t+\t.\t",
            "gene_id \"ENSG00000101384\"; transcript_id \"ENST00000254958\"; gene_name \"JAG1\"; gene_biotype \"protein_coding\";\n",
            "NC_000020.11\tENSEMBL\tCDS\t15001\t15250\t.\t+\t0\t",
            "gene_id \"ENSG00000101384\"; transcript_id \"ENST00000254958\"; gene_name \"JAG1\"; gene_biotype \"protein_coding\";\n",
        )
        .as_bytes();

        let mut deflate_enc = DeflateEncoder::new(Vec::new(), Compression::default());
        deflate_enc.write_all(gtf_uncompressed).unwrap();
        let deflated = deflate_enc.finish().unwrap();

        let total_block_size = 18 + deflated.len() + 8;
        let bsize = (total_block_size - 1) as u16;
        let mut bgzf_bytes = Vec::with_capacity(total_block_size);
        bgzf_bytes.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0]);
        bgzf_bytes.extend_from_slice(&bsize.to_le_bytes());
        bgzf_bytes.extend_from_slice(&deflated);
        bgzf_bytes.extend_from_slice(&0u32.to_le_bytes()); // CRC32
        bgzf_bytes.extend_from_slice(&(gtf_uncompressed.len() as u32).to_le_bytes()); // ISIZE

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let gtf_uri = format!("{tmp_dir}/test_tabix_intron_continuity.gtf.gz");
        std::fs::write(&gtf_uri, &bgzf_bytes).unwrap();

        let cnk_end_vo = (total_block_size as u64) << 16;
        let tbi = TbiIndex {
            names: vec![
                "NC_000020.11".to_string(),
                "NC_003070.9".to_string(),
                "NC_003279.8".to_string(),
            ],
            bai_like: BaiIndex {
                refs: vec![
                    BaiRefIndex {
                        // Leaf bin 4681 covers `[0, 16384)`
                        bins: vec![(4681, vec![BaiChunk { cnk_beg: 0, cnk_end: cnk_end_vo }])],
                        intervals: vec![0],
                        ..Default::default()
                    },
                    BaiRefIndex::default(),
                    BaiRefIndex::default(),
                ],
                ..Default::default()
            },
            vcf_file_size: total_block_size as u64,
            calibrated_bytes_per_variant: 40.0,
            ..Default::default()
        };

        // 1. Verify TbiIndex::find_contig_id resolves RefSeq chromosome accessions across species
        expect_that!(tbi.find_contig_id("chr20"), eq(Some(0)));
        expect_that!(tbi.find_contig_id("20"), eq(Some(0)));
        expect_that!(tbi.find_contig_id("1"), eq(Some(1))); // TAIR10 Chr1
        expect_that!(tbi.find_contig_id("Chr1"), eq(Some(1)));
        expect_that!(tbi.find_contig_id("I"), eq(Some(2))); // C. elegans I

        // 2. Query right inside the intron `[12000, 13000)` between Exon 1 `[9999, 10200)` and Exon
        //    2 `[15000, 15300)`: both flanking exons must be assembled so the transcript and its
        //    connecting intron span across the viewport!
        let mut reader = BgzfReader::open(&gtf_uri).unwrap();
        let hits = query_tabix_bed_region(&mut reader, &tbi, "chr20", 12000, 13000, 50).unwrap();
        expect_that!(hits.len(), eq(1));
        expect_that!(hits[0].chrom, eq("chr20"));
        expect_that!(hits[0].name, eq("JAG1"));
        expect_that!(hits[0].pos, eq(9999));
        expect_that!(hits[0].end_pos, eq(15300));
        expect_that!(hits[0].thick_start, eq(Some(10050)));
        expect_that!(hits[0].thick_end, eq(Some(15250)));
        expect_that!(hits[0].blocks, eq(&vec![[9999u64, 10200u64], [15000u64, 15300u64]]));
        expect_that!(hits[0].gene_id.as_deref(), eq(Some("ENSG00000101384")));
        expect_that!(hits[0].transcript_id.as_deref(), eq(Some("ENST00000254958")));
        expect_that!(hits[0].biotype.as_deref(), eq(Some("protein_coding")));
    }

    #[gtest]
    fn test_bam_duplicate_reads_excluded_from_coverage_and_retained_for_toggle() {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;

        let build_bgzf_block = |uncompressed: &[u8]| -> Vec<u8> {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(uncompressed).unwrap();
            let cdata = enc.finish().unwrap();
            let bsize = (18 + cdata.len() + 8 - 1) as u16;
            let mut block = Vec::new();
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&cdata);
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&(uncompressed.len() as u32).to_le_bytes());
            block
        };

        let mut uncomp = Vec::new();
        uncomp.extend_from_slice(b"BAM\x01");
        let hdr_text = b"@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr20\tLN:100\n";
        uncomp.extend_from_slice(&(hdr_text.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(hdr_text);
        uncomp.extend_from_slice(&1i32.to_le_bytes());
        let cname = b"chr20\0";
        uncomp.extend_from_slice(&(cname.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(cname);
        uncomp.extend_from_slice(&100i32.to_le_bytes());

        let rec_uncomp_offset = uncomp.len();
        let append_rec = |buf: &mut Vec<u8>, name: &[u8], flag: u16, packed_seq: [u8; 2]| {
            let cigar_op: u32 = (4 << 4) | 0; // 4M
            let l_seq: i32 = 4;
            let quals: [u8; 4] = [35; 4];
            let mut rec = Vec::new();
            rec.extend_from_slice(&0i32.to_le_bytes()); // refID = 0
            rec.extend_from_slice(&0i32.to_le_bytes()); // pos = 0
            rec.push(name.len() as u8);
            rec.push(60u8); // mapq = 60
            rec.extend_from_slice(&4681u16.to_le_bytes()); // bin
            rec.extend_from_slice(&1u16.to_le_bytes()); // n_cigar_op = 1
            rec.extend_from_slice(&flag.to_le_bytes());
            rec.extend_from_slice(&l_seq.to_le_bytes());
            rec.extend_from_slice(&(-1i32).to_le_bytes());
            rec.extend_from_slice(&(-1i32).to_le_bytes());
            rec.extend_from_slice(&0i32.to_le_bytes());
            rec.extend_from_slice(name);
            rec.extend_from_slice(&cigar_op.to_le_bytes());
            rec.extend_from_slice(&packed_seq);
            rec.extend_from_slice(&quals);
            buf.extend_from_slice(&(rec.len() as i32).to_le_bytes());
            buf.extend_from_slice(&rec);
        };

        // Read 1: non-duplicate (flag = 0), sequence "ACGT" ([0x12, 0x48])
        append_rec(&mut uncomp, b"unique_read\0", 0, [0x12, 0x48]);
        // Read 2: PCR duplicate (flag = 0x400), sequence "TTTT" ([0x88, 0x88])
        append_rec(&mut uncomp, b"dup_read\0", 0x400, [0x88, 0x88]);

        let mut bgzf_bytes = build_bgzf_block(&uncomp);
        bgzf_bytes.extend_from_slice(&build_bgzf_block(&[]));

        let mut bai_bytes = Vec::new();
        bai_bytes.extend_from_slice(b"BAI\x01");
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&4681u32.to_le_bytes());
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&(rec_uncomp_offset as u64).to_le_bytes());
        bai_bytes.extend_from_slice(&(uncomp.len() as u64).to_le_bytes());
        bai_bytes.extend_from_slice(&0i32.to_le_bytes());

        let tmp_dir = std::env::temp_dir();
        let bam_path = tmp_dir.join("test_dup_filter_cov.bam");
        std::fs::write(&bam_path, &bgzf_bytes).unwrap();
        let bam_uri = bam_path.to_str().unwrap();

        let mut reader = crate::bgzf::BgzfReader::open(bam_uri).unwrap();
        let _hdr = crate::bam::read_bam_header(&mut reader).unwrap();
        let bai = crate::bam::BaiIndex::parse(&bai_bytes).unwrap();
        let ref_seq = "ACGT";

        let res = crate::bam::query_bam_region(&mut reader, &bai, 0, 0, 4, ref_seq, 100).unwrap();
        // Both reads are returned in `res.reads` so client-side Show/Dim/Hide can toggle duplicates
        expect_that!(res.reads.len(), eq(2));
        expect_that!(res.reads[0].is_duplicate, eq(false));
        expect_that!(res.reads[1].is_duplicate, eq(true));

        // Coverage depth and base counts exclude the 0x400 duplicate read (depth = 1, not 2)
        for pos in 0..4usize {
            expect_that!(res.coverage[pos].depth, eq(1));
        }
        expect_that!(res.coverage[0].a, eq(1));
        expect_that!(res.coverage[0].t, eq(0));

        // When downsampling to max_reads = 1, the non-duplicate read is prioritized over the
        // duplicate
        let downsampled = crate::bam::spatially_downsample_reads(res.reads, 0, 4, 1);
        expect_that!(downsampled.len(), eq(1));
        expect_that!(downsampled[0].read_name, eq("unique_read"));
        expect_that!(downsampled[0].is_duplicate, eq(false));

        let _ = std::fs::remove_file(&bam_path);
    }

    #[gtest]
    fn test_bai_centromere_gap_and_next_slot_fast_forward() {
        let mut intervals = vec![0u64; 210];
        let left_arm_vo = 1_000_000u64 << 16;
        let right_arm_vo = 900_000_000u64 << 16;
        let slot_202_vo = 1_050_000_000u64 << 16;
        intervals[5] = left_arm_vo;
        // Simulate an ~3.1 Mb centromere N-gap across slots 6..=200 where intervals[k] == 0.
        intervals[201] = right_arm_vo;
        intervals[202] = slot_202_vo;

        let bai = crate::bam::BaiIndex {
            refs: vec![crate::bam::BaiRefIndex {
                bins: vec![
                    // Coarse root bin 0 spanning both arms across the centromere gap
                    (
                        0,
                        vec![crate::bam::BaiChunk {
                            cnk_beg: left_arm_vo,
                            cnk_end: slot_202_vo + (65_536u64 << 16),
                        }],
                    ),
                    // Leaf bin for slot 201 (4681 + 201 = 4882)
                    (
                        4681 + 201,
                        vec![crate::bam::BaiChunk { cnk_beg: right_arm_vo, cnk_end: slot_202_vo }],
                    ),
                    // Leaf bin for slot 202 (4681 + 202 = 4883)
                    (
                        4681 + 202,
                        vec![crate::bam::BaiChunk {
                            cnk_beg: slot_202_vo,
                            cnk_end: slot_202_vo + (32_768u64 << 16),
                        }],
                    ),
                ],
                intervals,
                loffsets: Vec::new(),
                min_shift: 14,
                depth: 5,
                meta_beg_vo: left_arm_vo,
                meta_end_vo: slot_202_vo + (65_536u64 << 16),
                n_mapped: 1000,
                n_unmapped: 0,
            }],
            bam_file_size: 0,
            calibrated_avg_read_bp: 0.0,
            calibrated_bytes_per_bp: 0.0,
        };

        // 1. Query strictly inside the centromere N-gap (slots 100..103): must return empty chunks
        //    rather than walking backwards 95 slots to `left_arm_vo`.
        let gap_chunks = bai.query_chunks(0, 100 * 16_384, 103 * 16_384);
        expect_that!(gap_chunks.is_empty(), eq(true));

        // 2. Query straddling the right edge of the centromere gap (slots 199..=202): must clamp
        //    `min_offset` forward to `right_arm_vo` (slot 201) instead of `left_arm_vo` (slot 5).
        let edge_chunks = bai.query_chunks(0, 199 * 16_384 + 500, 202 * 16_384 + 1000);
        expect_that!(edge_chunks.is_empty(), eq(false));
        expect_that!(edge_chunks[0].cnk_beg, eq(right_arm_vo));

        // 3. Fast-forwarding past a mega-pileup in slot 201 (`after_vo = right_arm_vo + 4 MiB`)
        //    jumps cleanly to `slot_202_vo` (leaf bin 4883) without scanning the 150 MB repeat.
        let after_vo = right_arm_vo + ((4 * 1024 * 1024_u64) << 16);
        let jump_vo = bai.next_slot_start_vo(0, 202, 202, after_vo, 202 * 16_384 + 1000);
        expect_that!(jump_vo, eq(Some(slot_202_vo)));
    }

    #[gtest]
    fn test_bcf_v22_binary_records_and_csi_zero_aux_query() {
        use crate::bgzf::BgzfReader;
        use crate::gcs_io::CachedRandomAccessFile;
        use crate::vcf::{
            parse_plain_vcf_region, query_vcf_bins_or_estimate, query_vcf_region,
            read_vcf_header_meta_and_calibrate, TbiIndex, VcfInMemoryIndex,
        };
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        fn push_bcf_typed_str(out: &mut Vec<u8>, s: &str) {
            let b = s.as_bytes();
            if b.len() < 15 {
                out.push(((b.len() as u8) << 4) | 7);
            } else {
                out.push((15 << 4) | 7);
                out.push(0x12); // int16 scalar
                out.extend_from_slice(&(b.len() as i16).to_le_bytes());
            }
            out.extend_from_slice(b);
        }

        fn make_bgzf_block(payload: &[u8]) -> Vec<u8> {
            use flate2::write::DeflateEncoder;
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            let deflated = enc.finish().unwrap();
            let crc = {
                // Minimal CRC32 (BGZF reader uses deflate stream + ISIZE).
                let mut c = 0xFFFF_FFFFu32;
                for &byte in payload {
                    c ^= byte as u32;
                    for _ in 0..8 {
                        c = if (c & 1) != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
                    }
                }
                !c
            };
            let bsize = (18 + deflated.len() + 8 - 1) as u16;
            let mut block = Vec::with_capacity(bsize as usize + 1);
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, 66, 67, 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&deflated);
            block.extend_from_slice(&crc.to_le_bytes());
            block.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            block
        }

        let header_txt = concat!(
            "##fileformat=VCFv4.2\n",
            "##FILTER=<ID=PASS,Description=\"All filters passed\",IDX=0>\n",
            "##FILTER=<ID=LowQual,Description=\"Low quality\",IDX=1>\n",
            "##INFO=<ID=AF,Number=A,Type=Float,Description=\"Allele Frequency\",IDX=2>\n",
            "##INFO=<ID=SOMATIC,Number=0,Type=Flag,Description=\"Somatic call\",IDX=3>\n",
            "##FORMAT=<ID=GT,Number=1,Type=String,Description=\"Genotype\",IDX=4>\n",
            "##FORMAT=<ID=GQ,Number=1,Type=Integer,Description=\"Genotype Quality\",IDX=5>\n",
            "##FORMAT=<ID=AD,Number=R,Type=Integer,Description=\"Allelic depths\",IDX=6>\n",
            "##contig=<ID=chr22,length=50818468,assembly=GRCh38,IDX=0>\n",
            "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tNA12878\n\0"
        );

        let mut raw_bcf = Vec::new();
        raw_bcf.extend_from_slice(b"BCF\x02\x02");
        raw_bcf.extend_from_slice(&(header_txt.len() as u32).to_le_bytes());
        raw_bcf.extend_from_slice(header_txt.as_bytes());
        let first_rec_uncompressed_off = raw_bcf.len();

        // Record 1: chr22:1001 (0-based 1000) rs123 A -> G, QUAL=50, FILTER=PASS, AF=0.375,
        // SOMATIC flag, GT=0|1, GQ=99, AD=10,6
        let mut shared1 = Vec::new();
        shared1.extend_from_slice(&0i32.to_le_bytes()); // chrom RID=0 (chr22)
        shared1.extend_from_slice(&1000i32.to_le_bytes()); // 0-based pos
        shared1.extend_from_slice(&1i32.to_le_bytes()); // rlen=1
        shared1.extend_from_slice(&50.0f32.to_le_bytes()); // qual=50
        shared1.extend_from_slice(&2u16.to_le_bytes()); // n_info=2
        shared1.extend_from_slice(&2u16.to_le_bytes()); // n_allele=2
        shared1.extend_from_slice(&[1, 0, 0]); // n_sample=1 (u24)
        shared1.push(3u8); // n_fmt=3
        push_bcf_typed_str(&mut shared1, "rs123456789012345"); // >15 chars tests overflow len!
        push_bcf_typed_str(&mut shared1, "A");
        push_bcf_typed_str(&mut shared1, "G");
        shared1.extend_from_slice(&[0x11, 0]); // FILTER=[0] ("PASS")
        shared1.extend_from_slice(&[0x11, 2, 0x15]); // INFO AF (IDX=2), float32 x1
        shared1.extend_from_slice(&0.375f32.to_le_bytes());
        shared1.extend_from_slice(&[0x11, 3, 0x00]); // INFO SOMATIC (IDX=3), Flag

        let mut indiv1 = Vec::new();
        // GT (IDX=4): 0|1 -> allele0=(0+1)<<1|0 = 2, allele1=(1+1)<<1|1 = 5
        indiv1.extend_from_slice(&[0x11, 4, 0x21, 2, 5]);
        // GQ (IDX=5): 99
        indiv1.extend_from_slice(&[0x11, 5, 0x11, 99]);
        // AD (IDX=6): [10, 6]
        indiv1.extend_from_slice(&[0x11, 6, 0x21, 10, 6]);

        raw_bcf.extend_from_slice(&(shared1.len() as u32).to_le_bytes());
        raw_bcf.extend_from_slice(&(indiv1.len() as u32).to_le_bytes());
        raw_bcf.extend_from_slice(&shared1);
        raw_bcf.extend_from_slice(&indiv1);

        // Record 2: chr22:1021 (0-based 1020) . A -> ATGG (Insertion), QUAL=missing, FILTER=LowQual
        let mut shared2 = Vec::new();
        shared2.extend_from_slice(&0i32.to_le_bytes());
        shared2.extend_from_slice(&1020i32.to_le_bytes());
        shared2.extend_from_slice(&1i32.to_le_bytes());
        shared2.extend_from_slice(&0x7F80_0001u32.to_le_bytes()); // missing QUAL
        shared2.extend_from_slice(&0u16.to_le_bytes()); // n_info=0
        shared2.extend_from_slice(&2u16.to_le_bytes()); // n_allele=2
        shared2.extend_from_slice(&[1, 0, 0]);
        shared2.push(1u8); // n_fmt=1
        push_bcf_typed_str(&mut shared2, ""); // missing ID -> "."
        push_bcf_typed_str(&mut shared2, "A");
        push_bcf_typed_str(&mut shared2, "ATGG");
        shared2.extend_from_slice(&[0x11, 1]); // FILTER=[1] ("LowQual")
        let indiv2 = vec![0x11, 4, 0x21, 4, 4]; // GT=1/1

        raw_bcf.extend_from_slice(&(shared2.len() as u32).to_le_bytes());
        raw_bcf.extend_from_slice(&(indiv2.len() as u32).to_le_bytes());
        raw_bcf.extend_from_slice(&shared2);
        raw_bcf.extend_from_slice(&indiv2);
        let end_uncompressed_off = raw_bcf.len();

        // 1. Test `parse_plain_vcf_region` and `VcfInMemoryIndex` directly on BCF v2.2 stream
        let plain_vars = parse_plain_vcf_region(&raw_bcf[..], "chr22", 995, 1030).unwrap();
        expect_that!(plain_vars.len(), eq(2));
        expect_that!(plain_vars[0].vcf_pos, eq(1001));
        expect_that!(plain_vars[0].id, eq("rs123456789012345"));
        expect_that!(plain_vars[0].ref_allele, eq("A"));
        expect_that!(plain_vars[0].alt_allele, eq("G"));
        expect_that!(plain_vars[0].qual, eq("50"));
        expect_that!(plain_vars[0].filter, eq("PASS"));
        expect_that!(plain_vars[0].genotype.as_deref(), eq(Some("0|1")));
        expect_that!(plain_vars[0].gq.as_deref(), eq(Some("99")));
        expect_that!(plain_vars[0].ad.as_deref(), eq(Some("10,6")));
        expect_that!(plain_vars[0].vaf, eq(Some(0.375)));
        expect_that!(
            plain_vars[0].info_fields.get("SOMATIC").map(String::as_str),
            eq(Some("true"))
        );
        expect_that!(plain_vars[1].vcf_pos, eq(1021));
        expect_that!(plain_vars[1].variant_type, eq("Insertion"));
        expect_that!(plain_vars[1].qual, eq("."));
        expect_that!(plain_vars[1].filter, eq("LowQual"));
        expect_that!(plain_vars[1].genotype.as_deref(), eq(Some("1/1")));

        let mem_idx = VcfInMemoryIndex::from_reader(&raw_bcf[..]).unwrap();
        expect_that!(mem_idx.sample_name.as_deref(), eq(Some("NA12878")));
        expect_that!(mem_idx.reference_hint.as_deref(), eq(Some("GRCh38")));
        expect_that!(mem_idx.query_region("22", 995, 1010, 100).len(), eq(1));

        // 2. Test BGZF `.bcf` + `CSI\1` (`l_aux=0`, depth=6) indexed streaming via `BgzfReader`
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let bcf_path = format!("{tmp_dir}/test_indexed.bcf");
        let csi_path = format!("{tmp_dir}/test_indexed.bcf.csi");
        let mut bgzf_bcf = make_bgzf_block(&raw_bcf);
        bgzf_bcf.extend_from_slice(&make_bgzf_block(&[])); // BGZF EOF block
        std::fs::write(&bcf_path, &bgzf_bcf).unwrap();

        // Synthesize a `bcftools index` CSI v1 index (`l_aux = 0`, `min_shift = 14`, `depth = 6`)
        let leaf_first_d6 = ((1u32 << 18) - 1) / 7; // 37449
        let mut raw_csi = Vec::new();
        raw_csi.extend_from_slice(b"CSI\x01");
        raw_csi.extend_from_slice(&14i32.to_le_bytes()); // min_shift
        raw_csi.extend_from_slice(&6i32.to_le_bytes()); // depth=6
        raw_csi.extend_from_slice(&0i32.to_le_bytes()); // l_aux=0 (no Tabix names in .bcf.csi!)
        raw_csi.extend_from_slice(&1i32.to_le_bytes()); // n_ref=1 (RID 0 = chr22)
        raw_csi.extend_from_slice(&1i32.to_le_bytes()); // n_bin=1
        raw_csi.extend_from_slice(&leaf_first_d6.to_le_bytes()); // leaf bin 0 (0..16384 bp)
        raw_csi.extend_from_slice(&(first_rec_uncompressed_off as u64).to_le_bytes()); // loffset
        raw_csi.extend_from_slice(&1i32.to_le_bytes()); // n_chunk=1
        raw_csi.extend_from_slice(&(first_rec_uncompressed_off as u64).to_le_bytes()); // cnk_beg
        raw_csi.extend_from_slice(&(end_uncompressed_off as u64).to_le_bytes()); // cnk_end
        let mut csi_gz = GzEncoder::new(Vec::new(), Compression::default());
        csi_gz.write_all(&raw_csi).unwrap();
        std::fs::write(&csi_path, csi_gz.finish().unwrap()).unwrap();

        let (mut tbi, _) = TbiIndex::load_for_vcf(&bcf_path).unwrap();
        expect_that!(tbi.names.is_empty(), eq(true)); // Before reading BCF header
        let file = CachedRandomAccessFile::open(&bcf_path).unwrap();
        let file_sz = file.file_size();
        let mut reader = BgzfReader::new(file);
        let hdr_meta = read_vcf_header_meta_and_calibrate(&mut reader, &mut tbi, file_sz);
        expect_that!(tbi.names.len(), eq(1));
        expect_that!(tbi.names[0], eq("chr22"));
        expect_that!(hdr_meta.sample_name.as_deref(), eq(Some("NA12878")));

        let csi_vars = query_vcf_region(&mut reader, &tbi, "chr22", 995, 1030).unwrap();
        expect_that!(csi_vars.len(), eq(2));
        expect_that!(csi_vars[0].genotype.as_deref(), eq(Some("0|1")));
        expect_that!(csi_vars[1].alt_allele, eq("ATGG"));

        let bins =
            query_vcf_bins_or_estimate(&mut reader, &tbi, "chr22", 50_818_468, 0, 2000, 2).unwrap();
        expect_that!(bins.len(), eq(2));
        expect_that!(bins[1].count, eq(2));
        expect_that!(bins[1].snv_count, eq(1));
        expect_that!(bins[1].ins_count, eq(1));
    }

    #[gtest]
    fn test_bedpe_parsing_indexing_and_engine_query() {
        use crate::bedpe::{parse_bedpe_line, BedpeInMemoryIndex};
        use crate::engine::{RegionQuery, SpindleEngine};
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        // 1. 7-column ENCODE Juicer Hi-C loop format (numeric loop count in column 7)
        let juicer_rec = parse_bedpe_line("chr20\t10000\t15000\tchr20\t45000\t50000\t87", 1, None)
            .expect("7-col Juicer loop should parse");
        expect_that!(juicer_rec.chrom1, eq("chr20"));
        expect_that!(juicer_rec.start1, eq(10000));
        expect_that!(juicer_rec.end1, eq(15000));
        expect_that!(juicer_rec.start2, eq(45000));
        expect_that!(juicer_rec.end2, eq(50000));
        expect_that!(juicer_rec.score, eq(Some(87.0)));
        expect_that!(juicer_rec.name, eq(""));

        // 2. 10+ column SV & enhancer-gene BEDPE with #columns color=11 directive and trans BND
        let bedpe_text = "\
#columns color=11
chr20\t100100\t100600\tchr20\t145000\t145500\tJAG1|enhancer_1\t0.842\t+\t-\t244,114,182\trE2G
chr20\t110000\t110200\tchr20\t125000\t125200\tMantaDEL:1\t65\t+\t-\t.\tTYPE:DELETION
chr20\t120000\t120150\tchr17\t7675000\t7675200\tSniffles.BND.4\t42\t+\t+\t.\tSVTYPE=BND
";
        let idx = BedpeInMemoryIndex::from_reader(bedpe_text.as_bytes()).unwrap();
        expect_that!(idx.records.len(), eq(3));
        expect_that!(idx.records[0].color_rgb.as_deref(), eq(Some("244,114,182")));
        expect_that!(idx.records[1].sv_type.as_deref(), eq(Some("DEL")));
        expect_that!(idx.records[2].sv_type.as_deref(), eq(Some("BND")));

        // Querying interior of cis loop [121_000, 122_000) returns spanning cis loops (#0 and #1)
        let interior_res = idx.query_region("chr20", 121_000, 122_000, 100);
        expect_that!(interior_res.records.len(), eq(2));
        expect_that!(interior_res.records[0].name, eq("JAG1|enhancer_1"));
        expect_that!(interior_res.records[1].name, eq("MantaDEL:1"));

        // Querying chr17 partner locus returns the inter-chromosomal translocation (#2)
        let trans_res = idx.query_region("17", 7_674_900, 7_675_500, 100);
        expect_that!(trans_res.records.len(), eq(1));
        expect_that!(trans_res.records[0].name, eq("Sniffles.BND.4"));

        // Uncapped queries report no truncation.
        expect_that!(interior_res.truncated, eq(false));
        expect_that!(interior_res.matched_total, eq(2));

        // Whole-genome queries over the cap keep inter-chromosomal pairs first, then the widest
        // cis pairs (not the highest scores), and report how many matched.
        let wg_text = "\
chr20\t1000\t1100\tchr20\t2000\t2100\tshort_high_score\t99
chr20\t1000\t1100\tchr20\t5000000\t5000100\tlong_low_score\t1
chr20\t1000\t1100\tchr20\t900000\t900100\tmid_low_score\t2
chr20\t3000\t3100\tchr17\t7000\t7100\ttrans_low_score\t0.5
";
        let wg_idx = BedpeInMemoryIndex::from_reader(wg_text.as_bytes()).unwrap();
        let wg_chroms = vec![
            crate::GenomeChromSpan {
                name: "chr17".to_string(),
                short_name: "17".to_string(),
                length: 83_257_441,
                offset: 0,
            },
            crate::GenomeChromSpan {
                name: "chr20".to_string(),
                short_name: "20".to_string(),
                length: 64_444_167,
                offset: 83_257_441,
            },
        ];
        let wg_capped = wg_idx.query_whole_genome(&wg_chroms, 2);
        let mut kept: Vec<&str> = wg_capped.records.iter().map(|r| r.name.as_str()).collect();
        kept.sort_unstable();
        expect_that!(kept, eq(&vec!["long_low_score", "trans_low_score"]));
        expect_that!(wg_capped.truncated, eq(true));
        expect_that!(wg_capped.matched_total, eq(4));
        expect_that!(wg_capped.rank_basis.as_str(), eq("span"));
        let wg_all = wg_idx.query_whole_genome(&wg_chroms, 100);
        expect_that!(wg_all.records.len(), eq(4));
        expect_that!(wg_all.truncated, eq(false));
        expect_that!(wg_all.rank_basis.as_str(), eq(""));

        // End-to-end gzipped .bedpe.gz query through SpindleEngine
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let gz_path = format!("{tmp_dir}/loops.grch38.bedpe.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(bedpe_text.as_bytes()).unwrap();
        std::fs::write(&gz_path, gz.finish().unwrap()).unwrap();

        let engine = SpindleEngine::new();
        let resp = engine.query_region_sync(&RegionQuery {
            bedpe: gz_path,
            bedpe_labels: "[\"GM12878 Loops\"]".to_string(),
            contig: "chr20".to_string(),
            start: 119_500,
            end: 121_000,
            ..Default::default()
        });
        expect_that!(resp.bedpe_tracks.len(), eq(1));
        expect_that!(resp.bedpe_tracks[0].sample_name, eq("GM12878 Loops"));
        expect_that!(resp.bedpe_tracks[0].inferred_assembly.as_deref(), eq(Some("GRCh38")));
        expect_that!(resp.bedpe_tracks[0].data.records.len(), eq(3));
    }

    #[gtest]
    fn test_seg_parsing_indexing_and_engine_query() {
        use crate::engine::{RegionQuery, SpindleEngine};
        use crate::seg::{parse_seg_line, SegInMemoryIndex};
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        // 1. 5-column (no num.mark) and 6-column quoted cBioPortal/TCGA .seg lines
        let rec5 = parse_seg_line("SampleB\t7\t55000001\t55300000\t-1.125", 1)
            .expect("5-col .seg line should parse");
        expect_that!(rec5.sample, eq("SampleB"));
        expect_that!(rec5.chrom, eq("7"));
        expect_that!(rec5.start, eq(55_000_000)); // 1-based -> 0-based
        expect_that!(rec5.end, eq(55_300_000));
        expect_that!(rec5.num_mark, eq(None));
        expect_that!(rec5.seg_mean, eq(-1.125));

        let seg_text = "\
#type=COPY_NUMBER
'ID'\t'chrom'\t'loc.start'\t'loc.end'\t'num.mark'\t'seg.mean'
'TCGA-02-0001'\t'chr7'\t'55086725'\t'55275031'\t'142'\t'2.3500'
TCGA-02-0002\t7\t55000001\t55400000\t210\t-0.8500
TCGA-02-0003\tchr17\t7668402\t7687550\t64\t-1.4200
";
        let idx = SegInMemoryIndex::from_reader(seg_text.as_bytes()).unwrap();
        expect_that!(idx.records.len(), eq(3));
        expect_that!(idx.samples.len(), eq(3));
        expect_that!(idx.records[0].start, eq(55_086_724));
        expect_that!(idx.records[0].end, eq(55_275_031));
        expect_that!(idx.records[0].num_mark, eq(Some(142)));

        // Querying chr7 returns the 2 overlapping chr7 segments AND preserves all 3 cohort sample
        // names
        let chr7_res = idx.query_region("chr7", 55_100_000, 55_200_000, 100);
        expect_that!(chr7_res.records.len(), eq(2));
        expect_that!(chr7_res.total_samples, eq(3));
        expect_that!(chr7_res.samples.len(), eq(3));

        // End-to-end gzipped .seg.gz query through SpindleEngine
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let gz_path = format!("{tmp_dir}/gbm_cohort.hg19.seg.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(seg_text.as_bytes()).unwrap();
        std::fs::write(&gz_path, gz.finish().unwrap()).unwrap();

        let engine = SpindleEngine::new();
        let resp = engine.query_region_sync(&RegionQuery {
            seg: gz_path,
            seg_labels: "[\"TCGA GBM Cohort\"]".to_string(),
            contig: "chr7".to_string(),
            start: 55_080_000,
            end: 55_280_000,
            ..Default::default()
        });
        expect_that!(resp.seg_tracks.len(), eq(1));
        expect_that!(resp.seg_tracks[0].sample_name, eq("TCGA GBM Cohort"));
        expect_that!(resp.seg_tracks[0].inferred_assembly.as_deref(), eq(Some("GRCh37")));
        expect_that!(resp.ref_assembly.as_deref(), eq(Some("GRCh37")));
        expect_that!(resp.seg_tracks[0].data.records.len(), eq(2));
        expect_that!(resp.seg_tracks[0].data.total_samples, eq(3));
    }

    #[gtest]
    fn test_cytoband_parsing_yaml_and_engine_query() {
        use crate::bed::parse_cytoband_bytes;
        use crate::engine::{RegionQuery, SpindleEngine};
        use crate::presets::parse_tracks_yaml_str;
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        let cyto_tsv = "\
#chrom\tchromStart\tchromEnd\tname\tgieStain
chr20\t26400000\t28100000\tp11.1\tacen
chr20\t0\t2300000\tp13\tgneg
20\t28100000\t30900000\tq11.1\tacen
chr20\t2300000\t5000000\tp12.3\tgpos50
chr13\t6000000\t12000000\tp12\tstalk
";
        let table = parse_cytoband_bytes(cyto_tsv.as_bytes()).unwrap();
        let chr20_bands = table.get("20").expect("normalized key '20' present");
        expect_that!(chr20_bands.len(), eq(4));
        expect_that!(chr20_bands[0].start, eq(0));
        expect_that!(chr20_bands[0].name, eq("p13"));
        expect_that!(chr20_bands[0].stain, eq("gneg"));
        expect_that!(chr20_bands[1].name, eq("p12.3"));
        expect_that!(chr20_bands[1].stain, eq("gpos50"));
        expect_that!(chr20_bands[2].name, eq("p11.1"));
        expect_that!(chr20_bands[2].stain, eq("acen"));
        expect_that!(chr20_bands[3].name, eq("q11.1"));
        expect_that!(chr20_bands[3].stain, eq("acen"));

        let chr13_bands = table.get("13").expect("normalized key '13' present");
        expect_that!(chr13_bands.len(), eq(1));
        expect_that!(chr13_bands[0].stain, eq("stalk"));

        // Verify gzipped `.txt.gz` cytoband loading and `chr20` / `20` aliasing in SpindleEngine
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let gz_cyto_path = format!("{tmp_dir}/custom_cytoBandIdeo.txt.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(cyto_tsv.as_bytes()).unwrap();
        std::fs::write(&gz_cyto_path, gz.finish().unwrap()).unwrap();

        let engine = SpindleEngine::new();
        let resp = engine.query_region_sync(&RegionQuery {
            cytoband: gz_cyto_path.clone(),
            contig: "20".to_string(),
            start: 10_000_001,
            end: 10_000_200,
            ..Default::default()
        });
        expect_that!(resp.cytobands.len(), eq(4));
        expect_that!(resp.cytobands[0].name, eq("p13"));
        expect_that!(resp.cytobands[2].stain, eq("acen"));
        expect_that!(resp.contig_length, eq(30_900_000));

        // Verify `cytoband:` YAML parsing
        let yaml_str =
            format!("fasta: https://example.org/custom.fa\ncytoband: {gz_cyto_path}\ntracks: []\n");
        let cfg = parse_tracks_yaml_str(&yaml_str).unwrap();
        expect_that!(cfg.cytoband_uri.as_deref(), eq(Some(gz_cyto_path.as_str())));
    }

    #[gtest]
    fn test_select_primary_genome_chroms_karyotype_and_filtering() {
        let noisy_grch38 = vec![
            ("chrUn_GL000219v1".to_string(), 179_198),
            ("chr10".to_string(), 133_797_422),
            ("chr2".to_string(), 242_193_529),
            ("chr1_KI270706v1_random".to_string(), 175_055),
            ("chrX".to_string(), 156_040_895),
            ("chr1".to_string(), 248_956_422),
            ("chrM".to_string(), 16_569),
            ("HLA-A*01:01:01:01".to_string(), 3_503),
            ("chrEBV".to_string(), 171_823),
            ("chrY".to_string(), 57_227_415),
        ];
        let spans = crate::select_primary_genome_chroms(&noisy_grch38, Some("GRCh38"), true);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        expect_that!(names, eq(&vec!["chr1", "chr2", "chr10", "chrX", "chrY"]));
        expect_that!(spans[0].short_name, eq("1"));
        expect_that!(spans[0].offset, eq(0));
        expect_that!(spans[1].offset, eq(248_956_422));
        expect_that!(spans[3].short_name, eq("X"));
        expect_that!(spans[4].short_name, eq("Y"));

        // C. elegans Roman numerals + X (excluding MtDNA)
        let ce11 = vec![
            ("MtDNA".to_string(), 13_794),
            ("X".to_string(), 17_718_942),
            ("III".to_string(), 13_783_801),
            ("I".to_string(), 15_072_434),
            ("II".to_string(), 15_279_421),
        ];
        let ce_spans = crate::select_primary_genome_chroms(&ce11, None, false);
        let ce_names: Vec<&str> = ce_spans.iter().map(|s| s.name.as_str()).collect();
        expect_that!(ce_names, eq(&vec!["I", "II", "III", "X"]));

        // Drosophila chromosome arms
        let dm6_spans = crate::select_primary_genome_chroms(&[], Some("dm6"), false);
        let dm6_names: Vec<&str> = dm6_spans.iter().map(|s| s.short_name.as_str()).collect();
        expect_that!(dm6_names, eq(&vec!["2L", "2R", "3L", "3R", "4", "X", "Y"]));

        // YAML `region: "all"` parsing
        expect_that!(
            parse_region_str("all"),
            eq(&Some(("all".to_string(), 1u64, 3_500_000_000u64)))
        );
        expect_that!(
            parse_region_str("All:10,000-50,000"),
            eq(&Some(("all".to_string(), 10_000u64, 50_000u64)))
        );
    }

    #[gtest]
    fn test_whole_genome_query_across_all_track_types() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());

        // 1. Multi-contig FASTA + FAI (`chr1` = 20,000 bp, `chr2` = 12,000 bp, `chrM` = 500 bp)
        // `chrM` is excluded from nuclear Genome-Wide View (`total = 32,000 bp`).
        let fa_path = format!("{tmp_dir}/wg_test.fa");
        let fai_path = format!("{fa_path}.fai");
        let chr1_seq = "ACGT".repeat(5_000);
        let chr2_seq = "TGCA".repeat(3_000);
        let chrm_seq = "AAAA".repeat(125);
        let fa_text = format!(">chr1\n{chr1_seq}\n>chr2\n{chr2_seq}\n>chrM\n{chrm_seq}\n");
        let chr1_off = 6u64;
        let chr2_off = chr1_off + 20_000 + 1 + 6;
        let chrm_off = chr2_off + 12_000 + 1 + 6;
        let fai_text = format!(
            "chr1\t20000\t{chr1_off}\t20000\t20001\n\
             chr2\t12000\t{chr2_off}\t12000\t12001\n\
             chrM\t500\t{chrm_off}\t500\t501\n"
        );
        std::fs::write(&fa_path, fa_text.as_bytes()).unwrap();
        std::fs::write(&fai_path, fai_text.as_bytes()).unwrap();

        // 2. Subset CRAM containing ONLY `chr1` (verifying graceful 0x coverage on missing `chr2`)
        let cram_path = format!("{tmp_dir}/wg_subset_chr1.cram");
        let crai_path = format!("{cram_path}.crai");
        let (cram_bytes, crai_bytes) =
            build_minimal_cram_and_crai_bytes("chr1", 20_000, "Sample1", "read1", 11, 20);
        std::fs::write(&cram_path, &cram_bytes).unwrap();
        std::fs::write(&crai_path, &crai_bytes).unwrap();

        // 3. Multi-chromosome `.seg` copy-number track
        let seg_path = format!("{tmp_dir}/wg_cnv.seg");
        let seg_text = "\
ID\tchrom\tloc.start\tloc.end\tnum.mark\tseg.mean
Tumor1\tchr1\t1001\t5000\t40\t1.25
Tumor1\tchr2\t2001\t6000\t35\t-0.95
";
        std::fs::write(&seg_path, seg_text.as_bytes()).unwrap();

        // 4. Inter-chromosomal + cis `.bedpe` structural variant track
        let bedpe_path = format!("{tmp_dir}/wg_sv.bedpe");
        let bedpe_text = "\
chr1\t2000\t2500\tchr2\t3000\t3500\tBND_1_2\t85\t+\t-
chr2\t7000\t7500\tchr2\t9000\t9500\tDUP_2\t42\t-\t+
";
        std::fs::write(&bedpe_path, bedpe_text.as_bytes()).unwrap();

        // 5. Compact `.bed` track with BED12 exons across `chr1` and `chr2`
        let bed_path = format!("{tmp_dir}/wg_genes.bed");
        let bed_text = "\
chr1\t500\t1500\tGENE_A\t100\t+\t600\t1400\t0\t2\t200,300,\t0,700,
chr2\t4000\t5000\tGENE_B\t200\t-\t4100\t4900\t0\t2\t250,250,\t0,750,
";
        std::fs::write(&bed_path, bed_text.as_bytes()).unwrap();

        // 6. Multi-chromosome `.vcf` track (`chr1` SNV + `chr2` Insertion)
        let vcf_path = format!("{tmp_dir}/wg_vars.vcf");
        let vcf_text = "\
##fileformat=VCFv4.2
##contig=<ID=chr1,length=20000>
##contig=<ID=chr2,length=12000>
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO
chr1\t3000\trs1\tA\tG\t50\tPASS\t.
chr2\t5000\trs2\tC\tCTGA\t60\tPASS\t.
";
        std::fs::write(&vcf_path, vcf_text.as_bytes()).unwrap();

        // 7. Multi-chromosome `.bedGraph` continuous signal track
        let bg_path = format!("{tmp_dir}/wg_signal.bedGraph");
        let bg_text = "\
chr1\t0\t10000\t2.5
chr2\t2000\t8000\t8.0
";
        std::fs::write(&bg_path, bg_text.as_bytes()).unwrap();

        let engine = SpindleEngine::new();
        let resp = engine.query_region_sync(&RegionQuery {
            fasta: fa_path,
            bam: cram_path,
            vcf: vcf_path,
            bed: bed_path,
            bigwig: bg_path,
            bedpe: bedpe_path,
            seg: seg_path,
            contig: "All".to_string(),
            start: 1,
            end: 3_500_000_000,
            ..Default::default()
        });

        expect_that!(resp.warnings.is_empty(), eq(true));
        expect_that!(resp.contig, eq("all"));
        expect_that!(resp.contig_length, eq(32_000));
        expect_that!(resp.start, eq(1));
        expect_that!(resp.end, eq(32_000));
        expect_that!(resp.ref_seq, eq(""));
        expect_that!(resp.genome_chroms.len(), eq(2));
        expect_that!(resp.genome_chroms[0].name, eq("chr1"));
        expect_that!(resp.genome_chroms[0].offset, eq(0));
        expect_that!(resp.genome_chroms[0].length, eq(20_000));
        expect_that!(resp.genome_chroms[1].name, eq("chr2"));
        expect_that!(resp.genome_chroms[1].offset, eq(20_000));
        expect_that!(resp.genome_chroms[1].length, eq(12_000));

        // Subset CRAM emits approx_coverage across both chr1 and missing chr2 with zero warnings
        expect_that!(resp.bam_tracks.len(), eq(1));
        expect_that!(resp.bam_tracks[0].data.reads_skipped_zoom, eq(true));
        expect_that!(resp.bam_tracks[0].data.approx_coverage.is_empty(), eq(false));
        let last_cov = resp.bam_tracks[0].data.approx_coverage.last().unwrap();
        expect_that!(last_cov.end, eq(32_000));
        expect_that!(last_cov.depth, eq(0.0));

        // SEG segments shifted by +chrom.offset while preserving original `rec.chrom`
        expect_that!(resp.seg_tracks.len(), eq(1));
        let seg_recs = &resp.seg_tracks[0].data.records;
        expect_that!(seg_recs.len(), eq(2));
        expect_that!(seg_recs[0].chrom, eq("chr1"));
        expect_that!(seg_recs[0].start, eq(1_000));
        expect_that!(seg_recs[0].end, eq(5_000));
        expect_that!(seg_recs[1].chrom, eq("chr2"));
        expect_that!(seg_recs[1].start, eq(22_000));
        expect_that!(seg_recs[1].end, eq(26_000));

        // BEDPE keeps true local chromosome coordinates for both trans (`chr1 <-> chr2`) and cis
        expect_that!(resp.bedpe_tracks.len(), eq(1));
        let bp_recs = &resp.bedpe_tracks[0].data.records;
        expect_that!(bp_recs.len(), eq(2));
        expect_that!(bp_recs[0].chrom1, eq("chr1"));
        expect_that!(bp_recs[0].start1, eq(2_000));
        expect_that!(bp_recs[0].chrom2, eq("chr2"));
        expect_that!(bp_recs[0].start2, eq(3_000));

        // Compact BED shifts pos, end_pos, thick_start/end, and exon blocks while preserving chrom
        expect_that!(resp.bed_tracks.len(), eq(1));
        let bed_ivs = &resp.bed_tracks[0].intervals;
        expect_that!(bed_ivs.len(), eq(2));
        expect_that!(bed_ivs[1].chrom, eq("chr2"));
        expect_that!(bed_ivs[1].name, eq("GENE_B"));
        expect_that!(bed_ivs[1].pos, eq(24_000));
        expect_that!(bed_ivs[1].end_pos, eq(25_000));
        expect_that!(bed_ivs[1].thick_start, eq(Some(24_100)));
        expect_that!(bed_ivs[1].blocks, eq(&vec![[24_000, 24_250], [24_750, 25_000]]));

        // VCF emits exact shifted variants on compact callsets (`<= 2,500`) alongside proportional
        // SNV/Ins/Del bins across `[0, 32_000)`
        expect_that!(resp.vcf_tracks.len(), eq(1));
        let vcf_vars = &resp.vcf_tracks[0].variants;
        expect_that!(vcf_vars.len(), eq(2));
        expect_that!(vcf_vars[0].chrom, eq("chr1"));
        expect_that!(vcf_vars[0].vcf_pos, eq(3_000));
        expect_that!(vcf_vars[0].pos, eq(2_999));
        expect_that!(vcf_vars[1].chrom, eq("chr2"));
        expect_that!(vcf_vars[1].vcf_pos, eq(5_000));
        expect_that!(vcf_vars[1].pos, eq(24_999));
        let vcf_bins = &resp.vcf_tracks[0].bins;
        let total_snv: u32 = vcf_bins.iter().filter(|b| b.end <= 20_000).map(|b| b.snv_count).sum();
        let total_ins: u32 =
            vcf_bins.iter().filter(|b| b.start >= 20_000).map(|b| b.ins_count).sum();
        expect_that!(total_snv, eq(1));
        expect_that!(total_ins, eq(1));

        // BigWig / bedGraph aggregates signal across both chromosomes
        expect_that!(resp.bigwig_tracks.len(), eq(1));
        expect_that!(resp.bigwig_tracks[0].data.max_value, eq(8.0));
        expect_that!(resp.bigwig_tracks[0].data.min_value, eq(2.5));
    }

    #[gtest]
    fn test_happy_multi_sample_benchmark_scan() {
        use crate::vcf::{vcf_record_benchmark_classes, VcfBenchClassFilter};

        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        // hap.py layout: one VCF with `TRUTH` and `QUERY` sample columns, each with its own BD.
        // 6,000 TP records (more than the 4,000-record cap of a normal query) surround the errors.
        let vcf_path = format!("{tmp_dir}/sample.happy.vcf");
        let mut vcf = String::from(
            "##fileformat=VCFv4.2\n\
             ##contig=<ID=chr1,length=3000000>\n\
             ##FORMAT=<ID=GT,Number=1,Type=String,Description=\"Genotype\">\n\
             ##FORMAT=<ID=BD,Number=1,Type=String,Description=\"Decision for call (TP/FP/FN/N)\">\n\
             #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tTRUTH\tQUERY\n",
        );
        for i in 0..6_000u64 {
            let pos = 1_000 + i * 400;
            vcf.push_str(&format!("chr1\t{pos}\t.\tC\tT\t.\t.\t.\tGT:BD\t0/1:TP\t0/1:TP\n"));
            if i == 10 {
                // False negative: only the truth sample has the variant.
                vcf.push_str(&format!(
                    "chr1\t{}\t.\tA\tG\t.\t.\t.\tGT:BD\t0/1:FN\t.:.\n",
                    pos + 50
                ));
            } else if i == 2_000 {
                // False positive: only the query sample has the variant.
                vcf.push_str(&format!(
                    "chr1\t{}\t.\tG\tA\t.\t.\t.\tGT:BD\t.:.\t0/1:FP\n",
                    pos + 50
                ));
            } else if i == 5_000 {
                // Genotype mismatch: FN in truth and FP in query on the same record.
                vcf.push_str(&format!(
                    "chr1\t{}\t.\tT\tC\t.\t.\t.\tGT:BD\t1/1:FN\t0/1:FP\n",
                    pos + 50
                ));
            } else if i == 5_500 {
                // Outside the confident regions: not assessed.
                vcf.push_str(&format!(
                    "chr1\t{}\t.\tT\tA\t.\t.\t.\tGT:BD\t.:UNK\t0/1:UNK\n",
                    pos + 50
                ));
            }
        }
        std::fs::write(&vcf_path, vcf.as_bytes()).unwrap();

        expect_that!(VcfBenchClassFilter::parse(""), eq(None));
        expect_that!(VcfBenchClassFilter::parse("nonsense"), eq(None));
        expect_that!(
            VcfBenchClassFilter::parse("fp, FN"),
            eq(Some(VcfBenchClassFilter { tp: false, fp: true, fn_: true }))
        );

        let engine = SpindleEngine::new();
        // A normal whole-chromosome query is too dense to return records (bins only).
        let normal = engine.query_region_sync(&RegionQuery {
            vcf: vcf_path.clone(),
            contig: "chr1".to_string(),
            start: 1,
            end: 3_000_000,
            skip_reads: true,
            ..Default::default()
        });
        expect_that!(normal.vcf_tracks[0].variants.len(), eq(0));
        expect_that!(normal.vcf_tracks[0].bench_counts, eq(None));

        // The benchmark scan returns only the FP / FN records, with counts for every class.
        let scan = engine.query_region_sync(&RegionQuery {
            vcf: vcf_path.clone(),
            contig: "chr1".to_string(),
            start: 1,
            end: 3_000_000,
            skip_reads: true,
            vcf_bench_classes: "FP,FN".to_string(),
            ..Default::default()
        });
        let track = &scan.vcf_tracks[0];
        expect_that!(track.variants.len(), eq(3));
        expect_that!(track.bins.len(), eq(0));
        expect_that!(track.bench_truncated, eq(false));
        let counts = track.bench_counts.expect("benchmark counts");
        expect_that!(counts.tp, eq(6_000));
        expect_that!(counts.fp, eq(2));
        expect_that!(counts.fn_, eq(2));
        // The query sample's FORMAT values are kept alongside the truth sample's.
        expect_that!(vcf_record_benchmark_classes(&track.variants[0]), eq((false, false, true)));
        expect_that!(vcf_record_benchmark_classes(&track.variants[1]), eq((false, true, false)));
        expect_that!(vcf_record_benchmark_classes(&track.variants[2]), eq((false, true, true)));
        expect_that!(track.variants[2].format_fields.get("BD").map(|s| s.as_str()), eq(Some("FN")));
        expect_that!(
            track.variants[2].extra_sample_fields[0].get("BD").map(|s| s.as_str()),
            eq(Some("FP"))
        );
        let json = serde_json::to_string(track).unwrap();
        expect_that!(json.contains("\"bench_counts\":{\"tp\":6000,\"fp\":2,\"fn\":2}"), eq(true));

        // Requesting TP over a sub-region returns just that region's TP records.
        let all = engine.query_region_sync(&RegionQuery {
            vcf: vcf_path,
            contig: "chr1".to_string(),
            start: 1,
            end: 1_000_000,
            skip_reads: true,
            vcf_bench_classes: "TP".to_string(),
            ..Default::default()
        });
        expect_that!(all.vcf_tracks[0].bench_truncated, eq(false));
        expect_that!(all.vcf_tracks[0].variants.len(), eq(2_498));
    }

    #[gtest]
    fn test_count_driven_vcf_and_per_track_bam_visibility() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());

        // 1. Compact VCF (5 variants across 2 Mb) vs. Dense VCF (4,050 variants across 2 Mb)
        let compact_vcf_path = format!("{tmp_dir}/compact_wide.vcf");
        let mut compact_vcf = String::from(
            "##fileformat=VCFv4.2\n\
             ##contig=<ID=chr1,length=3000000>\n\
             #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
        );
        for i in 0..5u64 {
            let pos = 10_000 + i * 350_000;
            compact_vcf.push_str(&format!("chr1\t{pos}\trs{i}\tA\tG\t50\tPASS\t.\n"));
        }
        std::fs::write(&compact_vcf_path, compact_vcf.as_bytes()).unwrap();

        let dense_vcf_path = format!("{tmp_dir}/dense_wide.vcf");
        let mut dense_vcf = String::from(
            "##fileformat=VCFv4.2\n\
             ##contig=<ID=chr1,length=3000000>\n\
             #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
        );
        for i in 0..4_050u64 {
            let pos = 1_000 + i * 400;
            dense_vcf.push_str(&format!("chr1\t{pos}\td{i}\tC\tT\t40\tPASS\t.\n"));
        }
        std::fs::write(&dense_vcf_path, dense_vcf.as_bytes()).unwrap();

        // 2. Two CRAM tracks over a 200 kb window (`chr1:1-200,000`) to test per-track
        // `bam_skip_reads = "[true, false]"` up to `MAX_BAM_READ_QUERY_BP` (`650 kb`).
        let fa_path = format!("{tmp_dir}/vis_range.fa");
        let fai_path = format!("{fa_path}.fai");
        let chr1_seq = "ACGT".repeat(75_000); // 300,000 bp
        std::fs::write(&fa_path, format!(">chr1\n{chr1_seq}\n").as_bytes()).unwrap();
        std::fs::write(&fai_path, b"chr1\t300000\t6\t300000\t300001\n").unwrap();

        let cram1 = format!("{tmp_dir}/vis_track0.cram");
        let cram2 = format!("{tmp_dir}/vis_track1.cram");
        let (cram_bytes, crai_bytes) =
            build_minimal_cram_and_crai_bytes("chr1", 300_000, "S1", "read_vis_1", 101, 20);
        std::fs::write(&cram1, &cram_bytes).unwrap();
        std::fs::write(format!("{cram1}.crai"), &crai_bytes).unwrap();
        std::fs::write(&cram2, &cram_bytes).unwrap();
        std::fs::write(format!("{cram2}.crai"), &crai_bytes).unwrap();

        let engine = SpindleEngine::new();
        let wide_resp = engine.query_region_sync(&RegionQuery {
            vcf: format!("{compact_vcf_path},{dense_vcf_path}"),
            contig: "chr1".to_string(),
            start: 1,
            end: 2_000_000,
            skip_reads: true,
            ..Default::default()
        });
        expect_that!(wide_resp.warnings.is_empty(), eq(true));
        expect_that!(wide_resp.vcf_tracks.len(), eq(2));
        // Compact VCF keeps all 5 exact variants even when `skip_reads == true` at 2 Mb!
        expect_that!(wide_resp.vcf_tracks[0].variants.len(), eq(5));
        let compact_bin_sum: u32 = wide_resp.vcf_tracks[0].bins.iter().map(|b| b.count).sum();
        expect_that!(compact_bin_sum, eq(5));
        // Dense VCF (> 4,000 calls) truncates `variants` and returns exact density `bins`
        expect_that!(wide_resp.vcf_tracks[1].variants.is_empty(), eq(true));
        let dense_bin_sum: u32 = wide_resp.vcf_tracks[1].bins.iter().map(|b| b.count).sum();
        expect_that!(dense_bin_sum, eq(4_050));

        // Whole-genome query on dense VCF (> 2,500 calls) falls back to bins cleanly
        let wg_dense = engine.query_region_sync(&RegionQuery {
            vcf: dense_vcf_path,
            contig: "All".to_string(),
            start: 1,
            end: 3_000_000,
            ..Default::default()
        });
        expect_that!(wg_dense.vcf_tracks[0].variants.is_empty(), eq(true));
        let wg_bin_sum: u32 = wg_dense.vcf_tracks[0].bins.iter().map(|b| b.count).sum();
        expect_that!(wg_bin_sum, eq(4_050));

        // Per-track `bam_skip_reads` at 200 kb skips Track 0 while loading reads for Track 1
        let vis_resp = engine.query_region_sync(&RegionQuery {
            fasta: fa_path,
            bam: format!("{cram1},{cram2}"),
            bam_skip_reads: "[true, false]".to_string(),
            skip_reads: true,
            contig: "chr1".to_string(),
            start: 1,
            end: 200_000,
            ..Default::default()
        });
        expect_that!(vis_resp.warnings.is_empty(), eq(true));
        expect_that!(vis_resp.bam_tracks.len(), eq(2));
        expect_that!(vis_resp.bam_tracks[0].data.reads_skipped_zoom, eq(true));
        expect_that!(vis_resp.bam_tracks[0].data.reads.is_empty(), eq(true));
        expect_that!(vis_resp.bam_tracks[1].data.reads_skipped_zoom, eq(false));
        expect_that!(vis_resp.bam_tracks[1].data.reads.len(), eq(1));

        // YAML parsing & default propagation for new display/threshold/visibility fields
        let yaml_cfg = crate::presets::parse_tracks_yaml_str(
            r#"
view:
  read_visibility_bp: 250000
tracks:
  BAM Default:
    path: gs://bucket/a.bam
    type: bam
  BAM Override:
    path: gs://bucket/b.bam
    type: bam
    visibility_range_bp: 100000
  Pangenome Default:
    path: gs://bucket/graph.gbz.db
    type: pangenome
  Truth VCF:
    path: gs://bucket/truth.vcf.gz
    type: vcf
    vcf_display_mode: variants
    vcf_histogram_threshold: 2500
  Dense BED:
    path: gs://bucket/features.bed.gz
    type: bed
    bed_display_mode: histogram
    bed_histogram_threshold: 500
"#,
        )
        .unwrap();
        expect_that!(yaml_cfg.view.read_visibility_bp, eq(Some(250_000)));
        // Each BAM track gets a companion Coverage track, so 5 configured tracks become 7.
        expect_that!(yaml_cfg.track_list.len(), eq(7));
        let non_cov: Vec<_> =
            yaml_cfg.track_list.iter().filter(|t| t.track_type != "coverage").collect();
        expect_that!(non_cov.len(), eq(5));
        expect_that!(non_cov[0].read_visibility_bp, eq(Some(250_000)));
        expect_that!(non_cov[1].read_visibility_bp, eq(Some(100_000)));
        expect_that!(non_cov[2].read_visibility_bp, eq(Some(250_000)));
        expect_that!(non_cov[3].vcf_display_mode.as_deref(), eq(Some("variants")));
        expect_that!(non_cov[3].vcf_histogram_threshold, eq(Some(2_500)));
        expect_that!(non_cov[4].bed_display_mode.as_deref(), eq(Some("histogram")));
        expect_that!(non_cov[4].bed_histogram_threshold, eq(Some(500)));
    }

    #[gtest]
    fn test_scoped_gcs_token_thread_isolation_and_per_base_bam_depth_cap() {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;

        let build_bgzf_block = |uncompressed: &[u8]| -> Vec<u8> {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(uncompressed).unwrap();
            let cdata = enc.finish().unwrap();
            let bsize = (18 + cdata.len() + 8 - 1) as u16;
            let mut block = Vec::new();
            block.extend_from_slice(&[31, 139, 8, 4, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0]);
            block.extend_from_slice(&bsize.to_le_bytes());
            block.extend_from_slice(&cdata);
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&(uncompressed.len() as u32).to_le_bytes());
            block
        };

        crate::gcs_io::set_runtime_gcs_access_token(None);
        expect_that!(crate::gcs_io::get_runtime_gcs_access_token(), none());
        {
            let _outer =
                crate::gcs_io::enter_scoped_gcs_access_token(Some("Bearer tok_req_a".to_string()));
            expect_that!(
                crate::gcs_io::get_runtime_gcs_access_token().as_deref(),
                eq(Some("tok_req_a"))
            );
            // Concurrent worker thread without a scoped guard must NOT observe `tok_req_a`
            let other_thread_tok =
                std::thread::spawn(crate::gcs_io::get_runtime_gcs_access_token).join().unwrap();
            expect_that!(other_thread_tok, none());
            {
                let _inner =
                    crate::gcs_io::enter_scoped_gcs_access_token(Some("tok_req_b".to_string()));
                expect_that!(
                    crate::gcs_io::get_runtime_gcs_access_token().as_deref(),
                    eq(Some("tok_req_b"))
                );
            }
            expect_that!(
                crate::gcs_io::get_runtime_gcs_access_token().as_deref(),
                eq(Some("tok_req_a"))
            );
        }
        expect_that!(crate::gcs_io::get_runtime_gcs_access_token(), none());

        // Verify `ParsedRegionQuery::bam_depth_cap_for` decouples per-base depth cap from 6x
        // overscan `bam_max_reads` while clamping cleanly.
        let pq = crate::engine::ParsedRegionQuery::from_query(&crate::engine::RegionQuery {
            bam: "a.bam,b.bam".to_string(),
            bam_max_reads: "50000,12000".to_string(),
            bam_depth_caps: "10000".to_string(),
            ..Default::default()
        });
        expect_that!(pq.bam_max_reads_for(0), eq(50_000));
        expect_that!(pq.bam_depth_cap_for(0), eq(10_000));
        expect_that!(pq.bam_max_reads_for(1), eq(12_000));
        expect_that!(pq.bam_depth_cap_for(1), eq(12_000));

        // Build a synthetic BAM with 35 reads all piled up at pos 0..4 and verify
        // `query_bam_region_with_depth_cap(..., max_reads = 200, per_base_depth_cap = 15)`
        // caps single-locus pileup reads at 15 while `BaseCoverageBin.depth` still counts all 35.
        let mut uncomp = Vec::new();
        uncomp.extend_from_slice(b"BAM\x01");
        let hdr_text = b"@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr20\tLN:100\n";
        uncomp.extend_from_slice(&(hdr_text.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(hdr_text);
        uncomp.extend_from_slice(&1i32.to_le_bytes());
        let cname = b"chr20\0";
        uncomp.extend_from_slice(&(cname.len() as i32).to_le_bytes());
        uncomp.extend_from_slice(cname);
        uncomp.extend_from_slice(&100i32.to_le_bytes());

        let rec_uncomp_offset = uncomp.len();
        for idx in 0..35u32 {
            let name = format!("r{idx}\0");
            let cigar_op: u32 = (4 << 4) | 0; // 4M
            let l_seq: i32 = 4;
            let quals: [u8; 4] = [35; 4];
            let mut rec = Vec::new();
            rec.extend_from_slice(&0i32.to_le_bytes());
            rec.extend_from_slice(&0i32.to_le_bytes());
            rec.push(name.len() as u8);
            rec.push(60u8);
            rec.extend_from_slice(&4681u16.to_le_bytes());
            rec.extend_from_slice(&1u16.to_le_bytes());
            rec.extend_from_slice(&0u16.to_le_bytes());
            rec.extend_from_slice(&l_seq.to_le_bytes());
            rec.extend_from_slice(&(-1i32).to_le_bytes());
            rec.extend_from_slice(&(-1i32).to_le_bytes());
            rec.extend_from_slice(&0i32.to_le_bytes());
            rec.extend_from_slice(name.as_bytes());
            rec.extend_from_slice(&cigar_op.to_le_bytes());
            rec.extend_from_slice(&[0x12, 0x48]); // ACGT
            rec.extend_from_slice(&quals);
            uncomp.extend_from_slice(&(rec.len() as i32).to_le_bytes());
            uncomp.extend_from_slice(&rec);
        }

        let mut bgzf_bytes = build_bgzf_block(&uncomp);
        bgzf_bytes.extend_from_slice(&build_bgzf_block(&[]));

        let mut bai_bytes = Vec::new();
        bai_bytes.extend_from_slice(b"BAI\x01");
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&4681u32.to_le_bytes());
        bai_bytes.extend_from_slice(&1i32.to_le_bytes());
        bai_bytes.extend_from_slice(&(rec_uncomp_offset as u64).to_le_bytes());
        bai_bytes.extend_from_slice(&(uncomp.len() as u64).to_le_bytes());
        bai_bytes.extend_from_slice(&0i32.to_le_bytes());

        let bam_path = std::env::temp_dir().join("test_per_base_depth_cap.bam");
        std::fs::write(&bam_path, &bgzf_bytes).unwrap();
        let bam_uri = bam_path.to_str().unwrap();

        let mut reader = crate::bgzf::BgzfReader::open(bam_uri).unwrap();
        let _hdr = crate::bam::read_bam_header(&mut reader).unwrap();
        let bai = crate::bam::BaiIndex::parse(&bai_bytes).unwrap();
        let res = crate::bam::query_bam_region_with_depth_cap(
            &mut reader,
            &bai,
            0,
            0,
            4,
            "ACGT",
            200,
            15,
        )
        .unwrap();
        expect_that!(res.reads.len(), eq(15));
        expect_that!(res.sampled, eq(true));
        expect_that!(res.coverage[0].depth, eq(35));
        let _ = std::fs::remove_file(&bam_path);
    }
}
