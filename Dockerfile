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
        curl \
        python3 \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add wasm32-unknown-unknown

WORKDIR /src
COPY . .

# wasm-bindgen-cli must match the wasm-bindgen crate version in Cargo.lock.
# The version is read from the lock file the same way the CI workflow does,
# so it cannot drift; upstream publishes prebuilt binaries for each release.
# The lock file has to be in the image before this runs, hence the COPY above.
#
# The extraction lives in a small script rather than inline: a multi-line
# python -c '...' inside a Dockerfile RUN breaks the instruction parser,
# since the embedded newlines are read as further Dockerfile instructions.
ARG WASM_BINDGEN_VERSION
RUN set -eux; \
    if [ -z "${WASM_BINDGEN_VERSION:-}" ]; then \
        WASM_BINDGEN_VERSION="$(python3 /src/tools/wasm_bindgen_version.py)"; \
    fi; \
    case "$(uname -m)" in \
      x86_64) \
        asset="wasm-bindgen-${WASM_BINDGEN_VERSION}-x86_64-unknown-linux-musl.tar.gz" ;; \
      aarch64) \
        asset="wasm-bindgen-${WASM_BINDGEN_VERSION}-aarch64-unknown-linux-gnu.tar.gz" ;; \
      *) echo "Unsupported architecture: $(uname -m)" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /tmp/wasm-bindgen.tar.gz \
      "https://github.com/rustwasm/wasm-bindgen/releases/download/${WASM_BINDGEN_VERSION}/${asset}"; \
    mkdir -p /tmp/wasm-bindgen; \
    tar -xzf /tmp/wasm-bindgen.tar.gz -C /tmp/wasm-bindgen --strip-components=1; \
    install -m 0755 /tmp/wasm-bindgen/wasm-bindgen /usr/local/bin/wasm-bindgen; \
    rm -rf /tmp/wasm-bindgen /tmp/wasm-bindgen.tar.gz

RUN ./build_wasm.sh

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
COPY --from=builder /src/static/ /usr/share/spindle/static/
COPY --from=builder /src/LICENSE /usr/share/spindle/LICENSE

COPY nginx.conf /etc/nginx/nginx.conf

RUN chown -R spindle:spindle /usr/share/spindle /data

USER spindle

EXPOSE 8080

WORKDIR /usr/share/spindle

CMD ["nginx", "-g", "daemon off;"]
