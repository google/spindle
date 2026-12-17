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

// Spindle Standalone WebAssembly Web Worker
// Provides synchronous random-access I/O (`globalThis.__spindle_js_io`) backed
// by:
//   1. Browser `FileReaderSync` (`file.slice(offset, offset + len)`) for local
//      files (`local://`)
//   2. CORS-enabled GCS JSON API
//      (`https://storage.googleapis.com/storage/v1/b/<bucket>/o/<obj>?alt=media`)
//   3. Direct HTTPS Range requests (`Range: bytes=start-end`) for `s3://` and
//      `https://` URLs

'use strict';

const fileReaderSync = new FileReaderSync();

/** @const {!Map<string, !File>} */
const localFilesByUri = new Map();

/** @const {!Map<string, !File>} */
const localFilesByLowerName = new Map();

/** @const {!Map<string, number>} */
const remoteSizeCache = new Map();

/** @type {string} */
let gcsAccessToken = '';

/** @type {?Object<string, *>} */
let wasmEngine = null;

/** @type {boolean} */
let wasmReady = false;

/** @type {?string} */
let wasmInitError = null;

/** @const {!Array<function(): void>} */
const readyWaiters = [];

/**
 * Registers browser `File` objects inside the Worker so they can be sliced
 * synchronously via `local://<filename>`.
 * @param {?Array<!File>} fileList
 * @return {!Array<{name: string, uri: string, size: number}>}
 */
function registerLocalFiles(fileList) {
  if (!fileList) return [];
  const registered = [];
  for (let i = 0; i < fileList.length; i++) {
    const file = fileList[i];
    if (!file || !file.name) continue;
    const uri = 'local://' + file.name;
    localFilesByUri.set(uri, file);
    localFilesByLowerName.set(file.name.toLowerCase(), file);
    registered.push({
      name: file.name,
      uri: uri,
      size: file.size,
    });
  }
  if (wasmEngine && typeof wasmEngine.clear_cache === 'function') {
    wasmEngine.clear_cache();
  }
  return registered;
}

/**
 * Looks up a registered local `File` by `local://` URI or basename.
 * @param {string} uri
 * @return {?File}
 */
function findLocalFile(uri) {
  const trimmed = String(uri || '').trim();
  if (localFilesByUri.has(trimmed)) {
    return localFilesByUri.get(trimmed) || null;
  }
  const withoutScheme = trimmed.startsWith('local://') ?
      trimmed.slice('local://'.length) :
      trimmed;
  const baseName = withoutScheme.split('/').pop() || withoutScheme;
  if (localFilesByUri.has('local://' + baseName)) {
    return localFilesByUri.get('local://' + baseName) || null;
  }
  const lower = baseName.toLowerCase();
  if (localFilesByLowerName.has(lower)) {
    return localFilesByLowerName.get(lower) || null;
  }
  return null;
}

/**
 * Percent-encodes a GCS object path for the GCS JSON API `/o/<encoded>` URL.
 * @param {string} objectPath
 * @return {string}
 */
function encodeGcsObject(objectPath) {
  return encodeURIComponent(objectPath);
}

/**
 * Resolves a `gs://`, `s3://`, or `https://` URI to an HTTPS endpoint URL and
 * whether GCS OAuth2 Bearer headers apply.
 * @param {string} uri
 * @return {{url: string, isGcs: boolean}}
 */
