# Spindle Genome Browser

Spindle is a fast, standalone genome browser written in Rust (compiled to
WebAssembly) and HTML5 Canvas. It builds into a single self-contained HTML file
(`spindle_standalone.html`) that runs 100% client-side in your browser with no
backend server required.

> [!TIP]
> ### [Launch Spindle Genome Browser Online →](https://google.github.io/spindle/)
>
> Runs 100% client-side in your browser via WebAssembly: open local files or
> public cloud URLs immediately with no installation. Prefer offline use?
> Download `spindle_standalone.html` from
> [Releases](https://github.com/google/spindle/releases).

> [!NOTE]
> Spindle is experimental beta software under active development. You may run
> into bugs or breaking changes. We welcome feedback, bug reports, and pull
> requests; see [CONTRIBUTING.md](CONTRIBUTING.md) to get started.

[![Spindle Genome Browser showing chr20 cytoband ideogram, MANE gene exons, PacBio Revio 5mC phased reads and coverage, and Illumina mRNA-seq Sashimi splice junctions](docs/spindle_screenshot.png)](https://google.github.io/spindle/)

## Key Features

- **Zero-Upload Local File Browsing (`local://`)**: Pick or drag-and-drop local
  genomic files and their companion indices directly from your computer. A
  dedicated Web Worker reads only the required byte ranges via `FileReaderSync`
  without uploading anything.
- **Direct Cloud Range Requests (`https://`, `s3://`, `gs://`)**:
  Streams indices (`.bai`, `.csi`, `.crai`, `.tbi`, `.fai`) and data blocks over
  HTTP `Range` requests directly from public HTTPS, S3, and GCS URLs, with
  optional client-side Bearer token authentication for private `gs://` buckets.
- **Multi-Modal Genomics Visualization**:
  - **Alignments (`BAM`, `CRAM`)**: Haplotype (`HP`), strand, read orientation,
    and read group coloring; 5mC/5hmC and 6mA base modification (`MM`/`ML`)
    overlays; inline insertion expansion; split-read (`SA`) minimaps; and
    RNA-seq Sashimi splice-junction arcs (`N` CIGAR).
  - **Variants (`VCF`, `BCF`)**: Tabix/CSI-indexed variant tracks, INFO/FORMAT
    inspection, filtering, and benchmark stepping (`hap.py` / Aardvark).
  - **Annotations & Signal (`BED`, `BigBed`, `BEDPE`, `GTF`, `GFF3`,
    `BigWig`, `SEG`)**:
    Gene exon/intron structures, structural variant arcs, copy-number segments,
    and quantitative signal tracks.
  - **Multi-Locus Split-Screen & SV View**: Inspect up to four genomic loci side
    by side with linked panning/zooming and cross-pane breakend arcs.
- **Shareable & Exportable**: Stateless share URLs, YAML session configs,
  high-resolution PNG/vector SVG snapshots, and batch figure export.

## Supported File Formats

| Track Type | Extensions | Companion Index |
| --- | --- | --- |
| Alignments | `.bam`, `.cram` | `.bai` / `.csi`, `.crai` |
| Variants | `.vcf.gz`, `.bcf` | `.tbi` / `.csi` |
| Annotations | `.bed`, `.bed.gz`, `.bb`, `.bedpe`, `.gtf.gz`, `.gff3.gz`, `.seg`, `.psl` | `.tbi` / `.csi` (for bgzipped files) |
| Signal | `.bw`, `.bigWig`, `.bedGraph.gz` | Built-in (`.bw`) or `.tbi` / `.csi` |
| Reference | `.fa`, `.fasta`, `.2bit` | `.fai` (for FASTA) |
| Sessions | `.yaml`, `.yml` | None |

## Building from Source

### Prerequisites

- Rust 1.88+ with the WebAssembly target:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- `wasm-bindgen-cli` matching the `wasm-bindgen` version pinned in `Cargo.lock`:
  ```bash
  cargo install --locked wasm-bindgen-cli --version 0.2.130
  ```
- Python 3 (standard library only, used by `bundle_standalone_html.py`)
- Node.js 20+ (optional, for running the frontend test suite)

### Build the Standalone HTML Bundle

```bash
./build_wasm.sh
```

This produces:

1. **`spindle_standalone.html`**: A single self-contained HTML file with CSS,
   JS, third-party notices, and the gzip-compressed Rust WebAssembly worker
   embedded inline. Open it directly in any modern browser (`file://`) with no
   web server required.
2. **`static/`**: Multi-file static web bundle (`index.html`, `styles.css`,
   `app.js`, `wasm_worker.js`, `spindle_wasm_bin.js`,
   `spindle_wasm_bin_bg.wasm`) ready for static hosting (for example GitHub
   Pages, S3, or Cloud Storage).

### Private Google Cloud Storage Buckets (Optional)

Public `gs://`, `s3://`, and `https://` datasets and local files (`local://`)
work without any authentication. To browse private `gs://` buckets directly from
the standalone browser, click **GCS Auth** in the header bar and paste a
short-lived Bearer token (~1 hour lifetime) from:

```bash
gcloud auth print-access-token
```

The token is sent directly to `https://storage.googleapis.com` and kept in
browser `sessionStorage` for the current tab when running from a dedicated
origin (`file://`, `localhost`, or a custom domain). On shared multi-project
origins such as `google.github.io`, Bearer tokens are kept in page memory only
(cleared on page reload, never written to `sessionStorage`) and persistent
`FileSystemFileHandle` IndexedDB storage is disabled so tokens and local file
handles are never shared with sibling sites; download `spindle_standalone.html`
from [Releases](https://github.com/google/spindle/releases) if you want reload
persistence. Private buckets accessed from a browser also need a CORS policy
permitting `Range` and `Authorization` headers:

```json
[
  {
    "origin": ["*"],
    "method": ["GET", "HEAD", "OPTIONS"],
    "responseHeader": ["Content-Type", "Content-Length", "Content-Range", "Accept-Ranges", "Range", "Authorization"],
    "maxAgeSeconds": 3600
  }
]
```

## Running in a Container

A `Dockerfile` is included that builds the WebAssembly bundle and serves it
with nginx:

```bash
docker build -t spindle .
docker run --rm -p 8080:8080 spindle
```

Then open http://localhost:8080.

The container can also serve a directory of genomic data. Spindle's
WebAssembly worker reads tracks itself over HTTP with byte-range requests, so
a mounted directory can be browsed directly:

```bash
docker run --rm -p 8080:8080 -v "$(pwd)/mydata:/data:ro" spindle
```

and then point a track at `http://localhost:8080/data/sample.bam`.

## Running Tests

```bash
# Rust unit tests
cargo test --locked --lib

# Frontend DOM and rendering test suite
node tests/frontend_test.mjs

# Verify third-party notices match Cargo.lock
cargo fetch --locked
python3 tools/generate_third_party_notices.py --check
```

## Third-Party Notices

`third_party/THIRD_PARTY_NOTICES.txt` lists every Rust crate in the Spindle
browser build, with its license and the full text of the license files it ships.
The License dialog in the app shows this file, and the standalone HTML file
carries a copy.

Regenerate it whenever a dependency in `Cargo.lock` changes:

```bash
cargo fetch --locked
python3 tools/generate_third_party_notices.py
```

`python3 tools/generate_third_party_notices.py --check` exits non-zero when the
checked-in file is out of date or if a dependency uses an unreviewed license.

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines. Spindle is
licensed under the [Apache License, Version 2.0](LICENSE).

## Disclaimer

This is not an officially supported Google product. This project is not eligible
for the Google Open Source Software Vulnerability Rewards Program.
