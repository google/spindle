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

//! Cross-platform random-access reader with page caching for Google Cloud Storage (`gs://`),
//! AWS S3 (`s3://`), HTTPS URLs, browser-local files (`local://`), and local filesystem paths.

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Mutex, OnceLock};

#[cfg(not(target_arch = "wasm32"))]
use std::io::Write;
#[cfg(not(target_arch = "wasm32"))]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::process::{Command, Stdio};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_namespace = ["globalThis", "__spindle_js_io"])]
extern "C" {
    #[wasm_bindgen(catch)]
    fn js_get_file_size(uri: &str) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn js_read_entire_file(uri: &str) -> Result<Vec<u8>, JsValue>;

    #[wasm_bindgen(catch)]
    fn js_pread_range(uri: &str, offset: f64, len: usize) -> Result<Vec<u8>, JsValue>;

    /// Returns the current timestamp in milliseconds (`Date.now()`) from the JS host.
    pub fn js_now_ms() -> f64;
}

#[cfg(target_arch = "wasm32")]
fn js_err_to_io(err: JsValue, context: &str) -> io::Error {
    let msg = err.as_string().unwrap_or_else(|| format!("{err:?}"));
    io::Error::new(io::ErrorKind::Other, format!("{context}: {msg}"))
}

const DEFAULT_PAGE_SIZE: u64 = 64 * 1024; // 64 KiB page cache for local / low-latency PReads
const HTTP_GCS_PAGE_SIZE: u64 = 256 * 1024; // 256 KiB page cache for HTTPS Range requests
const MAX_CACHED_PAGES: usize = 256; // Cap per-file RAM cache at 16-64 MiB
/// Most bytes fetched by one request when several neighboring cache pages are missing.
const MAX_COALESCED_FETCH_BYTES: u64 = 8 * 1024 * 1024;

static RUNTIME_GCS_ACCESS_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LocalFileAccessPolicy {
    /// Allow any local filesystem path (default for library / CLI / unit tests).
    #[default]
    AllowAll,
    /// Restrict local filesystem reads to canonicalized paths under the given root directory.
    AllowDir(PathBuf),
    /// Disallow all local filesystem reads (only remote `gs://`, `s3://`, `https://` URIs allowed).
    DenyAll,
}

#[cfg(not(target_arch = "wasm32"))]
static LOCAL_FILE_ACCESS_POLICY: OnceLock<Mutex<LocalFileAccessPolicy>> = OnceLock::new();

/// Sets the process-wide local filesystem access policy for `read_entire_file`, `get_file_size`,
/// and `CachedRandomAccessFile::open_with_page_size`.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_local_file_access_policy(policy: LocalFileAccessPolicy) {
    let lock = LOCAL_FILE_ACCESS_POLICY.get_or_init(|| Mutex::new(LocalFileAccessPolicy::AllowAll));
    if let Ok(mut guard) = lock.lock() {
        *guard = policy;
    }
}

/// Validates a local filesystem path against the active `LocalFileAccessPolicy`.
#[cfg(not(target_arch = "wasm32"))]
pub fn validate_local_file_path(path: &str) -> io::Result<PathBuf> {
    let policy = LOCAL_FILE_ACCESS_POLICY
        .get_or_init(|| Mutex::new(LocalFileAccessPolicy::AllowAll))
        .lock()
        .map(|g| g.clone())
        .unwrap_or(LocalFileAccessPolicy::DenyAll);
    validate_local_file_path_with_policy(path, &policy)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn validate_local_file_path_with_policy(
    path: &str,
    policy: &LocalFileAccessPolicy,
) -> io::Result<PathBuf> {
    match policy {
        LocalFileAccessPolicy::AllowAll => Ok(PathBuf::from(path)),
        LocalFileAccessPolicy::DenyAll => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Local filesystem reads are disabled in server mode",
        )),
        LocalFileAccessPolicy::AllowDir(root) => {
            let canon_root = std::fs::canonicalize(root).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Invalid --allow-local-dir root: {e}"),
                )
            })?;
            let canon_target = std::fs::canonicalize(path).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Local file path is outside the allowed directory or does not exist",
                )
            })?;
            if canon_target.starts_with(&canon_root) {
                Ok(canon_target)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Local file path is outside the allowed directory",
                ))
            }
        }
    }
}