function resolveRemoteHttpTarget(uri) {
  const trimmed = String(uri || '').trim();
  let gcsRest = null;
  if (trimmed.startsWith('gs://')) {
    gcsRest = trimmed.slice('gs://'.length);
  } else if (trimmed.startsWith('https://storage.cloud.google.com/')) {
    gcsRest = trimmed.slice('https://storage.cloud.google.com/'.length);
  } else if (
      trimmed.startsWith('https://storage.googleapis.com/') &&
      !trimmed.startsWith('https://storage.googleapis.com/storage/v1/b/')) {
    gcsRest = trimmed.slice('https://storage.googleapis.com/'.length);
  }
  if (gcsRest !== null) {
    const slashIdx = gcsRest.indexOf('/');
    if (slashIdx > 0 && slashIdx < gcsRest.length - 1) {
      const bucket = gcsRest.slice(0, slashIdx);
      const objectPath = gcsRest.slice(slashIdx + 1);
      return {
        url: 'https://storage.googleapis.com/storage/v1/b/' + bucket + '/o/' +
            encodeGcsObject(objectPath) + '?alt=media',
        isGcs: true,
      };
    }
  }
  if (trimmed.startsWith('s3://') || trimmed.startsWith('S3://')) {
    const rest = trimmed.slice(5);
    const slashIdx = rest.indexOf('/');
    if (slashIdx > 0 && slashIdx < rest.length - 1) {
      const bucket = rest.slice(0, slashIdx);
      const objectPath = rest.slice(slashIdx + 1);
      const url = bucket.includes('.') ?
          'https://s3.amazonaws.com/' + bucket + '/' + objectPath :
          'https://' + bucket + '.s3.amazonaws.com/' + objectPath;
      return {url, isGcs: false};
    }
  }
  if (trimmed.startsWith('https://') || trimmed.startsWith('http://')) {
    let isGcs = false;
    try {
      const parsed = new URL(trimmed);
      isGcs = parsed.protocol === 'https:' &&
          parsed.hostname === 'storage.googleapis.com' && !parsed.port &&
          !parsed.username && !parsed.password;
    } catch (_) {
      isGcs = false;
    }
    return {
      url: trimmed,
      isGcs,
    };
  }
  throw new Error('Unsupported URI in WebAssembly worker: ' + trimmed);
}

/**
 * Extracts the total object byte length from an HTTP `Content-Range` response
 * header (`bytes start-end/total`).
 * @param {?string} contentRangeHeader
 * @return {?number}
 */
function parseTotalSizeFromContentRange(contentRangeHeader) {
  if (!contentRangeHeader) return null;
  const slashIdx = contentRangeHeader.lastIndexOf('/');
  if (slashIdx < 0) return null;
  const totalStr = contentRangeHeader.slice(slashIdx + 1).trim();
  if (!totalStr || totalStr === '*') return null;
  const parsed = Number(totalStr);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : null;
}

/**
 * Executes a synchronous `XMLHttpRequest` inside the Web Worker with optional
 * `Range` headers.
 * @param {string} url
 * @param {boolean} isGcs
 * @param {?string} rangeHeader
 * @return {!XMLHttpRequest}
 */
function performSyncXhr(url, isGcs, rangeHeader) {
  const attempt = (withAuth) => {
    const xhr = new XMLHttpRequest();
    xhr.open('GET', url, false);
    xhr.responseType = 'arraybuffer';
    if (rangeHeader) {
      xhr.setRequestHeader('Range', rangeHeader);
    }
    if (withAuth && isGcs && gcsAccessToken) {
      xhr.setRequestHeader('Authorization', 'Bearer ' + gcsAccessToken);
    }
    xhr.send(null);
    return xhr;
  };

  const attemptWithTransientRetry = (withAuth) => {
    const maxAttempts = 3;
    const retryBackoffMs = [200, 500];
    const isTransientStatus = (status) => status === 408 || status === 429 ||
        status === 500 || status === 502 || status === 503 || status === 504;
    let lastErr = null;
    for (let i = 0; i < maxAttempts; i++) {
      try {
        const res = attempt(withAuth);
        if (isTransientStatus(res.status) && i + 1 < maxAttempts) {
          const delayMs = retryBackoffMs[i] || 500;
          const until = Date.now() + delayMs;
          while (Date.now() < until) {
            // Brief backoff inside the dedicated Web Worker on transient
            // HTTP 408/429/5xx responses.
          }
          continue;
        }
        return res;
      } catch (err) {
        lastErr = err;
        if (i + 1 < maxAttempts) {
          const delayMs = retryBackoffMs[i] || 500;
          const until = Date.now() + delayMs;
          while (Date.now() < until) {
            // Brief backoff inside the dedicated Web Worker on transient
            // network/connection resets.
          }
          continue;
        }
        throw lastErr;
      }
    }
    throw lastErr || new Error('XMLHttpRequest failed');
  };

  let xhr = attemptWithTransientRetry(Boolean(isGcs && gcsAccessToken));
  if ((xhr.status === 401 || xhr.status === 403) && isGcs && gcsAccessToken) {
    // Retry without Authorization header in case the bucket is public (e.g.
    // gs://deepvariant/) and the pasted token is expired or scoped to another
    // project.
    const retryXhr = attemptWithTransientRetry(false);
    if (retryXhr.status >= 200 && retryXhr.status < 300) {
      xhr = retryXhr;
    }
  }
  return xhr;
}

