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

//! Indexed FASTA (`.fa`/`.fasta` + `.fai`, BGZF `.fa.gz`/`.fasta.gz` + `.fai` + `.gzi`,
//! and UCSC `.2bit`) random-access sequence reader.

use crate::bgzf::read_bgzf_block_at;
use crate::gcs_io::{read_entire_file, CachedRandomAccessFile, IoStats};
use flate2::Decompress;
use serde::{Deserialize, Serialize};
use std::io;

/// A single contig entry from a SAMtools `.fai` index file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FaiRecord {
    pub name: String,
    pub length: u64,
    pub offset: u64,
    pub line_bases: u64,
    pub line_width: u64,
}

impl FaiRecord {
    /// Converts a 0-based base coordinate into the exact byte offset in the FASTA file.
    pub fn byte_offset_for_base(&self, base_pos: u64) -> u64 {
        let clamped = base_pos.min(self.length.saturating_sub(1));
        let line_idx = clamped / self.line_bases;
        let col_idx = clamped % self.line_bases;
        self.offset + line_idx * self.line_width + col_idx
    }
}

/// Parsed `.fai` (optionally paired with a BGZF `.gzi` index) or `.2bit` reference sequence index
/// with contig lookup helpers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FastaIndex {
    pub records: Vec<FaiRecord>,
    /// True when the underlying reference file is a UCSC `.2bit` packed binary genome file.
    #[serde(default)]
    pub is_twobit: bool,
    /// True when the `.2bit` file header is byte-swapped (`0x4327411A` instead of `0x1A412743`).
    #[serde(default)]
    pub twobit_swapped: bool,
    /// Optional BGZF `.gzi` index `(compressed_block_offset, uncompressed_offset)` entries for
    /// `.fa.gz`/`.fasta.gz`/`.bgz` references. Entry `(0, 0)` is implicit per the htslib spec.
    #[serde(default)]
    pub gzi: Option<Vec<(u64, u64)>>,
}

const TWOBIT_MAGIC: u32 = 0x1A41_2743;
const TWOBIT_MAGIC_SWAPPED: u32 = 0x4327_411A;

fn read_u32_endian(bytes: &[u8], offset: usize, swapped: bool) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(if swapped { u32::from_be_bytes(arr) } else { u32::from_le_bytes(arr) })
}

pub fn is_twobit_uri(uri: &str) -> bool {
    let without_query = uri.trim().split(['?', '#']).next().unwrap_or(uri.trim());
    without_query.to_ascii_lowercase().ends_with(".2bit")
}

/// Returns `true` when `uri` points to a BGZF-compressed FASTA (`.gz` or `.bgz`).
pub fn is_bgzf_fasta_uri(uri: &str) -> bool {
    let without_query = uri.trim().split(['?', '#']).next().unwrap_or(uri.trim());
    let lower = without_query.to_ascii_lowercase();
    lower.ends_with(".gz") || lower.ends_with(".bgz")
}

/// Parses a SAMtools/htslib binary `.gzi` index (`uint64_t n`, followed by `n` little-endian
/// `(compressed_offset, uncompressed_offset)` `uint64_t` pairs).
pub fn parse_gzi(bytes: &[u8]) -> io::Result<Vec<(u64, u64)>> {
    if bytes.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Truncated .gzi index ({} bytes; expected at least 8)", bytes.len()),
        ));
    }
    let raw_count = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let count = usize::try_from(raw_count)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Overflow in .gzi entry count"))?;
    let needed = count.checked_mul(16).and_then(|n| n.checked_add(8)).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "Overflow in .gzi entry count")
    })?;
    if bytes.len() < needed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Truncated .gzi index: header declares {count} entries ({needed} bytes), got {} bytes",
                bytes.len()
            ),
        ));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let base = 8 + i * 16;
        let comp = u64::from_le_bytes(bytes[base..base + 8].try_into().unwrap());
        let uncomp = u64::from_le_bytes(bytes[base + 8..base + 16].try_into().unwrap());
        entries.push((comp, uncomp));
    }
    Ok(entries)
}

fn is_mitochondrial_alias(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "m" | "mt" | "mtdna" | "chrm" | "chrmt" | "chrmtdna"
    )
}