thread_local! {
    static SCOPED_GCS_ACCESS_TOKEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn sanitize_bearer_token(token: Option<String>) -> Option<String> {
    token.and_then(|t| {
        let trimmed = t.trim().strip_prefix("Bearer ").unwrap_or(t.trim()).trim();
        if trimmed.is_empty() || trimmed.contains(['\r', '\n', '\0']) {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// RAII guard that binds an OAuth2 Bearer access token to the current thread for the duration of
/// a request or `spawn_blocking` worker call and restores the prior thread-local value on drop.
pub struct ScopedGcsTokenGuard {
    prev: Option<String>,
}

impl Drop for ScopedGcsTokenGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        SCOPED_GCS_ACCESS_TOKEN.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Scopes an optional GCS OAuth2 Bearer access token to the current thread until the returned
/// `ScopedGcsTokenGuard` is dropped, preventing cross-request token leaks on multi-user servers.
pub fn enter_scoped_gcs_access_token(token: Option<String>) -> ScopedGcsTokenGuard {
    let clean = sanitize_bearer_token(token);
    let prev = SCOPED_GCS_ACCESS_TOKEN.with(|slot| slot.replace(clean));
    ScopedGcsTokenGuard { prev }
}

/// Returns the thread-scoped GCS OAuth2 access token bound via `enter_scoped_gcs_access_token`, if
/// any.
pub fn get_scoped_gcs_access_token() -> Option<String> {
    SCOPED_GCS_ACCESS_TOKEN.with(|slot| slot.borrow().clone())
}

/// Sets or clears a runtime OAuth2 Bearer access token for GCS (`gs://`) requests
/// (used by single-user standalone WASM workers).
pub fn set_runtime_gcs_access_token(token: Option<String>) {
    let mutex = RUNTIME_GCS_ACCESS_TOKEN.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = mutex.lock() {
        *guard = sanitize_bearer_token(token);
    }
}

/// Returns the currently configured runtime GCS OAuth2 access token, preferring any thread-scoped
/// request token over the process-level standalone fallback.
pub fn get_runtime_gcs_access_token() -> Option<String> {
    if let Some(scoped) = get_scoped_gcs_access_token() {
        return Some(scoped);
    }
    let mutex = RUNTIME_GCS_ACCESS_TOKEN.get_or_init(|| Mutex::new(None));
    mutex.lock().ok().and_then(|g| g.clone())
}

#[cfg(not(target_arch = "wasm32"))]
struct CachedAccessToken {
    token: String,
    expires_at: Instant,
}

#[cfg(not(target_arch = "wasm32"))]
static METADATA_TOKEN_CACHE: OnceLock<Mutex<Option<CachedAccessToken>>> = OnceLock::new();

#[cfg(not(target_arch = "wasm32"))]
#[derive(Deserialize)]
struct MetadataTokenResponse {
    access_token: String,
    #[serde(default = "default_token_ttl")]
    expires_in: u64,
}

#[cfg(not(target_arch = "wasm32"))]
fn default_token_ttl() -> u64 {
    3000
}

/// Returns true when `gs://` paths should be read over HTTPS range requests.
pub fn use_http_gcs_backend_by_default() -> bool {
    #[allow(unreachable_code)]
    true
}

/// Returns true if `uri` refers to a browser-selected local file (`local://filename`).
pub fn is_local_browser_uri(uri: &str) -> bool {
    uri.trim().starts_with("local://")
}

/// Percent-encodes a GCS object path for the GCS JSON API (`/storage/v1/b/<bucket>/o/<encoded>`).
pub fn url_encode_gcs_object(object: &str) -> String {
    let mut encoded = String::with_capacity(object.len() * 2);
    for b in object.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{:02X}", b));
        }
    }
    encoded
}

fn split_gcs_bucket_and_object(uri: &str) -> Option<(&str, &str)> {
    let trimmed = uri.trim();
    let rest = trimmed
        .strip_prefix("gs://")
        .or_else(|| trimmed.strip_prefix("https://storage.googleapis.com/"))
        .or_else(|| trimmed.strip_prefix("https://storage.cloud.google.com/"))
        ?;
    if rest.starts_with("storage/v1/b/") {
        return None;
    }
    let (bucket, object) = rest.split_once('/')?;
    if bucket.is_empty() || object.is_empty() {
        return None;
    }
    Some((bucket, object))
}

/// Converts a `gs://bucket/object` path into an HTTPS GCS URL
/// (`https://storage.googleapis.com/bucket/object`) if it refers to a GCS object.
pub fn to_https_gcs_url(uri: &str) -> Option<String> {
    let (bucket, object) = split_gcs_bucket_and_object(uri)?;
    Some(format!("https://storage.googleapis.com/{bucket}/{object}"))
}

/// Converts a `gs://bucket/object` path into a CORS-enabled GCS JSON API media URL
/// (`https://storage.googleapis.com/storage/v1/b/<bucket>/o/<encoded_object>?alt=media`),
/// which supports wildcard CORS (`Access-Control-Allow-Origin: *`), `Range` headers, and
/// `Authorization: Bearer <token>` headers directly from a web browser without custom bucket CORS.
pub fn to_https_gcs_json_api_url(uri: &str) -> Option<String> {
    let (bucket, object) = split_gcs_bucket_and_object(uri)?;
    let encoded_obj = url_encode_gcs_object(object);
    Some(format!("https://storage.googleapis.com/storage/v1/b/{bucket}/o/{encoded_obj}?alt=media"))
}

/// Converts an `s3://bucket/object` URI or AWS S3 HTTPS URL into an HTTPS S3 URL suitable for
/// HTTP HEAD / GET / Range GET requests without GCP OAuth headers.
pub fn to_https_s3_url(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("s3://").or_else(|| trimmed.strip_prefix("S3://")) {
        let (bucket, object) = rest.split_once('/')?;
        if bucket.is_empty() || object.is_empty() {
            return None;
        }
        if bucket.contains('.') {
            return Some(format!("https://s3.amazonaws.com/{bucket}/{object}"));
        }
        return Some(format!("https://{bucket}.s3.amazonaws.com/{object}"));
    }
    if let Some(after_scheme) =
        trimmed.strip_prefix("https://").or_else(|| trimmed.strip_prefix("http://"))
    {
        let (host, path) = after_scheme.split_once('/')?;
        if path.is_empty() {
            return None;
        }
        let host_lower = host.to_ascii_lowercase();
        if host_lower == "s3.amazonaws.com"
            || host_lower.ends_with(".s3.amazonaws.com")
            || (host_lower.starts_with("s3.") && host_lower.ends_with(".amazonaws.com"))
            || (host_lower.starts_with("s3-") && host_lower.ends_with(".amazonaws.com"))
            || (host_lower.contains(".s3.") && host_lower.ends_with(".amazonaws.com"))
            || (host_lower.contains(".s3-") && host_lower.ends_with(".amazonaws.com"))
        {
            return Some(format!("https://{host}/{path}"));
        }
    }
    None
}

/// Resolves a remote URI into `(https_url, use_gcs_oauth)` where `use_gcs_oauth` is `true` only
/// for Google Cloud Storage (`gs://`, `storage.googleapis.com`) and `false` for
/// AWS S3 (`s3://`, `*.s3.amazonaws.com`) or generic `https://` URLs.
pub fn to_https_remote_url(uri: &str) -> Option<(String, bool)> {
    if let Some(gcs_url) = to_https_gcs_url(uri) {
        return Some((gcs_url, true));
    }
    if let Some(s3_url) = to_https_s3_url(uri) {
        return Some((s3_url, false));
    }
    let trimmed = uri.trim();
    if trimmed.starts_with("https://") {
        let is_gcs_json = trimmed.starts_with("https://storage.googleapis.com/storage/v1/b/");
        return Some((trimmed.to_string(), is_gcs_json));
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_this_network = octets[0] == 0;
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || is_cgnat
        || is_this_network
}

#[cfg(not(target_arch = "wasm32"))]
fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_unicast_link_local = (seg0 & 0xffc0) == 0xfe80;
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_unicast_link_local
}

#[cfg(not(target_arch = "wasm32"))]
fn is_disallowed_remote_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

/// Validates a remote HTTPS URL before issuing an outbound HTTP request, rejecting non-HTTPS
/// schemes, credential-bearing authorities, internal hostnames, and private/loopback/link-local
/// IP addresses (SSRF protection).
#[cfg(not(target_arch = "wasm32"))]
pub fn validate_remote_https_url(url: &str) -> io::Result<()> {
    let trimmed = url.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Remote URL contains invalid whitespace or control characters",
        ));
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Only https:// remote URLs are permitted",
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid remote URL authority"));
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6_host, tail)) = after_bracket.split_once(']') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Malformed IPv6 host in remote URL",
            ));
        };
        let port = if tail.is_empty() {
            443u16
        } else if let Some(port_str) = tail.strip_prefix(':') {
            port_str.parse::<u16>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid port in remote URL")
            })?
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Malformed host/port in remote URL",
            ));
        };
        (ipv6_host, port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let port = port_str.parse::<u16>().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "Invalid port in remote URL")
        })?;
        (h, port)
    } else {
        (authority, 443u16)
    };

    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lower.is_empty()
        || host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
        || host_lower == "metadata.goog"
        || host_lower.ends_with(".metadata.goog")
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Blocked internal or local remote host: {host}"),
        ));
    }

    if let Ok(ip) = host_lower.parse::<IpAddr>() {
        if is_disallowed_remote_ip(ip) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Blocked non-public remote IP address: {ip}"),
            ));
        }
        return Ok(());
    }

    let addrs = (host_lower.as_str(), port).to_socket_addrs().map_err(|e| {
        io::Error::new(io::ErrorKind::Other, format!("Failed to resolve remote host {host}: {e}"))
    })?;
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if is_disallowed_remote_ip(addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Remote host {host} resolved to a non-public IP address"),
            ));
        }
    }
    if !saw_any {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("Remote host {host} did not resolve to any IP address"),
        ));
    }
    Ok(())
}