/**
 * Formats an actionable error string for failed HTTP range or object requests.
 * @param {string} uri
 * @param {!XMLHttpRequest} xhr
 * @return {string}
 */
function formatHttpError(uri, xhr) {
  if (xhr.status === 401 || xhr.status === 403) {
    return (
        'HTTP ' + xhr.status + ' accessing ' + uri +
        '. For private GCS buckets, click "🔑 GCS Auth" in the header bar and paste a token from `gcloud auth print-access-token`.');
  }
  if (xhr.status === 404) {
    return 'File not found (HTTP 404): ' + uri;
  }
  return 'HTTP ' + xhr.status + ' (' + (xhr.statusText || 'error') + ') for ' +
      uri;
}

globalThis.__spindle_js_io = {
  js_now_ms() {
    return Date.now();
  },

  js_get_file_size(uri) {
    const localFile = findLocalFile(uri);
    if (localFile) {
      return localFile.size;
    }
    const key = String(uri || '').trim();
    if (remoteSizeCache.has(key)) {
      return remoteSizeCache.get(key);
    }
    const {url, isGcs} = resolveRemoteHttpTarget(key);
    const xhr = performSyncXhr(url, isGcs, 'bytes=0-0');
    if (xhr.status === 206) {
      const cr = xhr.getResponseHeader('Content-Range');
      const totalFromCr = parseTotalSizeFromContentRange(cr);
      if (totalFromCr !== null) {
        remoteSizeCache.set(key, totalFromCr);
        return totalFromCr;
      }
      // Some servers (e.g. UCSC `hgdownload.soe.ucsc.edu`) support CORS Range
      // requests (`Access-Control-Allow-Origin: *`,
      // `Access-Control-Allow-Headers: Range`) without exposing `Content-Range`
      // in `Access-Control-Expose-Headers`. Fall back to a `HEAD` request's
      // CORS-safelisted `Content-Length`, or `Number.MAX_SAFE_INTEGER` if
      // `HEAD` is unavailable, rather than using the 1-byte slice's
      // `Content-Length`.
      try {
        const headXhr = new XMLHttpRequest();
        headXhr.open('HEAD', url, false);
        if (isGcs && gcsAccessToken) {
          headXhr.setRequestHeader('Authorization', 'Bearer ' + gcsAccessToken);
        }
        headXhr.send(null);
        if (headXhr.status >= 200 && headXhr.status < 300) {
          const headCl = headXhr.getResponseHeader('Content-Length');
          if (headCl !== null && headCl !== '') {
            const parsedHeadCl = Number(headCl);
            if (Number.isFinite(parsedHeadCl) && parsedHeadCl > 0) {
              remoteSizeCache.set(key, parsedHeadCl);
              return parsedHeadCl;
            }
          }
        }
      } catch (_) {
        // Ignore HEAD fallback error and use unbounded upper limit below.
      }
      const fallbackMax = Number.MAX_SAFE_INTEGER;
      remoteSizeCache.set(key, fallbackMax);
      return fallbackMax;
    }
    if (xhr.status === 200) {
      const cl = xhr.getResponseHeader('Content-Length');
      if (cl !== null && cl !== '') {
        const parsedCl = Number(cl);
        if (Number.isFinite(parsedCl) && parsedCl >= 0) {
          remoteSizeCache.set(key, parsedCl);
          return parsedCl;
        }
      }
      if (xhr.response) {
        const len = xhr.response.byteLength || 0;
        remoteSizeCache.set(key, len);
        return len;
      }
    }
    if (xhr.status === 416) {
      // Empty 0-byte file
      remoteSizeCache.set(key, 0);
      return 0;
    }
    throw new Error(formatHttpError(key, xhr));
  },

  js_read_entire_file(uri) {
    const localFile = findLocalFile(uri);
    if (localFile) {
      const ab = fileReaderSync.readAsArrayBuffer(localFile);
      return new Uint8Array(ab);
    }
    const key = String(uri || '').trim();
    const {url, isGcs} = resolveRemoteHttpTarget(key);
    const xhr = performSyncXhr(url, isGcs, null);
    if (xhr.status >= 200 && xhr.status < 300 && xhr.response) {
      const bytes = new Uint8Array(xhr.response);
      remoteSizeCache.set(key, bytes.byteLength);
      return bytes;
    }
    throw new Error(formatHttpError(key, xhr));
  },

  js_pread_range(uri, offset, len) {
    if (len <= 0) {
      return new Uint8Array(0);
    }
    const start = Math.max(0, Math.floor(offset));
    const localFile = findLocalFile(uri);
    if (localFile) {
      const end = Math.min(localFile.size, start + len);
      if (start >= end) {
        return new Uint8Array(0);
      }
      const slice = localFile.slice(start, end);
      const ab = fileReaderSync.readAsArrayBuffer(slice);
      return new Uint8Array(ab);
    }
    const key = String(uri || '').trim();
    const {url, isGcs} = resolveRemoteHttpTarget(key);
    const endInclusive = start + len - 1;
    const xhr =
        performSyncXhr(url, isGcs, 'bytes=' + start + '-' + endInclusive);
    if ((xhr.status === 206 || xhr.status === 200) && xhr.response) {
      const cr = xhr.getResponseHeader('Content-Range');
      const totalFromCr = parseTotalSizeFromContentRange(cr);
      if (totalFromCr !== null) {
        remoteSizeCache.set(key, totalFromCr);
      }
      const bytes = new Uint8Array(xhr.response);
      if (xhr.status === 200 && (start > 0 || bytes.byteLength > len)) {
        return bytes.subarray(start, Math.min(bytes.byteLength, start + len));
      }
      return bytes;
    }
    throw new Error(formatHttpError(key, xhr));
  },
};

