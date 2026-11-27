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

//! Small HTTP helpers for the Spindle server: gzip response compression and content-hash
//! `ETag` revalidation. Kept free of any web-framework types so they can be unit-tested.

use flate2::{write::GzEncoder, Compression};
use std::io::{self, Write};

/// Responses smaller than this are sent as-is; gzip framing would not pay for itself.
pub const MIN_GZIP_BYTES: usize = 1024;

/// Returns `true` when an `Accept-Encoding` request header value allows a gzip response.
///
/// An explicit `gzip` (or `x-gzip`) entry wins over `*`; either is refused by `q=0`.
pub fn accepts_gzip(accept_encoding: &str) -> bool {
    let mut gzip: Option<bool> = None;
    let mut star: Option<bool> = None;
    for part in accept_encoding.split(',') {
        let mut fields = part.split(';');
        let coding = fields.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut allowed = true;
        for param in fields {
            let param = param.trim().to_ascii_lowercase();
            if let Some(q) = param.strip_prefix("q=") {
                allowed = q.trim().parse::<f32>().map(|v| v > 0.0).unwrap_or(true);
            }
        }
        match coding.as_str() {
            "gzip" | "x-gzip" => gzip = Some(allowed),
            "*" => star = Some(allowed),
            _ => {}
        }
    }
    gzip.or(star).unwrap_or(false)
}

/// Returns `true` for `Content-Type` values that are text-like and worth compressing.
pub fn is_compressible_content_type(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/wasm"
                | "application/yaml"
                | "application/x-yaml"
        )
}

/// Gzip-compresses `data` at `level` (0 to 9; 1 is fastest, 9 is smallest).
pub fn gzip_bytes(data: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let mut encoder =
        GzEncoder::new(Vec::with_capacity(data.len() / 4 + 64), Compression::new(level.min(9)));
    encoder.write_all(data)?;
    encoder.finish()
}

/// Returns a strong `ETag` value (quotes included) derived from the bytes of `data`.
///
/// The value is a 64-bit FNV-1a hash, so it is identical across processes and builds for
/// identical content.
pub fn content_etag(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:016x}-{:x}\"", data.len())
}

/// Returns `true` when an `If-None-Match` request header value matches `etag`.
///
/// Uses the weak comparison that `If-None-Match` calls for, so `W/"x"` matches `"x"`.
pub fn if_none_match_matches(if_none_match: &str, etag: &str) -> bool {
    let strip_weak = |s: &str| s.trim().trim_start_matches("W/").to_string();
    let want = strip_weak(etag);
    if want.is_empty() {
        return false;
    }
    if_none_match.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || strip_weak(candidate) == want
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use googletest::gtest;
    use std::io::Read;

    #[gtest]
    fn accepts_gzip_reads_codings_and_q_values() {
        assert!(accepts_gzip("gzip"));
        assert!(accepts_gzip("deflate, GZIP;q=0.5, br"));
        assert!(accepts_gzip("x-gzip"));
        assert!(accepts_gzip("*"));
        assert!(accepts_gzip("br;q=1.0, *;q=0.1"));
        assert!(!accepts_gzip(""));
        assert!(!accepts_gzip("br, deflate"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("gzip;q=0.0, *"));
        assert!(!accepts_gzip("identity, *;q=0"));
    }

    #[gtest]
    fn compressible_content_types_are_text_like() {
        assert!(is_compressible_content_type("application/json; charset=utf-8"));
        assert!(is_compressible_content_type("text/html"));
        assert!(is_compressible_content_type("Application/JavaScript"));
        assert!(is_compressible_content_type("image/svg+xml"));
        assert!(is_compressible_content_type("application/wasm"));
        assert!(!is_compressible_content_type("image/png"));
        assert!(!is_compressible_content_type("application/octet-stream"));
        assert!(!is_compressible_content_type(""));
    }

    #[gtest]
    fn gzip_bytes_round_trips_and_shrinks_repetitive_json() {
        let json = r#"{"pos":10000001,"depth":32},"#.repeat(4000).into_bytes();
        for level in [1, 6] {
            let packed = gzip_bytes(&json, level).unwrap();
            assert!(packed.len() * 10 < json.len(), "level {level}: {} bytes", packed.len());
            let mut unpacked = Vec::new();
            GzDecoder::new(packed.as_slice()).read_to_end(&mut unpacked).unwrap();
            assert_eq!(unpacked, json);
        }
    }

    #[gtest]
    fn content_etag_is_stable_and_content_dependent() {
        assert_eq!(content_etag(b""), "\"cbf29ce484222325-0\"");
        assert_eq!(content_etag(b"a"), "\"af63dc4c8601ec8c-1\"");
        assert_eq!(content_etag(b"spindle"), content_etag(b"spindle"));
        assert_ne!(content_etag(b"spindle"), content_etag(b"spindlf"));
    }

    #[gtest]
    fn if_none_match_uses_weak_comparison() {
        let etag = "\"abc-3\"";
        assert!(if_none_match_matches("\"abc-3\"", etag));
        assert!(if_none_match_matches("W/\"abc-3\"", etag));
        assert!(if_none_match_matches("\"zzz\", \"abc-3\"", etag));
        assert!(if_none_match_matches("*", etag));
        assert!(!if_none_match_matches("\"abc-4\"", etag));
        assert!(!if_none_match_matches("", etag));
        assert!(!if_none_match_matches("\"abc-3\"", ""));
    }
}
