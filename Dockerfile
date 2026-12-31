# Copyright 2026 Google LLC
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
# Builds Spindle and serves it with nginx.
#
#   docker build -t spindle .
#   docker run --rm -p 8080:8080 spindle
#   Then open http://localhost:8080
#
# To browse your own data, mount a directory of genomic files and point
# Spindle at them over HTTP:
#
#   docker run --rm -p 8080:8080 -v "$(pwd)/mydata:/data:ro" spindle
#   http://localhost:8080/data/sample.bam
#
# The WebAssembly bundle is architecture-independent, so it is built once on
# the build platform and reused for every target architecture.

# syntax=docker/dockerfile:1

FROM --platform=$BUILDPLATFORM rust:1.90-slim-trixie AS builder

# CARGO_HOME is placed under $HOME because build_wasm.sh remaps $HOME out of
# the compiled binary, while bundle_standalone_html.py rejects any bundle
# containing /usr/local/ (where the Rust toolchain image installs the crate
# registry by default). With the registry under $HOME the upstream build
# script needs no changes.
ENV CARGO_HOME=/root/.cargo
ENV RUSTUP_HOME=/usr/local/rustup

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        python3 \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add wasm32-unknown-unknown

WORKDIR /src
COPY . .

# wasm-bindgen-cli must match the wasm-bindgen crate version in Cargo.lock.
# The version is read from the lock file the same way the CI workflow does,
# so it cannot drift. Installing via cargo builds from source, so it works
# on any architecture without fetching prebuilt binaries. --root /usr/local
# puts the binary on PATH: CARGO_HOME was moved to /root/.cargo, so cargo's
# default install directory is not the /usr/local/cargo/bin the base image puts
# on PATH. The lock file has to be in the image before this runs, hence the
# COPY above.
ARG WASM_BINDGEN_VERSION
RUN set -eux; \
    if [ -z "${WASM_BINDGEN_VERSION:-}" ]; then \
        WASM_BINDGEN_VERSION="$(python3 /src/tools/wasm_bindgen_version.py)"; \
    fi; \
    cargo install --locked --root /usr/local wasm-bindgen-cli --version "${WASM_BINDGEN_VERSION}"

RUN ./build_wasm.sh --include_pwa_links

FROM debian:trixie-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        nginx \
    && rm -rf /var/lib/apt/lists/* && \
    rm -f /etc/nginx/sites-enabled/default && \
    useradd --create-home --shell /bin/bash spindle && \
    mkdir -p /usr/share/spindle /data

COPY --from=builder /src/spindle_standalone.html /usr/share/spindle/spindle_standalone.html
COPY --from=builder /src/static/manifest.webmanifest /usr/share/spindle/manifest.webmanifest
COPY --from=builder /src/static/sw.js /usr/share/spindle/sw.js
COPY --from=builder /src/static/favicon.svg /usr/share/spindle/favicon.svg
COPY --from=builder /src/static/icon-192.png /usr/share/spindle/icon-192.png
COPY --from=builder /src/static/icon-512.png /usr/share/spindle/icon-512.png
COPY --from=builder /src/static/ /usr/share/spindle/static/
COPY --from=builder /src/LICENSE /usr/share/spindle/LICENSE

COPY nginx.conf /etc/nginx/nginx.conf

RUN chmod -R a+rX,go-w /usr/share/spindle /data /etc/nginx/nginx.conf

USER spindle

EXPOSE 8080

WORKDIR /usr/share/spindle

CMD ["nginx", "-e", "stderr", "-g", "daemon off;"]