/**
 * Resolves all queued promises waiting for WebAssembly runtime initialization.
 */
function notifyReadyWaiters() {
  while (readyWaiters.length > 0) {
    const fn = readyWaiters.shift();
    try {
      fn();
    } catch (_e) {
    }
  }
}

/**
 * Returns a Promise that resolves to the initialized `SpindleWasmEngine`
 * instance once the WebAssembly binary finishes loading.
 * @return {!Promise<!Object<string, *>>}
 */
function ensureWasmLoaded() {
  if (wasmReady && wasmEngine) {
    return Promise.resolve(wasmEngine);
  }
  if (wasmInitError) {
    return Promise.reject(new Error(wasmInitError));
  }
  return new Promise((resolve, reject) => {
    readyWaiters.push(() => {
      if (wasmEngine) {
        resolve(wasmEngine);
      } else {
        reject(new Error(wasmInitError || 'WASM engine failed to initialize'));
      }
    });
  });
}

/** @type {boolean} */
let wasmInitStarted = false;

/**
 * Loads the compiled `spindle_wasm_bin.js` / `spindle_wasm_bin.wasm` bundle
 * (or embedded in-memory `Uint8Array` + JS glue in single-file HTML mode, or
 * open-source `pkg/spindle_wasm.js` fallback) inside the Web Worker.
 * @param {?Uint8Array=} embeddedWasmBytes
 * @param {?string=} embeddedGlueJs
 */