/// Returns `true` when `uri` is an `s3://` or non-GCS `http(s)://` URI that should be read
/// directly via HTTP Range requests even when running outside Cloud Run.
pub fn is_direct_http_uri(uri: &str) -> bool {
    matches!(to_https_remote_url(uri), Some((_, false)))
}

/// Retrieves an OAuth2 access token from the runtime override, `SPINDLE_GCS_ACCESS_TOKEN`,
/// `CLOUDSDK_AUTH_ACCESS_TOKEN`, or the GCP Cloud Run / GCE Metadata Server.
#[cfg(not(target_arch = "wasm32"))]
fn get_gcs_access_token() -> Option<String> {
    if let Some(runtime_token) = get_runtime_gcs_access_token() {
        return Some(runtime_token);
    }

    for env_key in ["SPINDLE_GCS_ACCESS_TOKEN", "CLOUDSDK_AUTH_ACCESS_TOKEN"] {
        if let Ok(val) = std::env::var(env_key) {
            let t = val.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }

    let cache_mutex = METADATA_TOKEN_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache_mutex.lock() {
        if let Some(cached) = guard.as_ref() {
            if Instant::now() < cached.expires_at {
                return Some(cached.token.clone());
            }
        }
    }

    let output = Command::new("curl")
        .args([
            "-sS",
            "-f",
            "--connect-timeout",
            "2",
            "--max-time",
            "4",
            "-H",
            "Metadata-Flavor: Google",
            "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let parsed: MetadataTokenResponse = serde_json::from_slice(&output.stdout).ok()?;
    let ttl_secs = parsed.expires_in.saturating_sub(60).max(30);
    let token = parsed.access_token;
    if let Ok(mut guard) = cache_mutex.lock() {
        *guard = Some(CachedAccessToken {
            token: token.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl_secs),
        });
    }
    Some(token)
}

#[cfg(not(target_arch = "wasm32"))]
static HTTP_REMOTE_SIZE_CACHE: OnceLock<Mutex<HashMap<String, (u64, Instant)>>> = OnceLock::new();

#[cfg(not(target_arch = "wasm32"))]
static MISSING_INDEX_PROBE_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

#[cfg(not(target_arch = "wasm32"))]
const HTTP_REMOTE_SIZE_TTL: Duration = Duration::from_secs(600);
#[cfg(not(target_arch = "wasm32"))]
const MISSING_INDEX_PROBE_TTL: Duration = Duration::from_secs(90);

#[cfg(not(target_arch = "wasm32"))]
fn is_companion_index_url(https_url: &str) -> bool {
    let base = https_url.split('?').next().unwrap_or(https_url).to_ascii_lowercase();
    base.ends_with(".tbi")
        || base.ends_with(".csi")
        || base.ends_with(".bai")
        || base.ends_with(".crai")
        || base.ends_with(".fai")
        || base.ends_with(".gzi")
}

#[cfg(not(target_arch = "wasm32"))]
fn format_curl_bearer_config_line(token: &str) -> String {
    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");
    format!("header = \"Authorization: Bearer {escaped}\"\n")
}

#[cfg(not(target_arch = "wasm32"))]
fn run_curl_with_optional_bearer(
    args: &[&str],
    https_url: &str,
    use_gcs_oauth: bool,
) -> io::Result<std::process::Output> {
    validate_remote_https_url(https_url)?;
    let mut cmd = Command::new("curl");
    cmd.args(["--proto", "=https", "--proto-redir", "=https"]);
    cmd.args(args);
    let bearer_token = if use_gcs_oauth { get_gcs_access_token() } else { None };
    if bearer_token.is_some() {
        cmd.args(["--config", "-"]);
        cmd.stdin(Stdio::piped());
    }
    cmd.arg(https_url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(token) = bearer_token {
        if let Some(mut stdin) = child.stdin.take() {
            let cfg_line = format_curl_bearer_config_line(&token);
            let _ = stdin.write_all(cfg_line.as_bytes());
        }
    }
    child.wait_with_output()
}

#[cfg(not(target_arch = "wasm32"))]
const CURL_TRANSIENT_MAX_ATTEMPTS: usize = 3;

#[cfg(not(target_arch = "wasm32"))]
const CURL_TRANSIENT_BACKOFF_MS: [u64; 2] = [200, 500];

#[cfg(not(target_arch = "wasm32"))]
fn extract_curl_http_status_code(stderr: &str) -> Option<u16> {
    let parse_status = |s: &str| -> Option<u16> {
        let s = s.trim_start();
        let bytes = s.as_bytes();
        if bytes.len() < 3
            || !bytes[..3].iter().all(u8::is_ascii_digit)
            || bytes.get(3).is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        let code = s[..3].parse::<u16>().ok()?;
        (100..=599).contains(&code).then_some(code)
    };

    for marker in ["error: ", "HTTP code "] {
        let mut rest = stderr;
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            if let Some(code) = parse_status(after) {
                return Some(code);
            }
            rest = after;
        }
    }

    let mut rest = stderr;
    while let Some(pos) = rest.find("HTTP/") {
        let after_proto = &rest[pos + "HTTP/".len()..];
        let ver_len = after_proto.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
        if ver_len > 0 {
            if let Some(after_space) = after_proto[ver_len..].strip_prefix(' ') {
                if let Some(code) = parse_status(after_space) {
                    return Some(code);
                }
            }
        }
        rest = after_proto;
    }

    None
}

#[cfg(not(target_arch = "wasm32"))]
fn is_transient_curl_failure(exit_code: Option<i32>, stderr: &str) -> bool {
    if let Some(code) = extract_curl_http_status_code(stderr) {
        return matches!(code, 408 | 429 | 500 | 502 | 503 | 504);
    }
    matches!(exit_code, Some(6 | 7 | 18 | 28 | 35 | 52 | 55 | 56 | 92))
}

#[cfg(not(target_arch = "wasm32"))]
fn run_curl_with_transient_retry(
    args: &[&str],
    https_url: &str,
    use_gcs_oauth: bool,
) -> io::Result<std::process::Output> {
    let mut attempt = 0usize;
    loop {
        let output = run_curl_with_optional_bearer(args, https_url, use_gcs_oauth)?;
        if output.status.success() || attempt + 1 >= CURL_TRANSIENT_MAX_ATTEMPTS {
            return Ok(output);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !is_transient_curl_failure(output.status.code(), &stderr) {
            return Ok(output);
        }
        let delay_ms = CURL_TRANSIENT_BACKOFF_MS
            .get(attempt)
            .copied()
            .unwrap_or(*CURL_TRANSIENT_BACKOFF_MS.last().unwrap_or(&500));
        std::thread::sleep(Duration::from_millis(delay_ms));
        attempt += 1;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn http_remote_get_file_size_via_range_probe(
    https_url: &str,
    use_gcs_oauth: bool,
) -> io::Result<u64> {
    let output = run_curl_with_transient_retry(
        &[
            "-sS",
            "-f",
            "-D",
            "-",
            "-o",
            "/dev/null",
            "-r",
            "0-0",
            "-L",
            "--connect-timeout",
            "5",
            "--max-time",
            "20",
            "-H",
            "Cache-Control: no-transform",
        ],
        https_url,
        use_gcs_oauth,
    )
    .map_err(|e| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("Failed to invoke curl for range size probe {https_url}: {e}"),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("HTTP size probe failed for {https_url}: {stderr}"),
        ));
    }
    let headers = String::from_utf8_lossy(&output.stdout);
    let mut found_len: Option<u64> = None;
    for line in headers.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-range:") {
            if let Some((_, total_str)) = rest.trim().rsplit_once('/') {
                if let Ok(v) = total_str.trim().parse::<u64>() {
                    found_len = Some(v);
                }
            }
        }
    }
    found_len.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("Missing Content-Range total size header for {https_url}"),
        )
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn http_remote_get_file_size(https_url: &str, use_gcs_oauth: bool) -> io::Result<u64> {
    let has_scoped_token = use_gcs_oauth && get_runtime_gcs_access_token().is_some();
    if !has_scoped_token {
        let cache = HTTP_REMOTE_SIZE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(&(sz, ts)) = guard.get(https_url) {
                if ts.elapsed() < HTTP_REMOTE_SIZE_TTL {
                    return Ok(sz);
                }
            }
        }
    }
    let output = run_curl_with_transient_retry(
        &[
            "-sS",
            "-f",
            "-I",
            "-L",
            "--connect-timeout",
            "5",
            "--max-time",
            "20",
            "-H",
            "Cache-Control: no-transform",
        ],
        https_url,
        use_gcs_oauth,
    )
    .map_err(|e| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("Failed to invoke curl for HEAD {https_url}: {e}"),
        )
    })?;
    let resolved_size = if output.status.success() {
        let headers = String::from_utf8_lossy(&output.stdout);
        let mut found_len: Option<u64> = None;
        for line in headers.lines() {
            let lower = line.trim().to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("content-length:") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    found_len = Some(v);
                }
            }
        }
        if let Some(len) = found_len {
            Ok(len)
        } else {
            http_remote_get_file_size_via_range_probe(https_url, use_gcs_oauth)
        }
    } else {
        // Fallback to a 1-byte GET Range probe (`Range: bytes=0-0`) for servers that redirect to
        // GET-signed S3 presigned URLs (such as ENCODE `@@download` links, which reject HEAD with
        // 403).
        http_remote_get_file_size_via_range_probe(https_url, use_gcs_oauth)
    }?;
    if !has_scoped_token {
        let cache = HTTP_REMOTE_SIZE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 1024 {
                guard.retain(|_, (_, ts)| ts.elapsed() < HTTP_REMOTE_SIZE_TTL);
                if guard.len() >= 1024 {
                    guard.clear();
                }
            }
            guard.insert(https_url.to_string(), (resolved_size, Instant::now()));
        }
    }
    Ok(resolved_size)
}

