#!/usr/bin/env bash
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

# Builds the standalone Spindle Rust WebAssembly bundle into ./static/ and
# generates a single self-contained ./spindle_standalone.html file.
set -euo pipefail

# Remap workspace and home paths so local directory names are not embedded in
# the compiled .wasm panic locations.
RUSTFLAGS="--remap-path-prefix=$(pwd)=. --remap-path-prefix=${HOME}=~ ${RUSTFLAGS:-}" \
  cargo build --locked --target wasm32-unknown-unknown --release --lib
wasm-bindgen \
  --target no-modules \
  --no-typescript \
  --out-dir static \
  --out-name spindle_wasm_bin \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/spindle_lib.wasm"

python3 bundle_standalone_html.py \
  --wasm_dir static \
  --default_preset grch38_hg38 \
  --output_html spindle_standalone.html
cp -f spindle_standalone.html static/spindle_standalone.html
cp -f third_party/THIRD_PARTY_NOTICES.txt static/third_party_notices.txt

echo "Built standalone single-file HTML bundle: ./spindle_standalone.html"
echo "You can open ./spindle_standalone.html directly in your browser (file://) or serve ./static/ with any static file host."