function initWasmBundle(embeddedWasmBytes = null, embeddedGlueJs = null) {
  if (wasmInitStarted) {
    return;
  }
  wasmInitStarted = true;
  const wasmBytesView =
      embeddedWasmBytes ? new Uint8Array(embeddedWasmBytes) : null;

  try {
    // 1. Configure the Emscripten-style Module
    // (`spindle_wasm_bin.js`)
    const moduleConfig = {
      locateFile(path) {
        if (path.endsWith('.wasm')) {
          return 'spindle_wasm_bin.wasm';
        }
        return path;
      },
      onRuntimeInitialized() {
        try {
          const EngineClass =
              (globalThis.Module && globalThis.Module.SpindleWasmEngine) ||
              globalThis.SpindleWasmEngine;
          if (!EngineClass) {
            throw new Error('SpindleWasmEngine class not exported on Module');
          }
          wasmEngine = new EngineClass();
          wasmReady = true;
          self.postMessage({type: 'ready'});
          notifyReadyWaiters();
        } catch (err) {
          wasmInitError = String(err && err.message ? err.message : err);
          self.postMessage({type: 'init_error', error: wasmInitError});
          notifyReadyWaiters();
        }
      },
    };
    if (wasmBytesView) {
      moduleConfig.wasmBinary = wasmBytesView;
    }
    globalThis.Module = moduleConfig;

    if (embeddedGlueJs) {
      const glueBlob =
          new Blob([embeddedGlueJs], {type: 'application/javascript'});
      const glueUrl = URL.createObjectURL(glueBlob);
      try {
        importScripts(glueUrl);
      } finally {
        URL.revokeObjectURL(glueUrl);
      }
      // If the embedded glue is from open-source `wasm-bindgen --target
      // no-modules`, `wasm_bindgen` is a global initializer function rather
      // than an Emscripten Module.
      if (typeof wasm_bindgen === 'function' && wasmBytesView) {
        wasm_bindgen(wasmBytesView)
            .then(() => {
              wasmEngine = new wasm_bindgen.SpindleWasmEngine();
              wasmReady = true;
              self.postMessage({type: 'ready'});
              notifyReadyWaiters();
            })
            .catch((err) => {
              wasmInitError = String(err && err.message ? err.message : err);
              self.postMessage({type: 'init_error', error: wasmInitError});
              notifyReadyWaiters();
            });
      }
      return;
    }

    importScripts('spindle_wasm_bin.js');
    if (typeof wasm_bindgen === 'function') {
      wasm_bindgen(wasmBytesView || 'spindle_wasm_bin_bg.wasm')
          .then(() => {
            wasmEngine = new wasm_bindgen.SpindleWasmEngine();
            wasmReady = true;
            self.postMessage({type: 'ready'});
            notifyReadyWaiters();
          })
          .catch((err) => {
            wasmInitError = String(err && err.message ? err.message : err);
            self.postMessage({type: 'init_error', error: wasmInitError});
            notifyReadyWaiters();
          });
    }
  } catch (primaryErr) {
    // 2. Fallback to standard open-source wasm-bindgen `--target no-modules`
    // (`pkg/spindle_wasm.js`)
    try {
      importScripts('pkg/spindle_wasm.js');
      if (typeof wasm_bindgen === 'function') {
        wasm_bindgen(wasmBytesView || 'pkg/spindle_wasm_bg.wasm')
            .then(() => {
              wasmEngine = new wasm_bindgen.SpindleWasmEngine();
              wasmReady = true;
              self.postMessage({type: 'ready'});
              notifyReadyWaiters();
            })
            .catch((err) => {
              wasmInitError = String(err && err.message ? err.message : err);
              self.postMessage({type: 'init_error', error: wasmInitError});
              notifyReadyWaiters();
            });
        return;
      }
    } catch (_fallbackErr) {
    }
    wasmInitError = 'WebAssembly bundle not found (' +
        String(primaryErr && primaryErr.message ? primaryErr.message :
                                                  primaryErr) +
        ')';
    self.postMessage({type: 'init_error', error: wasmInitError});
    notifyReadyWaiters();
  }
}