#[cfg(not(target_arch = "wasm32"))]
fn http_remote_read_entire_file(
    https_url: &str,
    use_gcs_oauth: bool,
) -> io::Result<(Vec<u8>, IoStats)> {
    let has_scoped_token = use_gcs_oauth && get_runtime_gcs_access_token().is_some();
    let is_index_probe = !has_scoped_token && is_companion_index_url(https_url);
    if is_index_probe {
        let miss_cache = MISSING_INDEX_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = miss_cache.lock() {
            if let Some(&ts) = guard.get(https_url) {
                if ts.elapsed() < MISSING_INDEX_PROBE_TTL {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("Cached missing companion index for {https_url}"),
                    ));
                }
            }
        }
    }
    let output = run_curl_with_transient_retry(
        &[
            "-sS",
            "-f",
            "-L",
            "--connect-timeout",
            "5",
            "--max-time",
            "60",
            "-H",
            "Cache-Control: no-transform",
        ],
        https_url,
        use_gcs_oauth,
    )
    .map_err(|e| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("Failed to invoke curl for GET {https_url}: {e}"),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_index_probe
            && (stderr.contains("404") || stderr.contains("The requested URL returned error: 404"))
        {
            let miss_cache = MISSING_INDEX_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(mut guard) = miss_cache.lock() {
                if guard.len() >= 1024 {
                    guard.retain(|_, ts| ts.elapsed() < MISSING_INDEX_PROBE_TTL);
                    if guard.len() >= 1024 {
                        guard.clear();
                    }
                }
                guard.insert(https_url.to_string(), Instant::now());
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("HTTP GET failed for {https_url}: {stderr}"),
        ));
    }
    let bytes = output.stdout;
    let stats = IoStats { rpc_calls: 1, bytes_fetched: bytes.len() as u64, cache_hits: 0 };
    Ok((bytes, stats))
}