impl FastaIndex {
    /// Parses the text content of a `.fai` file.
    pub fn parse(text: &str) -> io::Result<Self> {
        let mut records = Vec::new();
        for (line_num, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 5 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Malformed .fai line {}: {}", line_num + 1, line),
                ));
            }
            let name = cols[0].trim().to_string();
            let length: u64 = cols[1].trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid length on .fai line {}: {e}", line_num + 1),
                )
            })?;
            let offset: u64 = cols[2].trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid offset on .fai line {}: {e}", line_num + 1),
                )
            })?;
            let line_bases: u64 = cols[3].trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid line_bases on .fai line {}: {e}", line_num + 1),
                )
            })?;
            let line_width: u64 = cols[4].trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid line_width on .fai line {}: {e}", line_num + 1),
                )
            })?;
            if line_bases == 0 || line_width == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Zero line_bases/line_width on .fai line {}", line_num + 1),
                ));
            }
            records.push(FaiRecord { name, length, offset, line_bases, line_width });
        }
        Ok(Self { records, is_twobit: false, twobit_swapped: false, gzi: None })
    }

    /// Parses a UCSC `.2bit` binary reference genome directory from an open random-access file.
    pub fn load_twobit(twobit_uri: &str) -> io::Result<(Self, IoStats)> {
        let mut file = CachedRandomAccessFile::open(twobit_uri)?;
        let file_size = file.file_size();
        if file_size < 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("File '{twobit_uri}' is too small to be a .2bit genome ({file_size} B)"),
            ));
        }
        let init_len = (file_size as usize).min(65_536);
        let mut dir_bytes = file.read_range(0, init_len)?;
        let magic_le = u32::from_le_bytes(dir_bytes[0..4].try_into().unwrap());
        let swapped = match magic_le {
            TWOBIT_MAGIC => false,
            TWOBIT_MAGIC_SWAPPED => true,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid .2bit magic signature 0x{magic_le:08x} in '{twobit_uri}'"),
                ));
            }
        };
        let version = read_u32_endian(&dir_bytes, 4, swapped).unwrap_or(1);
        if version != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unsupported .2bit version {version} in '{twobit_uri}'"),
            ));
        }
        let seq_count = read_u32_endian(&dir_bytes, 8, swapped).unwrap_or(0) as usize;
        if seq_count > 200_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unreasonable .2bit sequenceCount {seq_count} in '{twobit_uri}'"),
            ));
        }
        let max_dir_bytes =
            16usize.saturating_add(seq_count.saturating_mul(64)).min(file_size as usize);
        if max_dir_bytes > dir_bytes.len() {
            dir_bytes = file.read_range(0, max_dir_bytes)?;
        }

        let mut raw_entries: Vec<(String, u64)> = Vec::with_capacity(seq_count);
        let mut pos = 16usize;
        for _ in 0..seq_count {
            if pos >= dir_bytes.len() {
                let needed = (pos + 65_536).min(file_size as usize);
                dir_bytes = file.read_range(0, needed)?;
            }
            let Some(&name_len_u8) = dir_bytes.get(pos) else {
                break;
            };
            let name_len = name_len_u8 as usize;
            pos += 1;
            if pos + name_len + 4 > dir_bytes.len() {
                let needed = (pos + name_len + 4 + 65_536).min(file_size as usize);
                dir_bytes = file.read_range(0, needed)?;
            }
            let Some(name_slice) = dir_bytes.get(pos..pos + name_len) else {
                break;
            };
            let name = String::from_utf8_lossy(name_slice).to_string();
            pos += name_len;
            let Some(seq_offset) = read_u32_endian(&dir_bytes, pos, swapped) else {
                break;
            };
            pos += 4;
            raw_entries.push((name, seq_offset as u64));
        }

        let mut records = Vec::with_capacity(raw_entries.len());
        let mut exact_reads = 0usize;
        for (i, (name, offset)) in raw_entries.iter().enumerate() {
            let is_primary = !name.contains('_') && exact_reads < 28;
            let length = if raw_entries.len() <= 32 || is_primary {
                exact_reads += 1;
                if let Ok(hdr) = file.read_range(*offset, 4) {
                    read_u32_endian(&hdr, 0, swapped).unwrap_or(0) as u64
                } else {
                    0
                }
            } else {
                let next_offset = raw_entries.get(i + 1).map(|(_, o)| *o).unwrap_or(file_size);
                next_offset.saturating_sub(*offset + 16).saturating_mul(4)
            };
            records.push(FaiRecord {
                name: name.clone(),
                length,
                offset: *offset,
                line_bases: 0,
                line_width: 0,
            });
        }
        let stats = file.take_stats();
        Ok((Self { records, is_twobit: true, twobit_swapped: swapped, gzi: None }, stats))
    }

    /// Validates that `fasta_uri` does not point to an alignment, variant, interval, signal,
    /// or index file accidentally pasted into the Reference FASTA input.
    pub fn validate_fasta_uri(fasta_uri: &str) -> io::Result<()> {
        let trimmed = fasta_uri.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
        let filename = without_query.rsplit('/').next().unwrap_or(without_query);
        let lower = filename.to_ascii_lowercase();

        if lower.ends_with(".bam") || lower.ends_with(".cram") || lower.ends_with(".sam") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "It looks like you pasted an alignment file ('{filename}') into the Reference FASTA field. Please move it to a Track row below and provide a .fa or .fasta reference genome here."
                ),
            ));
        }
        if lower.ends_with(".vcf")
            || lower.ends_with(".vcf.gz")
            || lower.ends_with(".vcf.bgz")
            || lower.ends_with(".bcf")
            || lower.ends_with(".bcf.gz")
            || lower.ends_with(".bcf.bgz")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "It looks like you pasted a variant file ('{filename}') into the Reference FASTA field. Please move it to a Track row below and provide a .fa or .fasta reference genome here."
                ),
            ));
        }
        if lower.ends_with(".bed")
            || lower.ends_with(".bed.gz")
            || lower.ends_with(".bed.bgz")
            || lower.ends_with(".bedpe")
            || lower.ends_with(".bedpe.txt")
            || lower.ends_with(".bedpe.gz")
            || lower.ends_with(".bedpe.bgz")
            || lower.ends_with(".seg")
            || lower.ends_with(".seg.txt")
            || lower.ends_with(".seg.gz")
            || lower.ends_with(".seg.bgz")
            || lower.ends_with(".cbs")
            || lower.ends_with(".gff")
            || lower.ends_with(".gff.gz")
            || lower.ends_with(".gff3")
            || lower.ends_with(".gff3.gz")
            || lower.ends_with(".gtf")
            || lower.ends_with(".gtf.gz")
            || lower.ends_with(".bw")
            || lower.ends_with(".bigwig")
            || lower.ends_with(".bedgraph")
            || lower.ends_with(".bedgraph.gz")
            || lower.ends_with(".gbz.db")
            || lower.ends_with(".gbz")
            || lower.ends_with(".gfa")
            || lower.ends_with(".gfa.gz")
            || lower.ends_with(".gfa.bgz")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "It looks like you pasted a track file ('{filename}') into the Reference FASTA field. Please move it to a Track row below and provide a .fa or .fasta reference genome here."
                ),
            ));
        }
        if lower.ends_with(".bai")
            || lower.ends_with(".crai")
            || lower.ends_with(".tbi")
            || lower.ends_with(".csi")
            || lower.ends_with(".fai")
            || lower.ends_with(".gzi")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "It looks like you pasted an index file ('{filename}') into the Reference FASTA field. Spindle loads the .fai index automatically — please provide the main .fa or .fasta reference file here instead."
                ),
            ));
        }
        Ok(())
    }

    /// Loads `<fasta_uri>.fai` (plus `<fasta_uri>.gzi` for BGZF-compressed `.gz`/`.bgz` FASTA,
    /// or embedded `.2bit` directory) from cloud storage or local disk.
    pub fn load_for_fasta(fasta_uri: &str) -> io::Result<(Self, IoStats)> {
        Self::validate_fasta_uri(fasta_uri)?;
        let trimmed = fasta_uri.trim();
        if is_twobit_uri(trimmed) {
            return Self::load_twobit(trimmed);
        }
        let fai_uri = format!("{trimmed}.fai");
        let (bytes, mut stats) = read_entire_file(&fai_uri)?;
        let text = String::from_utf8(bytes).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("Invalid UTF-8 in {fai_uri}: {e}"))
        })?;
        let mut index = Self::parse(&text)?;
        if is_bgzf_fasta_uri(trimmed) {
            let gzi_uri = format!("{trimmed}.gzi");
            let (gzi_bytes, gzi_stats) = read_entire_file(&gzi_uri).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "Compressed FASTA '{trimmed}' requires a BGZF .gzi index ('{gzi_uri}', \
                         generated by 'samtools faidx' or 'bgzip -r'): {e}"
                    ),
                )
            })?;
            stats.merge(&gzi_stats);
            index.gzi = Some(parse_gzi(&gzi_bytes)?);
        }
        Ok((index, stats))
    }

    /// Finds a contig by exact name, chr-prefixed/stripped alias (e.g., `20` <-> `chr20`, `I` <->
    /// `chrI`), or mitochondrial alias (`chrM` <-> `MtDNA` <-> `M` <-> `MT`).
    pub fn find_contig(&self, query: &str) -> Option<&FaiRecord> {
        let q = query.trim();
        if let Some(rec) = self.records.iter().find(|r| r.name == q) {
            return Some(rec);
        }
        let alt = if let Some(stripped) = q.strip_prefix("chr") {
            stripped.to_string()
        } else {
            format!("chr{q}")
        };
        if let Some(rec) = self.records.iter().find(|r| r.name == alt) {
            return Some(rec);
        }
        if is_mitochondrial_alias(q) {
            return self.records.iter().find(|r| is_mitochondrial_alias(&r.name));
        }
        None
    }

    fn fetch_twobit_sequence(
        &self,
        fasta_file: &mut CachedRandomAccessFile,
        rec: &FaiRecord,
        start: u64,
        end: u64,
    ) -> io::Result<String> {
        let swapped = self.twobit_swapped;
        let seq_offset = rec.offset;
        let meta = fasta_file.read_range(seq_offset, 8)?;
        let dna_size = read_u32_endian(&meta, 0, swapped).unwrap_or(0) as u64;
        let n_block_count = read_u32_endian(&meta, 4, swapped).unwrap_or(0) as usize;
        if start >= end || start >= dna_size {
            return Ok(String::new());
        }
        let clamped_end = end.min(dna_size);
        if n_block_count > 5_000_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unreasonable .2bit nBlockCount {n_block_count}"),
            ));
        }

        let n_blocks_bytes_len = n_block_count.saturating_mul(8).saturating_add(4);
        let n_and_mask_hdr = fasta_file.read_range(seq_offset + 8, n_blocks_bytes_len)?;
        let mask_block_count =
            read_u32_endian(&n_and_mask_hdr, n_block_count * 8, swapped).unwrap_or(0) as usize;
        let packed_dna_offset = seq_offset
            .saturating_add(16)
            .saturating_add((n_block_count as u64) * 8)
            .saturating_add((mask_block_count as u64) * 8);

        let first_byte_idx = start / 4;
        let last_byte_idx = (clamped_end - 1) / 4;
        let byte_len = (last_byte_idx - first_byte_idx + 1) as usize;
        let packed = fasta_file.read_range(packed_dna_offset + first_byte_idx, byte_len)?;

        let mut overlapping_n_blocks: Vec<(u64, u64)> = Vec::new();
        for i in 0..n_block_count {
            let n_start = read_u32_endian(&n_and_mask_hdr, i * 4, swapped).unwrap_or(0) as u64;
            let n_size = read_u32_endian(&n_and_mask_hdr, n_block_count * 4 + i * 4, swapped)
                .unwrap_or(0) as u64;
            let n_end = n_start.saturating_add(n_size);
            if n_end > start && n_start < clamped_end {
                overlapping_n_blocks.push((n_start, n_end));
            }
        }

        const TWOBIT_BASES: [u8; 4] = [b'T', b'C', b'A', b'G'];
        let expected_bases = (clamped_end - start) as usize;
        let mut out_bytes = Vec::with_capacity(expected_bases);
        for pos0 in start..clamped_end {
            let b_idx = ((pos0 / 4) - first_byte_idx) as usize;
            let shift = 6 - 2 * ((pos0 % 4) as u8);
            let code = ((packed.get(b_idx).copied().unwrap_or(0) >> shift) & 0x03) as usize;
            out_bytes.push(TWOBIT_BASES[code]);
        }
        for (n_start, n_end) in overlapping_n_blocks {
            let ov_start = n_start.max(start);
            let ov_end = n_end.min(clamped_end);
            for pos0 in ov_start..ov_end {
                out_bytes[(pos0 - start) as usize] = b'N';
            }
        }
        Ok(String::from_utf8(out_bytes).unwrap_or_default())
    }

    fn fetch_bgzf_sequence(
        &self,
        fasta_file: &mut CachedRandomAccessFile,
        gzi_entries: &[(u64, u64)],
        byte_start: u64,
        byte_len: usize,
        expected_bases: usize,
    ) -> io::Result<String> {
        // Binary search for the largest `.gzi` entry with `uncompressed_offset <= byte_start`.
        // Per the htslib `.gzi` spec, entry `(0, 0)` is implicit.
        let idx = gzi_entries.partition_point(|&(_, u)| u <= byte_start);
        let (mut block_offset, raw_skip) = if idx == 0 {
            (0u64, byte_start)
        } else {
            let (c, u) = gzi_entries[idx - 1];
            (c, byte_start - u)
        };
        let mut skip_in_block = usize::try_from(raw_skip).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("BGZF .gzi offset delta {raw_skip} exceeds addressable size"),
            )
        })?;

        let mut decompressor = Decompress::new(false);
        let mut seq = String::with_capacity(expected_bases);
        let mut remaining = byte_len;
        let file_size = fasta_file.file_size();

        while remaining > 0 && block_offset < file_size {
            let (block_data, next_block_offset) =
                read_bgzf_block_at(fasta_file, &mut decompressor, block_offset)?;
            if block_data.is_empty() {
                if next_block_offset > block_offset && next_block_offset < file_size {
                    block_offset = next_block_offset;
                    continue;
                }
                break;
            }
            if skip_in_block >= block_data.len() {
                skip_in_block -= block_data.len();
                block_offset = next_block_offset;
                continue;
            }
            let avail = block_data.len() - skip_in_block;
            let take = avail.min(remaining);
            for &b in &block_data[skip_in_block..skip_in_block + take] {
                if !b.is_ascii_whitespace() {
                    seq.push((b as char).to_ascii_uppercase());
                }
            }
            remaining -= take;
            skip_in_block = 0;
            block_offset = next_block_offset;
        }
        Ok(seq)
    }

    /// Fetches the uppercase DNA sequence in 0-based half-open coordinates `[start, end)`
    /// from an open `CachedRandomAccessFile` for the FASTA (plain or BGZF `.gz`/`.bgz`) or
    /// `.2bit` reference.
    pub fn fetch_sequence(
        &self,
        fasta_file: &mut CachedRandomAccessFile,
        contig: &str,
        start: u64,
        end: u64,
    ) -> io::Result<String> {
        let rec = self.find_contig(contig).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Contig '{contig}' not found in FASTA index"),
            )
        })?;
        if self.is_twobit {
            return self.fetch_twobit_sequence(fasta_file, rec, start, end);
        }
        if start >= end || start >= rec.length {
            return Ok(String::new());
        }
        let clamped_end = end.min(rec.length);
        let expected_bases = (clamped_end - start) as usize;
        let byte_start = rec.byte_offset_for_base(start);
        let byte_end_inclusive = rec.byte_offset_for_base(clamped_end - 1);
        let byte_len = (byte_end_inclusive - byte_start + 1) as usize;

        if let Some(ref gzi_entries) = self.gzi {
            return self.fetch_bgzf_sequence(
                fasta_file,
                gzi_entries,
                byte_start,
                byte_len,
                expected_bases,
            );
        }

        let raw_bytes = fasta_file.read_range(byte_start, byte_len)?;
        let mut seq = String::with_capacity(expected_bases);
        for &b in &raw_bytes {
            if !b.is_ascii_whitespace() {
                seq.push((b as char).to_ascii_uppercase());
            }
        }
        Ok(seq)
    }
}