/**
 * Handles incoming RPC messages from `SpindleWasmWorkerClient` on the main UI
 * thread.
 * @param {!MessageEvent<*>} event
 */
async function handleWorkerMessage(event) {
  const msg = event.data || {};
  const id = msg.id;
  const action = msg.action || msg.type;

  try {
    if (action === 'init') {
      if (msg.gcsToken !== undefined) {
        const raw = String(msg.gcsToken || '').trim();
        gcsAccessToken = raw.replace(/^Bearer\s+/i, '').trim();
      }
      if (!wasmInitStarted) {
        initWasmBundle(msg.wasmBytes || null, msg.wasmGlueJs || null);
      }
      await ensureWasmLoaded();
      self.postMessage({
        id,
        ok: true,
        data: {
          ready: true,
          hasToken: Boolean(gcsAccessToken),
        },
      });
      return;
    }

    if (action === 'set_gcs_token') {
      const raw = String(msg.token || msg.gcsToken || '').trim();
      gcsAccessToken = raw.replace(/^Bearer\s+/i, '').trim();
      remoteSizeCache.clear();
      if (wasmEngine && typeof wasmEngine.clear_cache === 'function') {
        wasmEngine.clear_cache();
      }
      self.postMessage({
        id,
        ok: true,
        data: {hasToken: Boolean(gcsAccessToken)},
      });
      return;
    }

    if (action === 'register_local_files') {
      const registered = registerLocalFiles(msg.files || []);
      self.postMessage({
        id,
        ok: true,
        data: {files: registered},
      });
      return;
    }

    if (action === 'list_local_files') {
      const list = [];
      for (const [uri, file] of localFilesByUri.entries()) {
        list.push({name: file.name, uri, size: file.size});
      }
      self.postMessage({id, ok: true, data: {files: list}});
      return;
    }

    const engine = await ensureWasmLoaded();

    if (action === 'presets') {
      const jsonStr = engine.get_presets_json();
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    if (action === 'contigs') {
      const jsonStr =
          engine.query_contigs_json(JSON.stringify(msg.query || {}));
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    if (action === 'region') {
      const jsonStr = engine.query_region_json(JSON.stringify(msg.query || {}));
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    if (action === 'bed_search') {
      const jsonStr =
          engine.query_bed_search_json(JSON.stringify(msg.query || {}));
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    if (action === 'tracks_yaml_text' || action === 'parse_yaml_text') {
      const yamlInput = String(msg.yaml ?? msg.yamlText ?? '');
      const jsonStr = engine.parse_tracks_yaml_text(yamlInput);
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    if (action === 'tracks_yaml_uri' || action === 'load_yaml_uri') {
      const jsonStr = engine.load_tracks_yaml_uri(String(msg.uri || ''));
      self.postMessage({id, ok: true, data: JSON.parse(jsonStr)});
      return;
    }

    throw new Error('Unknown worker action: ' + String(action));
  } catch (err) {
    const errMsg = typeof err === 'string' ? err :
        err && err.message                 ? err.message :
                                             String(err);
    self.postMessage({id, ok: false, error: errMsg});
  }
}

self.onmessage = handleWorkerMessage;

if (!self.location || self.location.protocol !== 'blob:') {
  initWasmBundle();
}