#[cfg(not(target_arch = "wasm32"))]
fn http_remote_pread_range(
    https_url: &str,
    offset: u64,
    len: usize,
    use_gcs_oauth: bool,
) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let end_inclusive = offset + (len as u64) - 1;
    let range_arg = format!("{offset}-{end_inclusive}");
    let output = run_curl_with_transient_retry(
        &[
            "-sS",
            "-f",
            "-L",
            "--connect-timeout",
            "5",
            "--max-time",
            "30",
            "-H",
            "Cache-Control: no-transform",
            "-r",
            &range_arg,
        ],
        https_url,
        use_gcs_oauth,
    )
    .map_err(|e| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("Failed to invoke curl for Range GET {https_url}: {e}"),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("HTTP Range GET ({offset}-{end_inclusive}) failed for {https_url}: {stderr}"),
        ));
    }
    Ok(output.stdout)
}

/// Telemetry counters for random-access I/O operations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IoStats {
    pub rpc_calls: usize,
    pub bytes_fetched: u64,
    pub cache_hits: usize,
}

impl IoStats {
    pub fn merge(&mut self, other: &IoStats) {
        self.rpc_calls += other.rpc_calls;
        self.bytes_fetched += other.bytes_fetched;
        self.cache_hits += other.cache_hits;
    }
}

/// Normalizes a URI for the active backend.
pub fn normalize_gcs_path(uri: &str) -> String {
    let trimmed = uri.trim();
    if is_local_browser_uri(trimmed) {
        return trimmed.to_string();
    }
    #[allow(unreachable_code)]
    trimmed.to_string()
}

/// Converts a normalized backend path back to a user-facing URI (`gs://...`, `s3://...`,
/// `local://...`) for UI display.
pub fn to_display_uri(path: &str) -> String {
    let trimmed = path.trim();
    #[allow(unreachable_code)]
    trimmed.to_string()
}

/// Sanitizes internal path prefixes in warning messages before returning them to the UI.
pub fn sanitize_warning_message(msg: String) -> String {
    #[allow(unreachable_code)]
    msg
}

/// Reads an entire file (such as `.fai` or `.tbi`) in one call.
pub fn read_entire_file(uri: &str) -> io::Result<(Vec<u8>, IoStats)> {
    let resolved = normalize_gcs_path(uri);
    #[cfg(target_arch = "wasm32")]
    {
        let bytes = js_read_entire_file(&resolved)
            .map_err(|e| js_err_to_io(e, &format!("Failed to read {resolved}")))?;
        let stats = IoStats { rpc_calls: 1, bytes_fetched: bytes.len() as u64, cache_hits: 0 };
        return Ok((bytes, stats));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if use_http_gcs_backend_by_default() || is_direct_http_uri(&resolved) {
            if let Some((https_url, use_gcs_oauth)) = to_https_remote_url(&resolved) {
                return http_remote_read_entire_file(&https_url, use_gcs_oauth);
            }
            let local_path = validate_local_file_path(&resolved)?;
            let bytes = std::fs::read(&local_path)?;
            let stats = IoStats { rpc_calls: 1, bytes_fetched: bytes.len() as u64, cache_hits: 0 };
            return Ok((bytes, stats));
        }
        if Path::new(&resolved).exists() {
            let local_path = validate_local_file_path(&resolved)?;
            let bytes = std::fs::read(&local_path)?;
            let stats = IoStats { rpc_calls: 1, bytes_fetched: bytes.len() as u64, cache_hits: 0 };
            return Ok((bytes, stats));
        }
        #[allow(unreachable_code)]
        {
            let local_path = validate_local_file_path(&resolved)?;
            let bytes = std::fs::read(&local_path)?;
            let stats = IoStats { rpc_calls: 1, bytes_fetched: bytes.len() as u64, cache_hits: 0 };
            Ok((bytes, stats))
        }
    }
}

/// Returns the byte size of `uri` (`gs://...`, `s3://...`, `local://...`, or local path).
pub fn get_file_size(uri: &str) -> io::Result<u64> {
    let resolved = normalize_gcs_path(uri);
    #[cfg(target_arch = "wasm32")]
    {
        let sz = js_get_file_size(&resolved)
            .map_err(|e| js_err_to_io(e, &format!("Failed to stat size of {resolved}")))?;
        return Ok(sz.max(0.0) as u64);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if use_http_gcs_backend_by_default() || is_direct_http_uri(&resolved) {
            if let Some((https_url, use_gcs_oauth)) = to_https_remote_url(&resolved) {
                return http_remote_get_file_size(&https_url, use_gcs_oauth);
            }
            let local_path = validate_local_file_path(&resolved)?;
            let meta = std::fs::metadata(&local_path)?;
            return Ok(meta.len());
        }
        if Path::new(&resolved).exists() {
            let local_path = validate_local_file_path(&resolved)?;
            let meta = std::fs::metadata(&local_path)?;
            return Ok(meta.len());
        }
        #[allow(unreachable_code)]
        {
            let local_path = validate_local_file_path(&resolved)?;
            let meta = std::fs::metadata(&local_path)?;
            Ok(meta.len())
        }
    }
}

enum RandomAccessBackend {
    #[cfg(not(target_arch = "wasm32"))]
    LocalStdFile(std::fs::File),
    #[cfg(not(target_arch = "wasm32"))]
    HttpGcs { https_url: String, use_gcs_oauth: bool },
    #[cfg(target_arch = "wasm32")]
    WasmJs { uri: String },
}

/// Seekable, page-cached random-access file backed by HTTPS Range requests, local files,
/// or WebAssembly Worker JS I/O (`FileReaderSync` / `XMLHttpRequest`).
pub struct CachedRandomAccessFile {
    backend: RandomAccessBackend,
    resolved_path: String,
    file_size: u64,
    pos: u64,
    page_size: u64,
    pages: HashMap<u64, (Vec<u8>, u64)>,
    access_clock: u64,
    stats: IoStats,
}

impl CachedRandomAccessFile {
    /// Opens a file at `uri` (`gs://...`, `s3://...`, `local://...`, or local path) for reading.
    pub fn open(uri: &str) -> io::Result<Self> {
        let default_ps = if is_local_browser_uri(uri) {
            DEFAULT_PAGE_SIZE
        } else if use_http_gcs_backend_by_default() || is_direct_http_uri(uri) {
            HTTP_GCS_PAGE_SIZE
        } else {
            DEFAULT_PAGE_SIZE
        };
        Self::open_with_page_size(uri, default_ps)
    }

