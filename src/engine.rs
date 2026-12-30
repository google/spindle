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

//! Shared index cache and genomic region query engine used by both the Axum HTTP server
//! (`src/main.rs`) and the standalone WebAssembly Web Worker (`src/wasm_api.rs`).

use crate::bam::{
    calibrate_bai_from_initial_records, query_bam_region_with_depth_cap, read_bam_header,
    ApproxCoverageBin, BaiIndex, BamHeader, BamRegionResult,
};
use crate::bed::{
    calibrate_tabix_bed_index, load_cytoband_table_from_uri, query_tabix_bed_bins_or_estimate,
    query_tabix_bed_region, query_tabix_bed_region_if_compact, query_tabix_bed_whole_genome,
    BedInMemoryIndex, MAX_EAGER_IN_MEMORY_TABIX_BED_BYTES, MAX_IN_MEMORY_BED_BYTES,
};
use crate::bedpe::{
    query_bedpe_tabix_region, query_bedpe_tabix_whole_genome, BedpeInMemoryIndex,
    MAX_BEDPE_RECORDS_PER_QUERY, MAX_IN_MEMORY_BEDPE_BYTES,
};
use crate::bgzf::BgzfReader;
use crate::bigwig::{
    query_tabix_bedgraph_region, query_tabix_bedgraph_whole_genome, BedGraphInMemoryIndex,
    BigWigHeaderIndex, MAX_IN_MEMORY_BEDGRAPH_BYTES,
};
use crate::cram::{query_cram_region_with_depth_cap, read_cram_header, CraiIndex};
use crate::fasta::{FaiRecord, FastaIndex};
use crate::gcs_io::{
    get_file_size, normalize_gcs_path, sanitize_warning_message, to_display_uri,
    CachedRandomAccessFile, IoStats,
};
use crate::pangenome::{
    is_valid_pangenome_extension, resolve_pangenome_uri, CachedPangenomeSource,
    PangenomeRegionResult,
};
use crate::presets::{parse_bool_list, parse_labels_list, parse_usize_list, split_uri_list};
use crate::seg::{
    query_seg_tabix_region, query_seg_tabix_whole_genome, SegInMemoryIndex,
    MAX_IN_MEMORY_SEG_BYTES, MAX_SEG_RECORDS_PER_QUERY,
};
use crate::vcf::{
    collect_vcf_benchmark_scan, compute_vcf_bins_from_variants, query_tabix_vcf_whole_genome,
    query_vcf_bins_or_estimate, query_vcf_region_if_compact, query_vcf_region_with_cap,
    read_vcf_header_meta_and_calibrate, scan_vcf_region_benchmark, TbiIndex, VcfBenchClassFilter,
    VcfHeaderMeta, VcfInMemoryIndex, MAX_BENCHMARK_SCAN_RECORDS,
    MAX_EAGER_IN_MEMORY_TABIX_VCF_BYTES, MAX_IN_MEMORY_VCF_BYTES,
};
use crate::{
    allocate_proportional_chrom_bins, find_contig_length_in_pairs, infer_assembly_from_text,
    infer_reference_assembly, is_whole_genome_contig, select_primary_genome_chroms, BamTrackData,
    BedTrackData, BedpeTrackData, BigWigTrackData, CytobandRecord, GenomeChromSpan,
    PangenomeTrackData, RegionResponse, SegTrackData, TelemetrySummary, VcfTrackData,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

pub const MAX_FASTA_QUERY_BP: u64 = 100_000;
pub const MAX_BAM_READ_QUERY_BP: u64 = 650_000;
pub const MAX_VCF_QUERY_BP: u64 = 500_000;
pub const MAX_TABIX_BED_QUERY_BP: u64 = 5_000_000;
const MAX_COMPACT_VCF_VARIANTS: usize = 4_000;
const MAX_WHOLE_GENOME_COMPACT_VCF_VARIANTS: usize = 2_500;
const MAX_MACRO_VCF_TABIX_CHUNK_BYTES: u64 = 768 * 1024;
const MAX_MACRO_BED_RAW_INTERVALS: usize = 4_000;
const MAX_MACRO_BIGBED_LEAF_BYTES: u64 = 768 * 1024;
const MAX_MACRO_TABIX_CHUNK_BYTES: u64 = 512 * 1024;

/// Cross-platform high-resolution timer that works on both native targets (`std::time::Instant`)
/// and `wasm32-unknown-unknown` (`js_now_ms()`).
pub struct PerfTimer {
    #[cfg(not(target_arch = "wasm32"))]
    t0: std::time::Instant,
    #[cfg(target_arch = "wasm32")]
    t0_ms: f64,
}

impl PerfTimer {
    pub fn start() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            t0: std::time::Instant::now(),
            #[cfg(target_arch = "wasm32")]
            t0_ms: crate::gcs_io::js_now_ms(),
        }
    }

    pub fn elapsed_ms(&self) -> f64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.t0.elapsed().as_secs_f64() * 1000.0
        }
        #[cfg(target_arch = "wasm32")]
        {
            (crate::gcs_io::js_now_ms() - self.t0_ms).max(0.0)
        }
    }
}

pub fn extract_file_basename(uri: &str) -> String {
    let trimmed = uri.trim().trim_end_matches('/');
    let after_scheme = trimmed.strip_prefix("local://").unwrap_or(trimmed);
    after_scheme.rsplit('/').next().unwrap_or(after_scheme).to_string()
}

pub fn infer_sample_from_filename(file_name: &str) -> String {
    if file_name.contains("CoLoRSdb") {
        return "CoLoRSdb PoN".to_string();
    }
    if file_name.contains("HG2-T2TQ100") || file_name.starts_with("HG002") {
        return "HG002".to_string();
    }
    let stem = file_name
        .strip_suffix(".vcf.gz")
        .or_else(|| file_name.strip_suffix(".vcf.bgz"))
        .or_else(|| file_name.strip_suffix(".bcf.gz"))
        .or_else(|| file_name.strip_suffix(".bcf.bgz"))
        .or_else(|| file_name.strip_suffix(".bcf"))
        .or_else(|| file_name.strip_suffix(".vcf"))
        .or_else(|| file_name.strip_suffix(".bedpe.gz"))
        .or_else(|| file_name.strip_suffix(".bedpe.bgz"))
        .or_else(|| file_name.strip_suffix(".bedpe.txt"))
        .or_else(|| file_name.strip_suffix(".bedpe"))
        .or_else(|| file_name.strip_suffix(".seg.gz"))
        .or_else(|| file_name.strip_suffix(".seg.bgz"))
        .or_else(|| file_name.strip_suffix(".seg.txt"))
        .or_else(|| file_name.strip_suffix(".seg"))
        .or_else(|| file_name.strip_suffix(".cbs"))
        .or_else(|| file_name.strip_suffix(".bed.gz"))
        .or_else(|| file_name.strip_suffix(".bed"))
        .or_else(|| file_name.strip_suffix(".bam"))
        .or_else(|| file_name.strip_suffix(".cram"))
        .or_else(|| file_name.strip_suffix(".bw"))
        .or_else(|| file_name.strip_suffix(".bigWig"))
        .or_else(|| file_name.strip_suffix(".bigwig"))
        .or_else(|| file_name.strip_suffix(".bb"))
        .or_else(|| file_name.strip_suffix(".bigBed"))
        .or_else(|| file_name.strip_suffix(".bigbed"))
        .or_else(|| file_name.strip_suffix(".bedGraph.gz"))
        .or_else(|| file_name.strip_suffix(".bedgraph.gz"))
        .or_else(|| file_name.strip_suffix(".bedGraph"))
        .or_else(|| file_name.strip_suffix(".bedgraph"))
        .or_else(|| file_name.strip_suffix(".wig.gz"))
        .or_else(|| file_name.strip_suffix(".wig"))
        .or_else(|| file_name.strip_suffix(".gbz.db"))
        .or_else(|| file_name.strip_suffix(".gbz"))
        .or_else(|| file_name.strip_suffix(".gfa.gz"))
        .or_else(|| file_name.strip_suffix(".gfa.bgz"))
        .or_else(|| file_name.strip_suffix(".gfa"))
        .unwrap_or(file_name);
    stem.split(['.', '_']).next().unwrap_or(stem).to_string()
}

#[derive(Default)]
pub struct IndexCache {
    pub fasta_indices: HashMap<String, Arc<FastaIndex>>,
    pub fasta_readers: HashMap<String, Arc<Mutex<CachedRandomAccessFile>>>,
    pub bam_indices: HashMap<String, Arc<(BamHeader, BaiIndex)>>,
    pub bam_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub cram_indices: HashMap<String, Arc<(BamHeader, CraiIndex, u8)>>,
    pub cram_readers: HashMap<String, Arc<Mutex<CachedRandomAccessFile>>>,
    pub vcf_indices: HashMap<String, Arc<(TbiIndex, VcfHeaderMeta)>>,
    pub vcf_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub vcf_memory_indices: HashMap<String, Arc<VcfInMemoryIndex>>,
    pub bed_tabix_indices: HashMap<String, Arc<TbiIndex>>,
    pub bed_tabix_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub bed_memory_indices: HashMap<String, Arc<BedInMemoryIndex>>,
    pub bigbed_indices: HashMap<String, Arc<BigWigHeaderIndex>>,
    pub bigbed_readers: HashMap<String, Arc<Mutex<CachedRandomAccessFile>>>,
    pub bigbed_search_indices: HashMap<String, Option<Arc<BedInMemoryIndex>>>,
    pub bigwig_indices: HashMap<String, Arc<BigWigHeaderIndex>>,
    pub bigwig_readers: HashMap<String, Arc<Mutex<CachedRandomAccessFile>>>,
    pub bedgraph_tabix_indices: HashMap<String, Arc<TbiIndex>>,
    pub bedgraph_tabix_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub bedgraph_memory_indices: HashMap<String, Arc<BedGraphInMemoryIndex>>,
    pub pangenome_sources: HashMap<String, CachedPangenomeSource>,
    pub bedpe_tabix_indices: HashMap<String, Arc<TbiIndex>>,
    pub bedpe_tabix_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub bedpe_memory_indices: HashMap<String, Arc<BedpeInMemoryIndex>>,
    pub seg_tabix_indices: HashMap<String, Arc<TbiIndex>>,
    pub seg_tabix_readers: HashMap<String, Arc<Mutex<BgzfReader>>>,
    pub seg_memory_indices: HashMap<String, Arc<SegInMemoryIndex>>,
    pub cytoband_tables: HashMap<String, Arc<HashMap<String, Vec<CytobandRecord>>>>,
}

pub enum CachedSegSource {
    Tabix(Arc<TbiIndex>, Arc<Mutex<BgzfReader>>),
    InMemory(Arc<SegInMemoryIndex>),
}

pub enum CachedBedpeSource {
    Tabix(Arc<TbiIndex>, Arc<Mutex<BgzfReader>>),
    InMemory(Arc<BedpeInMemoryIndex>),
}

pub enum CachedVcfSource {
    Tabix(Arc<(TbiIndex, VcfHeaderMeta)>, Arc<Mutex<BgzfReader>>),
    InMemory(Arc<VcfInMemoryIndex>),
}

pub enum CachedBedSource {
    BigBed(Arc<BigWigHeaderIndex>, Arc<Mutex<CachedRandomAccessFile>>),
    Tabix(Arc<TbiIndex>, Arc<Mutex<BgzfReader>>),
    InMemory(Arc<BedInMemoryIndex>),
}

