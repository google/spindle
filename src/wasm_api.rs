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

//! WebAssembly (`wasm32`) bindings for the standalone Spindle genome browser Web Worker.

use crate::engine::{BedSearchQuery, ContigsQuery, RegionQuery, SpindleEngine};
use crate::gcs_io::to_https_gcs_json_api_url;
use crate::presets::{default_presets, load_tracks_yaml_from_uri, parse_tracks_yaml_str};
use crate::{enforce_region_response_budget, MAX_SAFE_REGION_RESPONSE_BYTES};
use wasm_bindgen::prelude::*;

/// Stateful WebAssembly genome browser engine running inside a browser Web Worker.
#[wasm_bindgen]
pub struct SpindleWasmEngine {
    engine: SpindleEngine,
}

impl Default for SpindleWasmEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl SpindleWasmEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self { engine: SpindleEngine::new() }
    }

    /// Clears all cached indices and file readers (e.g. when local files or auth tokens change).
    pub fn clear_cache(&self) {
        self.engine.clear_cache();
    }

    /// Returns the embedded dataset presets as a JSON string.
    pub fn get_presets_json(&self) -> Result<String, JsValue> {
        let presets = default_presets();
        serde_json::to_string(&presets).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Queries the contig list from `ContigsQuery` JSON and returns `ContigsResponse` JSON.
    pub fn query_contigs_json(&self, query_json: &str) -> Result<String, JsValue> {
        let q: ContigsQuery = serde_json::from_str(query_json)
            .map_err(|e| JsValue::from_str(&format!("Invalid ContigsQuery JSON: {e}")))?;
        let resp = self.engine.query_contigs(&q).map_err(|e| JsValue::from_str(&e))?;
        serde_json::to_string(&resp).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Queries a genomic region from `RegionQuery` JSON and returns `RegionResponse` JSON.
    pub fn query_region_json(&self, query_json: &str) -> Result<String, JsValue> {
        let q: RegionQuery = serde_json::from_str(query_json)
            .map_err(|e| JsValue::from_str(&format!("Invalid RegionQuery JSON: {e}")))?;
        let mut resp = self.engine.query_region_sync(&q);
        let bytes = enforce_region_response_budget(&mut resp, MAX_SAFE_REGION_RESPONSE_BYTES)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        String::from_utf8(bytes).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Searches in-memory BED / GFF3 / GTF tracks from `BedSearchQuery` JSON and returns
    /// `BedSearchResponse` JSON.
    pub fn query_bed_search_json(&self, query_json: &str) -> Result<String, JsValue> {
        let q: BedSearchQuery = serde_json::from_str(query_json)
            .map_err(|e| JsValue::from_str(&format!("Invalid BedSearchQuery JSON: {e}")))?;
        let resp = self.engine.query_bed_search(&q);
        serde_json::to_string(&resp).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Parses a YAML configuration string and returns `TracksYamlConfig` JSON.
    pub fn parse_tracks_yaml_text(&self, yaml_text: &str) -> Result<String, JsValue> {
        let cfg = parse_tracks_yaml_str(yaml_text).map_err(|e| JsValue::from_str(&e))?;
        serde_json::to_string(&cfg).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Loads and parses a YAML configuration from a `gs://`, `s3://`, `local://`, or `https://`
    /// URI and returns `TracksYamlConfig` JSON.
    pub fn load_tracks_yaml_uri(&self, uri: &str) -> Result<String, JsValue> {
        let cfg = load_tracks_yaml_from_uri(uri).map_err(|e| JsValue::from_str(&e))?;
        serde_json::to_string(&cfg).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Converts a `gs://bucket/object` URI into a CORS-enabled GCS JSON API media URL.
    pub fn to_gcs_json_api_url(uri: &str) -> Option<String> {
        to_https_gcs_json_api_url(uri)
    }
}