    /// Opens a file with a custom page cache size in bytes.
    pub fn open_with_page_size(uri: &str, page_size: u64) -> io::Result<Self> {
        let resolved_path = normalize_gcs_path(uri);
        #[cfg(target_arch = "wasm32")]
        {
            let sz = js_get_file_size(&resolved_path)
                .map_err(|e| js_err_to_io(e, &format!("Failed to open {resolved_path}")))?;
            let file_size = sz.max(0.0) as u64;
            let min_ps =
                if is_local_browser_uri(&resolved_path) { 4096 } else { HTTP_GCS_PAGE_SIZE };
            return Ok(Self {
                backend: RandomAccessBackend::WasmJs { uri: resolved_path.clone() },
                resolved_path,
                file_size,
                pos: 0,
                page_size: page_size.max(min_ps),
                pages: HashMap::new(),
                access_clock: 0,
                stats: IoStats::default(),
            });
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if use_http_gcs_backend_by_default() || is_direct_http_uri(&resolved_path) {
                if let Some((https_url, use_gcs_oauth)) = to_https_remote_url(&resolved_path) {
                    let file_size = http_remote_get_file_size(&https_url, use_gcs_oauth)?;
                    return Ok(Self {
                        backend: RandomAccessBackend::HttpGcs { https_url, use_gcs_oauth },
                        resolved_path,
                        file_size,
                        pos: 0,
                        page_size: page_size.max(HTTP_GCS_PAGE_SIZE),
                        pages: HashMap::new(),
                        access_clock: 0,
                        stats: IoStats::default(),
                    });
                }
                let local_path = validate_local_file_path(&resolved_path)?;
                let std_file = std::fs::File::open(&local_path)?;
                let file_size = std_file.metadata()?.len();
                return Ok(Self {
                    backend: RandomAccessBackend::LocalStdFile(std_file),
                    resolved_path,
                    file_size,
                    pos: 0,
                    page_size: page_size.max(4096),
                    pages: HashMap::new(),
                    access_clock: 0,
                    stats: IoStats::default(),
                });
            }
            if Path::new(&resolved_path).exists() {
                let local_path = validate_local_file_path(&resolved_path)?;
                let std_file = std::fs::File::open(&local_path)?;
                let file_size = std_file.metadata()?.len();
                return Ok(Self {
                    backend: RandomAccessBackend::LocalStdFile(std_file),
                    resolved_path,
                    file_size,
                    pos: 0,
                    page_size: page_size.max(4096),
                    pages: HashMap::new(),
                    access_clock: 0,
                    stats: IoStats::default(),
                });
            }

            #[allow(unreachable_code)]
            {
                let local_path = validate_local_file_path(&resolved_path)?;
                let std_file = std::fs::File::open(&local_path)?;
                let file_size = std_file.metadata()?.len();
                Ok(Self {
                    backend: RandomAccessBackend::LocalStdFile(std_file),
                    resolved_path,
                    file_size,
                    pos: 0,
                    page_size: page_size.max(4096),
                    pages: HashMap::new(),
                    access_clock: 0,
                    stats: IoStats::default(),
                })
            }
        }
    }

    pub fn resolved_path(&self) -> &str {
        &self.resolved_path
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn stats(&self) -> &IoStats {
        &self.stats
    }

    pub fn take_stats(&mut self) -> IoStats {
        std::mem::take(&mut self.stats)
    }

    /// Reads raw bytes directly without going through the page cache
    /// (used for large contiguous reads or filling a single cache page).
    fn raw_pread_exact(&mut self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if offset >= self.file_size || len == 0 {
            return Ok(Vec::new());
        }
        let max_avail = (self.file_size - offset) as usize;
        let target_len = len.min(max_avail);

        match &mut self.backend {
            #[cfg(target_arch = "wasm32")]
            RandomAccessBackend::WasmJs { uri } => {
                let bytes = js_pread_range(uri, offset as f64, target_len).map_err(|e| {
                    js_err_to_io(e, &format!("PRead failed for {uri} at offset {offset}"))
                })?;
                self.stats.rpc_calls += 1;
                self.stats.bytes_fetched += bytes.len() as u64;
                Ok(bytes)
            }
            #[cfg(not(target_arch = "wasm32"))]
            RandomAccessBackend::HttpGcs { https_url, use_gcs_oauth } => {
                let bytes = http_remote_pread_range(https_url, offset, target_len, *use_gcs_oauth)?;
                self.stats.rpc_calls += 1;
                self.stats.bytes_fetched += bytes.len() as u64;
                Ok(bytes)
            }
            #[cfg(not(target_arch = "wasm32"))]
            RandomAccessBackend::LocalStdFile(std_file) => {
                use std::os::unix::fs::FileExt;
                let mut buf = vec![0u8; target_len];
                let n = std_file.read_at(&mut buf, offset)?;
                self.stats.rpc_calls += 1;
                self.stats.bytes_fetched += n as u64;
                buf.truncate(n);
                Ok(buf)
            }
        }
    }

    /// Reads a contiguous byte range directly without populating or evicting small random-access
    /// cache pages (used for bulk BigBed gene search index loading).
    pub fn read_bulk_uncached(&mut self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.raw_pread_exact(offset, len)
    }

    /// Most pages this file keeps in its cache.
    fn max_cached_pages(&self) -> usize {
        ((64 * 1024 * 1024) / self.page_size.max(4096)).min(MAX_CACHED_PAGES as u64).max(16)
            as usize
    }

    /// Fetches page `first_idx` (which must not be cached) and the uncached pages directly
    /// after it, up to `last_idx`, with a single backend request, and caches each page.
    ///
    /// The run stops at the first page that is already cached, at
    /// `MAX_COALESCED_FETCH_BYTES`, and at half the cache size, so one large read cannot push
    /// its own pages out. Returns how many pages were requested.
    fn load_missing_page_run(&mut self, first_idx: u64, last_idx: u64) -> io::Result<u64> {
        let page_size = self.page_size.max(1);
        let max_cached_pages = self.max_cached_pages();
        let max_run =
            (MAX_COALESCED_FETCH_BYTES / page_size).min((max_cached_pages / 2) as u64).max(1);
        let mut run = 1u64;
        while run < max_run
            && first_idx + run <= last_idx
            && (first_idx + run) * page_size < self.file_size
            && !self.pages.contains_key(&(first_idx + run))
        {
            run += 1;
        }

        let needed_len = self.pages.len() + run as usize;
        if needed_len > max_cached_pages {
            let evict_count = (self.pages.len() / 4).max(needed_len - max_cached_pages).max(1);
            let mut candidates: Vec<(u64, u64)> = self
                .pages
                .iter()
                .filter_map(
                    |(&idx, &(_, last_tick))| {
                        if idx == 0 {
                            None
                        } else {
                            Some((last_tick, idx))
                        }
                    },
                )
                .collect();
            candidates.sort_unstable_by_key(|&(last_tick, _)| last_tick);
            for &(_, idx) in candidates.iter().take(evict_count) {
                self.pages.remove(&idx);
            }
        }

        let data = self.raw_pread_exact(first_idx * page_size, (run * page_size) as usize)?;
        let tick = self.access_clock;
        for k in 0..run {
            let lo = ((k * page_size) as usize).min(data.len());
            let hi = (((k + 1) * page_size) as usize).min(data.len());
            if k > 0 && lo == hi {
                break;
            }
            self.pages.insert(first_idx + k, (data[lo..hi].to_vec(), tick));
        }
        Ok(run)
    }

    /// Loads the uncached pages covering `[offset, offset + len)` into the page cache, using
    /// one request per run of neighboring missing pages. Call it before a sequence of small
    /// reads whose overall byte range is already known.
    pub fn prefetch(&mut self, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 || offset >= self.file_size {
            return Ok(());
        }
        let page_size = self.page_size.max(1);
        let end = offset.saturating_add(len).min(self.file_size);
        let last_idx = (end - 1) / page_size;
        let mut idx = offset / page_size;
        // Never load more than the cache can hold at once.
        let mut budget = (self.max_cached_pages() / 2) as u64;
        while idx <= last_idx && budget > 0 {
            if self.pages.contains_key(&idx) {
                idx += 1;
                continue;
            }
            self.access_clock = self.access_clock.wrapping_add(1);
            let loaded = self.load_missing_page_run(idx, last_idx.min(idx + budget - 1))?;
            budget = budget.saturating_sub(loaded);
            idx += loaded;
        }
        Ok(())
    }

    /// Reads up to `buf.len()` bytes starting at `offset` using the page cache.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.file_size || buf.is_empty() {
            return Ok(0);
        }
        let max_avail = (self.file_size - offset) as usize;
        let to_read = buf.len().min(max_avail);
        let mut copied = 0usize;