pub enum CachedBigWigSource {
    Binary(Arc<BigWigHeaderIndex>, Arc<Mutex<CachedRandomAccessFile>>),
    TabixBedGraph(Arc<TbiIndex>, Arc<Mutex<BgzfReader>>),
    InMemoryBedGraph(Arc<BedGraphInMemoryIndex>),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContigsQuery {
    #[serde(default)]
    pub fasta: String,
    #[serde(default)]
    pub bam: String,
    #[serde(default)]
    pub pangenome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContigsResponse {
    pub contigs: Vec<FaiRecord>,
    pub resolved_fasta: String,
    pub elapsed_ms: f64,
    pub io_stats: IoStats,
    pub index_cached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionQuery {
    #[serde(default)]
    pub fasta: String,
    #[serde(default)]
    pub cytoband: String,
    #[serde(default)]
    pub bam: String,
    #[serde(default)]
    pub bam_labels: String,
    #[serde(default)]
    pub vcf: String,
    #[serde(default)]
    pub vcf_labels: String,
    #[serde(default)]
    pub bed: String,
    #[serde(default)]
    pub bed_labels: String,
    #[serde(default)]
    pub bigwig: String,
    #[serde(default)]
    pub bigwig_labels: String,
    #[serde(default)]
    pub pangenome: String,
    #[serde(default)]
    pub pangenome_labels: String,
    #[serde(default)]
    pub bedpe: String,
    #[serde(default)]
    pub bedpe_labels: String,
    #[serde(default)]
    pub seg: String,
    #[serde(default)]
    pub seg_labels: String,
    #[serde(default = "default_contig")]
    pub contig: String,
    /// 1-based inclusive start coordinate.
    #[serde(default = "default_start")]
    pub start: u64,
    /// 1-based inclusive end coordinate.
    #[serde(default = "default_end")]
    pub end: u64,
    #[serde(default = "default_max_reads")]
    pub max_reads: usize,
    #[serde(default)]
    pub bam_max_reads: String,
    /// Optional comma-separated per-BAM single-base pileup depth caps (defaulting to each track's
    /// `Max Reads`), decoupled from `bam_max_reads` when `6x` horizontal overscan increases the
    /// total buffer read budget.
    #[serde(default)]
    pub bam_depth_caps: String,
    #[serde(default)]
    pub bam_skip_reads: String,
    #[serde(default)]
    pub pangenome_skip_reads: String,
    /// When true, skips fetching BAM/CRAM read alignments and per-base coverage (used when the
    /// viewport is zoomed out beyond the read-loading threshold).
    #[serde(default)]
    pub skip_reads: bool,
    /// Comma-separated benchmark decision classes (`TP`, `FP`, `FN`). When set, each VCF track is
    /// scanned over the whole requested region and only records carrying one of these
    /// `FORMAT/BD` classes are returned, with per-class counts, instead of the usual capped
    /// variants or density bins.
    #[serde(default)]
    pub vcf_bench_classes: String,
}

impl Default for RegionQuery {
    fn default() -> Self {
        Self {
            fasta: String::new(),
            cytoband: String::new(),
            bam: String::new(),
            bam_labels: String::new(),
            vcf: String::new(),
            vcf_labels: String::new(),
            bed: String::new(),
            bed_labels: String::new(),
            bigwig: String::new(),
            bigwig_labels: String::new(),
            pangenome: String::new(),
            pangenome_labels: String::new(),
            bedpe: String::new(),
            bedpe_labels: String::new(),
            seg: String::new(),
            seg_labels: String::new(),
            contig: default_contig(),
            start: default_start(),
            end: default_end(),
            max_reads: default_max_reads(),
            bam_max_reads: String::new(),
            bam_depth_caps: String::new(),
            bam_skip_reads: String::new(),
            pangenome_skip_reads: String::new(),
            skip_reads: false,
            vcf_bench_classes: String::new(),
        }
    }
}

fn default_contig() -> String {
    "chr20".to_string()
}
fn default_start() -> u64 {
    10_002_130
}
fn default_end() -> u64 {
    10_002_360
}
fn default_max_reads() -> usize {
    10_000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BedSearchQuery {
    #[serde(default)]
    pub bed: String,
    #[serde(default)]
    pub bed_labels: String,
    #[serde(default)]
    pub contig: String,
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_bed_search_limit")]
    pub limit: usize,
}

fn default_bed_search_limit() -> usize {
    20
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BedFeatureMatch {
    pub name: String,
    pub chrom: String,
    /// 1-based inclusive start coordinate.
    pub start: u64,
    /// 1-based inclusive end coordinate.
    pub end: u64,
    pub length_bp: u64,
    pub interval_count: usize,
    pub strand: Option<String>,
    pub track_name: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BedSearchResponse {
    pub matches: Vec<BedFeatureMatch>,
    pub total_indexed_features: usize,
}

/// Thread-safe, cloneable index cache and query engine shared across HTTP handlers and WASM calls.
#[derive(Clone, Default)]
pub struct SpindleEngine {
    pub cache: Arc<RwLock<IndexCache>>,
    pub load_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

const MAX_CACHED_TRACK_READERS_PER_TYPE: usize = 16;

impl SpindleEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached indices and file readers (e.g. when local files are re-mounted or auth
    /// credentials change).
    pub fn clear_cache(&self) {
        if let Ok(mut guard) = self.cache.write() {
            *guard = IndexCache::default();
        }
    }

    /// Returns a per-URI mutex so concurrent requests for the same cold track serialize their
    /// initial index load while requests for different tracks proceed in parallel.
    pub fn acquire_uri_load_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut guard = self.load_locks.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() > 256 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(guard.entry(key.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    pub fn get_or_load_fasta(
        &self,
        fasta_uri: &str,
    ) -> Result<(Arc<FastaIndex>, Arc<Mutex<CachedRandomAccessFile>>, IoStats, bool), String> {
        let key = normalize_gcs_path(fasta_uri);
        if let Ok(guard) = self.cache.read() {
            if let (Some(idx), Some(reader)) =
                (guard.fasta_indices.get(&key), guard.fasta_readers.get(&key))
            {
                return Ok((Arc::clone(idx), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(idx), Some(reader)) =
                (guard.fasta_indices.get(&key), guard.fasta_readers.get(&key))
            {
                return Ok((Arc::clone(idx), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let (idx, stats) = FastaIndex::load_for_fasta(&key).map_err(|e| e.to_string())?;
        let file = CachedRandomAccessFile::open(&key).map_err(|e| e.to_string())?;
        let arc_idx = Arc::new(idx);
        let arc_reader = Arc::new(Mutex::new(file));
        if let Ok(mut guard) = self.cache.write() {
            guard.fasta_indices.insert(key.clone(), Arc::clone(&arc_idx));
            guard.fasta_readers.insert(key, Arc::clone(&arc_reader));
        }
        Ok((arc_idx, arc_reader, stats, false))
    }

    pub fn get_or_load_bam(
        &self,
        bam_uri: &str,
    ) -> Result<(Arc<(BamHeader, BaiIndex)>, Arc<Mutex<BgzfReader>>, IoStats, bool), String> {
        let key = normalize_gcs_path(bam_uri);
        if let Ok(guard) = self.cache.read() {
            if let (Some(meta), Some(reader)) =
                (guard.bam_indices.get(&key), guard.bam_readers.get(&key))
            {
                return Ok((Arc::clone(meta), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(meta), Some(reader)) =
                (guard.bam_indices.get(&key), guard.bam_readers.get(&key))
            {
                return Ok((Arc::clone(meta), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let file = CachedRandomAccessFile::open_with_page_size(&key, 1024 * 1024)
            .map_err(|e| e.to_string())?;
        let bam_file_size = file.file_size();
        let mut bgzf = BgzfReader::new(file);
        let header = read_bam_header(&mut bgzf).map_err(|e| e.to_string())?;
        let (mut bai, bai_stats) = BaiIndex::load_for_bam(&key).map_err(|e| e.to_string())?;
        calibrate_bai_from_initial_records(&mut bgzf, &header, &mut bai, bam_file_size);
        let mut stats = bgzf.take_stats();
        stats.merge(&bai_stats);

        let arc_meta = Arc::new((header, bai));
        let arc_reader = Arc::new(Mutex::new(bgzf));
        if let Ok(mut guard) = self.cache.write() {
            if guard.bam_readers.len() >= MAX_CACHED_TRACK_READERS_PER_TYPE
                && !guard.bam_readers.contains_key(&key)
            {
                guard.bam_indices.clear();
                guard.bam_readers.clear();
            }
            guard.bam_indices.insert(key.clone(), Arc::clone(&arc_meta));
            guard.bam_readers.insert(key, Arc::clone(&arc_reader));
        }
        Ok((arc_meta, arc_reader, stats, false))
    }

    pub fn get_or_load_vcf(
        &self,
        vcf_uri: &str,
    ) -> Result<(CachedVcfSource, IoStats, bool), String> {
        let key = normalize_gcs_path(vcf_uri);
        let key_lower = key.to_ascii_lowercase();
        if let Ok(guard) = self.cache.read() {
            if let (Some(tbi_meta), Some(reader)) =
                (guard.vcf_indices.get(&key), guard.vcf_readers.get(&key))
            {
                return Ok((
                    CachedVcfSource::Tabix(Arc::clone(tbi_meta), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.vcf_memory_indices.get(&key) {
                return Ok((
                    CachedVcfSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(tbi_meta), Some(reader)) =
                (guard.vcf_indices.get(&key), guard.vcf_readers.get(&key))
            {
                return Ok((
                    CachedVcfSource::Tabix(Arc::clone(tbi_meta), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.vcf_memory_indices.get(&key) {
                return Ok((
                    CachedVcfSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let is_compressed = key_lower.ends_with(".gz")
            || key_lower.ends_with(".bgz")
            || key_lower.ends_with(".bcf");
        let file_size = get_file_size(&key).unwrap_or(0);

        if file_size > 0
            && (file_size <= MAX_EAGER_IN_MEMORY_TABIX_VCF_BYTES
                || (!is_compressed && file_size <= MAX_IN_MEMORY_VCF_BYTES))
        {
            if let Ok((mem_idx, stats)) = VcfInMemoryIndex::load_from_uri(&key) {
                let arc_mem = Arc::new(mem_idx);
                if let Ok(mut guard) = self.cache.write() {
                    guard.vcf_memory_indices.insert(key, Arc::clone(&arc_mem));
                }
                return Ok((CachedVcfSource::InMemory(arc_mem), stats, false));
            }
        }

        if is_compressed {
            if let Ok((mut tbi, mut stats)) = TbiIndex::load_for_vcf(&key) {
                if let Ok(file) = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024) {
                    let vcf_file_size = file.file_size();
                    let mut bgzf = BgzfReader::new(file);
                    let header_meta =
                        read_vcf_header_meta_and_calibrate(&mut bgzf, &mut tbi, vcf_file_size);
                    stats.merge(&bgzf.take_stats());

                    let arc_tbi = Arc::new((tbi, header_meta));
                    let arc_reader = Arc::new(Mutex::new(bgzf));
                    if let Ok(mut guard) = self.cache.write() {
                        guard.vcf_indices.insert(key.clone(), Arc::clone(&arc_tbi));
                        guard.vcf_readers.insert(key, Arc::clone(&arc_reader));
                    }
                    return Ok((CachedVcfSource::Tabix(arc_tbi, arc_reader), stats, false));
                }
            }
        }

        if file_size > MAX_IN_MEMORY_VCF_BYTES {
            return Err(format!(
                "VCF/BCF file '{}' exceeds 48 MiB and has no companion .tbi/.csi index",
                extract_file_basename(&key)
            ));
        }

        let (mem_idx, stats) = VcfInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
        let arc_mem = Arc::new(mem_idx);
        if let Ok(mut guard) = self.cache.write() {
            guard.vcf_memory_indices.insert(key, Arc::clone(&arc_mem));
        }
        Ok((CachedVcfSource::InMemory(arc_mem), stats, false))
    }

    pub fn get_or_load_bed(
        &self,
        bed_uri: &str,
    ) -> Result<(CachedBedSource, IoStats, bool), String> {
        let key = normalize_gcs_path(bed_uri);
        let key_lower = key.to_ascii_lowercase();
        let valid_bed_ext = key_lower.ends_with(".bed")
            || key_lower.ends_with(".bed.gz")
            || key_lower.ends_with(".bed.bgz")
            || key_lower.ends_with(".bed12")
            || key_lower.ends_with(".bed12.gz")
            || key_lower.ends_with(".bed12.bgz")
            || key_lower.ends_with(".bb")
            || key_lower.ends_with(".bigbed")
            || key_lower.ends_with(".gff")
            || key_lower.ends_with(".gff.gz")
            || key_lower.ends_with(".gff.bgz")
            || key_lower.ends_with(".gff3")
            || key_lower.ends_with(".gff3.gz")
            || key_lower.ends_with(".gff3.bgz")
            || key_lower.ends_with(".gtf")
            || key_lower.ends_with(".gtf.gz")
            || key_lower.ends_with(".gtf.bgz")
            || key_lower.ends_with(".narrowpeak")
            || key_lower.ends_with(".narrowpeak.gz")
            || key_lower.ends_with(".broadpeak")
            || key_lower.ends_with(".broadpeak.gz")
            || key_lower.ends_with(".gappedpeak")
            || key_lower.ends_with(".gappedpeak.gz")
            || key_lower.ends_with(".psl")
            || key_lower.ends_with(".psl.gz");
        if !valid_bed_ext {
            return Err(format!(
                "Invalid BED/BigBed/GFF/GTF file extension for '{}' (expected .bed, .bb, .gff3, .gtf, etc.)",
                extract_file_basename(&key)
            ));
        }

        if let Ok(guard) = self.cache.read() {
            if let (Some(bb_idx), Some(reader)) =
                (guard.bigbed_indices.get(&key), guard.bigbed_readers.get(&key))
            {
                return Ok((
                    CachedBedSource::BigBed(Arc::clone(bb_idx), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.bed_memory_indices.get(&key) {
                return Ok((
                    CachedBedSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bed_tabix_indices.get(&key), guard.bed_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBedSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(bb_idx), Some(reader)) =
                (guard.bigbed_indices.get(&key), guard.bigbed_readers.get(&key))
            {
                return Ok((
                    CachedBedSource::BigBed(Arc::clone(bb_idx), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.bed_memory_indices.get(&key) {
                return Ok((
                    CachedBedSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bed_tabix_indices.get(&key), guard.bed_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBedSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        if key_lower.ends_with(".bb") || key_lower.ends_with(".bigbed") {
            let mut file = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024)
                .map_err(|e| e.to_string())?;
            let idx =
                BigWigHeaderIndex::read_bigbed_from_file(&mut file).map_err(|e| e.to_string())?;
            let stats = file.take_stats();
            let arc_idx = Arc::new(idx);
            let arc_reader = Arc::new(Mutex::new(file));
            if let Ok(mut guard) = self.cache.write() {
                guard.bigbed_indices.insert(key.clone(), Arc::clone(&arc_idx));
                guard.bigbed_readers.insert(key, Arc::clone(&arc_reader));
            }
            return Ok((CachedBedSource::BigBed(arc_idx, arc_reader), stats, false));
        }

        let file_size = get_file_size(&key).unwrap_or(0);
        let is_compressed = key_lower.ends_with(".gz") || key_lower.ends_with(".bgz");

        if file_size > 0
            && (file_size <= MAX_EAGER_IN_MEMORY_TABIX_BED_BYTES
                || (!is_compressed && file_size <= MAX_IN_MEMORY_BED_BYTES))
        {
            if let Ok((mem_idx, stats)) = BedInMemoryIndex::load_from_uri(&key) {
                let arc_mem = Arc::new(mem_idx);
                if let Ok(mut guard) = self.cache.write() {
                    guard.bed_memory_indices.insert(key, Arc::clone(&arc_mem));
                }
                return Ok((CachedBedSource::InMemory(arc_mem), stats, false));
            }
        }

        if is_compressed {
            if let Ok((mut tbi, mut stats)) = TbiIndex::load_for_vcf(&key) {
                if let Ok(file) = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024) {
                    let bed_file_size = file.file_size();
                    let mut bgzf = BgzfReader::new(file);
                    calibrate_tabix_bed_index(&mut bgzf, &mut tbi, bed_file_size);
                    stats.merge(&bgzf.take_stats());
                    let arc_tbi = Arc::new(tbi);
                    let arc_reader = Arc::new(Mutex::new(bgzf));
                    if let Ok(mut guard) = self.cache.write() {
                        guard.bed_tabix_indices.insert(key.clone(), Arc::clone(&arc_tbi));
                        guard.bed_tabix_readers.insert(key, Arc::clone(&arc_reader));
                    }
                    return Ok((CachedBedSource::Tabix(arc_tbi, arc_reader), stats, false));
                }
            }
        }

        if file_size > MAX_IN_MEMORY_BED_BYTES {
            return Err(format!(
                "BED file '{}' exceeds 64 MiB and has no companion .tbi Tabix index",
                extract_file_basename(&key)
            ));
        }

        let (mem_idx, stats) = BedInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
        let arc_mem = Arc::new(mem_idx);
        if let Ok(mut guard) = self.cache.write() {
            guard.bed_memory_indices.insert(key, Arc::clone(&arc_mem));
        }
        Ok((CachedBedSource::InMemory(arc_mem), stats, false))
    }

    pub fn get_or_load_cram(
        &self,
        cram_uri: &str,
    ) -> Result<
        (Arc<(BamHeader, CraiIndex, u8)>, Arc<Mutex<CachedRandomAccessFile>>, IoStats, bool),
        String,
    > {
        let key = normalize_gcs_path(cram_uri);
        if let Ok(guard) = self.cache.read() {
            if let (Some(meta), Some(reader)) =
                (guard.cram_indices.get(&key), guard.cram_readers.get(&key))
            {
                return Ok((Arc::clone(meta), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(meta), Some(reader)) =
                (guard.cram_indices.get(&key), guard.cram_readers.get(&key))
            {
                return Ok((Arc::clone(meta), Arc::clone(reader), IoStats::default(), true));
            }
        }
        let mut file = CachedRandomAccessFile::open_with_page_size(&key, 1024 * 1024)
            .map_err(|e| e.to_string())?;
        let (header, major) = read_cram_header(&mut file).map_err(|e| e.to_string())?;
        let mut stats = file.take_stats();
        let (crai, crai_stats) = CraiIndex::load_for_cram(&key).map_err(|e| e.to_string())?;
        stats.merge(&crai_stats);

        let arc_meta = Arc::new((header, crai, major));
        let arc_reader = Arc::new(Mutex::new(file));
        if let Ok(mut guard) = self.cache.write() {
            if guard.cram_readers.len() >= MAX_CACHED_TRACK_READERS_PER_TYPE
                && !guard.cram_readers.contains_key(&key)
            {
                guard.cram_indices.clear();
                guard.cram_readers.clear();
            }
            guard.cram_indices.insert(key.clone(), Arc::clone(&arc_meta));
            guard.cram_readers.insert(key, Arc::clone(&arc_reader));
        }
        Ok((arc_meta, arc_reader, stats, false))
    }

    pub fn get_or_load_bigwig(
        &self,
        bigwig_uri: &str,
    ) -> Result<(CachedBigWigSource, IoStats, bool), String> {
        let key = normalize_gcs_path(bigwig_uri);
        let key_lower = key.to_ascii_lowercase();

        if let Ok(guard) = self.cache.read() {
            if let (Some(idx), Some(reader)) =
                (guard.bigwig_indices.get(&key), guard.bigwig_readers.get(&key))
            {
                return Ok((
                    CachedBigWigSource::Binary(Arc::clone(idx), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.bedgraph_memory_indices.get(&key) {
                return Ok((
                    CachedBigWigSource::InMemoryBedGraph(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bedgraph_tabix_indices.get(&key), guard.bedgraph_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBigWigSource::TabixBedGraph(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let (Some(idx), Some(reader)) =
                (guard.bigwig_indices.get(&key), guard.bigwig_readers.get(&key))
            {
                return Ok((
                    CachedBigWigSource::Binary(Arc::clone(idx), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
            if let Some(mem_idx) = guard.bedgraph_memory_indices.get(&key) {
                return Ok((
                    CachedBigWigSource::InMemoryBedGraph(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bedgraph_tabix_indices.get(&key), guard.bedgraph_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBigWigSource::TabixBedGraph(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        if key_lower.ends_with(".bw") || key_lower.ends_with(".bigwig") {
            let mut file = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024)
                .map_err(|e| e.to_string())?;
            let idx = BigWigHeaderIndex::read_from_file(&mut file).map_err(|e| e.to_string())?;
            let stats = file.take_stats();
            let arc_idx = Arc::new(idx);
            let arc_reader = Arc::new(Mutex::new(file));
            if let Ok(mut guard) = self.cache.write() {
                guard.bigwig_indices.insert(key.clone(), Arc::clone(&arc_idx));
                guard.bigwig_readers.insert(key, Arc::clone(&arc_reader));
            }
            return Ok((CachedBigWigSource::Binary(arc_idx, arc_reader), stats, false));
        }

        let file_size = get_file_size(&key).unwrap_or(0);
        if file_size > 0 && file_size <= MAX_IN_MEMORY_BEDGRAPH_BYTES {
            if let Ok((mem_idx, stats)) = BedGraphInMemoryIndex::load_from_uri(&key) {
                let arc_mem = Arc::new(mem_idx);
                if let Ok(mut guard) = self.cache.write() {
                    guard.bedgraph_memory_indices.insert(key, Arc::clone(&arc_mem));
                }
                return Ok((CachedBigWigSource::InMemoryBedGraph(arc_mem), stats, false));
            }
        }

        if key_lower.ends_with(".gz") || key_lower.ends_with(".bgz") {
            if let Ok((tbi, stats)) = TbiIndex::load_for_vcf(&key) {
                if let Ok(file) = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024) {
                    let bgzf = BgzfReader::new(file);
                    let arc_tbi = Arc::new(tbi);
                    let arc_reader = Arc::new(Mutex::new(bgzf));
                    if let Ok(mut guard) = self.cache.write() {
                        guard.bedgraph_tabix_indices.insert(key.clone(), Arc::clone(&arc_tbi));
                        guard.bedgraph_tabix_readers.insert(key, Arc::clone(&arc_reader));
                    }
                    return Ok((
                        CachedBigWigSource::TabixBedGraph(arc_tbi, arc_reader),
                        stats,
                        false,
                    ));
                }
            }
        }

        let (mem_idx, stats) =
            BedGraphInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
        let arc_mem = Arc::new(mem_idx);
        if let Ok(mut guard) = self.cache.write() {
            guard.bedgraph_memory_indices.insert(key, Arc::clone(&arc_mem));
        }
        Ok((CachedBigWigSource::InMemoryBedGraph(arc_mem), stats, false))
    }

    pub fn get_or_load_pangenome(
        &self,
        pangenome_uri: &str,
    ) -> Result<(CachedPangenomeSource, IoStats, bool), String> {
        let raw_key = normalize_gcs_path(pangenome_uri);
        if !is_valid_pangenome_extension(&raw_key) {
            return Err(format!(
                "Invalid pangenome file extension for '{}' (expected .gbz.db, .gbz, .gfa, or .gfa.gz)",
                extract_file_basename(&raw_key)
            ));
        }
        let key = resolve_pangenome_uri(&raw_key);

        if let Ok(guard) = self.cache.read() {
            if let Some(src) = guard.pangenome_sources.get(&key) {
                return Ok((src.clone(), IoStats::default(), true));
            }
        }

        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let Some(src) = guard.pangenome_sources.get(&key) {
                return Ok((src.clone(), IoStats::default(), true));
            }
        }

        let (src, stats) = CachedPangenomeSource::load_from_uri(&raw_key)?;
        if let Ok(mut guard) = self.cache.write() {
            if guard.pangenome_sources.len() >= MAX_CACHED_TRACK_READERS_PER_TYPE
                && !guard.pangenome_sources.contains_key(&key)
            {
                guard.pangenome_sources.clear();
            }
            guard.pangenome_sources.insert(key, src.clone());
        }
        Ok((src, stats, false))
    }

    /// Queries the contig list from `fasta`, the first alignment track in `bam`, or the first
    /// pangenome track in `pangenome`.
    pub fn query_contigs(&self, q: &ContigsQuery) -> Result<ContigsResponse, String> {
        let t0 = PerfTimer::start();
        let fasta_uri = q.fasta.trim().to_string();
        let first_bam = split_uri_list(&q.bam).into_iter().next().unwrap_or_default();
        let first_pangenome = split_uri_list(&q.pangenome).into_iter().next().unwrap_or_default();

        if !fasta_uri.is_empty() {
            let (idx, _reader, stats, cached) = self.get_or_load_fasta(&fasta_uri)?;
            return Ok(ContigsResponse {
                contigs: idx.records.clone(),
                resolved_fasta: to_display_uri(&fasta_uri),
                elapsed_ms: t0.elapsed_ms(),
                io_stats: stats,
                index_cached: cached,
            });
        }
        if !first_bam.is_empty() {
            if first_bam.trim().to_ascii_lowercase().ends_with(".cram") {
                let (meta, _reader, stats, cached) = self.get_or_load_cram(&first_bam)?;
                let contigs = meta
                    .0
                    .contigs
                    .iter()
                    .map(|c| FaiRecord {
                        name: c.name.clone(),
                        length: c.length,
                        offset: 0,
                        line_bases: 60,
                        line_width: 61,
                    })
                    .collect();
                return Ok(ContigsResponse {
                    contigs,
                    resolved_fasta: String::new(),
                    elapsed_ms: t0.elapsed_ms(),
                    io_stats: stats,
                    index_cached: cached,
                });
            }
            let (meta, _reader, stats, cached) = self.get_or_load_bam(&first_bam)?;
            let contigs = meta
                .0
                .contigs
                .iter()
                .map(|c| FaiRecord {
                    name: c.name.clone(),
                    length: c.length,
                    offset: 0,
                    line_bases: 60,
                    line_width: 61,
                })
                .collect();
            return Ok(ContigsResponse {
                contigs,
                resolved_fasta: String::new(),
                elapsed_ms: t0.elapsed_ms(),
                io_stats: stats,
                index_cached: cached,
            });
        }
        if !first_pangenome.is_empty() {
            let (src, stats, cached) = self.get_or_load_pangenome(&first_pangenome)?;
            let contigs = src.fai_records();
            return Ok(ContigsResponse {
                contigs,
                resolved_fasta: String::new(),
                elapsed_ms: t0.elapsed_ms(),
                io_stats: stats,
                index_cached: cached,
            });
        }
        Err("Either 'fasta', 'bam', or 'pangenome' query parameter is required".to_string())
    }

    fn get_or_load_bigbed_search_index(
        &self,
        bed_uri: &str,
        bb_idx: &Arc<BigWigHeaderIndex>,
        reader_arc: &Arc<Mutex<CachedRandomAccessFile>>,
    ) -> Option<Arc<BedInMemoryIndex>> {
        let key = normalize_gcs_path(bed_uri);
        if let Ok(guard) = self.cache.read() {
            if let Some(cached_opt) = guard.bigbed_search_indices.get(&key) {
                return cached_opt.clone();
            }
        }
        let lock_key = format!("bbsearch:{key}");
        let uri_lock = self.acquire_uri_load_lock(&lock_key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let Some(cached_opt) = guard.bigbed_search_indices.get(&key) {
                return cached_opt.clone();
            }
        }
        let built_opt = {
            let Ok(mut file) = reader_arc.lock() else {
                return None;
            };
            match bb_idx.build_bigbed_feature_search_index(&mut file) {
                Ok(Some(idx)) => Some(Arc::new(idx)),
                Ok(None) => None,
                Err(_) => return None,
            }
        };
        if let Ok(mut guard) = self.cache.write() {
            guard.bigbed_search_indices.insert(key, built_opt.clone());
        }
        built_opt
    }

    /// Searches BED / BigBed / GFF3 / GTF tracks for gene or feature names matching `q.q`.
    pub fn query_bed_search(&self, q: &BedSearchQuery) -> BedSearchResponse {
        let bed_uris = split_uri_list(&q.bed);
        let bed_labels = parse_labels_list(&q.bed_labels);
        let active_contig = q.contig.trim().to_string();
        let query_str = q.q.trim().to_string();
        let limit = q.limit.clamp(1, 50);

        if bed_uris.is_empty() {
            return BedSearchResponse { matches: Vec::new(), total_indexed_features: 0 };
        }

        let q_lower = query_str.to_ascii_lowercase();
        let mut total_indexed_features = 0usize;
        let mut scored: Vec<(u8, usize, BedFeatureMatch)> = Vec::new();

        for (idx, bed_uri) in bed_uris.iter().enumerate() {
            let Ok((source, _stats, _cached)) = self.get_or_load_bed(bed_uri) else {
                continue;
            };
            let mem_arc = match source {
                CachedBedSource::InMemory(m) => m,
                CachedBedSource::BigBed(bb_idx, reader_arc) => {
                    let Some(m) =
                        self.get_or_load_bigbed_search_index(bed_uri, &bb_idx, &reader_arc)
                    else {
                        continue;
                    };
                    m
                }
                CachedBedSource::Tabix(_, _) => continue,
            };
            total_indexed_features += mem_arc.features.len();
            let file_name = extract_file_basename(bed_uri);
            let track_name = bed_labels
                .get(idx)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| infer_sample_from_filename(&file_name));

            let entries = mem_arc.search_features(&query_str, &active_contig, limit);
            for (rank, e) in entries.into_iter().enumerate() {
                let e_lower = e.name.to_ascii_lowercase();
                let tier = if q_lower.is_empty() || e_lower == q_lower {
                    0u8
                } else if e_lower.starts_with(&q_lower) {
                    1u8
                } else {
                    2u8
                };
                scored.push((
                    tier,
                    rank,
                    BedFeatureMatch {
                        name: e.name,
                        chrom: e.chrom,
                        start: e.pos + 1,
                        end: e.end_pos,
                        length_bp: e.end_pos.saturating_sub(e.pos),
                        interval_count: e.interval_count,
                        strand: e.strand,
                        track_name: track_name.clone(),
                        file_name: file_name.clone(),
                    },
                ));
            }
        }

        scored.sort_by(|(t_a, r_a, a), (t_b, r_b, b)| {
            t_a.cmp(t_b).then_with(|| a.name.len().cmp(&b.name.len())).then_with(|| r_a.cmp(r_b))
        });

        let matches = scored.into_iter().take(limit).map(|(_, _, m)| m).collect();
        BedSearchResponse { matches, total_indexed_features }
    }

    /// Fetches the reference FASTA sequence and contigs for `[start_0, end_0)`.
    pub fn fetch_fasta_track(
        &self,
        fasta_uri: &str,
        contig: &str,
        start_0: u64,
        end_0: u64,
        skip_reads: bool,
    ) -> Result<(String, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        if fasta_uri.is_empty() {
            return Ok((String::new(), Vec::new(), 0u64, IoStats::default(), true, 0.0));
        }
        let span_bp = end_0.saturating_sub(start_0);
        let (idx, reader_arc, mut stats, cached) = self.get_or_load_fasta(fasta_uri)?;
        let contig_len = idx.find_contig(contig).map(|c| c.length).unwrap_or(0);
        let seq = if !skip_reads && span_bp <= MAX_FASTA_QUERY_BP {
            let mut f = reader_arc.lock().map_err(|_| "FASTA reader lock poisoned".to_string())?;
            let s =
                idx.fetch_sequence(&mut f, contig, start_0, end_0).map_err(|e| e.to_string())?;
            stats.merge(&f.take_stats());
            s
        } else {
            String::new()
        };
        Ok((seq, idx.records.clone(), contig_len, stats, cached, t0.elapsed_ms()))
    }

    /// Fetches a single BAM or CRAM track over `[start_0, end_0)`.
    pub fn fetch_bam_or_cram_track(
        &self,
        track_index: usize,
        bam_uri: &str,
        contig: &str,
        fasta_for_cram: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
        skip_reads: bool,
        track_max_reads: usize,
    ) -> Result<(BamTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        self.fetch_bam_or_cram_track_with_depth_cap(
            track_index,
            bam_uri,
            contig,
            fasta_for_cram,
            custom_label,
            start_0,
            end_0,
            skip_reads,
            track_max_reads,
            track_max_reads,
        )
    }

    /// Fetches a single BAM or CRAM track over `[start_0, end_0)` with an independent
    /// `track_depth_cap` for per-base pileup depth.
    pub fn fetch_bam_or_cram_track_with_depth_cap(
        &self,
        track_index: usize,
        bam_uri: &str,
        contig: &str,
        fasta_for_cram: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
        skip_reads: bool,
        track_max_reads: usize,
        track_depth_cap: usize,
    ) -> Result<(BamTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let is_cram = bam_uri.trim().to_ascii_lowercase().ends_with(".cram");
        if is_cram {
            let (meta, reader_arc, mut stats, mut cached) = self.get_or_load_cram(bam_uri)?;
            let (ref header, ref crai, major) = *meta;
            let bam_contigs: Vec<FaiRecord> = header
                .contigs
                .iter()
                .map(|c| FaiRecord {
                    name: c.name.clone(),
                    length: c.length,
                    offset: 0,
                    line_bases: 60,
                    line_width: 61,
                })
                .collect();
            let Some(bam_contig) = header.find_contig(contig) else {
                return Err(format!(
                    "Contig '{contig}' not found in CRAM '{}'",
                    extract_file_basename(bam_uri)
                ));
            };
            let region_data = if skip_reads {
                let approx_coverage = crai.estimate_region_coverage(
                    bam_contig.ref_id,
                    bam_contig.length,
                    start_0,
                    end_0,
                    240,
                );
                BamRegionResult { reads_skipped_zoom: true, approx_coverage, ..Default::default() }
            } else {
                let (ref_slice_start_0, ref_slice_end_0) =
                    crai.overlapping_alignment_bounds(bam_contig.ref_id, start_0, end_0);
                let mut cram_ref_seq = String::new();
                if !fasta_for_cram.is_empty() {
                    if let Ok((fa_idx, fa_reader_arc, fa_st, fa_c)) =
                        self.get_or_load_fasta(fasta_for_cram)
                    {
                        stats.merge(&fa_st);
                        cached &= fa_c;
                        if let Ok(mut fa_f) = fa_reader_arc.lock() {
                            if let Ok(s) = fa_idx.fetch_sequence(
                                &mut fa_f,
                                contig,
                                ref_slice_start_0,
                                ref_slice_end_0,
                            ) {
                                cram_ref_seq = s;
                            }
                            stats.merge(&fa_f.take_stats());
                        }
                    }
                }
                let mut reader =
                    reader_arc.lock().map_err(|_| "CRAM reader lock poisoned".to_string())?;
                let mut res = query_cram_region_with_depth_cap(
                    &mut reader,
                    crai,
                    major,
                    bam_contig.ref_id,
                    start_0,
                    end_0,
                    ref_slice_start_0,
                    &cram_ref_seq,
                    track_max_reads,
                    track_depth_cap,
                )
                .map_err(|e| e.to_string())?;
                for r in &mut res.reads {
                    if let Some(m_ref_id) = r.mate_ref_id {
                        if let Some(mc) = header.contigs.get(m_ref_id) {
                            r.mate_contig = Some(mc.name.clone());
                        }
                    }
                }
                stats.merge(&reader.take_stats());
                res
            };
            let file_name = extract_file_basename(bam_uri);
            let sample_name = custom_label
                .or_else(|| header.sample_name.clone())
                .unwrap_or_else(|| infer_sample_from_filename(&file_name));
            let display_uri = to_display_uri(bam_uri);
            let pairs: Vec<(String, u64)> =
                header.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
            let inferred_assembly =
                infer_reference_assembly(&display_uri, &pairs, Some(&header.header_text));
            let (rg_headers, pg_headers) =
                BamHeader::extract_rg_and_pg_headers(&header.header_text);
            return Ok((
                BamTrackData {
                    track_index,
                    resolved_path: display_uri,
                    uri: bam_uri.trim().to_string(),
                    file_name,
                    sample_name,
                    inferred_assembly,
                    track_contig_length: Some(bam_contig.length),
                    rg_headers,
                    pg_headers,
                    data: region_data,
                },
                bam_contigs,
                bam_contig.length,
                stats,
                cached,
                t0.elapsed_ms(),
            ));
        }

        let (meta, reader_arc, mut stats, mut cached) = self.get_or_load_bam(bam_uri)?;
        let (ref header, ref bai) = *meta;
        let bam_contigs: Vec<FaiRecord> = header
            .contigs
            .iter()
            .map(|c| FaiRecord {
                name: c.name.clone(),
                length: c.length,
                offset: 0,
                line_bases: 60,
                line_width: 61,
            })
            .collect();
        let Some(bam_contig) = header.find_contig(contig) else {
            return Err(format!(
                "Contig '{contig}' not found in BAM '{}'",
                extract_file_basename(bam_uri)
            ));
        };
        let region_data = if skip_reads {
            let approx_coverage = bai.estimate_region_coverage(
                bam_contig.ref_id,
                bam_contig.length,
                start_0,
                end_0,
                240,
            );
            BamRegionResult { reads_skipped_zoom: true, approx_coverage, ..Default::default() }
        } else {
            let mut bam_ref_seq = String::new();
            if !fasta_for_cram.is_empty() {
                if let Ok((fa_idx, fa_reader_arc, fa_st, fa_c)) =
                    self.get_or_load_fasta(fasta_for_cram)
                {
                    stats.merge(&fa_st);
                    cached &= fa_c;
                    if let Ok(mut fa_f) = fa_reader_arc.lock() {
                        if let Ok(s) = fa_idx.fetch_sequence(&mut fa_f, contig, start_0, end_0) {
                            bam_ref_seq = s;
                        }
                        stats.merge(&fa_f.take_stats());
                    }
                }
            }
            let mut reader =
                reader_arc.lock().map_err(|_| "BAM reader lock poisoned".to_string())?;
            let mut res = query_bam_region_with_depth_cap(
                &mut reader,
                bai,
                bam_contig.ref_id,
                start_0,
                end_0,
                &bam_ref_seq,
                track_max_reads,
                track_depth_cap,
            )
            .map_err(|e| e.to_string())?;
            for r in &mut res.reads {
                if let Some(m_ref_id) = r.mate_ref_id {
                    if let Some(mc) = header.contigs.get(m_ref_id) {
                        r.mate_contig = Some(mc.name.clone());
                    }
                }
            }
            stats.merge(&reader.take_stats());
            res
        };
        let file_name = extract_file_basename(bam_uri);
        let sample_name = custom_label
            .or_else(|| header.sample_name.clone())
            .unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bam_uri);
        let pairs: Vec<(String, u64)> =
            header.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
        let inferred_assembly =
            infer_reference_assembly(&display_uri, &pairs, Some(&header.header_text));
        let (rg_headers, pg_headers) = BamHeader::extract_rg_and_pg_headers(&header.header_text);
        Ok((
            BamTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bam_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: Some(bam_contig.length),
                rg_headers,
                pg_headers,
                data: region_data,
            },
            bam_contigs,
            bam_contig.length,
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches a single VCF track over `[start_0, end_0)`.
    ///
    /// Variant loading is count- and byte-bounded (`<= 4,000` calls / `<= 768 KiB` compressed
    /// Tabix span) rather than tied to BAM's `skip_reads` cutoff, so sparse and moderate VCFs
    /// continue returning exact variants with full `INFO`/`FORMAT`/`FILTER` metadata across wide
    /// windows while dense population VCFs (e.g. gnomAD) short-circuit to density bins in $O(1)$.
    pub fn fetch_vcf_track(
        &self,
        track_index: usize,
        vcf_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
        _skip_reads: bool,
        bench_classes: &str,
    ) -> Result<(VcfTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let span_bp = end_0.saturating_sub(start_0);
        let (source, mut stats, cached) = self.get_or_load_vcf(vcf_uri)?;
        if let Some(filter) = VcfBenchClassFilter::parse(bench_classes) {
            // Benchmark scan: read the whole region and keep only records of the wanted classes.
            let (scan, header_meta) = match source {
                CachedVcfSource::Tabix(tbi_meta, reader_arc) => {
                    let (ref tbi, ref base_meta) = *tbi_meta;
                    let mut reader =
                        reader_arc.lock().map_err(|_| "VCF reader lock poisoned".to_string())?;
                    let scan = scan_vcf_region_benchmark(
                        &mut reader,
                        tbi,
                        contig,
                        start_0,
                        end_0,
                        filter,
                        MAX_BENCHMARK_SCAN_RECORDS,
                    )
                    .map_err(|e| e.to_string())?;
                    stats.merge(&reader.take_stats());
                    (scan, base_meta.clone())
                }
                CachedVcfSource::InMemory(mem_arc) => {
                    let base_meta = VcfHeaderMeta {
                        sample_name: mem_arc.sample_name.clone(),
                        info_schema: mem_arc.info_schema.clone(),
                        format_schema: mem_arc.format_schema.clone(),
                        filter_ids: mem_arc.filter_ids.clone(),
                        has_qual: mem_arc.has_qual,
                        contig_lengths: mem_arc.contig_lengths.clone(),
                        reference_hint: mem_arc.reference_hint.clone(),
                    };
                    let all = mem_arc.query_region(contig, start_0, end_0, usize::MAX);
                    (collect_vcf_benchmark_scan(all, filter, MAX_BENCHMARK_SCAN_RECORDS), base_meta)
                }
            };
            let file_name = extract_file_basename(vcf_uri);
            let sample_name = custom_label
                .or(header_meta.sample_name)
                .unwrap_or_else(|| infer_sample_from_filename(&file_name));
            let display_uri = to_display_uri(vcf_uri);
            let inferred_assembly = infer_reference_assembly(
                &display_uri,
                &header_meta.contig_lengths,
                header_meta.reference_hint.as_deref(),
            );
            let track_contig_length =
                find_contig_length_in_pairs(&header_meta.contig_lengths, contig);
            return Ok((
                VcfTrackData {
                    track_index,
                    resolved_path: display_uri,
                    uri: vcf_uri.trim().to_string(),
                    file_name,
                    sample_name,
                    inferred_assembly,
                    track_contig_length,
                    variants: scan.variants,
                    bins: Vec::new(),
                    info_schema: header_meta.info_schema,
                    format_schema: header_meta.format_schema,
                    filter_ids: header_meta.filter_ids,
                    has_qual: header_meta.has_qual,
                    bench_counts: Some(scan.counts),
                    bench_truncated: scan.truncated,
                },
                stats,
                cached,
                t0.elapsed_ms(),
            ));
        }
        let (variants, bins, header_meta) = match source {
            CachedVcfSource::Tabix(tbi_meta, reader_arc) => {
                let (ref tbi, ref base_meta) = *tbi_meta;
                let contig_len_est = find_contig_length_in_pairs(&base_meta.contig_lengths, contig)
                    .unwrap_or(end_0)
                    .max(end_0);
                let mut reader =
                    reader_arc.lock().map_err(|_| "VCF reader lock poisoned".to_string())?;
                if span_bp > MAX_VCF_QUERY_BP {
                    let compact_vars = query_vcf_region_if_compact(
                        &mut reader,
                        tbi,
                        contig,
                        start_0,
                        end_0,
                        MAX_COMPACT_VCF_VARIANTS,
                        MAX_MACRO_VCF_TABIX_CHUNK_BYTES,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(vars) = compact_vars {
                        let b = if !vars.is_empty() {
                            compute_vcf_bins_from_variants(&vars, start_0, end_0, 160)
                        } else {
                            Vec::new()
                        };
                        stats.merge(&reader.take_stats());
                        (vars, b, base_meta.clone())
                    } else {
                        let b = query_vcf_bins_or_estimate(
                            &mut reader,
                            tbi,
                            contig,
                            contig_len_est,
                            start_0,
                            end_0,
                            160,
                        )
                        .map_err(|e| e.to_string())?;
                        stats.merge(&reader.take_stats());
                        (Vec::new(), b, base_meta.clone())
                    }
                } else {
                    let res = query_vcf_region_with_cap(
                        &mut reader,
                        tbi,
                        contig,
                        start_0,
                        end_0,
                        MAX_COMPACT_VCF_VARIANTS.saturating_add(1),
                    )
                    .map_err(|e| e.to_string())?;
                    if res.len() > MAX_COMPACT_VCF_VARIANTS {
                        let b = query_vcf_bins_or_estimate(
                            &mut reader,
                            tbi,
                            contig,
                            contig_len_est,
                            start_0,
                            end_0,
                            160,
                        )
                        .map_err(|e| e.to_string())?;
                        stats.merge(&reader.take_stats());
                        (Vec::new(), b, base_meta.clone())
                    } else {
                        let b = if !res.is_empty() {
                            compute_vcf_bins_from_variants(&res, start_0, end_0, 160)
                        } else {
                            Vec::new()
                        };
                        stats.merge(&reader.take_stats());
                        (res, b, base_meta.clone())
                    }
                }
            }
            CachedVcfSource::InMemory(mem_arc) => {
                let base_meta = VcfHeaderMeta {
                    sample_name: mem_arc.sample_name.clone(),
                    info_schema: mem_arc.info_schema.clone(),
                    format_schema: mem_arc.format_schema.clone(),
                    filter_ids: mem_arc.filter_ids.clone(),
                    has_qual: mem_arc.has_qual,
                    contig_lengths: mem_arc.contig_lengths.clone(),
                    reference_hint: mem_arc.reference_hint.clone(),
                };
                let v = mem_arc.query_region(
                    contig,
                    start_0,
                    end_0,
                    MAX_COMPACT_VCF_VARIANTS.saturating_add(1),
                );
                if v.len() > MAX_COMPACT_VCF_VARIANTS {
                    let b = mem_arc.query_bins(contig, start_0, end_0, 160);
                    (Vec::new(), b, base_meta)
                } else {
                    let b = if !v.is_empty() {
                        compute_vcf_bins_from_variants(&v, start_0, end_0, 160)
                    } else {
                        Vec::new()
                    };
                    (v, b, base_meta)
                }
            }
        };
        let file_name = extract_file_basename(vcf_uri);
        let sample_name = custom_label
            .or(header_meta.sample_name)
            .unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(vcf_uri);
        let inferred_assembly = infer_reference_assembly(
            &display_uri,
            &header_meta.contig_lengths,
            header_meta.reference_hint.as_deref(),
        );
        let track_contig_length = find_contig_length_in_pairs(&header_meta.contig_lengths, contig);
        Ok((
            VcfTrackData {
                track_index,
                resolved_path: display_uri,
                uri: vcf_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length,
                variants,
                bins,
                info_schema: header_meta.info_schema,
                format_schema: header_meta.format_schema,
                filter_ids: header_meta.filter_ids,
                has_qual: header_meta.has_qual,
                bench_counts: None,
                bench_truncated: false,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches a single BED / GFF3 / GTF track over `[start_0, end_0)`.
    pub fn fetch_bed_track(
        &self,
        track_index: usize,
        bed_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
        _skip_reads: bool,
    ) -> Result<(BedTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let span_bp = end_0.saturating_sub(start_0);
        let (source, mut stats, cached) = self.get_or_load_bed(bed_uri)?;
        let (intervals, bins, in_memory, feature_count, bb_contigs, track_contig_length) =
            match source {
                CachedBedSource::BigBed(idx_arc, reader_arc) => {
                    let mut reader =
                        reader_arc.lock().map_err(|_| "BigBed reader lock poisoned".to_string())?;
                    let pairs: Vec<(String, u64)> =
                        idx_arc.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                    let c_len = idx_arc.find_chrom(contig).map(|(_, sz)| sz as u64);
                    if span_bp > MAX_TABIX_BED_QUERY_BP {
                        let compact_ivs = idx_arc
                            .query_bigbed_region_if_compact(
                                &mut reader,
                                contig,
                                start_0,
                                end_0,
                                MAX_MACRO_BED_RAW_INTERVALS,
                                MAX_MACRO_BIGBED_LEAF_BYTES,
                            )
                            .map_err(|e| e.to_string())?;
                        if let Some(ivs) = compact_ivs {
                            let b = if ivs.len() > 12 {
                                idx_arc
                                    .query_bigbed_bins(&mut reader, contig, start_0, end_0, 160)
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            stats.merge(&reader.take_stats());
                            (ivs, b, false, 0, pairs, c_len)
                        } else {
                            let b = idx_arc
                                .query_bigbed_bins(&mut reader, contig, start_0, end_0, 160)
                                .map_err(|e| e.to_string())?;
                            stats.merge(&reader.take_stats());
                            (Vec::new(), b, false, 0, pairs, c_len)
                        }
                    } else {
                        let ivs = idx_arc
                            .query_bigbed_region(
                                &mut reader,
                                contig,
                                start_0,
                                end_0,
                                MAX_MACRO_BED_RAW_INTERVALS,
                            )
                            .map_err(|e| e.to_string())?;
                        let b = if ivs.len() > 12 && (span_bp >= 1_000_000 || ivs.len() > 350) {
                            idx_arc
                                .query_bigbed_bins(&mut reader, contig, start_0, end_0, 160)
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        stats.merge(&reader.take_stats());
                        (ivs, b, false, 0, pairs, c_len)
                    }
                }
                CachedBedSource::Tabix(tbi_arc, reader_arc) => {
                    let mut reader =
                        reader_arc.lock().map_err(|_| "BED reader lock poisoned".to_string())?;
                    if span_bp > MAX_TABIX_BED_QUERY_BP {
                        let compact_ivs = query_tabix_bed_region_if_compact(
                            &mut reader,
                            &tbi_arc,
                            contig,
                            start_0,
                            end_0,
                            MAX_MACRO_BED_RAW_INTERVALS,
                            MAX_MACRO_TABIX_CHUNK_BYTES,
                        )
                        .map_err(|e| e.to_string())?;
                        if let Some(ivs) = compact_ivs {
                            let b = if ivs.len() > 12 {
                                query_tabix_bed_bins_or_estimate(
                                    &mut reader,
                                    &tbi_arc,
                                    contig,
                                    end_0,
                                    start_0,
                                    end_0,
                                    160,
                                )
                                .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            stats.merge(&reader.take_stats());
                            (ivs, b, false, 0, Vec::new(), None)
                        } else {
                            let b = query_tabix_bed_bins_or_estimate(
                                &mut reader,
                                &tbi_arc,
                                contig,
                                end_0,
                                start_0,
                                end_0,
                                160,
                            )
                            .map_err(|e| e.to_string())?;
                            stats.merge(&reader.take_stats());
                            (Vec::new(), b, false, 0, Vec::new(), None)
                        }
                    } else {
                        let ivs = query_tabix_bed_region(
                            &mut reader,
                            &tbi_arc,
                            contig,
                            start_0,
                            end_0,
                            MAX_MACRO_BED_RAW_INTERVALS,
                        )
                        .map_err(|e| e.to_string())?;
                        let b = if ivs.len() > 12 && (span_bp >= 1_000_000 || ivs.len() > 350) {
                            query_tabix_bed_bins_or_estimate(
                                &mut reader,
                                &tbi_arc,
                                contig,
                                end_0,
                                start_0,
                                end_0,
                                160,
                            )
                            .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        stats.merge(&reader.take_stats());
                        (ivs, b, false, 0, Vec::new(), None)
                    }
                }
                CachedBedSource::InMemory(mem_arc) => {
                    let feat_count = mem_arc.features.len();
                    if span_bp > MAX_TABIX_BED_QUERY_BP {
                        let ivs = mem_arc.query_region(
                            contig,
                            start_0,
                            end_0,
                            MAX_MACRO_BED_RAW_INTERVALS.saturating_add(1),
                        );
                        if ivs.len() > MAX_MACRO_BED_RAW_INTERVALS {
                            let b = mem_arc.query_bins(contig, start_0, end_0, 160);
                            (Vec::new(), b, true, feat_count, Vec::new(), None)
                        } else {
                            let b = if ivs.len() > 12 {
                                mem_arc.query_bins(contig, start_0, end_0, 160)
                            } else {
                                Vec::new()
                            };
                            (ivs, b, true, feat_count, Vec::new(), None)
                        }
                    } else {
                        let ivs = mem_arc.query_region(
                            contig,
                            start_0,
                            end_0,
                            MAX_MACRO_BED_RAW_INTERVALS,
                        );
                        let b = if ivs.len() > 12 && (span_bp >= 1_000_000 || ivs.len() > 350) {
                            mem_arc.query_bins(contig, start_0, end_0, 160)
                        } else {
                            Vec::new()
                        };
                        (ivs, b, true, feat_count, Vec::new(), None)
                    }
                }
            };
        let file_name = extract_file_basename(bed_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bed_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &bb_contigs, None);
        Ok((
            BedTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bed_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length,
                in_memory,
                feature_count,
                intervals,
                bins,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches a single BigWig / bedGraph / WIG track over `[start_0, end_0)`.
    pub fn fetch_bigwig_track(
        &self,
        track_index: usize,
        bw_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
    ) -> Result<(BigWigTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_bigwig(bw_uri)?;
        let (data, bw_contigs, track_contig_length) = match source {
            CachedBigWigSource::Binary(idx_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BigWig reader lock poisoned".to_string())?;
                let res = idx_arc
                    .query_region(&mut reader, contig, start_0, end_0)
                    .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                let pairs: Vec<(String, u64)> =
                    idx_arc.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                let c_len = idx_arc.find_chrom(contig).map(|(_, sz)| sz as u64);
                (res, pairs, c_len)
            }
            CachedBigWigSource::TabixBedGraph(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "bedGraph reader lock poisoned".to_string())?;
                let res =
                    query_tabix_bedgraph_region(&mut reader, &tbi_arc, contig, start_0, end_0)
                        .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                (res, Vec::new(), None)
            }
            CachedBigWigSource::InMemoryBedGraph(mem_arc) => {
                (mem_arc.query_region(contig, start_0, end_0), Vec::new(), None)
            }
        };
        let file_name = extract_file_basename(bw_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bw_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &bw_contigs, None);
        Ok((
            BigWigTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bw_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches a single pangenome track (`.gbz.db`, `.gbz`, `.gfa`) over `[start_0, end_0)`.
    pub fn fetch_pangenome_track(
        &self,
        track_index: usize,
        pangenome_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
        skip_reads: bool,
    ) -> Result<(PangenomeTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_pangenome(pangenome_uri)?;
        let pairs = source.contig_lengths();
        let fai_records = source.fai_records();
        let track_contig_length = find_contig_length_in_pairs(&pairs, contig);
        let data = if skip_reads {
            let mut skipped = source.query_region(
                pangenome_uri,
                contig,
                start_0,
                start_0.saturating_add(crate::pangenome::MAX_PANGENOME_QUERY_BP + 1_000),
            )?;
            skipped.skipped_zoom = true;
            skipped.walks.clear();
            skipped
        } else {
            source.query_region(pangenome_uri, contig, start_0, end_0)?
        };
        stats.merge(&source.take_stats());
        let resolved_uri = resolve_pangenome_uri(pangenome_uri);
        let file_name = extract_file_basename(&resolved_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(&resolved_uri);
        let inferred_assembly = infer_reference_assembly(
            &display_uri,
            &pairs,
            if data.ref_path_name.is_empty() { None } else { Some(data.ref_path_name.as_str()) },
        );
        Ok((
            PangenomeTrackData {
                track_index,
                resolved_path: display_uri,
                uri: resolved_uri,
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length,
                data,
            },
            fai_records,
            track_contig_length.unwrap_or(0),
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Loads or retrieves a cached BEDPE source (`.bedpe`, `.bedpe.gz`).
    pub fn get_or_load_bedpe(
        &self,
        bedpe_uri: &str,
    ) -> Result<(CachedBedpeSource, IoStats, bool), String> {
        let key = normalize_gcs_path(bedpe_uri);
        let key_lower = key.to_ascii_lowercase();
        if let Ok(guard) = self.cache.read() {
            if let Some(mem_idx) = guard.bedpe_memory_indices.get(&key) {
                return Ok((
                    CachedBedpeSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bedpe_tabix_indices.get(&key), guard.bedpe_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBedpeSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let Some(mem_idx) = guard.bedpe_memory_indices.get(&key) {
                return Ok((
                    CachedBedpeSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.bedpe_tabix_indices.get(&key), guard.bedpe_tabix_readers.get(&key))
            {
                return Ok((
                    CachedBedpeSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let is_compressed = key_lower.ends_with(".gz") || key_lower.ends_with(".bgz");
        let file_size = get_file_size(&key).unwrap_or(0);

        if file_size > 0 && file_size <= MAX_IN_MEMORY_BEDPE_BYTES {
            let (mem_idx, stats) =
                BedpeInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
            let arc_mem = Arc::new(mem_idx);
            if let Ok(mut guard) = self.cache.write() {
                guard.bedpe_memory_indices.insert(key, Arc::clone(&arc_mem));
            }
            return Ok((CachedBedpeSource::InMemory(arc_mem), stats, false));
        }

        if is_compressed {
            if let Ok((tbi, stats)) = TbiIndex::load_for_vcf(&key) {
                if let Ok(file) = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024) {
                    let bgzf = BgzfReader::new(file);
                    let arc_tbi = Arc::new(tbi);
                    let arc_reader = Arc::new(Mutex::new(bgzf));
                    if let Ok(mut guard) = self.cache.write() {
                        guard.bedpe_tabix_indices.insert(key.clone(), Arc::clone(&arc_tbi));
                        guard.bedpe_tabix_readers.insert(key, Arc::clone(&arc_reader));
                    }
                    return Ok((CachedBedpeSource::Tabix(arc_tbi, arc_reader), stats, false));
                }
            }
        }

        if file_size > MAX_IN_MEMORY_BEDPE_BYTES {
            return Err(format!(
                "BEDPE file '{}' exceeds 64 MiB and has no companion .tbi/.csi index",
                extract_file_basename(&key)
            ));
        }

        let (mem_idx, stats) =
            BedpeInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
        let arc_mem = Arc::new(mem_idx);
        if let Ok(mut guard) = self.cache.write() {
            guard.bedpe_memory_indices.insert(key, Arc::clone(&arc_mem));
        }
        Ok((CachedBedpeSource::InMemory(arc_mem), stats, false))
    }

    /// Fetches a single BEDPE track (`.bedpe`, `.bedpe.gz`) over `[start_0, end_0)`.
    pub fn fetch_bedpe_track(
        &self,
        track_index: usize,
        bedpe_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
    ) -> Result<(BedpeTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_bedpe(bedpe_uri)?;
        let data = match source {
            CachedBedpeSource::InMemory(mem_arc) => {
                mem_arc.query_region(contig, start_0, end_0, MAX_BEDPE_RECORDS_PER_QUERY)
            }
            CachedBedpeSource::Tabix(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BEDPE reader lock poisoned".to_string())?;
                let res = query_bedpe_tabix_region(
                    &mut reader,
                    &tbi_arc,
                    contig,
                    start_0,
                    end_0,
                    MAX_BEDPE_RECORDS_PER_QUERY,
                )
                .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                res
            }
        };
        let file_name = extract_file_basename(bedpe_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bedpe_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &[], None);
        Ok((
            BedpeTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bedpe_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Loads or retrieves a cached `.seg` copy-number source (`.seg`, `.seg.gz`).
    pub fn get_or_load_seg(
        &self,
        seg_uri: &str,
    ) -> Result<(CachedSegSource, IoStats, bool), String> {
        let key = normalize_gcs_path(seg_uri);
        let key_lower = key.to_ascii_lowercase();
        if let Ok(guard) = self.cache.read() {
            if let Some(mem_idx) = guard.seg_memory_indices.get(&key) {
                return Ok((
                    CachedSegSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.seg_tabix_indices.get(&key), guard.seg_tabix_readers.get(&key))
            {
                return Ok((
                    CachedSegSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let Some(mem_idx) = guard.seg_memory_indices.get(&key) {
                return Ok((
                    CachedSegSource::InMemory(Arc::clone(mem_idx)),
                    IoStats::default(),
                    true,
                ));
            }
            if let (Some(tbi), Some(reader)) =
                (guard.seg_tabix_indices.get(&key), guard.seg_tabix_readers.get(&key))
            {
                return Ok((
                    CachedSegSource::Tabix(Arc::clone(tbi), Arc::clone(reader)),
                    IoStats::default(),
                    true,
                ));
            }
        }

        let is_compressed = key_lower.ends_with(".gz") || key_lower.ends_with(".bgz");
        let file_size = get_file_size(&key).unwrap_or(0);

        if file_size > 0 && file_size <= MAX_IN_MEMORY_SEG_BYTES {
            let (mem_idx, stats) =
                SegInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
            let arc_mem = Arc::new(mem_idx);
            if let Ok(mut guard) = self.cache.write() {
                guard.seg_memory_indices.insert(key, Arc::clone(&arc_mem));
            }
            return Ok((CachedSegSource::InMemory(arc_mem), stats, false));
        }

        if is_compressed {
            if let Ok((tbi, stats)) = TbiIndex::load_for_vcf(&key) {
                if let Ok(file) = CachedRandomAccessFile::open_with_page_size(&key, 64 * 1024) {
                    let bgzf = BgzfReader::new(file);
                    let arc_tbi = Arc::new(tbi);
                    let arc_reader = Arc::new(Mutex::new(bgzf));
                    if let Ok(mut guard) = self.cache.write() {
                        guard.seg_tabix_indices.insert(key.clone(), Arc::clone(&arc_tbi));
                        guard.seg_tabix_readers.insert(key, Arc::clone(&arc_reader));
                    }
                    return Ok((CachedSegSource::Tabix(arc_tbi, arc_reader), stats, false));
                }
            }
        }

        if file_size > MAX_IN_MEMORY_SEG_BYTES {
            return Err(format!(
                "SEG file '{}' exceeds 64 MiB and has no companion .tbi/.csi index",
                extract_file_basename(&key)
            ));
        }

        let (mem_idx, stats) = SegInMemoryIndex::load_from_uri(&key).map_err(|e| e.to_string())?;
        let arc_mem = Arc::new(mem_idx);
        if let Ok(mut guard) = self.cache.write() {
            guard.seg_memory_indices.insert(key, Arc::clone(&arc_mem));
        }
        Ok((CachedSegSource::InMemory(arc_mem), stats, false))
    }

    /// Fetches a single `.seg` copy-number track over `[start_0, end_0)`.
    pub fn fetch_seg_track(
        &self,
        track_index: usize,
        seg_uri: &str,
        contig: &str,
        custom_label: Option<String>,
        start_0: u64,
        end_0: u64,
    ) -> Result<(SegTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_seg(seg_uri)?;
        let data = match source {
            CachedSegSource::InMemory(mem_arc) => {
                mem_arc.query_region(contig, start_0, end_0, MAX_SEG_RECORDS_PER_QUERY)
            }
            CachedSegSource::Tabix(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "SEG reader lock poisoned".to_string())?;
                let res = query_seg_tabix_region(
                    &mut reader,
                    &tbi_arc,
                    contig,
                    start_0,
                    end_0,
                    MAX_SEG_RECORDS_PER_QUERY,
                )
                .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                res
            }
        };
        let file_name = extract_file_basename(seg_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(seg_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &[], None);
        Ok((
            SegTrackData {
                track_index,
                resolved_path: display_uri,
                uri: seg_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Resolves the primary chromosome layout (`Vec<GenomeChromSpan>`) and reference `FaiRecord`
    /// contigs for Genome-Wide View (`contig == "all"`), inspecting FASTA, BAM/CRAM, BigWig,
    /// BigBed, VCF `##contig` headers, Pangenome paths, Cytoband tables, assembly URI hints, or
    /// observed coordinates in `.seg` / `.bedpe` / `.bed` / `.vcf` tracks.
    pub fn resolve_whole_genome_chroms(
        &self,
        parsed: &ParsedRegionQuery,
    ) -> (Vec<FaiRecord>, Vec<GenomeChromSpan>, IoStats, bool) {
        let mut stats = IoStats::default();
        let mut all_cached = true;
        let mut fai_contigs: Vec<FaiRecord> = Vec::new();
        let mut best_pairs: Vec<(String, u64)> = Vec::new();
        let mut inferred_asm: Option<String> = None;

        if !parsed.fasta_uri.is_empty() {
            if let Ok((idx, _reader, st, cached)) = self.get_or_load_fasta(&parsed.fasta_uri) {
                stats.merge(&st);
                all_cached &= cached;
                fai_contigs = idx.records.clone();
                best_pairs = idx.records.iter().map(|c| (c.name.clone(), c.length)).collect();
                inferred_asm = infer_reference_assembly(&parsed.fasta_uri, &best_pairs, None);
            }
        }

        if best_pairs.len() < 2 {
            for bam_uri in &parsed.bam_uris {
                let is_cram = bam_uri.trim().to_ascii_lowercase().ends_with(".cram");
                if is_cram {
                    if let Ok((meta, _, st, cached)) = self.get_or_load_cram(bam_uri) {
                        stats.merge(&st);
                        all_cached &= cached;
                        let pairs: Vec<(String, u64)> =
                            meta.0.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
                        if inferred_asm.is_none() {
                            inferred_asm = infer_reference_assembly(
                                bam_uri,
                                &pairs,
                                Some(&meta.0.header_text),
                            );
                        }
                        if pairs.len() > best_pairs.len() {
                            best_pairs = pairs;
                            if fai_contigs.is_empty() {
                                fai_contigs = meta
                                    .0
                                    .contigs
                                    .iter()
                                    .map(|c| FaiRecord {
                                        name: c.name.clone(),
                                        length: c.length,
                                        offset: 0,
                                        line_bases: 60,
                                        line_width: 61,
                                    })
                                    .collect();
                            }
                        }
                        if best_pairs.len() >= 2 {
                            break;
                        }
                    }
                } else if let Ok((meta, _, st, cached)) = self.get_or_load_bam(bam_uri) {
                    stats.merge(&st);
                    all_cached &= cached;
                    let pairs: Vec<(String, u64)> =
                        meta.0.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
                    if inferred_asm.is_none() {
                        inferred_asm =
                            infer_reference_assembly(bam_uri, &pairs, Some(&meta.0.header_text));
                    }
                    if pairs.len() > best_pairs.len() {
                        best_pairs = pairs;
                        if fai_contigs.is_empty() {
                            fai_contigs = meta
                                .0
                                .contigs
                                .iter()
                                .map(|c| FaiRecord {
                                    name: c.name.clone(),
                                    length: c.length,
                                    offset: 0,
                                    line_bases: 60,
                                    line_width: 61,
                                })
                                .collect();
                        }
                    }
                    if best_pairs.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if best_pairs.len() < 2 {
            for bw_uri in &parsed.bigwig_uris {
                if let Ok((CachedBigWigSource::Binary(idx, _), st, cached)) =
                    self.get_or_load_bigwig(bw_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    let pairs: Vec<(String, u64)> =
                        idx.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                    if inferred_asm.is_none() {
                        inferred_asm = infer_reference_assembly(bw_uri, &pairs, None);
                    }
                    if pairs.len() > best_pairs.len() {
                        best_pairs = pairs;
                    }
                    if best_pairs.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if best_pairs.len() < 2 {
            for bed_uri in &parsed.bed_uris {
                if let Ok((CachedBedSource::BigBed(idx, _), st, cached)) =
                    self.get_or_load_bed(bed_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    let pairs: Vec<(String, u64)> =
                        idx.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                    if inferred_asm.is_none() {
                        inferred_asm = infer_reference_assembly(bed_uri, &pairs, None);
                    }
                    if pairs.len() > best_pairs.len() {
                        best_pairs = pairs;
                    }
                    if best_pairs.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if best_pairs.len() < 2 {
            for vcf_uri in &parsed.vcf_uris {
                if let Ok((src, st, cached)) = self.get_or_load_vcf(vcf_uri) {
                    stats.merge(&st);
                    all_cached &= cached;
                    let (pairs, hint) = match src {
                        CachedVcfSource::Tabix(tbi_meta, _) => {
                            (tbi_meta.1.contig_lengths.clone(), tbi_meta.1.reference_hint.clone())
                        }
                        CachedVcfSource::InMemory(mem) => {
                            (mem.contig_lengths.clone(), mem.reference_hint.clone())
                        }
                    };
                    if inferred_asm.is_none() {
                        inferred_asm = infer_reference_assembly(vcf_uri, &pairs, hint.as_deref());
                    }
                    if pairs.len() > best_pairs.len() {
                        best_pairs = pairs;
                    }
                    if best_pairs.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if best_pairs.len() < 2 {
            for pg_uri in &parsed.pangenome_uris {
                if let Ok((src, st, cached)) = self.get_or_load_pangenome(pg_uri) {
                    stats.merge(&st);
                    all_cached &= cached;
                    let pairs = src.contig_lengths();
                    if inferred_asm.is_none() {
                        inferred_asm = infer_reference_assembly(pg_uri, &pairs, None);
                    }
                    if pairs.len() > best_pairs.len() {
                        best_pairs = pairs;
                        if fai_contigs.is_empty() {
                            fai_contigs = src.fai_records();
                        }
                    }
                    if best_pairs.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if best_pairs.len() < 2 && !parsed.cytoband_uri.is_empty() {
            let key = normalize_gcs_path(&parsed.cytoband_uri);
            let tbl_opt = if let Ok(guard) = self.cache.read() {
                guard.cytoband_tables.get(&key).cloned()
            } else {
                None
            };
            let resolved_tbl = if let Some(tbl) = tbl_opt {
                Some(tbl)
            } else if let Ok((table, st)) = load_cytoband_table_from_uri(&key) {
                stats.merge(&st);
                all_cached = false;
                let arc_tbl = Arc::new(table);
                if let Ok(mut guard) = self.cache.write() {
                    guard.cytoband_tables.insert(key, Arc::clone(&arc_tbl));
                }
                Some(arc_tbl)
            } else {
                None
            };
            if let Some(tbl) = resolved_tbl {
                let mut pairs: Vec<(String, u64)> = tbl
                    .values()
                    .filter_map(|bands| {
                        let first = bands.first()?;
                        let max_end = bands.iter().map(|b| b.end).max()?;
                        (max_end > 0).then_some((first.chrom.clone(), max_end))
                    })
                    .collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                if inferred_asm.is_none() {
                    inferred_asm = infer_reference_assembly(&parsed.cytoband_uri, &pairs, None);
                }
                if pairs.len() > best_pairs.len() {
                    best_pairs = pairs;
                }
            }
        }

        // Gather observed coordinate bounds from in-memory `.seg`, `.bedpe`, `.bed`, `.vcf`, or
        // `.bedGraph` tracks when no authoritative contig-length dictionary was present.
        let mut observed_order: Vec<String> = Vec::new();
        let mut observed_max: HashMap<String, (String, u64)> = HashMap::new();
        let mut merge_observed = |items: Vec<(String, u64)>| {
            for (name, len) in items {
                let k = crate::bigwig::canonical_chrom_key(&name);
                match observed_max.get_mut(&k) {
                    Some((_, prev)) => {
                        if len > *prev {
                            *prev = len;
                        }
                    }
                    None => {
                        observed_order.push(k.clone());
                        observed_max.insert(k, (name, len));
                    }
                }
            }
        };

        if best_pairs.is_empty() {
            for seg_uri in &parsed.seg_uris {
                if let Ok((CachedSegSource::InMemory(mem), st, cached)) =
                    self.get_or_load_seg(seg_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    merge_observed(mem.observed_chrom_max_ends());
                }
            }
            for bedpe_uri in &parsed.bedpe_uris {
                if let Ok((CachedBedpeSource::InMemory(mem), st, cached)) =
                    self.get_or_load_bedpe(bedpe_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    merge_observed(mem.observed_chrom_max_ends());
                }
            }
            for bed_uri in &parsed.bed_uris {
                if let Ok((CachedBedSource::InMemory(mem), st, cached)) =
                    self.get_or_load_bed(bed_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    merge_observed(mem.observed_chrom_max_ends());
                }
            }
            for vcf_uri in &parsed.vcf_uris {
                if let Ok((CachedVcfSource::InMemory(mem), st, cached)) =
                    self.get_or_load_vcf(vcf_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    merge_observed(mem.observed_chrom_max_ends());
                }
            }
            for bw_uri in &parsed.bigwig_uris {
                if let Ok((CachedBigWigSource::InMemoryBedGraph(mem), st, cached)) =
                    self.get_or_load_bigwig(bw_uri)
                {
                    stats.merge(&st);
                    all_cached &= cached;
                    merge_observed(mem.observed_chrom_max_ends());
                }
            }
        }

        if inferred_asm.is_none() {
            for uri in std::iter::once(&parsed.fasta_uri)
                .chain(parsed.seg_uris.iter())
                .chain(parsed.bedpe_uris.iter())
                .chain(parsed.bed_uris.iter())
                .chain(parsed.vcf_uris.iter())
                .chain(parsed.bigwig_uris.iter())
                .chain(parsed.bam_uris.iter())
            {
                if let Some(asm) = infer_assembly_from_text(uri) {
                    inferred_asm = Some(asm);
                    break;
                }
            }
        }

        let observed_pairs: Vec<(String, u64)> =
            observed_order.into_iter().filter_map(|k| observed_max.remove(&k)).collect();

        let prefer_chr_prefix = if !best_pairs.is_empty() {
            best_pairs.iter().any(|(n, _)| n.starts_with("chr"))
        } else if !observed_pairs.is_empty() {
            observed_pairs.iter().any(|(n, _)| n.starts_with("chr"))
        } else {
            !matches!(
                inferred_asm.as_deref(),
                Some("GRCh37" | "WBcel235" | "ce10" | "dm6" | "TAIR10")
            )
        };

        let pairs_for_selection: &[(String, u64)] = if !best_pairs.is_empty() {
            &best_pairs
        } else if inferred_asm.is_some() {
            &[]
        } else {
            &observed_pairs
        };

        let genome_chroms = select_primary_genome_chroms(
            pairs_for_selection,
            inferred_asm.as_deref(),
            prefer_chr_prefix,
        );

        if fai_contigs.is_empty() && !genome_chroms.is_empty() {
            fai_contigs = genome_chroms
                .iter()
                .map(|c| FaiRecord {
                    name: c.name.clone(),
                    length: c.length,
                    offset: 0,
                    line_bases: 60,
                    line_width: 61,
                })
                .collect();
        }

        (fai_contigs, genome_chroms, stats, all_cached)
    }

    /// Fetches FASTA metadata in Genome-Wide View (`ref_seq` empty, `contig_len =
    /// total_genome_bp`).
    pub fn fetch_fasta_track_whole_genome(
        &self,
        fasta_uri: &str,
        total_genome_bp: u64,
    ) -> Result<(String, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        if fasta_uri.is_empty() {
            return Ok((String::new(), Vec::new(), total_genome_bp, IoStats::default(), true, 0.0));
        }
        let (idx, _reader_arc, stats, cached) = self.get_or_load_fasta(fasta_uri)?;
        Ok((String::new(), idx.records.clone(), total_genome_bp, stats, cached, t0.elapsed_ms()))
    }

    /// Fetches whole-genome `.bai` / `.crai` approximate coverage bins across `chroms` (`0` bytes
    /// of BAM/CRAM read alignment I/O, gracefully emitting `0.0x` bins on chromosomes absent from
    /// subset BAMs).
    pub fn fetch_bam_or_cram_track_whole_genome(
        &self,
        track_index: usize,
        bam_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(BamTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let total_genome_bp = chroms.last().map_or(0, |c| c.offset.saturating_add(c.length));
        let alloc = allocate_proportional_chrom_bins(chroms, 400, 2);
        let is_cram = bam_uri.trim().to_ascii_lowercase().ends_with(".cram");

        if is_cram {
            let (meta, _reader_arc, stats, cached) = self.get_or_load_cram(bam_uri)?;
            let (ref header, ref crai, _major) = *meta;
            let bam_contigs: Vec<FaiRecord> = header
                .contigs
                .iter()
                .map(|c| FaiRecord {
                    name: c.name.clone(),
                    length: c.length,
                    offset: 0,
                    line_bases: 60,
                    line_width: 61,
                })
                .collect();
            let mut approx_coverage = Vec::with_capacity(alloc.iter().sum());
            for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
                if let Some(bc) = header.find_contig(&chrom.name) {
                    for mut b in
                        crai.estimate_region_coverage(bc.ref_id, bc.length, 0, chrom.length, n_bins)
                    {
                        b.start = chrom.offset.saturating_add(b.start);
                        b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                        approx_coverage.push(b);
                    }
                } else {
                    let n = n_bins.max(1);
                    let span = chrom.length.max(1);
                    for i in 0..n {
                        let s = chrom
                            .offset
                            .saturating_add(((i as u128 * span as u128) / n as u128) as u64);
                        let e = chrom
                            .offset
                            .saturating_add((((i + 1) as u128 * span as u128) / n as u128) as u64)
                            .max(s + 1);
                        approx_coverage.push(ApproxCoverageBin { start: s, end: e, depth: 0.0 });
                    }
                }
            }
            let file_name = extract_file_basename(bam_uri);
            let sample_name = custom_label
                .or_else(|| header.sample_name.clone())
                .unwrap_or_else(|| infer_sample_from_filename(&file_name));
            let display_uri = to_display_uri(bam_uri);
            let pairs: Vec<(String, u64)> =
                header.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
            let inferred_assembly =
                infer_reference_assembly(&display_uri, &pairs, Some(&header.header_text));
            let (rg_headers, pg_headers) =
                BamHeader::extract_rg_and_pg_headers(&header.header_text);
            return Ok((
                BamTrackData {
                    track_index,
                    resolved_path: display_uri,
                    uri: bam_uri.trim().to_string(),
                    file_name,
                    sample_name,
                    inferred_assembly,
                    track_contig_length: None,
                    rg_headers,
                    pg_headers,
                    data: BamRegionResult {
                        reads_skipped_zoom: true,
                        approx_coverage,
                        ..Default::default()
                    },
                },
                bam_contigs,
                total_genome_bp,
                stats,
                cached,
                t0.elapsed_ms(),
            ));
        }

        let (meta, _reader_arc, stats, cached) = self.get_or_load_bam(bam_uri)?;
        let (ref header, ref bai) = *meta;
        let bam_contigs: Vec<FaiRecord> = header
            .contigs
            .iter()
            .map(|c| FaiRecord {
                name: c.name.clone(),
                length: c.length,
                offset: 0,
                line_bases: 60,
                line_width: 61,
            })
            .collect();
        let mut approx_coverage = Vec::with_capacity(alloc.iter().sum());
        for (chrom, n_bins) in chroms.iter().zip(alloc.iter().copied()) {
            if let Some(bc) = header.find_contig(&chrom.name) {
                for mut b in
                    bai.estimate_region_coverage(bc.ref_id, bc.length, 0, chrom.length, n_bins)
                {
                    b.start = chrom.offset.saturating_add(b.start);
                    b.end = chrom.offset.saturating_add(b.end).max(b.start + 1);
                    approx_coverage.push(b);
                }
            } else {
                let n = n_bins.max(1);
                let span = chrom.length.max(1);
                for i in 0..n {
                    let s = chrom
                        .offset
                        .saturating_add(((i as u128 * span as u128) / n as u128) as u64);
                    let e = chrom
                        .offset
                        .saturating_add((((i + 1) as u128 * span as u128) / n as u128) as u64)
                        .max(s + 1);
                    approx_coverage.push(ApproxCoverageBin { start: s, end: e, depth: 0.0 });
                }
            }
        }
        let file_name = extract_file_basename(bam_uri);
        let sample_name = custom_label
            .or_else(|| header.sample_name.clone())
            .unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bam_uri);
        let pairs: Vec<(String, u64)> =
            header.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
        let inferred_assembly =
            infer_reference_assembly(&display_uri, &pairs, Some(&header.header_text));
        let (rg_headers, pg_headers) = BamHeader::extract_rg_and_pg_headers(&header.header_text);
        Ok((
            BamTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bam_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                rg_headers,
                pg_headers,
                data: BamRegionResult {
                    reads_skipped_zoom: true,
                    approx_coverage,
                    ..Default::default()
                },
            },
            bam_contigs,
            total_genome_bp,
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches whole-genome VCF/BCF shifted variants (when `<= 2,500` total across `chroms`)
    /// alongside proportional variant density bins across `chroms`.
    pub fn fetch_vcf_track_whole_genome(
        &self,
        track_index: usize,
        vcf_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(VcfTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_vcf(vcf_uri)?;
        let (variants, bins, header_meta) = match source {
            CachedVcfSource::Tabix(tbi_meta, reader_arc) => {
                let (ref tbi, ref base_meta) = *tbi_meta;
                let mut reader =
                    reader_arc.lock().map_err(|_| "VCF reader lock poisoned".to_string())?;
                let (vars, b) = query_tabix_vcf_whole_genome(
                    &mut reader,
                    tbi,
                    chroms,
                    MAX_WHOLE_GENOME_COMPACT_VCF_VARIANTS,
                    320,
                )
                .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                (vars, b, base_meta.clone())
            }
            CachedVcfSource::InMemory(mem_arc) => {
                let base_meta = VcfHeaderMeta {
                    sample_name: mem_arc.sample_name.clone(),
                    info_schema: mem_arc.info_schema.clone(),
                    format_schema: mem_arc.format_schema.clone(),
                    filter_ids: mem_arc.filter_ids.clone(),
                    has_qual: mem_arc.has_qual,
                    contig_lengths: mem_arc.contig_lengths.clone(),
                    reference_hint: mem_arc.reference_hint.clone(),
                };
                let (vars, b) =
                    mem_arc.query_whole_genome(chroms, MAX_WHOLE_GENOME_COMPACT_VCF_VARIANTS, 320);
                (vars, b, base_meta)
            }
        };
        let file_name = extract_file_basename(vcf_uri);
        let sample_name = custom_label
            .or(header_meta.sample_name)
            .unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(vcf_uri);
        let inferred_assembly = infer_reference_assembly(
            &display_uri,
            &header_meta.contig_lengths,
            header_meta.reference_hint.as_deref(),
        );
        Ok((
            VcfTrackData {
                track_index,
                resolved_path: display_uri,
                uri: vcf_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                variants,
                bins,
                info_schema: header_meta.info_schema,
                format_schema: header_meta.format_schema,
                filter_ids: header_meta.filter_ids,
                has_qual: header_meta.has_qual,
                bench_counts: None,
                bench_truncated: false,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches whole-genome BED / BigBed / GFF / GTF intervals (when `<= 1,000` total across
    /// `chroms`) or proportional density bins across `chroms`.
    pub fn fetch_bed_track_whole_genome(
        &self,
        track_index: usize,
        bed_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(BedTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_bed(bed_uri)?;
        let (intervals, bins, in_memory, feature_count, bb_contigs) = match source {
            CachedBedSource::BigBed(idx_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BigBed reader lock poisoned".to_string())?;
                let pairs: Vec<(String, u64)> =
                    idx_arc.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                let (ivs, b) = idx_arc
                    .query_bigbed_whole_genome(&mut reader, chroms, 1_000, 320)
                    .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                (ivs, b, false, 0, pairs)
            }
            CachedBedSource::Tabix(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BED reader lock poisoned".to_string())?;
                let (ivs, b) =
                    query_tabix_bed_whole_genome(&mut reader, &tbi_arc, chroms, 1_000, 320)
                        .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                (ivs, b, false, 0, Vec::new())
            }
            CachedBedSource::InMemory(mem_arc) => {
                let feat_count = mem_arc.features.len();
                let (ivs, b) = mem_arc.query_whole_genome(chroms, 1_000, 320);
                (ivs, b, true, feat_count, Vec::new())
            }
        };
        let file_name = extract_file_basename(bed_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bed_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &bb_contigs, None);
        Ok((
            BedTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bed_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                in_memory,
                feature_count,
                intervals,
                bins,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches whole-genome BigWig / bedGraph / WIG signal bins across `chroms`.
    pub fn fetch_bigwig_track_whole_genome(
        &self,
        track_index: usize,
        bw_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(BigWigTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_bigwig(bw_uri)?;
        let (data, bw_contigs) = match source {
            CachedBigWigSource::Binary(idx_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BigWig reader lock poisoned".to_string())?;
                let res = idx_arc
                    .query_whole_genome(&mut reader, chroms, 600)
                    .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                let pairs: Vec<(String, u64)> =
                    idx_arc.chroms.iter().map(|(n, _, sz)| (n.clone(), *sz as u64)).collect();
                (res, pairs)
            }
            CachedBigWigSource::TabixBedGraph(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "bedGraph reader lock poisoned".to_string())?;
                let res = query_tabix_bedgraph_whole_genome(&mut reader, &tbi_arc, chroms, 600)
                    .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                (res, Vec::new())
            }
            CachedBigWigSource::InMemoryBedGraph(mem_arc) => {
                (mem_arc.query_whole_genome(chroms, 600), Vec::new())
            }
        };
        let file_name = extract_file_basename(bw_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bw_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &bw_contigs, None);
        Ok((
            BigWigTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bw_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches pangenome track metadata in Genome-Wide View without issuing SQLite subgraph
    /// extraction queries (`skipped_zoom = true`).
    pub fn fetch_pangenome_track_whole_genome(
        &self,
        track_index: usize,
        pangenome_uri: &str,
        total_genome_bp: u64,
        custom_label: Option<String>,
    ) -> Result<(PangenomeTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, stats, cached) = self.get_or_load_pangenome(pangenome_uri)?;
        let pairs = source.contig_lengths();
        let fai_records = source.fai_records();
        let resolved_uri = resolve_pangenome_uri(pangenome_uri);
        let file_name = extract_file_basename(&resolved_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(&resolved_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &pairs, None);
        Ok((
            PangenomeTrackData {
                track_index,
                resolved_path: display_uri,
                uri: resolved_uri,
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data: PangenomeRegionResult { skipped_zoom: true, ..Default::default() },
            },
            fai_records,
            total_genome_bp,
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches all cis and inter-chromosomal BEDPE interactions across `chroms` for Genome-Wide
    /// View, keeping anchor coordinates in local chromosome space.
    pub fn fetch_bedpe_track_whole_genome(
        &self,
        track_index: usize,
        bedpe_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(BedpeTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_bedpe(bedpe_uri)?;
        let data = match source {
            CachedBedpeSource::InMemory(mem_arc) => {
                mem_arc.query_whole_genome(chroms, MAX_BEDPE_RECORDS_PER_QUERY)
            }
            CachedBedpeSource::Tabix(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "BEDPE reader lock poisoned".to_string())?;
                let res = query_bedpe_tabix_whole_genome(
                    &mut reader,
                    &tbi_arc,
                    chroms,
                    MAX_BEDPE_RECORDS_PER_QUERY,
                )
                .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                res
            }
        };
        let file_name = extract_file_basename(bedpe_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(bedpe_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &[], None);
        Ok((
            BedpeTrackData {
                track_index,
                resolved_path: display_uri,
                uri: bedpe_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Fetches whole-genome `.seg` copy-number segments shifted onto `[chrom.offset + start,
    /// chrom.offset + end)` across `chroms`.
    pub fn fetch_seg_track_whole_genome(
        &self,
        track_index: usize,
        seg_uri: &str,
        chroms: &[GenomeChromSpan],
        custom_label: Option<String>,
    ) -> Result<(SegTrackData, IoStats, bool, f64), String> {
        let t0 = PerfTimer::start();
        let (source, mut stats, cached) = self.get_or_load_seg(seg_uri)?;
        let data = match source {
            CachedSegSource::InMemory(mem_arc) => {
                mem_arc.query_whole_genome(chroms, MAX_SEG_RECORDS_PER_QUERY)
            }
            CachedSegSource::Tabix(tbi_arc, reader_arc) => {
                let mut reader =
                    reader_arc.lock().map_err(|_| "SEG reader lock poisoned".to_string())?;
                let res = query_seg_tabix_whole_genome(
                    &mut reader,
                    &tbi_arc,
                    chroms,
                    MAX_SEG_RECORDS_PER_QUERY,
                )
                .map_err(|e| e.to_string())?;
                stats.merge(&reader.take_stats());
                res
            }
        };
        let file_name = extract_file_basename(seg_uri);
        let sample_name = custom_label.unwrap_or_else(|| infer_sample_from_filename(&file_name));
        let display_uri = to_display_uri(seg_uri);
        let inferred_assembly = infer_reference_assembly(&display_uri, &[], None);
        Ok((
            SegTrackData {
                track_index,
                resolved_path: display_uri,
                uri: seg_uri.trim().to_string(),
                file_name,
                sample_name,
                inferred_assembly,
                track_contig_length: None,
                data,
            },
            stats,
            cached,
            t0.elapsed_ms(),
        ))
    }

    /// Executes a complete `RegionQuery` synchronously (used by the WebAssembly Web Worker and
    /// unit tests).
    pub fn query_region_sync(&self, q: &RegionQuery) -> RegionResponse {
        let total_t0 = PerfTimer::start();
        let parsed = ParsedRegionQuery::from_query(q);
        if is_whole_genome_contig(&parsed.contig) {
            let (wg_contigs, genome_chroms, wg_stats, wg_cached) =
                self.resolve_whole_genome_chroms(&parsed);
            let total_genome_bp =
                genome_chroms.last().map_or(0, |c| c.offset.saturating_add(c.length));
            let mut acc = RegionAccumulator::new_whole_genome(
                parsed.clone(),
                wg_contigs,
                genome_chroms.clone(),
                wg_stats,
                wg_cached,
            );
            acc.record_fasta(
                self.fetch_fasta_track_whole_genome(&parsed.fasta_uri, total_genome_bp),
            );
            for (track_index, bam_uri) in parsed.bam_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.bam_labels, track_index);
                acc.record_bam(self.fetch_bam_or_cram_track_whole_genome(
                    track_index,
                    bam_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            for (track_index, vcf_uri) in parsed.vcf_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.vcf_labels, track_index);
                acc.record_vcf(self.fetch_vcf_track_whole_genome(
                    track_index,
                    vcf_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            for (track_index, bed_uri) in parsed.bed_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.bed_labels, track_index);
                acc.record_bed(self.fetch_bed_track_whole_genome(
                    track_index,
                    bed_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            for (track_index, bw_uri) in parsed.bigwig_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.bigwig_labels, track_index);
                acc.record_bigwig(self.fetch_bigwig_track_whole_genome(
                    track_index,
                    bw_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            for (track_index, pg_uri) in parsed.pangenome_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.pangenome_labels, track_index);
                acc.record_pangenome(self.fetch_pangenome_track_whole_genome(
                    track_index,
                    pg_uri,
                    total_genome_bp,
                    custom_label,
                ));
            }
            for (track_index, bedpe_uri) in parsed.bedpe_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.bedpe_labels, track_index);
                acc.record_bedpe(self.fetch_bedpe_track_whole_genome(
                    track_index,
                    bedpe_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            for (track_index, seg_uri) in parsed.seg_uris.iter().enumerate() {
                let custom_label =
                    ParsedRegionQuery::custom_label_for(&parsed.seg_labels, track_index);
                acc.record_seg(self.fetch_seg_track_whole_genome(
                    track_index,
                    seg_uri,
                    &genome_chroms,
                    custom_label,
                ));
            }
            return acc.finalize(total_t0.elapsed_ms());
        }

        let mut acc = RegionAccumulator::new(parsed.clone());

        acc.record_fasta(self.fetch_fasta_track(
            &parsed.fasta_uri,
            &parsed.contig,
            parsed.start_0,
            parsed.end_0,
            parsed.skip_reads,
        ));

        for (track_index, bam_uri) in parsed.bam_uris.iter().enumerate() {
            let custom_label = ParsedRegionQuery::custom_label_for(&parsed.bam_labels, track_index);
            let track_max_reads = parsed.bam_max_reads_for(track_index);
            let track_depth_cap = parsed.bam_depth_cap_for(track_index);
            let track_skip_reads = parsed.bam_skip_reads_for(track_index);
            acc.record_bam(self.fetch_bam_or_cram_track_with_depth_cap(
                track_index,
                bam_uri,
                &parsed.contig,
                &parsed.fasta_uri,
                custom_label,
                parsed.start_0,
                parsed.end_0,
                track_skip_reads,
                track_max_reads,
                track_depth_cap,
            ));
        }

        for (track_index, vcf_uri) in parsed.vcf_uris.iter().enumerate() {
            let custom_label = ParsedRegionQuery::custom_label_for(&parsed.vcf_labels, track_index);
            acc.record_vcf(self.fetch_vcf_track(
                track_index,
                vcf_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
                parsed.skip_reads,
                &parsed.vcf_bench_classes,
            ));
        }

        for (track_index, bed_uri) in parsed.bed_uris.iter().enumerate() {
            let custom_label = ParsedRegionQuery::custom_label_for(&parsed.bed_labels, track_index);
            acc.record_bed(self.fetch_bed_track(
                track_index,
                bed_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
                parsed.skip_reads,
            ));
        }

        for (track_index, bw_uri) in parsed.bigwig_uris.iter().enumerate() {
            let custom_label =
                ParsedRegionQuery::custom_label_for(&parsed.bigwig_labels, track_index);
            acc.record_bigwig(self.fetch_bigwig_track(
                track_index,
                bw_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
            ));
        }

        for (track_index, pg_uri) in parsed.pangenome_uris.iter().enumerate() {
            let custom_label =
                ParsedRegionQuery::custom_label_for(&parsed.pangenome_labels, track_index);
            let track_skip_reads = parsed.pangenome_skip_reads_for(track_index);
            acc.record_pangenome(self.fetch_pangenome_track(
                track_index,
                pg_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
                track_skip_reads,
            ));
        }

        for (track_index, bedpe_uri) in parsed.bedpe_uris.iter().enumerate() {
            let custom_label =
                ParsedRegionQuery::custom_label_for(&parsed.bedpe_labels, track_index);
            acc.record_bedpe(self.fetch_bedpe_track(
                track_index,
                bedpe_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
            ));
        }

        for (track_index, seg_uri) in parsed.seg_uris.iter().enumerate() {
            let custom_label = ParsedRegionQuery::custom_label_for(&parsed.seg_labels, track_index);
            acc.record_seg(self.fetch_seg_track(
                track_index,
                seg_uri,
                &parsed.contig,
                custom_label,
                parsed.start_0,
                parsed.end_0,
            ));
        }

        if !parsed.cytoband_uri.is_empty() {
            acc.record_cytobands(
                self.fetch_cytobands_for_contig(&parsed.cytoband_uri, &parsed.contig),
            );
        }

        acc.finalize(total_t0.elapsed_ms())
    }

    pub fn fetch_cytobands_for_contig(
        &self,
        cytoband_uri: &str,
        contig: &str,
    ) -> Result<(Vec<CytobandRecord>, IoStats, bool), String> {
        let trimmed = cytoband_uri.trim();
        if trimmed.is_empty() {
            return Ok((Vec::new(), IoStats::default(), true));
        }
        let key = normalize_gcs_path(trimmed);
        let chrom_key = crate::bigwig::canonical_chrom_key(contig);
        if let Ok(guard) = self.cache.read() {
            if let Some(tbl) = guard.cytoband_tables.get(&key) {
                let bands = tbl.get(&chrom_key).cloned().unwrap_or_default();
                return Ok((bands, IoStats::default(), true));
            }
        }
        let uri_lock = self.acquire_uri_load_lock(&key);
        let _load_guard = uri_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = self.cache.read() {
            if let Some(tbl) = guard.cytoband_tables.get(&key) {
                let bands = tbl.get(&chrom_key).cloned().unwrap_or_default();
                return Ok((bands, IoStats::default(), true));
            }
        }
        let (table, stats) = load_cytoband_table_from_uri(&key)?;
        let bands = table.get(&chrom_key).cloned().unwrap_or_default();
        let arc_tbl = Arc::new(table);
        if let Ok(mut guard) = self.cache.write() {
            guard.cytoband_tables.insert(key, arc_tbl);
        }
        Ok((bands, stats, false))
    }
}

/// Normalized, parsed parameters for a `RegionQuery` shared between
/// `SpindleEngine::query_region_sync` and the parallel Axum server `region_handler`.
#[derive(Debug, Clone)]
pub struct ParsedRegionQuery {
    pub contig: String,
    pub req_start_1: u64,
    pub req_end_1: u64,
    pub start_0: u64,
    pub end_0: u64,
    pub force_skip_all: bool,
    pub skip_reads: bool,
    pub max_reads: usize,
    pub fasta_uri: String,
    pub cytoband_uri: String,
    pub bam_uris: Vec<String>,
    pub bam_labels: Vec<String>,
    pub bam_max_reads_list: Vec<usize>,
    pub bam_depth_caps_list: Vec<usize>,
    pub bam_skip_reads_list: Vec<bool>,
    pub vcf_uris: Vec<String>,
    pub vcf_labels: Vec<String>,
    pub bed_uris: Vec<String>,
    pub bed_labels: Vec<String>,
    pub bigwig_uris: Vec<String>,
    pub bigwig_labels: Vec<String>,
    pub pangenome_uris: Vec<String>,
    pub pangenome_labels: Vec<String>,
    pub pangenome_skip_reads_list: Vec<bool>,
    pub bedpe_uris: Vec<String>,
    pub bedpe_labels: Vec<String>,
    pub seg_uris: Vec<String>,
    pub seg_labels: Vec<String>,
    pub vcf_bench_classes: String,
}

impl ParsedRegionQuery {
    pub fn from_query(q: &RegionQuery) -> Self {
        let raw_contig = q.contig.trim();
        let whole_genome = is_whole_genome_contig(raw_contig);
        let contig = if whole_genome { "all".to_string() } else { raw_contig.to_string() };
        let req_start_1 = q.start.max(1);
        let req_end_1 = q.end.max(req_start_1);
        let start_0 = req_start_1 - 1;
        let end_0 = req_end_1;
        let span_bp = end_0.saturating_sub(start_0);
        let force_skip_all = whole_genome || span_bp > MAX_BAM_READ_QUERY_BP;
        let skip_reads = force_skip_all || q.skip_reads;
        let max_reads = q.max_reads.clamp(10, 50_000);
        Self {
            contig,
            req_start_1,
            req_end_1,
            start_0,
            end_0,
            force_skip_all,
            skip_reads,
            max_reads,
            fasta_uri: q.fasta.trim().to_string(),
            cytoband_uri: q.cytoband.trim().to_string(),
            bam_uris: split_uri_list(&q.bam),
            bam_labels: parse_labels_list(&q.bam_labels),
            bam_max_reads_list: parse_usize_list(&q.bam_max_reads),
            bam_depth_caps_list: parse_usize_list(&q.bam_depth_caps),
            bam_skip_reads_list: parse_bool_list(&q.bam_skip_reads),
            vcf_uris: split_uri_list(&q.vcf),
            vcf_labels: parse_labels_list(&q.vcf_labels),
            bed_uris: split_uri_list(&q.bed),
            bed_labels: parse_labels_list(&q.bed_labels),
            bigwig_uris: split_uri_list(&q.bigwig),
            bigwig_labels: parse_labels_list(&q.bigwig_labels),
            pangenome_uris: split_uri_list(&q.pangenome),
            pangenome_labels: parse_labels_list(&q.pangenome_labels),
            pangenome_skip_reads_list: parse_bool_list(&q.pangenome_skip_reads),
            bedpe_uris: split_uri_list(&q.bedpe),
            bedpe_labels: parse_labels_list(&q.bedpe_labels),
            seg_uris: split_uri_list(&q.seg),
            seg_labels: parse_labels_list(&q.seg_labels),
            vcf_bench_classes: q.vcf_bench_classes.trim().to_string(),
        }
    }

    pub fn custom_label_for(labels: &[String], track_index: usize) -> Option<String> {
        labels.get(track_index).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn bam_max_reads_for(&self, track_index: usize) -> usize {
        self.bam_max_reads_list
            .get(track_index)
            .copied()
            .unwrap_or(self.max_reads)
            .clamp(10, 50_000)
    }

    pub fn bam_depth_cap_for(&self, track_index: usize) -> usize {
        let track_max = self.bam_max_reads_for(track_index);
        self.bam_depth_caps_list.get(track_index).copied().unwrap_or(track_max).clamp(10, track_max)
    }

    pub fn bam_skip_reads_for(&self, track_index: usize) -> bool {
        if self.force_skip_all {
            return true;
        }
        self.bam_skip_reads_list.get(track_index).copied().unwrap_or(self.skip_reads)
    }

    pub fn pangenome_skip_reads_for(&self, track_index: usize) -> bool {
        if self.force_skip_all {
            return true;
        }
        self.pangenome_skip_reads_list.get(track_index).copied().unwrap_or(self.skip_reads)
    }
}

/// Accumulates per-track results, I/O telemetry, and warnings into a finalized `RegionResponse`.
pub struct RegionAccumulator {
    pub parsed: ParsedRegionQuery,
    pub ref_seq: String,
    pub contigs: Vec<FaiRecord>,
    pub contig_length: u64,
    pub genome_chroms: Vec<GenomeChromSpan>,
    pub cytobands: Vec<CytobandRecord>,
    pub bam_tracks: Vec<BamTrackData>,
    pub vcf_tracks: Vec<VcfTrackData>,
    pub bed_tracks: Vec<BedTrackData>,
    pub bigwig_tracks: Vec<BigWigTrackData>,
    pub pangenome_tracks: Vec<PangenomeTrackData>,
    pub bedpe_tracks: Vec<BedpeTrackData>,
    pub seg_tracks: Vec<SegTrackData>,
    pub warnings: Vec<String>,
    pub total_stats: IoStats,
    pub all_cached: bool,
    pub fasta_ms: f64,
    pub bam_ms: f64,
    pub vcf_ms: f64,
    pub bed_ms: f64,
    pub bigwig_ms: f64,
    pub pangenome_ms: f64,
    pub bedpe_ms: f64,
    pub seg_ms: f64,
}

impl RegionAccumulator {
    pub fn new(parsed: ParsedRegionQuery) -> Self {
        Self {
            bam_tracks: Vec::with_capacity(parsed.bam_uris.len()),
            vcf_tracks: Vec::with_capacity(parsed.vcf_uris.len()),
            bed_tracks: Vec::with_capacity(parsed.bed_uris.len()),
            bigwig_tracks: Vec::with_capacity(parsed.bigwig_uris.len()),
            pangenome_tracks: Vec::with_capacity(parsed.pangenome_uris.len()),
            bedpe_tracks: Vec::with_capacity(parsed.bedpe_uris.len()),
            seg_tracks: Vec::with_capacity(parsed.seg_uris.len()),
            parsed,
            ref_seq: String::new(),
            contigs: Vec::new(),
            contig_length: 0,
            genome_chroms: Vec::new(),
            cytobands: Vec::new(),
            warnings: Vec::new(),
            total_stats: IoStats::default(),
            all_cached: true,
            fasta_ms: 0.0,
            bam_ms: 0.0,
            vcf_ms: 0.0,
            bed_ms: 0.0,
            bigwig_ms: 0.0,
            pangenome_ms: 0.0,
            bedpe_ms: 0.0,
            seg_ms: 0.0,
        }
    }

    pub fn new_whole_genome(
        parsed: ParsedRegionQuery,
        contigs: Vec<FaiRecord>,
        genome_chroms: Vec<GenomeChromSpan>,
        initial_stats: IoStats,
        initial_cached: bool,
    ) -> Self {
        let total_genome_bp = genome_chroms.last().map_or(0, |c| c.offset.saturating_add(c.length));
        let mut acc = Self::new(parsed);
        acc.contigs = contigs;
        acc.contig_length = total_genome_bp;
        acc.genome_chroms = genome_chroms;
        acc.total_stats = initial_stats;
        acc.all_cached = initial_cached;
        acc
    }

    pub fn record_fasta(
        &mut self,
        res: Result<(String, Vec<FaiRecord>, u64, IoStats, bool, f64), String>,
    ) {
        match res {
            Ok((ref_seq, contigs, contig_length, fa_stats, fa_cached, fasta_ms)) => {
                self.ref_seq = ref_seq;
                if !contigs.is_empty() {
                    self.contigs = contigs;
                }
                if contig_length > 0 {
                    self.contig_length = contig_length;
                }
                self.total_stats.merge(&fa_stats);
                self.all_cached &= fa_cached;
                self.fasta_ms = fasta_ms;
            }
            Err(e) => {
                self.warnings.push(sanitize_warning_message(format!("FASTA warning: {e}")));
                self.all_cached = false;
            }
        }
    }

    pub fn record_bam(
        &mut self,
        res: Result<(BamTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String>,
    ) {
        match res {
            Ok((mut track, bam_contigs, bam_c_len, b_stats, b_cached, ms)) => {
                self.total_stats.merge(&b_stats);
                self.all_cached &= b_cached;
                self.bam_ms = self.bam_ms.max(ms);
                if self.contigs.is_empty() {
                    self.contigs = bam_contigs;
                }
                if self.contig_length == 0 {
                    self.contig_length = bam_c_len;
                }
                track.data.apply_reference(self.parsed.start_0, &self.ref_seq);
                self.bam_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("BAM warning: {e}"))),
        }
    }

    pub fn record_vcf(&mut self, res: Result<(VcfTrackData, IoStats, bool, f64), String>) {
        match res {
            Ok((track, v_stats, v_cached, ms)) => {
                self.total_stats.merge(&v_stats);
                self.all_cached &= v_cached;
                self.vcf_ms = self.vcf_ms.max(ms);
                self.vcf_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("VCF warning: {e}"))),
        }
    }

    pub fn record_bed(&mut self, res: Result<(BedTrackData, IoStats, bool, f64), String>) {
        match res {
            Ok((track, bd_stats, bd_cached, ms)) => {
                self.total_stats.merge(&bd_stats);
                self.all_cached &= bd_cached;
                self.bed_ms = self.bed_ms.max(ms);
                self.bed_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("BED warning: {e}"))),
        }
    }

    pub fn record_bigwig(&mut self, res: Result<(BigWigTrackData, IoStats, bool, f64), String>) {
        match res {
            Ok((track, bw_stats, bw_cached, ms)) => {
                self.total_stats.merge(&bw_stats);
                self.all_cached &= bw_cached;
                self.bigwig_ms = self.bigwig_ms.max(ms);
                self.bigwig_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("BigWig warning: {e}"))),
        }
    }

    pub fn record_pangenome(
        &mut self,
        res: Result<(PangenomeTrackData, Vec<FaiRecord>, u64, IoStats, bool, f64), String>,
    ) {
        match res {
            Ok((track, pg_contigs, pg_c_len, pg_stats, pg_cached, ms)) => {
                self.total_stats.merge(&pg_stats);
                self.all_cached &= pg_cached;
                self.pangenome_ms = self.pangenome_ms.max(ms);
                if self.contigs.is_empty() && !pg_contigs.is_empty() {
                    self.contigs = pg_contigs;
                }
                if self.contig_length == 0 && pg_c_len > 0 {
                    self.contig_length = pg_c_len;
                }
                self.pangenome_tracks.push(track);
            }
            Err(e) => {
                self.warnings.push(sanitize_warning_message(format!("Pangenome warning: {e}")))
            }
        }
    }

    pub fn record_bedpe(&mut self, res: Result<(BedpeTrackData, IoStats, bool, f64), String>) {
        match res {
            Ok((track, bp_stats, bp_cached, ms)) => {
                self.total_stats.merge(&bp_stats);
                self.all_cached &= bp_cached;
                self.bedpe_ms = self.bedpe_ms.max(ms);
                self.bedpe_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("BEDPE warning: {e}"))),
        }
    }

    pub fn record_seg(&mut self, res: Result<(SegTrackData, IoStats, bool, f64), String>) {
        match res {
            Ok((track, sg_stats, sg_cached, ms)) => {
                self.total_stats.merge(&sg_stats);
                self.all_cached &= sg_cached;
                self.seg_ms = self.seg_ms.max(ms);
                self.seg_tracks.push(track);
            }
            Err(e) => self.warnings.push(sanitize_warning_message(format!("SEG warning: {e}"))),
        }
    }

    pub fn record_cytobands(&mut self, res: Result<(Vec<CytobandRecord>, IoStats, bool), String>) {
        match res {
            Ok((bands, cb_stats, cb_cached)) => {
                self.total_stats.merge(&cb_stats);
                self.all_cached &= cb_cached;
                if self.contig_length == 0 {
                    if let Some(max_end) = bands.iter().map(|b| b.end).max() {
                        self.contig_length = max_end;
                    }
                }
                self.cytobands = bands;
            }
            Err(e) => {
                self.warnings.push(sanitize_warning_message(format!("Cytoband warning: {e}")))
            }
        }
    }

    pub fn finalize(self, elapsed_ms: f64) -> RegionResponse {
        let resolved_bams: Vec<String> =
            self.bam_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_vcfs: Vec<String> =
            self.vcf_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_beds: Vec<String> =
            self.bed_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_bigwigs: Vec<String> =
            self.bigwig_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_pangenomes: Vec<String> =
            self.pangenome_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_bedpes: Vec<String> =
            self.bedpe_tracks.iter().map(|t| t.resolved_path.clone()).collect();
        let resolved_segs: Vec<String> =
            self.seg_tracks.iter().map(|t| t.resolved_path.clone()).collect();

        let is_wg = !self.genome_chroms.is_empty() || is_whole_genome_contig(&self.parsed.contig);
        let default_coords_omitted = is_wg
            && ((self.parsed.req_start_1 == default_start()
                && self.parsed.req_end_1 == default_end())
                || (self.parsed.req_start_1 == 1 && self.parsed.req_end_1 <= 1));
        let final_end_1 = if default_coords_omitted && self.contig_length > 0 {
            self.contig_length
        } else if self.contig_length > 0 {
            self.parsed.req_end_1.min(self.contig_length)
        } else {
            self.parsed.req_end_1
        };
        let final_start_1 = if default_coords_omitted {
            1
        } else {
            self.parsed.req_start_1.min(final_end_1.max(1))
        };
        let final_start_0 = final_start_1.saturating_sub(1);
        let final_end_0 = final_end_1.max(final_start_1);

        let ref_pairs: Vec<(String, u64)> =
            self.contigs.iter().map(|c| (c.name.clone(), c.length)).collect();
        let ref_assembly = infer_reference_assembly(&self.parsed.fasta_uri, &ref_pairs, None)
            .or_else(|| {
                let mut track_asms = self
                    .bam_tracks
                    .iter()
                    .filter_map(|t| t.inferred_assembly.as_deref())
                    .chain(self.vcf_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()))
                    .chain(self.bed_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()))
                    .chain(self.bigwig_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()))
                    .chain(
                        self.pangenome_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()),
                    )
                    .chain(self.bedpe_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()))
                    .chain(self.seg_tracks.iter().filter_map(|t| t.inferred_assembly.as_deref()));
                let first = track_asms.next()?;
                if track_asms.all(|a| a == first) {
                    Some(first.to_string())
                } else {
                    None
                }
            });

        RegionResponse {
            contig: self.parsed.contig,
            contig_length: self.contig_length,
            ref_assembly,
            cytobands: self.cytobands,
            genome_chroms: self.genome_chroms,
            start: final_start_1,
            end: final_end_1,
            start_0based: final_start_0,
            end_0based: final_end_0,
            window_bp: final_end_0.saturating_sub(final_start_0),
            ref_seq: self.ref_seq,
            contigs: self.contigs,
            bam: BamRegionResult::default(),
            bam_tracks: self.bam_tracks,
            variants: Vec::new(),
            vcf_tracks: self.vcf_tracks,
            bed_tracks: self.bed_tracks,
            bigwig_tracks: self.bigwig_tracks,
            pangenome_tracks: self.pangenome_tracks,
            bedpe_tracks: self.bedpe_tracks,
            seg_tracks: self.seg_tracks,
            warnings: self.warnings,
            telemetry: TelemetrySummary {
                elapsed_ms,
                fasta_ms: self.fasta_ms,
                bam_ms: self.bam_ms,
                vcf_ms: self.vcf_ms,
                bed_ms: self.bed_ms,
                bigwig_ms: self.bigwig_ms,
                pangenome_ms: self.pangenome_ms,
                bedpe_ms: self.bedpe_ms,
                seg_ms: self.seg_ms,
                io_stats: self.total_stats,
                index_cache_hit: self.all_cached,
                resolved_fasta: if self.parsed.fasta_uri.is_empty() {
                    String::new()
                } else {
                    to_display_uri(&self.parsed.fasta_uri)
                },
                resolved_bam: resolved_bams.join(", "),
                resolved_vcf: resolved_vcfs.join(", "),
                resolved_bed: resolved_beds.join(", "),
                resolved_bigwig: resolved_bigwigs.join(", "),
                resolved_pangenome: resolved_pangenomes.join(", "),
                resolved_bedpe: resolved_bedpes.join(", "),
                resolved_seg: resolved_segs.join(", "),
            },
            response_stripped: false,
            original_response_bytes: 0,
            final_response_bytes: 0,
        }
    }
}