        while copied < to_read {
            let cur_offset = offset + copied as u64;
            let page_idx = cur_offset / self.page_size;
            let page_start = page_idx * self.page_size;
            let offset_in_page = (cur_offset - page_start) as usize;

            self.access_clock = self.access_clock.wrapping_add(1);
            let tick = self.access_clock;

            if let Some(entry) = self.pages.get_mut(&page_idx) {
                self.stats.cache_hits += 1;
                entry.1 = tick;
            } else {
                // Fetch this page together with the missing pages that follow it in this
                // read, so a read spanning N uncached pages costs one request, not N.
                let last_needed_idx = (offset + to_read as u64 - 1) / self.page_size;
                self.load_missing_page_run(page_idx, last_needed_idx)?;
            }

            let page = &self.pages.get(&page_idx).unwrap().0;
            if offset_in_page >= page.len() {
                break;
            }
            let avail_in_page = page.len() - offset_in_page;
            let chunk = (to_read - copied).min(avail_in_page);
            buf[copied..copied + chunk]
                .copy_from_slice(&page[offset_in_page..offset_in_page + chunk]);
            copied += chunk;
        }

        Ok(copied)
    }

    /// Reads an exact range `[offset, offset + len)` into a `Vec<u8>`.
    pub fn read_range(&mut self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if offset >= self.file_size || len == 0 {
            return Ok(Vec::new());
        }
        let max_avail = (self.file_size - offset) as usize;
        let target_len = len.min(max_avail);
        let mut out = vec![0u8; target_len];
        let n = self.read_at(offset, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}

impl Read for CachedRandomAccessFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.read_at(self.pos, buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for CachedRandomAccessFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next_pos: i128 = match pos {
            SeekFrom::Start(p) => i128::from(p),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.file_size) + i128::from(delta),
        };
        if next_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot seek to a negative file offset",
            ));
        }
        let clamped = (next_pos as u64).min(self.file_size);
        self.pos = clamped;
        Ok(self.pos)
    }
}


#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use googletest::gtest;
    use std::path::PathBuf;

    #[gtest]
    fn test_lru_page_cache_retains_hot_btree_pages_and_page_zero() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let path = PathBuf::from(&tmp_dir).join("spindle_lru_page_cache_test.bin");
        let page_size = 4096usize;
        let total_pages = MAX_CACHED_PAGES + 16;
        let mut raw = vec![0u8; page_size * total_pages];
        for p in 0..total_pages {
            raw[p * page_size] = (p & 0xff) as u8;
            raw[p * page_size + 1] = ((p >> 8) & 0xff) as u8;
        }
        std::fs::write(&path, &raw).unwrap();

        let uri = path.to_string_lossy().to_string();
        let mut reader =
            CachedRandomAccessFile::open_with_page_size(&uri, page_size as u64).unwrap();
        let mut buf = [0u8; 2];

        // Fill the cache with `MAX_CACHED_PAGES` sequential pages (0..256)
        for p in 0..MAX_CACHED_PAGES {
            reader.read_at((p * page_size) as u64, &mut buf).unwrap();
        }
        assert_eq!(reader.pages.len(), MAX_CACHED_PAGES);

        // Touch simulated SQLite B-tree root/internal pages (1, 2, 3) so they become MRU
        for &hot_page in &[1usize, 2, 3] {
            reader.read_at((hot_page * page_size) as u64, &mut buf).unwrap();
        }

        // Trigger LRU eviction by reading page `MAX_CACHED_PAGES` (256)
        reader.read_at((MAX_CACHED_PAGES * page_size) as u64, &mut buf).unwrap();
        assert_eq!(u16::from_le_bytes(buf), MAX_CACHED_PAGES as u16);

        // Page 0 (SQLite header) and hot B-tree pages (1, 2, 3) must remain cached,
        // while the oldest untouched pages (4, 5, ...) were evicted.
        assert!(reader.pages.contains_key(&0));
        assert!(reader.pages.contains_key(&1));
        assert!(reader.pages.contains_key(&2));
        assert!(reader.pages.contains_key(&3));
        assert!(!reader.pages.contains_key(&4));
        assert!(reader.pages.contains_key(&(MAX_CACHED_PAGES as u64)));

        let _ = std::fs::remove_file(&path);
    }

    #[gtest]
    fn test_read_spanning_missing_pages_uses_one_request_per_run() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let path = PathBuf::from(&tmp_dir).join("spindle_coalesced_page_fetch_test.bin");
        let page_size = 4096usize;
        let total_len = page_size * 40 + 100;
        let raw: Vec<u8> = (0..total_len).map(|i| ((i * 31 + i / 251) & 0xff) as u8).collect();
        std::fs::write(&path, &raw).unwrap();
        let uri = path.to_string_lossy().to_string();
        let mut reader =
            CachedRandomAccessFile::open_with_page_size(&uri, page_size as u64).unwrap();

        // A read across 13 uncached pages is one request, and the bytes are right.
        let got = reader.read_range(1000, 50_000).unwrap();
        assert_eq!(got, &raw[1000..51_000]);
        assert_eq!(reader.stats().rpc_calls, 1);
        assert_eq!(reader.stats().bytes_fetched, (13 * page_size) as u64);
        assert_eq!(reader.pages.len(), 13);

        // Reading the same bytes again needs no request.
        assert_eq!(reader.read_range(1000, 50_000).unwrap(), &raw[1000..51_000]);
        assert_eq!(reader.stats().rpc_calls, 1);

        // A cached page in the middle splits the missing pages into two runs.
        let mut two = [0u8; 2];
        reader.read_at((20 * page_size) as u64, &mut two).unwrap();
        assert_eq!(reader.stats().rpc_calls, 2);
        let lo = 18 * page_size;
        let hi = 23 * page_size;
        assert_eq!(reader.read_range(lo as u64, hi - lo).unwrap(), &raw[lo..hi]);
        assert_eq!(reader.stats().rpc_calls, 4);

        // prefetch() loads a range ahead of small reads, which then cost nothing.
        reader.prefetch((30 * page_size) as u64, (4 * page_size) as u64).unwrap();
        assert_eq!(reader.stats().rpc_calls, 5);
        for p in 30..34 {
            reader.read_at((p * page_size + 7) as u64, &mut two).unwrap();
            assert_eq!(two, raw[p * page_size + 7..p * page_size + 9]);
        }
        assert_eq!(reader.stats().rpc_calls, 5);
        reader.prefetch((30 * page_size) as u64, (4 * page_size) as u64).unwrap();
        assert_eq!(reader.stats().rpc_calls, 5);

        // A read running past the end of the file returns only what exists.
        let tail = reader.read_range((total_len - 150) as u64, 5_000).unwrap();
        assert_eq!(tail, &raw[total_len - 150..]);
        reader.prefetch(total_len as u64 + 10, 4096).unwrap();

        let _ = std::fs::remove_file(&path);
    }

    #[gtest]
    fn test_large_read_stays_within_the_page_cache() {
        let tmp_dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let path = PathBuf::from(&tmp_dir).join("spindle_large_read_page_cache_test.bin");
        let page_size = 4096usize;
        let total_len = page_size * (MAX_CACHED_PAGES * 3);
        let raw: Vec<u8> = (0..total_len).map(|i| ((i * 7 + i / 4099) & 0xff) as u8).collect();
        std::fs::write(&path, &raw).unwrap();
        let uri = path.to_string_lossy().to_string();
        let mut reader =
            CachedRandomAccessFile::open_with_page_size(&uri, page_size as u64).unwrap();

        // One read far larger than the cache: correct bytes, bounded cache, few requests.
        let got = reader.read_range(10, total_len - 20).unwrap();
        assert_eq!(got, &raw[10..total_len - 10]);
        assert!(reader.pages.len() <= MAX_CACHED_PAGES);
        assert_eq!(reader.stats().rpc_calls, 6);

        reader.prefetch(0, total_len as u64).unwrap();
        assert!(reader.pages.len() <= MAX_CACHED_PAGES);

        let _ = std::fs::remove_file(&path);
    }

    #[gtest]
    fn test_is_transient_curl_failure_classification() {
        // Transient HTTP statuses are retried.
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 503"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 429"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 500"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 502"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 504"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 408"
        ));
        assert!(is_transient_curl_failure(Some(22), "HTTP/1.1 503 Service Unavailable"));
        assert!(is_transient_curl_failure(Some(22), "HTTP/2 503"));
        assert!(is_transient_curl_failure(
            Some(56),
            "curl: (56) Received HTTP code 502 from proxy after CONNECT"
        ));
        assert!(is_transient_curl_failure(
            Some(22),
            "curl: (22) proxy error: reset; The requested URL returned error: 503"
        ));
        // Transient network / timeout / TLS reset exit codes are retried, even
        // when stderr includes unrelated numbers matching 4xx status codes.
        assert!(is_transient_curl_failure(Some(28), "curl: (28) Operation timed out"));
        assert!(is_transient_curl_failure(
            Some(28),
            "curl: (28) Operation timed out after 400 milliseconds with 404 bytes received"
        ));
        assert!(is_transient_curl_failure(Some(56), "curl: (56) Recv failure: Connection reset"));
        assert!(is_transient_curl_failure(Some(35), "curl: (35) SSL connect error"));
        assert!(is_transient_curl_failure(
            Some(92),
            "curl: (92) HTTP/2 stream 1 was not closed cleanly"
        ));

        // Permanent 4xx errors are never retried, including proxy CONNECT
        // errors reported on exit code 56.
        assert!(!is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 401"
        ));
        assert!(!is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 403"
        ));
        assert!(!is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 404"
        ));
        assert!(!is_transient_curl_failure(
            Some(22),
            "curl: (22) The requested URL returned error: 416"
        ));
        assert!(!is_transient_curl_failure(
            Some(56),
            "curl: (56) Received HTTP code 403 from proxy after CONNECT"
        ));
        assert!(!is_transient_curl_failure(Some(56), "HTTP/1.1 403 Forbidden"));
        assert!(!is_transient_curl_failure(Some(22), "HTTP/2 404 Not Found"));
        // Unrelated numbers in stderr do not trigger retries on non-transient
        // exit codes, and malformed status tokens are ignored.
        assert!(!is_transient_curl_failure(
            Some(22),
            "curl: (22) transfer failed after 503 milliseconds"
        ));
        assert!(!is_transient_curl_failure(Some(22), "curl: (22) error: 5030"));
        assert!(!is_transient_curl_failure(Some(22), "curl: (22) error: 50"));
        assert!(!is_transient_curl_failure(None, "curl killed by signal"));
    }
}
