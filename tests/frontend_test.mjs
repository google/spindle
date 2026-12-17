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

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import zlib from 'node:zlib';

const registeredSuites = [];
function describe(suiteName, fn) {
  registeredSuites.push({suiteName, fn});
}
const registeredTests = [];
function it(testName, fn) {
  registeredTests.push({testName, fn});
}

const TEST_DIR = path.dirname(path.resolve(process.argv[1]));
const ROOT_DIR = path.resolve(TEST_DIR, '..');

const indexHtmlSource = fs.readFileSync(
    path.join(ROOT_DIR, 'static/index.html'), 'utf8');
const stylesCssSource = fs.readFileSync(
    path.join(ROOT_DIR, 'static/styles.css'), 'utf8');
const appJsSource = fs.readFileSync(
    path.join(ROOT_DIR, 'static/app.js'), 'utf8');
const workerJsSource = fs.readFileSync(
    path.join(ROOT_DIR, 'static/wasm_worker.js'), 'utf8');
const thirdPartyNoticesPath =
    fs.existsSync(path.join(ROOT_DIR, 'third_party', 'THIRD_PARTY_NOTICES.txt')) ?
    path.join(ROOT_DIR, 'third_party', 'THIRD_PARTY_NOTICES.txt') :
    path.join(ROOT_DIR, 'THIRD_PARTY_NOTICES.txt');
const thirdPartyNoticesSource = fs.readFileSync(thirdPartyNoticesPath, 'utf8');

/**
 * Extracts all HTML element IDs declared in an HTML string.
 * @param {string} html
 * @return {!Set<string>}
 */
function extractHtmlIds(html) {
  const ids = new Set();
  const re = /\bid="([^"]+)"/g;
  let m;
  while ((m = re.exec(html)) !== null) {
    ids.add(m[1]);
  }
  return ids;
}

class MockClassList {
  constructor(initialClasses = []) {
    this.set_ = new Set(initialClasses.filter(Boolean));
  }
  add(...tokens) {
    for (const t of tokens) {
      if (t) this.set_.add(String(t));
    }
  }
  remove(...tokens) {
    for (const t of tokens) {
      this.set_.delete(String(t));
    }
  }
  contains(token) {
    return this.set_.has(String(token));
  }
  toggle(token, force) {
    const key = String(token);
    const shouldHave =
        force === undefined ? !this.set_.has(key) : Boolean(force);
    if (shouldHave) {
      this.set_.add(key);
    } else {
      this.set_.delete(key);
    }
    return shouldHave;
  }
  toString() {
    return Array.from(this.set_).join(' ');
  }
}

class MockCanvasContext2D {
  constructor() {
    this.fillStyle = '#000';
    this.strokeStyle = '#000';
    this.lineWidth = 1;
    this.font = '11px sans-serif';
    this.textAlign = 'left';
    this.textBaseline = 'alphabetic';
    this.globalAlpha = 1;
    this.ops = [];
  }
  save() {}
  restore() {}
  scale() {}
  translate() {}
  setTransform() {}
  resetTransform() {}
  clearRect(x, y, w, h) {
    this.ops.push(['clearRect', x, y, w, h]);
  }
  fillRect(x, y, w, h) {
    this.ops.push(['fillRect', x, y, w, h, String(this.fillStyle)]);
  }
  strokeRect(x, y, w, h) {
    this.ops.push([
      'strokeRect',
      x,
      y,
      w,
      h,
      String(this.strokeStyle),
      Number(this.lineWidth),
    ]);
  }
  beginPath() {
    if (this.recordPaths) {
      this.curSubpaths_ = [];
    }
  }
  closePath() {}
  moveTo(x, y) {
    if (this.recordPaths) {
      if (!this.curSubpaths_) this.curSubpaths_ = [];
      this.curSubpaths_.push([[Number(x), Number(y)]]);
    }
  }
  lineTo(x, y) {
    if (this.recordPaths && this.curSubpaths_ && this.curSubpaths_.length > 0) {
      this.curSubpaths_[this.curSubpaths_.length - 1].push(
          [Number(x), Number(y)]);
    }
  }
  quadraticCurveTo() {}
  bezierCurveTo() {}
  arc() {}
  arcTo() {}
  ellipse() {}
  rect() {}
  roundRect() {}
  clip() {}
  fill() {
    if (this.recordPaths && this.curSubpaths_) {
      if (!this.filledPaths) this.filledPaths = [];
      this.filledPaths.push({
        fillStyle: String(this.fillStyle),
        globalAlpha: Number(this.globalAlpha),
        subpaths: this.curSubpaths_.map((sp) => sp.slice()),
      });
    }
  }
  stroke() {
    this.ops.push(['stroke', String(this.strokeStyle), Number(this.lineWidth)]);
    if (this.recordPaths && this.curSubpaths_) {
      if (!this.strokedPaths) this.strokedPaths = [];
      this.strokedPaths.push({
        strokeStyle: String(this.strokeStyle),
        subpaths: this.curSubpaths_.map((sp) => sp.slice()),
      });
    }
  }
  setLineDash() {}
  fillText(text, x, y) {
    this.ops.push(['fillText', String(text), x, y, String(this.fillStyle)]);
  }
  strokeText() {}
  drawImage() {}
  measureText(text) {
    return {width: String(text || '').length * 6.5};
  }
  createLinearGradient() {
    return {addColorStop() {}};
  }
}

/**
 * Parses lightweight child MockElements from an HTML fragment so
 * `querySelector` / `querySelectorAll` work on dynamically rendered panes.
 * @param {string} html
 * @param {!MockDocument} doc
 * @return {!Array<!MockElement>}
 */
function parseMockHtmlChildren(html, doc) {
  const src = String(html || '');
  const rootChildren = [];
  const stack = [];
  const voidTags = new Set(['INPUT', 'BR', 'HR', 'IMG']);
  const tokenRe =
      /<\/([a-zA-Z0-9-]+)\s*>|<(button|input|select|option|div|span|label|a|svg|g|path|rect|circle|line|polygon|polyline)\b([^>]*?)(\/?)>/gi;
  const attrRe = /([a-zA-Z0-9_-]+)(?:="([^"]*)"|='([^']*)'|=([^\s>]+))?/g;
  let m;
  while ((m = tokenRe.exec(src)) !== null) {
    if (m[1]) {
      const closeTag = m[1].toUpperCase();
      let matchIdx = -1;
      for (let i = stack.length - 1; i >= 0; i--) {
        if (stack[i].el.tagName === closeTag) {
          matchIdx = i;
          break;
        }
      }
      if (matchIdx >= 0) {
        while (stack.length > matchIdx) {
          const popped = stack.pop();
          const inner = src.slice(popped.innerStart, m.index);
          popped.el.innerHTML_ = inner;
          popped.el.textContent = inner.replace(/<[^>]+>/g, '').trim();
        }
      }
      continue;
    }
    const tag = (m[2] || 'div').toUpperCase();
    const attrStr = m[3] || '';
    const selfClosing = Boolean(m[4]) || voidTags.has(tag);
    const el = new MockElement(tag, doc);
    attrRe.lastIndex = 0;
    let am;
    while ((am = attrRe.exec(attrStr)) !== null) {
      const name = am[1];
      const val = am[2] ?? am[3] ?? am[4] ?? '';
      el.setAttribute(name, val);
    }
    if (el.id && doc) {
      doc.elementsById.set(el.id, el);
    }
    if (stack.length > 0) {
      const parent = stack[stack.length - 1].el;
      el.parentElement = parent;
      parent.children.push(el);
    } else {
      rootChildren.push(el);
    }
    if (!selfClosing) {
      stack.push({
        el,
        innerStart: m.index + m[0].length,
      });
    }
  }
  while (stack.length > 0) {
    const popped = stack.pop();
    const inner = src.slice(popped.innerStart);
    popped.el.innerHTML_ = inner;
    popped.el.textContent = inner.replace(/<[^>]+>/g, '').trim();
  }
  return rootChildren;
}

class MockElement {
  constructor(tagName = 'DIV', ownerDocument = null) {
    this.tagName = String(tagName || 'DIV').toUpperCase();
    this.ownerDocument = ownerDocument;
    this.id = '';
    this.value = '';
    this.type = '';
    this.checked = false;
    this.disabled = false;
    this.textContent = '';
    this.innerHTML_ = '';
    this.style = {
      setProperty(k, v) {
        this[k] = String(v ?? '');
      },
      removeProperty(k) {
        delete this[k];
      },
      getPropertyValue(k) {
        return this[k] || '';
      },
    };
    this.dataset = {};
    this.attributes_ = new Map();
    this.classList = new MockClassList();
    this.listeners_ = new Map();
    this.children = [];
    this.parentElement = null;
    this.scrollTop = 0;
    this.scrollLeft = 0;
    this.clientWidth = 1280;
    this.clientHeight = 720;
    this.width = 1280;
    this.height = 720;
    this.ctx2d_ = new MockCanvasContext2D();
  }

  get isConnected() {
    if (!this.ownerDocument) return false;
    let cur = this;
    while (cur) {
      if (cur === this.ownerDocument.body ||
          cur === this.ownerDocument.documentElement) {
        return true;
      }
      cur = cur.parentElement;
    }
    return false;
  }

  get innerHTML() {
    return this.innerHTML_;
  }

  set innerHTML(val) {
    const prevActive =
        this.ownerDocument ? this.ownerDocument.activeElement : null;
    const shouldBlurDetachedActive =
        Boolean(prevActive && prevActive !== this && this.contains(prevActive));
    const detachTree = (node) => {
      for (const ch of node.children || []) {
        ch.parentElement = null;
        detachTree(ch);
      }
    };
    detachTree(this);
    this.innerHTML_ = String(val ?? '');
    this.children = parseMockHtmlChildren(this.innerHTML_, this.ownerDocument);
    for (const ch of this.children) {
      ch.parentElement = this;
      if (ch.id && this.ownerDocument) {
        this.ownerDocument.elementsById.set(ch.id, ch);
      }
    }
    if (shouldBlurDetachedActive) {
      prevActive.blur();
    }
  }

  get className() {
    return this.classList.toString();
  }

  set className(val) {
    this.classList = new MockClassList(String(val || '').split(/\s+/));
  }

  setAttribute(name, value) {
    const k = String(name);
    const v = String(value ?? '');
    this.attributes_.set(k, v);
    if (k === 'id') {
      this.id = v;
    } else if (k === 'class') {
      this.className = v;
    } else if (k === 'value') {
      this.value = v;
    } else if (k === 'type') {
      this.type = v;
    } else if (k === 'checked') {
      this.checked = true;
    } else if (k === 'disabled') {
      this.disabled = true;
    } else if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      this.dataset[camel] = v;
    }
  }

  getAttribute(name) {
    if (name === 'id' && this.id) return this.id;
    if (this.attributes_.has(name)) return this.attributes_.get(name);
    if (String(name).startsWith('data-')) {
      const camel = String(name)
                        .slice(5)
                        .replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      if (this.dataset[camel] !== undefined) {
        return String(this.dataset[camel]);
      }
    }
    return null;
  }

  removeAttribute(name) {
    this.attributes_.delete(name);
    if (name === 'disabled') this.disabled = false;
    if (name === 'checked') this.checked = false;
  }

  addEventListener(type, fn) {
    if (!this.listeners_.has(type)) {
      this.listeners_.set(type, []);
    }
    this.listeners_.get(type).push(fn);
  }

  removeEventListener(type, fn) {
    if (!this.listeners_.has(type)) return;
    this.listeners_.set(
        type, this.listeners_.get(type).filter((f) => f !== fn));
  }

  dispatchEvent(evt) {
    const type = typeof evt === 'string' ? evt : evt.type;
    const eventObj = typeof evt === 'string' ? {type} : evt;
    if (!eventObj.target) eventObj.target = this;
    if (!eventObj.preventDefault) eventObj.preventDefault = () => {};
    if (!eventObj.stopPropagation) eventObj.stopPropagation = () => {};
    const handlers = this.listeners_.get(type) || [];
    for (const h of handlers) {
      h(eventObj);
    }
  }

  click() {
    this.dispatchEvent({type: 'click', target: this});
  }

  focus() {
    if (this.ownerDocument) {
      this.ownerDocument.activeElement = this;
    }
  }
  blur() {
    if (this.ownerDocument && this.ownerDocument.activeElement === this) {
      this.ownerDocument.activeElement = null;
    }
    this.dispatchEvent({type: 'blur', target: this});
  }
  scrollIntoView() {}

  get firstChild() {
    return this.children.length > 0 ? this.children[0] : null;
  }

  get lastChild() {
    return this.children.length > 0 ? this.children[this.children.length - 1] : null;
  }

  get options() {
    return this.tagName === 'SELECT' ?
        this.children.filter((c) => c.tagName === 'OPTION') :
        undefined;
  }

  appendChild(child) {
    child.parentElement = this;
    this.children.push(child);
    if (child.id && this.ownerDocument) {
      this.ownerDocument.elementsById.set(child.id, child);
    }
    return child;
  }

  insertBefore(newNode, referenceNode) {
    newNode.parentElement = this;
    if (!referenceNode) {
      return this.appendChild(newNode);
    }
    const idx = this.children.indexOf(referenceNode);
    if (idx >= 0) {
      this.children.splice(idx, 0, newNode);
    } else {
      this.children.push(newNode);
    }
    if (newNode.id && this.ownerDocument) {
      this.ownerDocument.elementsById.set(newNode.id, newNode);
    }
    return newNode;
  }

  replaceChildren(...nodes) {
    this.children = [];
    for (const n of nodes) {
      this.appendChild(n);
    }
  }

  remove() {
    if (this.parentElement) {
      this.parentElement.children =
          this.parentElement.children.filter((c) => c !== this);
      this.parentElement = null;
    }
  }

  contains(other) {
    if (!other) return false;
    if (other === this) return true;
    return this.children.some((c) => c.contains && c.contains(other));
  }

  closest(selector) {
    let cur = this;
    while (cur) {
      if (cur.matchesSelector_(selector)) return cur;
      cur = cur.parentElement;
    }
    return null;
  }

  matchesSelector_(selector) {
    const sel = String(selector || '').replace(/^:scope\s*>\s*/, '').trim();
    if (!sel) return false;
    if (sel.startsWith('#')) {
      return this.id === sel.slice(1);
    }
    if (sel.startsWith('.')) {
      const classes = sel.slice(1).split('.').filter(Boolean);
      return classes.length > 0 &&
          classes.every((cls) => this.classList.contains(cls));
    }
    if (sel.startsWith('[')) {
      const attrRegex = /\[([a-zA-Z0-9_-]+)(?:="([^"]*)")?\]/g;
      let m;
      let consumed = 0;
      while ((m = attrRegex.exec(sel)) !== null) {
        consumed += m[0].length;
        const actual = this.getAttribute(m[1]);
        if (actual === null) return false;
        if (m[2] !== undefined && actual !== m[2]) return false;
      }
      if (consumed === sel.length && consumed > 0) {
        return true;
      }
    }
    return this.tagName === sel.toUpperCase();
  }

  querySelectorAll(selector) {
    const selectors =
        String(selector || '').split(',').map((s) => s.trim()).filter(Boolean);
    const out = [];
    const visit = (node) => {
      for (const child of node.children) {
        if (selectors.some((sel) => child.matchesSelector_(sel))) {
          out.push(child);
        }
        visit(child);
      }
    };
    visit(this);
    return out;
  }

  querySelector(selector) {
    const all = this.querySelectorAll(selector);
    return all.length > 0 ? all[0] : null;
  }

  getBoundingClientRect() {
    return {
      left: 0,
      top: 0,
      right: this.clientWidth,
      bottom: this.clientHeight,
      width: this.clientWidth,
      height: this.clientHeight,
    };
  }

  getContext(kind) {
    if (kind === '2d') return this.ctx2d_;
    return null;
  }

  toBlob(cb, mimeType = 'image/png') {
    if (typeof this.ownerDocument?.onCanvasToBlob === 'function') {
      this.ownerDocument.onCanvasToBlob(this);
    }
    const pngBytes = new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10]);
    cb(new Blob([pngBytes], {type: mimeType}));
  }
}

class MockStorage {
  constructor() {
    this.map_ = new Map();
  }
  getItem(key) {
    return this.map_.has(String(key)) ? this.map_.get(String(key)) : null;
  }
  setItem(key, val) {
    this.map_.set(String(key), String(val));
  }
  removeItem(key) {
    this.map_.delete(String(key));
  }
  clear() {
    this.map_.clear();
  }
}

class MockDocument {
  constructor(htmlSource) {
    this.elementsById = new Map();
    this.requestedIds = new Set();
    this.documentElement = new MockElement('HTML', this);
    this.body = new MockElement('BODY', this);
    this.populateFromHtml_(htmlSource);
  }

  populateFromHtml_(html) {
    const tagRe = /<([a-zA-Z0-9-]+)\b([^>]*)>/g;
    let m;
    while ((m = tagRe.exec(html)) !== null) {
      const tagName = m[1].toUpperCase();
      const attrs = m[2] || '';
      const idMatch = attrs.match(/\bid="([^"]+)"/);
      if (!idMatch) continue;
      const id = idMatch[1];
      const el = new MockElement(tagName, this);
      el.parentElement = this.body;
      el.id = id;
      const classMatch = attrs.match(/\bclass="([^"]+)"/);
      if (classMatch) {
        el.className = classMatch[1];
      }
      const ariaExpanded = attrs.match(/\baria-expanded="([^"]+)"/);
      if (ariaExpanded) {
        el.setAttribute('aria-expanded', ariaExpanded[1]);
      }
      const ariaHidden = attrs.match(/\baria-hidden="([^"]+)"/);
      if (ariaHidden) {
        el.setAttribute('aria-hidden', ariaHidden[1]);
      }
      if (/\bchecked\b/.test(attrs)) {
        el.checked = true;
      }
      for (const dm of attrs.matchAll(/\b(data-[a-zA-Z0-9_-]+)="([^"]*)"/g)) {
        el.setAttribute(dm[1], dm[2]);
      }
      this.elementsById.set(id, el);
    }
  }

  getElementById(id) {
    this.requestedIds.add(id);
    return this.elementsById.get(id) || null;
  }

  createElement(tagName) {
    return new MockElement(tagName, this);
  }

  createElementNS(_ns, tagName) {
    return new MockElement(tagName, this);
  }

  querySelectorAll(selector) {
    const out = [];
    for (const el of this.elementsById.values()) {
      if (el.matchesSelector_(selector)) out.push(el);
    }
    return out;
  }

  querySelector(selector) {
    const all = this.querySelectorAll(selector);
    return all.length > 0 ? all[0] : null;
  }

  addEventListener() {}
  removeEventListener() {}
}

/**
 * Creates a sandboxed browser VM environment and evaluates `static/app.js`.
 * @param {!Object<string, *>=} options
 * @return {!Object<string, *>}
 */
function createBrowserEnv(options = {}) {
  const document = new MockDocument(indexHtmlSource);
  const localStorage = new MockStorage();
  const sessionStorage = new MockStorage();
  if (options.initialSessionStorage) {
    for (const [k, v] of Object.entries(options.initialSessionStorage)) {
      sessionStorage.setItem(k, v);
    }
  }
  const createdBlobUrls = [];

  const mockPresets = [
    {
      id: 'test_preset_grch38',
      name: 'Test Preset GRCh38',
      platform: 'PacBio HiFi',
      badge: 'HiFi',
      fasta_uri: 'https://example.org/GRCh38.fa',
      bam_uris: ['https://example.org/sample.bam'],
      bam_labels: ['Sample HiFi'],
      vcf_uris: ['https://example.org/variants.vcf.gz'],
      vcf_labels: ['Sample VCF'],
      bed_uris: ['https://example.org/genes.bed.gz'],
      bed_labels: ['GENCODE Genes'],
      bigwig_uris: ['https://example.org/phyloP.bw'],
      bigwig_labels: ['PhyloP Conservation'],
      default_contig: 'chr20',
      default_start: 10000100,
      default_end: 10000300,
      track_list: [],
    },
  ];

  const mockRegionData = {
    contig: 'chr20',
    contig_length: 64444167,
    start: 10000001,
    end: 10000500,
    start_0based: 10000000,
    end_0based: 10000500,
    window_bp: 500,
    ref_seq: 'ACGTACGTAC'.repeat(50),
    fasta_uri: 'https://example.org/GRCh38.fa',
    inferred_fasta_assembly: 'GRCh38',
    contigs: [{name: 'chr20', length: 64444167}],
    bam_tracks: [
      {
        track_index: 0,
        uri: 'https://example.org/sample.bam',
        resolved_path: 'https://example.org/sample.bam',
        file_name: 'sample.bam',
        sample_name: 'HG002',
        inferred_assembly: 'GRCh38',
        track_contig_length: 64444167,
        data: {
          reads: [
            {
              read_name: 'read_1',
              flag: 99,
              pos: 10000100,
              end_pos: 10000220,
              mapq: 60,
              is_reverse: false,
              is_paired: true,
              is_proper_pair: true,
              is_duplicate: false,
              is_supplementary: false,
              mate_pos: 10000250,
              insert_size: 250,
              haplotype: 1,
              phase_set: 10000000,
              edit_distance: 1,
              read_group: 'rg1',
              aux_tags: {HP: '1', AS: '240'},
              has_methylation: true,
              base_mods: [
                {
                  pos: 10000105,
                  canonical_base: 'C',
                  mod_code: 'm',
                  strand: '+',
                  prob: 240,
                },
              ],
              cigar_summary: '120M',
              read_len: 120,
              left_soft_clip: 0,
              left_soft_clip_bases: '',
              right_soft_clip: 0,
              right_soft_clip_bases: '',
              spans: [{start: 10000100, end: 10000220}],
              mismatches: [
                {pos: 10000116, read_base: 'T', ref_base: 'C', qual: 38},
              ],
              insertions: [],
              deletions: [],
              ref_skips: [{start: 10000140, end: 10000160, length: 20}],
              mean_base_qual: 35,
              row: 0,
            },
          ],
          coverage: [
            {
              pos: 10000116,
              depth: 20,
              a: 0,
              c: 10,
              g: 0,
              t: 10,
              n: 0,
              del: 0,
              ins: 0,
              mean_qual: 36,
              hp1_depth: 10,
              hp1_t: 10,
              hp2_depth: 10,
              hp2_c: 10,
            },
          ],
          approx_coverage: [],
          splice_junctions: [
            {
              start: 10000140,
              end: 10000160,
              length: 20,
              count: 8,
              fwd_count: 5,
              rev_count: 3,
              strand: '+',
            },
          ],
          total_reads_in_region: 1,
          sampled: false,
          reads_skipped_zoom: false,
          max_row: 1,
        },
      },
    ],
    vcf_tracks: [
      {
        track_index: 0,
        uri: 'https://example.org/variants.vcf.gz',
        resolved_path: 'https://example.org/variants.vcf.gz',
        file_name: 'variants.vcf.gz',
        sample_name: 'HG002',
        inferred_assembly: 'GRCh38',
        track_contig_length: 64444167,
        has_qual: true,
        filter_ids: ['PASS', 'PON', 'GERMLINE', 'RefCall'],
        info_schema: [
          {
            id: 'type',
            number: '1',
            field_type: 'String',
            description: 'Class',
            observed_values: ['somatic', 'germline', 'ref'],
          },
          {
            id: 'TLOD',
            number: '1',
            field_type: 'Float',
            description: 'Tumor LOD',
            observed_values: [],
          },
          {
            id: 'SOMATIC',
            number: '0',
            field_type: 'Flag',
            description: 'Somatic flag',
            observed_values: [],
          },
        ],
        format_schema: [
          {id: 'GT', number: '1', field_type: 'String', description: 'Genotype'},
          {id: 'GQ', number: '1', field_type: 'Integer', description: 'GQ'},
          {id: 'DP', number: '1', field_type: 'Integer', description: 'Depth'},
          {id: 'VAF', number: 'A', field_type: 'Float', description: 'VAF'},
        ],
        variants: [
          {
            chrom: 'chr20',
            pos: 10000116,
            end_pos: 10000117,
            vcf_pos: 10000117,
            id: 'rs123',
            ref_allele: 'C',
            alt_allele: 'T',
            qual: '60.0',
            filter: 'PASS',
            variant_type: 'SNV',
            genotype: '0/1',
            gq: '55',
            dp: '40',
            ad: '20,20',
            vaf: '0.50',
            info_fields: {type: 'somatic', TLOD: '18.5', SOMATIC: 'true'},
            format_fields: {GT: '0/1', GQ: '55', DP: '40', VAF: '0.50'},
          },
          {
            chrom: 'chr20',
            pos: 10000150,
            end_pos: 10000151,
            vcf_pos: 10000151,
            id: '.',
            ref_allele: 'G',
            alt_allele: 'A',
            qual: '22.0',
            filter: 'PON;GERMLINE',
            variant_type: 'SNV',
            genotype: '0/1',
            gq: '25',
            dp: '30',
            ad: '24,6',
            vaf: '0.20',
            info_fields: {type: 'germline', TLOD: '4.1'},
            format_fields: {GT: '0/1', GQ: '25', DP: '30', VAF: '0.20'},
          },
          {
            chrom: 'chr20',
            pos: 10000180,
            end_pos: 10000181,
            vcf_pos: 10000181,
            id: '.',
            ref_allele: 'A',
            alt_allele: 'ACGT',
            qual: '12.0',
            filter: 'RefCall',
            variant_type: 'Insertion',
            genotype: '0/0',
            gq: '10',
            dp: '15',
            ad: '14,1',
            vaf: '0.06',
            info_fields: {type: 'ref', TLOD: '1.2'},
            format_fields: {GT: '0/0', GQ: '10', DP: '15', VAF: '0.06'},
          },
        ],
        bins: [],
      },
    ],
    bed_tracks: [
      {
        track_index: 0,
        uri: 'https://example.org/genes.bed.gz',
        resolved_path: 'https://example.org/genes.bed.gz',
        file_name: 'genes.bed.gz',
        inferred_assembly: 'GRCh38',
        intervals: [
          {
            chrom: 'chr20',
            pos: 10000110,
            end_pos: 10000260,
            name: 'JAG1',
            score: 1000,
            strand: '-',
            thick_start: 10000120,
            thick_end: 10000240,
            blocks: [
              [10000110, 10000140],
              [10000160, 10000260],
            ],
          },
        ],
        bins: [],
      },
    ],
    bigwig_tracks: [
      {
        track_index: 0,
        uri: 'https://example.org/phyloP.bw',
        resolved_path: 'https://example.org/phyloP.bw',
        file_name: 'phyloP.bw',
        inferred_assembly: 'GRCh38',
        track_contig_length: 64444167,
        intervals: [
          {start: 10000100, end: 10000200, value: 2.5},
          {start: 10000200, end: 10000300, value: -0.8},
        ],
        min_value: -0.8,
        max_value: 2.5,
      },
    ],
    warnings: [],
    telemetry: {
      elapsed_ms: 4.2,
      rpc_count: 3,
      bytes_read: 16384,
      index_cache_hit: true,
    },
  };

  const windowListeners = new Map();
  const baseLocation = {
    protocol: 'https:',
    hostname: 'localhost',
    host: 'localhost:8080',
    pathname: '/',
    search: '',
    href: 'https://localhost:8080/',
  };
  const windowObj = {
    location: {...baseLocation, ...(options.location || {})},
    ...(options.standaloneSingleFile ?
            {SPINDLE_STANDALONE_SINGLE_FILE: true} :
            {}),
    ...(options.showOpenFilePicker ?
            {showOpenFilePicker: options.showOpenFilePicker} :
            {}),
    ...(options.indexedDB ? {indexedDB: options.indexedDB} : {}),
    history: {
      replaceState(_state, _title, url) {
        if (url) {
          const qIdx = String(url).indexOf('?');
          windowObj.location.search = qIdx >= 0 ? String(url).slice(qIdx) : '';
        }
      },
      pushState(_state, _title, url) {
        if (url) {
          const qIdx = String(url).indexOf('?');
          windowObj.location.search = qIdx >= 0 ? String(url).slice(qIdx) : '';
        }
      },
    },
    devicePixelRatio: 1,
    innerWidth: 1440,
    innerHeight: 900,
    localStorage,
    sessionStorage,
    navigator: {
      clipboard: {
        async writeText() {},
      },
    },
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
    dispatchEvent(evt) {
      const type = typeof evt === 'string' ? evt : evt.type;
      const eventObj = typeof evt === 'string' ? {type} : evt;
      if (!eventObj.preventDefault) eventObj.preventDefault = () => {};
      if (!eventObj.stopPropagation) eventObj.stopPropagation = () => {};
      const handlers = windowListeners.get(type) || [];
      for (const h of handlers) {
        h(eventObj);
      }
    },
    removeEventListener() {},
    requestAnimationFrame(cb) {
      cb(0);
      return 1;
    },
    cancelAnimationFrame() {},
    ResizeObserver: class {
      constructor(cb) {
        this.cb = cb;
      }
      observe() {}
      disconnect() {}
    },
    fetch: async (url) => {
      const u = String(url);
      if (u.startsWith('/api/presets')) {
        return {
          ok: true,
          status: 200,
          async json() {
            return mockPresets;
          },
        };
      }
      if (u.startsWith('/api/region')) {
        const qIdx = u.indexOf('?');
        const params =
            new URLSearchParams(qIdx >= 0 ? u.slice(qIdx + 1) : '');
        const reqContig = params.get('contig') || '';
        return {
          ok: true,
          status: 200,
          async json() {
            const cloned = structuredClone(mockRegionData);
            if (reqContig && reqContig !== cloned.contig) {
              cloned.contig = reqContig;
              cloned.contig_length = 250000000;
              cloned.contigs = [
                ...cloned.contigs,
                {name: reqContig, length: 250000000},
              ];
            }
            return cloned;
          },
        };
      }
      if (u.startsWith('/api/bed_search')) {
        return {
          ok: true,
          status: 200,
          async json() {
            return {
              matches: [
                {
                  name: 'JAG1',
                  chrom: 'chr20',
                  start: 10000111,
                  end: 10000260,
                  length_bp: 150,
                  strand: '-',
                  interval_count: 2,
                  track_name: 'GENCODE Genes',
                  file_name: 'genes.bed.gz',
                },
              ],
              total_indexed_features: 1,
            };
          },
        };
      }
      return {
        ok: true,
        status: 200,
        async json() {
          return {};
        },
        async text() {
          return '';
        },
      };
    },
  };

  const urlGlobal = {
    createObjectURL(blob) {
      createdBlobUrls.push(blob);
      return `blob:mock-${createdBlobUrls.length}`;
    },
    revokeObjectURL() {},
  };
  Object.setPrototypeOf(urlGlobal, URL);

  const browserEnv = {
    window: windowObj,
    document,
    localStorage,
    sessionStorage,
    ...(options.indexedDB ? {indexedDB: options.indexedDB} : {}),
    navigator: windowObj.navigator,
    history: windowObj.history,
    location: windowObj.location,
    fetch: windowObj.fetch,
    ResizeObserver: windowObj.ResizeObserver,
    requestAnimationFrame: windowObj.requestAnimationFrame,
    cancelAnimationFrame: windowObj.cancelAnimationFrame,
    performance,
    URL: urlGlobal,
    URLSearchParams,
    Headers,
    AbortController,
    Blob,
    Worker: class {
      postMessage(msg) {
        if (!options.standaloneSingleFile || !msg ||
            typeof this.onmessage !== 'function') {
          return;
        }
        const data = msg.type === 'presets' ?
            mockPresets :
            (msg.type === 'region' ? structuredClone(mockRegionData) : {});
        setTimeout(() => {
          if (typeof this.onmessage === 'function') {
            this.onmessage({data: {id: msg.id, ok: true, data}});
          }
        }, 0);
      }
      terminate() {}
      addEventListener() {}
      removeEventListener() {}
    },
    TextEncoder,
    TextDecoder,
    CompressionStream,
    DecompressionStream,
    Response,
    btoa,
    atob,
    setTimeout,
    clearTimeout,
    console,
    Math,
    Number,
    String,
    Boolean,
    Array,
    Object,
    Map,
    Set,
    WeakMap,
    Promise,
    JSON,
    RegExp,
    Error,
    TypeError,
    Uint8Array,
    Int32Array,
    Float64Array,
  };
  windowObj.window = windowObj;
  windowObj.document = document;
  browserEnv.globalThis = browserEnv;

  const context = vm.createContext(browserEnv);
  const instrumentedSource = `${appJsSource}\n` +
      `globalThis.__testExports = { state, els, LIBRARY_SPECIES_CATALOG, CODON_TABLE, DEFAULT_MAX_READS, MAX_BAM_TRACK_HEIGHT_PX, SvgRecordingContext2D, getPalette };`;
  vm.runInContext(instrumentedSource, context, {filename: 'static/app.js'});

  return {
    context,
    document,
    localStorage,
    sessionStorage,
    createdBlobUrls,
    mockRegionData,
    exports: context.__testExports,
  };
}

describe('Spindle Frontend & DOM Comprehensive Suite', () => {
  it('validates JavaScript syntax and DOM ID bindings across index.html, styles.css, app.js, and wasm_worker.js', () => {
    // 1. Both scripts must parse without syntax errors
    assert.doesNotThrow(() => new vm.Script(appJsSource, {filename: 'app.js'}));
    assert.doesNotThrow(
        () => new vm.Script(workerJsSource, {filename: 'wasm_worker.js'}));

    // 2. Regression check: `getBigwigTracks` typo must never appear in app.js
    assert.equal(
        /\bgetBigwigTracks\b/.test(appJsSource),
        false,
        'Found misspelled `getBigwigTracks` in static/app.js; use `getBigWigTracks`');

    // 3. Every element ID looked up in `const els = { ... }` must exist in static/index.html
    const htmlIds = extractHtmlIds(indexHtmlSource);
    const env = createBrowserEnv();
    for (const [key, val] of Object.entries(env.exports.els)) {
      assert.notEqual(
          val,
          null,
          `els.${key} resolved to null — missing matching id in static/index.html`);
    }
    for (const reqId of env.document.requestedIds) {
      if (reqId === 'spindle-embedded-wasm-gz-b64') continue;
      assert.equal(
          htmlIds.has(reqId),
          true,
          `document.getElementById('${reqId}') was called at startup, but #${reqId} is missing from static/index.html`);
    }

    // 4. Verify required Track Library sidebar CSS rules exist in static/styles.css
    assert.equal(stylesCssSource.includes('.app-main'), true);
    assert.equal(stylesCssSource.includes('.track-library-pane'), true);
    assert.equal(stylesCssSource.includes('.track-library-pane.is-open'), true);
    for (const cls of [
      '.library-track-card',
      '.library-track-card-top',
      '.library-track-title-wrap',
      '.library-track-badges-row',
      '.library-track-category',
      '.library-track-name',
      '.library-track-btn',
      '.library-track-desc',
      '.library-track-meta-row',
      '.library-track-source',
      '.library-empty-state',
      '.library-empty-reset-btn',
    ]) {
      assert.equal(
          stylesCssSource.includes(cls),
          true,
          `Missing CSS rule for ${cls} in static/styles.css`);
    }
    assert.equal(
        htmlIds.has('library-ref-uri-preview'),
        false,
        '#library-ref-uri-preview should be removed from static/index.html');
  });

  it('opens, closes, and persists the full-height left Track Library sidebar pane', async () => {
    const env = createBrowserEnv();
    const {context, exports, localStorage} = env;
    const {state, els} = exports;

    // Wait a microtask tick for initApp() promises to settle
    await new Promise((r) => setTimeout(r, 10));

    // Initially closed
    assert.equal(state.trackLibraryOpen, false);
    assert.equal(els.trackLibraryPane.classList.contains('is-open'), false);
    assert.equal(els.btnToggleTrackLibrary.getAttribute('aria-expanded'), 'false');

    // Clicking `#btn-toggle-track-library` opens the pane
    els.btnToggleTrackLibrary.click();
    assert.equal(state.trackLibraryOpen, true);
    assert.equal(els.trackLibraryPane.classList.contains('is-open'), true);
    assert.equal(els.trackLibraryPane.getAttribute('aria-hidden'), 'false');
    assert.equal(els.btnToggleTrackLibrary.classList.contains('is-open'), true);
    assert.equal(els.btnToggleTrackLibrary.getAttribute('aria-expanded'), 'true');

    // Verify localStorage persistence of `trackLibraryOpen`
    const savedRaw = localStorage.getItem('spindle.ui_pane_state.v1');
    assert.ok(savedRaw, 'Expected UI pane state to be saved in localStorage');
    const savedJson = JSON.parse(savedRaw);
    assert.equal(savedJson.trackLibraryOpen, true);

    // Clicking `#btn-close-track-library` (upper-right close button) closes the pane
    els.btnCloseTrackLibrary.click();
    assert.equal(state.trackLibraryOpen, false);
    assert.equal(els.trackLibraryPane.classList.contains('is-open'), false);
    assert.equal(els.trackLibraryPane.getAttribute('aria-hidden'), 'true');
    assert.equal(els.btnToggleTrackLibrary.classList.contains('is-open'), false);
    assert.equal(els.btnToggleTrackLibrary.getAttribute('aria-expanded'), 'false');

    // Verify `restoreUiPaneState` restores `trackLibraryOpen: true`
    context.restoreUiPaneState({trackLibraryOpen: true});
    assert.equal(state.trackLibraryOpen, true);
    assert.equal(els.trackLibraryPane.classList.contains('is-open'), true);
  });

  it('renders Species and Reference Genome dropdowns with organism icons, defaults to the already-set reference genome, and switches between hg37, hg38, CHM13, and model organisms', async () => {
    const env = createBrowserEnv();
    const {context, exports} = env;
    const {state, els, LIBRARY_SPECIES_CATALOG} = exports;

    await new Promise((r) => setTimeout(r, 20));

    // 1. Verify all 6 requested species are present with SVG icons and reference genomes
    const speciesIds = Array.from(LIBRARY_SPECIES_CATALOG.map((s) => s.id));
    assert.deepEqual(speciesIds, [
      'human',
      'c_elegans',
      'drosophila',
      'yeast',
      'mouse',
      'arabidopsis',
    ]);
    const speciesNames = Array.from(LIBRARY_SPECIES_CATALOG.map((s) => s.name));
    assert.deepEqual(speciesNames, [
      'Human',
      'C. elegans',
      'Drosophila',
      'Yeast',
      'Mouse',
      'Arabidopsis',
    ]);
    for (const sp of LIBRARY_SPECIES_CATALOG) {
      assert.equal(sp.iconSvg.includes('<svg'), true, `Missing SVG icon for ${sp.name}`);
      assert.equal(sp.references.length >= 1, true, `Missing reference genomes for ${sp.name}`);
    }

    // 2. Human has hg37, hg38, CHM13
    const humanEntry = LIBRARY_SPECIES_CATALOG.find((s) => s.id === 'human');
    assert.deepEqual(
        Array.from(humanEntry.references.map((r) => r.id)),
        ['hg37', 'hg38', 'CHM13']);

    // 3. Since the initial preset uses `https://example.org/GRCh38.fa`, the Track Library
    //    must detect and default to Human -> hg38
    assert.equal(state.librarySpeciesId, 'human');
    assert.equal(state.libraryRefBySpecies.human, 'hg38');
    assert.equal(els.librarySpeciesLabel.textContent, 'Human');
    assert.equal(els.libraryRefLabel.textContent, 'hg38');
    assert.equal(els.librarySpeciesIcon.innerHTML.includes('<svg'), true);
    assert.equal(els.libraryRefIcon.innerHTML.includes('<svg'), true);
    assert.equal(els.libraryRefStatusBadge.textContent, 'Active');

    // 4. Opening the Species dropdown menu renders all 6 species with icons
    els.librarySpeciesBtn.click();
    assert.equal(els.librarySpeciesMenu.classList.contains('hidden'), false);
    assert.equal(els.librarySpeciesBtn.getAttribute('aria-expanded'), 'true');
    const speciesOptions = els.librarySpeciesMenu.querySelectorAll('.library-dropdown-option');
    assert.equal(speciesOptions.length, 6);

    // 5. Opening the Reference Genome dropdown menu for Human renders hg37, hg38, CHM13
    els.libraryRefBtn.click();
    assert.equal(els.librarySpeciesMenu.classList.contains('hidden'), true);
    assert.equal(els.libraryRefMenu.classList.contains('hidden'), false);
    const humanRefOptions = els.libraryRefMenu.querySelectorAll('.library-dropdown-option');
    assert.equal(humanRefOptions.length, 3);
    assert.deepEqual(
        Array.from(humanRefOptions.map((btn) => btn.getAttribute('data-ref-id'))),
        ['hg37', 'hg38', 'CHM13']);

    // 6. Selecting hg37 in the Track Library updates the Track Library dropdown and track cards
    //    (showing the 'hg37' shortname on each card) WITHOUT changing `state.fastaUri` until
    //    `Set Reference Genome` (`#btn-library-set-ref`) is clicked.
    const initialFastaUri = state.fastaUri;
    const setRefBtn = context.document.getElementById('btn-library-set-ref');
    assert.ok(setRefBtn, 'Expected #btn-library-set-ref button');
    assert.equal(setRefBtn.textContent.trim(), 'Set Reference Genome');

    const hg37Btn = humanRefOptions.find((btn) => btn.getAttribute('data-ref-id') === 'hg37');
    hg37Btn.click();
    assert.equal(state.libraryRefBySpecies.human, 'hg37');
    assert.equal(els.libraryRefLabel.textContent, 'hg37');
    assert.equal(els.libraryRefMenu.classList.contains('hidden'), true);
    // Active reference genome is NOT changed yet
    assert.equal(state.fastaUri, initialFastaUri);
    assert.equal(els.fastaUriInput.value, initialFastaUri);
    assert.equal(setRefBtn.classList.contains('is-current'), false);

    // Every rendered library track card displays the selected reference shortname ('hg37')
    let renderedCards = els.libraryTracksList.querySelectorAll('.library-track-card');
    assert.equal(renderedCards.length > 0, true);
    for (const card of renderedCards) {
      assert.equal(card.getAttribute('data-library-track-ref'), 'hg37');
    }
    const refBadges =
        els.libraryTracksList.querySelectorAll('.library-track-ref-badge');
    assert.equal(refBadges.length, renderedCards.length);
    for (const refBadge of refBadges) {
      assert.equal(refBadge.textContent.trim(), 'hg37');
    }
    const refNotes =
        els.libraryTracksList.querySelectorAll('.library-track-ref-note');
    assert.equal(refNotes.length, renderedCards.length);
    for (const refNote of refNotes) {
      assert.equal(refNote.textContent.includes('hg37'), true);
    }

    // Clicking 'Set Reference Genome' (`#btn-library-set-ref`) now updates `state.fastaUri` and `#fasta-uri-input`
    setRefBtn.click();
    assert.equal(
        state.fastaUri, 'gs://deepvariant/case-study-testdata/hs37d5.fa');
    assert.equal(
        els.fastaUriInput.value,
        'gs://deepvariant/case-study-testdata/hs37d5.fa');
    assert.equal(setRefBtn.classList.contains('is-current'), true);

    // 7. Selecting CHM13 updates the Track Library cards to 'CHM13' without changing `state.fastaUri` until Set Reference Genome is clicked
    context.selectLibraryReference('CHM13');
    assert.equal(state.libraryRefBySpecies.human, 'CHM13');
    assert.equal(els.libraryRefLabel.textContent, 'CHM13');
    assert.equal(
        state.fastaUri, 'gs://deepvariant/case-study-testdata/hs37d5.fa');
    renderedCards = els.libraryTracksList.querySelectorAll('.library-track-card');
    assert.equal(renderedCards[0].getAttribute('data-library-track-ref'), 'CHM13');
    setRefBtn.click();
    assert.equal(
        state.fastaUri,
        'https://hgdownload.soe.ucsc.edu/goldenPath/hs1/bigZips/hs1.2bit');

    // 8. Selecting C. elegans switches the Track Library species/reference to ce11 without changing `state.fastaUri` or `state.contig` until Set Reference Genome is clicked
    const prevContig = state.contig;
    context.selectLibrarySpecies('c_elegans');
    assert.equal(state.librarySpeciesId, 'c_elegans');
    assert.equal(els.librarySpeciesLabel.textContent, 'C. elegans');
    assert.equal(els.libraryRefLabel.textContent, 'ce11');
    assert.equal(
        state.fastaUri,
        'https://hgdownload.soe.ucsc.edu/goldenPath/hs1/bigZips/hs1.2bit');
    assert.equal(state.contig, prevContig);
    renderedCards = els.libraryTracksList.querySelectorAll('.library-track-card');
    assert.equal(renderedCards[0].getAttribute('data-library-track-ref'), 'ce11');
    setRefBtn.click();
    assert.equal(
        state.fastaUri.includes('20250625_c_elegans_WS283.genome.fa'), true);
    assert.equal(state.contig, 'I');

    // 9. When an external/custom FASTA is typed into `#fasta-uri-input`, `syncLibrarySelectorsFromActiveFasta`
    //    auto-detects the species & build (e.g. dm6 -> Drosophila)
    els.fastaUriInput.value = 'https://example.org/Drosophila_melanogaster.dm6.fa';
    context.applyCustomTrackInputs();
    assert.equal(state.librarySpeciesId, 'drosophila');
    assert.equal(state.libraryRefBySpecies.drosophila, 'dm6');
    assert.equal(els.librarySpeciesLabel.textContent, 'Drosophila');
    assert.equal(els.libraryRefLabel.textContent, 'dm6');
  });

  it('filters Track Library UCSC Conservation, GC BigWig, and Gene/Transcript (.bb / .bed) tracks by type pill and search box, renders UCSC attribution, and adds/removes tracks even when broken tracks exist', async () => {
    const env = createBrowserEnv();
    const {context, exports} = env;
    const {state, els, LIBRARY_SPECIES_CATALOG} = exports;

    await new Promise((r) => setTimeout(r, 20));

    // 0. Verify `.bb` / `.bigBed` track type inference and `BIGBED` badge label
    assert.equal(
        context.inferTrackTypeFromUri(
            'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb'),
        'bed');
    assert.equal(
        context.inferTrackTypeFromUri('local://gencodeV47.bigBed'),
        'bed');
    assert.equal(
        context.normalizeTrackType(
            'bb', 'https://example.org/genes.bb', false),
        'bed');
    assert.equal(
        context.getTrackBadgeLabel(
            'bed', 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb'),
        'BIGBED');

    // 1. Every reference across all 6 species has both verified BigWig tracks and Gene/BED tracks
    let totalTracks = 0;
    let totalBigWigTracks = 0;
    let totalGeneTracks = 0;
    for (const sp of LIBRARY_SPECIES_CATALOG) {
      for (const ref of sp.references) {
        assert.equal(
            Array.isArray(ref.tracks) && ref.tracks.length >= 2,
            true,
            `Expected >= 2 tracks for ${sp.name} (${ref.id})`);
        const refBigWigs = ref.tracks.filter((t) => t.type === 'bigwig');
        const refGenes = ref.tracks.filter((t) => t.type === 'bed');
        assert.equal(
            refBigWigs.length >= 1,
            true,
            `Expected >= 1 BigWig track for ${sp.name} (${ref.id})`);
        assert.equal(
            refGenes.length >= 1,
            true,
            `Expected >= 1 Gene/BED track for ${sp.name} (${ref.id})`);
        for (const tr of ref.tracks) {
          totalTracks += 1;
          if (tr.type === 'bigwig') totalBigWigTracks += 1;
          if (tr.type === 'bed') totalGeneTracks += 1;
          assert.equal(
              tr.path.startsWith('https://hgdownload.soe.ucsc.edu/') ||
                  tr.path.startsWith('s3://ngi-igenomes/') ||
                  tr.path.startsWith('https://raw.githubusercontent.com/') ||
                  tr.path.startsWith('https://media.githubusercontent.com/') ||
                  tr.path.startsWith('https://www.encodeproject.org/'),
              true,
              `Expected verified public HTTPS or AWS Open Data path for ${tr.id}: ${tr.path}`);
          assert.equal(
              Boolean(tr.attributionUrl && tr.attributionUrl.startsWith('https://')),
              true,
              `Expected HTTPS attributionUrl on ${tr.id}`);
          if (String(tr.source || '').includes('UCSC')) {
            assert.equal(
                tr.attributionUrl,
                'https://genome.ucsc.edu/index.html',
                `Expected UCSC attributionUrl to point to https://genome.ucsc.edu/index.html on ${tr.id}`);
          }
        }
      }
    }
    assert.equal(totalBigWigTracks, 32);
    assert.equal(totalGeneTracks, 29);
    assert.equal(totalTracks, 69);

    // 2. Active reference defaults to Human -> hg38
    assert.equal(state.librarySpeciesId, 'human');
    assert.equal(state.libraryRefBySpecies.human, 'hg38');
    const hg38Tracks = Array.from(context.getLibraryTracksForActiveReference());
    assert.equal(hg38Tracks.length, 19);
    assert.deepEqual(
        hg38Tracks.map((t) => t.id),
        [
          'hg38_mane_select',
          'hg38_gencode_v47',
          'hg38_phylop_100way',
          'hg38_phastcons_100way',
          'hg38_phylop_470way',
          'hg38_phastcons_470way',
          'hg38_gc5base',
          'hg38_hprc_decomposed_over3_vcf',
          'hg38_hprc_decomposed_all_vcf',
          'hg38_hprc_v21_sv',
          'hg38_hgsvc3_sv',
          'hg38_hprc_inserts_v1',
          'hg38_hprc_deletions_v1',
          'hg38_hprc_inversions_v1',
          'hg38_hprc_duplications_v1',
          'hg38_glimpse_gnomad_chr22_bcf',
          'hg38_glimpse_na12878_chr22_bcf',
          'hg38_encode_gm12878_re2g_bedpe',
          'hg38_encode_gm12878_hic_loops_bedpe',
        ]);
    assert.equal(
        els.libraryTracksList.querySelectorAll('.library-track-card').length,
        19);
    assert.equal(
        els.libraryUcscAttribution.classList.contains('hidden'),
        false);
    assert.equal(
        els.libraryTracksList.innerHTML.includes('UCSC Genome Browser'),
        true);
    assert.equal(
        els.libraryTracksList.innerHTML.includes('BIGBED'),
        true);
    assert.equal(
        els.libraryTracksList.innerHTML.includes('BCF'),
        true);
    assert.equal(
        els.libraryTracksList.innerHTML.includes('BEDPE'),
        true);

    // 3. Type filter pills filter the Track Library list (including Pangenome)
    context.setLibraryTypeFilter('pangenome');
    assert.equal(state.libraryTypeFilter, 'pangenome');
    const hg38PangenomeTracks = Array.from(context.getFilteredLibraryTracks());
    assert.equal(hg38PangenomeTracks.length, 8);
    assert.deepEqual(
        hg38PangenomeTracks.map((t) => t.id),
        [
          'hg38_hprc_decomposed_over3_vcf',
          'hg38_hprc_decomposed_all_vcf',
          'hg38_hprc_v21_sv',
          'hg38_hgsvc3_sv',
          'hg38_hprc_inserts_v1',
          'hg38_hprc_deletions_v1',
          'hg38_hprc_inversions_v1',
          'hg38_hprc_duplications_v1',
        ]);

    context.setLibraryTypeFilter('bigwig');
    assert.equal(state.libraryTypeFilter, 'bigwig');
    assert.equal(context.getFilteredLibraryTracks().length, 5);

    context.setLibraryTypeFilter('bed');
    assert.equal(state.libraryTypeFilter, 'bed');
    const hg38GeneTracks = Array.from(context.getFilteredLibraryTracks());
    assert.equal(hg38GeneTracks.length, 8);
    assert.deepEqual(
        hg38GeneTracks.slice(0, 2).map((t) => t.id),
        ['hg38_mane_select', 'hg38_gencode_v47']);

    context.setLibraryTypeFilter('vcf');
    assert.equal(state.libraryTypeFilter, 'vcf');
    const hg38VcfTracks = Array.from(context.getFilteredLibraryTracks());
    assert.equal(hg38VcfTracks.length, 4);
    assert.deepEqual(
        hg38VcfTracks.map((t) => t.id),
        [
          'hg38_hprc_decomposed_over3_vcf',
          'hg38_hprc_decomposed_all_vcf',
          'hg38_glimpse_gnomad_chr22_bcf',
          'hg38_glimpse_na12878_chr22_bcf',
        ]);

    context.setLibraryTypeFilter('bedpe');
    assert.equal(state.libraryTypeFilter, 'bedpe');
    const hg38BedpeTracks = Array.from(context.getFilteredLibraryTracks());
    assert.equal(hg38BedpeTracks.length, 2);
    assert.deepEqual(
        hg38BedpeTracks.map((t) => t.id),
        [
          'hg38_encode_gm12878_re2g_bedpe',
          'hg38_encode_gm12878_hic_loops_bedpe',
        ]);

    context.selectLibraryReference('hg37');
    context.setLibraryTypeFilter('seg');
    assert.equal(state.libraryTypeFilter, 'seg');
    const hg37SegTracks = Array.from(context.getFilteredLibraryTracks());
    assert.equal(hg37SegTracks.length, 2);
    assert.deepEqual(
        hg37SegTracks.map((t) => t.id),
        ['hg37_tcga_gbm_tp_seg', 'hg37_cptac_gbm_2021_seg']);
    context.selectLibraryReference('hg38');

    context.setLibraryTypeFilter('bam');
    assert.equal(context.getFilteredLibraryTracks().length, 0);
    assert.equal(
        els.libraryTracksList.innerHTML.includes(
            'No curated BAM / CRAM tracks'),
        true);

    context.setLibraryTypeFilter('all');
    assert.equal(context.getFilteredLibraryTracks().length, 19);

    // 4. Text search input filters by name, category, description, badge, or source
    context.setLibrarySearchQuery('MANE Select');
    assert.equal(els.btnClearLibrarySearch.classList.contains('hidden'), false);
    const maneMatches = Array.from(context.getFilteredLibraryTracks());
    assert.equal(maneMatches.length, 1);
    assert.equal(maneMatches[0].id, 'hg38_mane_select');

    context.setLibrarySearchQuery('PhyloP 100-way');
    const phyloMatches = Array.from(context.getFilteredLibraryTracks());
    assert.equal(phyloMatches.length, 1);
    assert.equal(phyloMatches[0].id, 'hg38_phylop_100way');
    assert.equal(
        els.libraryTracksList.querySelectorAll('.library-track-card').length,
        1);

    context.setLibrarySearchQuery('gc5Base');
    const gcMatches = Array.from(context.getFilteredLibraryTracks());
    assert.equal(gcMatches.length, 1);
    assert.equal(gcMatches[0].id, 'hg38_gc5base');

    // Clear search button resets query and shows all 19 tracks
    els.btnClearLibrarySearch.click();
    assert.equal(state.librarySearchQuery, '');
    assert.equal(els.btnClearLibrarySearch.classList.contains('hidden'), true);
    assert.equal(context.getFilteredLibraryTracks().length, 19);
    assert.equal(
        els.libraryTracksList.querySelectorAll('.library-track-card').length,
        19);

    // 5. Inject a broken/nonexistent track into `state.trackList` to verify adding/removing
    //    Library tracks still works cleanly when other tracks have errors
    state.trackList.splice(state.trackList.length - 1, 0, {
      id: 'broken_bed_track',
      type: 'bed',
      name: 'Broken BED Track',
      path: 'gs://nonexistent-bucket/broken.bed.gz',
      color: '',
      visible: true,
    });

    // Add `hg38_mane_select` (BigBed gene track), `hg38_phylop_100way`, and `hg38_gc5base`
    const addedMane = context.toggleLibraryTrack('hg38_mane_select', {
      skipFetch: true,
    });
    assert.equal(addedMane, true);
    assert.equal(
        context.isLibraryTrackAdded(hg38Tracks[0]),
        true,
        'Expected MANE Select to be marked as added');
    assert.equal(
        state.bedEntries.some((e) => e.uri === hg38Tracks[0].path),
        true,
        'Expected state.bedEntries to include MANE Select .bb URI');

    const addedPhylop = context.toggleLibraryTrack('hg38_phylop_100way', {
      skipFetch: true,
    });
    assert.equal(addedPhylop, true);
    assert.equal(
        context.isLibraryTrackAdded(hg38Tracks[2]),
        true,
        'Expected PhyloP 100-way to be marked as added');
    assert.equal(
        state.bigwigEntries.some((e) => e.uri === hg38Tracks[2].path),
        true,
        'Expected state.bigwigEntries to include PhyloP 100-way URI');

    const addedGc = context.toggleLibraryTrack('hg38_gc5base', {
      skipFetch: true,
    });
    assert.equal(addedGc, true);
    assert.equal(context.isLibraryTrackAdded(hg38Tracks[6]), true);

    // Trailing blank row must still be at the end of `state.trackList`
    const lastRow = state.trackList[state.trackList.length - 1];
    assert.equal(lastRow.path, '');

    // Toggling `hg38_phylop_100way` again removes it cleanly while keeping `hg38_mane_select` and `hg38_gc5base`
    const removedPhylop = context.toggleLibraryTrack('hg38_phylop_100way', {
      skipFetch: true,
    });
    assert.equal(removedPhylop, false);
    assert.equal(context.isLibraryTrackAdded(hg38Tracks[2]), false);
    assert.equal(context.isLibraryTrackAdded(hg38Tracks[0]), true);
    assert.equal(context.isLibraryTrackAdded(hg38Tracks[6]), true);
  });

  it('splits multi-filter VCF tokens, collects header filter IDs, and evaluates all VCF filter rules', () => {
    const env = createBrowserEnv();
    const {context} = env;

    // 1. Semicolon and comma multi-filter token splitting
    assert.deepEqual(
        Array.from(context.splitVcfVariantFilterTokens('PASS')), ['PASS']);
    assert.deepEqual(
        Array.from(context.splitVcfVariantFilterTokens('.')), ['PASS']);
    assert.deepEqual(
        Array.from(context.splitVcfVariantFilterTokens('')), ['PASS']);
    assert.deepEqual(
        Array.from(context.splitVcfVariantFilterTokens('PON;GERMLINE')),
        ['PON', 'GERMLINE']);
    assert.deepEqual(
        Array.from(context.splitVcfVariantFilterTokens('RefCall;LowGQ;PON')),
        ['RefCall', 'LowGQ', 'PON']);

    // 2. Header + excluded FILTER ID collection (`PASS` first, then header IDs split on `;`, then excluded IDs)
    const vTrack = {
      filter_ids: ['PON;GERMLINE', 'HEADER_ONLY_FILTER', 'RefCall;LowDepth'],
    };
    const trackItem = {vcfExcludedFilters: ['ExtraExcluded']};
    const collected = Array.from(context.collectVcfTrackFilterIds(vTrack, trackItem));
    assert.deepEqual(collected, [
      'PASS',
      'PON',
      'GERMLINE',
      'HEADER_ONLY_FILTER',
      'RefCall',
      'LowDepth',
      'ExtraExcluded',
    ]);

    // 3. Per-FILTER-ID exclusion on multi-filter variants (`PON;GERMLINE`)
    const passVar = {
      chrom: 'chr20',
      pos: 100,
      end_pos: 101,
      ref_allele: 'C',
      alt_allele: 'T',
      qual: '60',
      filter: 'PASS',
      variant_type: 'SNV',
      genotype: '0/1',
      gq: '55',
      dp: '40',
      vaf: '0.5',
      info_fields: {type: 'somatic', TLOD: '18.5', SOMATIC: 'true'},
      format_fields: {GT: '0/1', GQ: '55', DP: '40', VAF: '0.5'},
    };
    const multiFilterVar = {
      ...passVar,
      pos: 150,
      end_pos: 151,
      filter: 'PON;GERMLINE',
      info_fields: {type: 'germline', TLOD: '4.0'},
    };
    const refCallIndel = {
      ...passVar,
      pos: 200,
      end_pos: 201,
      ref_allele: 'A',
      alt_allele: 'ACGTACGT', // 7 bp insertion
      qual: '18',
      filter: 'RefCall',
      variant_type: 'Insertion',
      genotype: '1/1',
      gq: '15',
      dp: '12',
      vaf: '0.9',
      info_fields: {type: 'ref', TLOD: '1.1'},
      format_fields: {GT: '1/1', GQ: '15', DP: '12', VAF: '0.9'},
    };

    // Default trackItem: all variants pass
    assert.equal(context.evaluateVcfVariantFilter(passVar, {type: 'vcf'}), true);
    assert.equal(
        context.evaluateVcfVariantFilter(multiFilterVar, {type: 'vcf'}), true);
    assert.equal(
        context.evaluateVcfVariantFilter(refCallIndel, {type: 'vcf'}), true);

    // Excluding `'GERMLINE'` must filter out `PON;GERMLINE` while keeping `PASS` and `RefCall`
    const excludeGermline = {type: 'vcf', vcfExcludedFilters: ['GERMLINE']};
    assert.equal(context.evaluateVcfVariantFilter(passVar, excludeGermline), true);
    assert.equal(
        context.evaluateVcfVariantFilter(multiFilterVar, excludeGermline),
        false);
    assert.equal(
        context.evaluateVcfVariantFilter(refCallIndel, excludeGermline), true);

    // Excluding `'PASS'` filters out `PASS` while keeping `PON;GERMLINE`
    const excludePass = {type: 'vcf', vcfExcludedFilters: ['PASS']};
    assert.equal(context.evaluateVcfVariantFilter(passVar, excludePass), false);
    assert.equal(
        context.evaluateVcfVariantFilter(multiFilterVar, excludePass), true);

    // Preset `vcfFilterStatus: 'pass'` keeps only `PASS`
    assert.equal(
        context.evaluateVcfVariantFilter(
            passVar, {type: 'vcf', vcfFilterStatus: 'pass'}),
        true);
    assert.equal(
        context.evaluateVcfVariantFilter(
            multiFilterVar, {type: 'vcf', vcfFilterStatus: 'pass'}),
        false);

    // Preset `vcfFilterStatus: 'non_refcall'` excludes `RefCall` (even inside multi-token `PON;RefCall`)
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel, {type: 'vcf', vcfFilterStatus: 'non_refcall'}),
        false);
    assert.equal(
        context.evaluateVcfVariantFilter(
            {...multiFilterVar, filter: 'PON;RefCall'},
            {type: 'vcf', vcfFilterStatus: 'non_refcall'}),
        false);

    // Genotype filter (`het`, `hom_alt`, `hom_ref`)
    assert.equal(
        context.evaluateVcfVariantFilter(
            passVar, {type: 'vcf', vcfGenotypeFilter: 'het'}),
        true);
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel, {type: 'vcf', vcfGenotypeFilter: 'het'}),
        false);
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel, {type: 'vcf', vcfGenotypeFilter: 'hom_alt'}),
        true);

    // Numeric thresholds (`vcfMinQual`, `vcfMinDp`, `vcfMinGq`, `vcfMinAf`, `vcfMaxAf`, `vcfMinIndelBp`, `vcfMaxIndelBp`)
    assert.equal(
        context.evaluateVcfVariantFilter(passVar, {type: 'vcf', vcfMinQual: 50}),
        true);
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel, {type: 'vcf', vcfMinQual: 50}),
        false);
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel,
            {type: 'vcf', vcfMinIndelBp: 5, vcfMaxIndelBp: 10}),
        true);
    assert.equal(
        context.evaluateVcfVariantFilter(
            refCallIndel, {type: 'vcf', vcfMaxIndelBp: 4}),
        false);

    // INFO/type filter (`somatic`, `germline`, `ref`)
    assert.equal(
        context.evaluateVcfVariantFilter(
            passVar, {type: 'vcf', vcfInfoType: ['somatic']}),
        true);
    assert.equal(
        context.evaluateVcfVariantFilter(
            multiFilterVar, {type: 'vcf', vcfInfoType: ['somatic']}),
        false);

    // Custom INFO & FORMAT field rules
    const infoRuleTrack = {
      type: 'vcf',
      vcfInfoFilters: [
        {field: 'TLOD', field_type: 'Float', op: 'range', min: 10.0, max: null},
        {field: 'SOMATIC', field_type: 'Flag', op: 'flag_present'},
      ],
      vcfFormatFilters: [
        {field: 'GQ', field_type: 'Integer', op: 'range', min: 40, max: null},
      ],
    };
    assert.equal(context.evaluateVcfVariantFilter(passVar, infoRuleTrack), true);
    assert.equal(
        context.evaluateVcfVariantFilter(multiFilterVar, infoRuleTrack), false);

    // Resetting VCF track filters clears all active filters
    const dirtyItem = {
      type: 'vcf',
      vcfFilterStatus: 'pass',
      vcfExcludedFilters: ['PON'],
      vcfMinQual: 30,
      vcfInfoType: ['somatic'],
      vcfInfoFilters: infoRuleTrack.vcfInfoFilters,
    };
    assert.equal(context.hasActiveVcfFilters(dirtyItem), true);
    context.resetVcfTrackFilters(dirtyItem);
    assert.equal(context.hasActiveVcfFilters(dirtyItem), false);
  });

  it('keeps the sidebar Inspector / Config / Bookmarks tabs fixed above independently scrolling panes', () => {
    const rule = (selector) => {
      const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      const m = stylesCssSource.match(new RegExp(`\\n${escaped} \\{[^}]*\\}`));
      assert.ok(m, `Expected a ${selector} CSS rule`);
      return m[0];
    };
    // The sidebar shell does not scroll, so the tab bar (its first child)
    // always sits at the very top.
    const shell = rule('.inspector-panel-inner');
    assert.ok(/overflow:\s*hidden/.test(shell));
    assert.ok(/padding:\s*0;/.test(shell));
    assert.ok(
        /class="inspector-panel-inner"[^>]*>\s*(?:<!--[^>]*-->\s*)*<div class="sidebar-submenu-toolbar"/
            .test(indexHtmlSource));
    const toolbar = rule('.sidebar-submenu-toolbar');
    assert.strictEqual(/position:\s*sticky/.test(toolbar), false);
    assert.ok(/border-bottom:\s*1px solid/.test(toolbar));
    assert.ok(/background:\s*var\(--bg-surface\)/.test(toolbar));
    // Each pane scrolls on its own below the bar and has top padding so its
    // first row clears the bar.
    const pane = rule('.sidebar-pane');
    assert.ok(/overflow-y:\s*auto/.test(pane));
    assert.ok(/padding:\s*12px/.test(pane));
  });

  it('selects the exact clicked track in the Config sidebar and renders VCF FILTER ID chips and BigWig/BED/BAM sections', async () => {
    const env = createBrowserEnv();
    const {context, exports, mockRegionData} = env;
    const {state, els} = exports;

    await new Promise((r) => setTimeout(r, 20));
    state.data = structuredClone(mockRegionData);
    context.prepareTracksData(null, state.data);

    const configuredTracks = state.trackList.filter(
        (t) => t.type === 'coverage' || Boolean(t.path && t.path.trim()));
    assert.equal(
        configuredTracks.length >= 5,
        true,
        'Expected BAM, Coverage, VCF, BED, and BigWig tracks in state.trackList');

    const bamTrack = configuredTracks.find((t) => t.type === 'bam');
    const covTrack = configuredTracks.find((t) => t.type === 'coverage');
    const vcfTrack = configuredTracks.find((t) => t.type === 'vcf');
    const bedTrack = configuredTracks.find((t) => t.type === 'bed');
    const bwTrack = configuredTracks.find((t) => t.type === 'bigwig');

    // 1. Opening Config for the VCF track must select the VCF track (not reset to track 0)
    context.openTrackSettingsInSidebar(vcfTrack.id);
    assert.equal(state.activeSidebarTab, 'tracks');
    assert.equal(state.selectedSettingsTrackId, vcfTrack.id);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('Variant Call Filters'), true);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('vcf-filter-id-chips'), true);
    assert.equal(els.sidebarPaneTracks.innerHTML.includes('PON'), true);
    assert.equal(els.sidebarPaneTracks.innerHTML.includes('GERMLINE'), true);

    // 2. Opening Config for the BigWig track must render Signal Track Info without throwing
    context.openTrackSettingsInSidebar(bwTrack.id);
    assert.equal(state.selectedSettingsTrackId, bwTrack.id);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('Signal Track Info'), true);

    // 3. Opening Config for the BED track must render BED12 Exons + Introns info
    context.openTrackSettingsInSidebar(bedTrack.id);
    assert.equal(state.selectedSettingsTrackId, bedTrack.id);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('BED12 Exons + Introns'),
        true);

    // 4. Opening Config for Coverage and BAM tracks
    context.openTrackSettingsInSidebar(covTrack.id);
    assert.equal(state.selectedSettingsTrackId, covTrack.id);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('Splice Junction Bands'), true);

    context.openTrackSettingsInSidebar(bamTrack.id);
    assert.equal(state.selectedSettingsTrackId, bamTrack.id);
    assert.equal(
        els.sidebarPaneTracks.innerHTML.includes('Color Reads By'), true);
  });

  it('always shows the companion Coverage toggle above the splice junction options and dims the junction threshold while Coverage is hidden',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, mockRegionData} = env;
       const {state, els} = exports;

       await new Promise((r) => setTimeout(r, 20));
       state.data = structuredClone(mockRegionData);
       context.prepareTracksData(null, state.data);

       const bamTrack = state.trackList.find((t) => t.type === 'bam');
       const covTrack = state.trackList.find((t) => t.type === 'coverage');
       assert.ok(bamTrack && covTrack);
       bamTrack.showSpliceJunctions = true;
       covTrack.showSpliceJunctions = true;
       covTrack.hidden = false;
       state.collapsedConfigSections = {};

       const renderBamConfig = () => {
         context.openTrackSettingsInSidebar(bamTrack.id);
         context.renderTrackSettingsPane();
         return els.sidebarPaneTracks.innerHTML;
       };

       // Splice junctions on, Coverage visible: toggle sits above the splice
       // options (not below the threshold block) and nothing is dimmed.
       const shownHtml = renderBamConfig();
       const covIdx = shownHtml.indexOf('id="sidebar-bam-show-cov"');
       const sjIdx =
           shownHtml.indexOf('id="sidebar-bam-show-splice-junctions"');
       const thresholdIdx = shownHtml.indexOf('id="sidebar-bam-min-sj-group"');
       assert.ok(covIdx > 0 && sjIdx > 0 && thresholdIdx > 0);
       assert.ok(covIdx < sjIdx && sjIdx < thresholdIdx);
       assert.strictEqual(
           shownHtml.includes('track-settings-field-group is-disabled'), false);
       assert.strictEqual(shownHtml.includes('reads only'), false);

       // Coverage hidden: toggle still present, threshold block dimmed and
       // disabled, splice checkbox labelled as affecting reads only.
       covTrack.hidden = true;
       const hiddenHtml = renderBamConfig();
       assert.ok(hiddenHtml.includes('id="sidebar-bam-show-cov"'));
       assert.ok(
           hiddenHtml.includes('track-settings-field-group is-disabled'));
       assert.ok(hiddenHtml.includes('Coverage track hidden'));
       assert.ok(hiddenHtml.includes('reads only'));

       // Splice junctions off: the Coverage toggle is still shown.
       bamTrack.showSpliceJunctions = false;
       covTrack.showSpliceJunctions = false;
       const sjOffHtml = renderBamConfig();
       assert.ok(sjOffHtml.includes('id="sidebar-bam-show-cov"'));
       assert.strictEqual(
           sjOffHtml.includes('id="sidebar-bam-min-sj-group"'), false);
     });

  it('packs VCF variants, BED12 intervals, BAM reads, Quick Consensus, splice junctions, and renders canvases + YAML export', async () => {
    const env = createBrowserEnv();
    const {context, exports, createdBlobUrls, mockRegionData} = env;
    const {state} = exports;

    await new Promise((r) => setTimeout(r, 20));
    state.data = structuredClone(mockRegionData);
    context.prepareTracksData(null, state.data);

    // 1. VCF multi-row packing: overlapping variants get packed into distinct rows without mutating shared source objects
    const vcfVars = state.data.vcf_tracks[0].variants;
    const packedVcf =
        context.packVcfVariantsIntoRows(vcfVars, 10000100, 10000200, null);
    assert.equal(packedVcf.visVariants.length, 3);
    assert.equal(packedVcf.numRows >= 1, true);

    // 2. Pileup layout cache key updates immediately when `vcfExcludedFilters` changes
    const vcfItem = state.trackList.find((t) => t.type === 'vcf');
    const layoutBefore = context.computePileupLayout(state.data);
    vcfItem.vcfExcludedFilters = ['PON', 'RefCall'];
    context.invalidatePileupCache();
    const layoutAfter = context.computePileupLayout(state.data);
    assert.notEqual(layoutBefore, layoutAfter);

    // 3. Quick Consensus VAF filter suppresses low-VAF noise (<15%) while keeping real high-VAF variants (50%)
    const qcReads = [
      {
        pos: 100,
        end_pos: 120,
        mismatches: [
          {pos: 105, read_base: 'T', ref_base: 'C', qual: 35}, // 10/20 = 50% VAF (keep)
          {pos: 110, read_base: 'A', ref_base: 'G', qual: 30}, // 1/20 = 5% VAF (suppress)
        ],
        insertions: [{pos: 108, length: 1, bases: 'A'}], // 1/20 = 5% VAF (suppress)
        deletions: [{start: 112, end: 113, length: 1, bases: 'T'}], // 1/20 = 5% VAF (suppress)
      },
      {
        pos: 100,
        end_pos: 120,
        mismatches: [
          {pos: 105, read_base: 'T', ref_base: 'C', qual: 35}, // 2nd supporting read
        ],
        insertions: [],
        deletions: [],
      },
    ];
    const qcCov = [];
    for (let p = 100; p <= 120; p++) {
      if (p === 105) {
        qcCov.push({pos: p, depth: 20, c: 10, t: 10});
      } else if (p === 108) {
        qcCov.push({pos: p, depth: 20, c: 20, ins: 1});
      } else if (p === 110) {
        qcCov.push({pos: p, depth: 20, c: 19, a: 1});
      } else if (p === 112) {
        qcCov.push({pos: p, depth: 20, c: 19, del: 1});
      } else {
        qcCov.push({pos: p, depth: 20, c: 20});
      }
    }
    const qcFilter = context.buildQuickConsensusFilter(
        {reads: qcReads, coverage: qcCov},
        'C'.repeat(25),
        100,
        100,
        120,
        15);
    assert.equal(qcFilter.passSnvPosSet.has(105), true);
    assert.equal(qcFilter.passSnvPosSet.has(110), false);
    assert.equal(qcFilter.passInsPosSet.has(108), false);
    assert.equal(qcFilter.isDelSpanPassing(112, 113), false);

    // 4. SAM flag & pair orientation decoding
    const flagBits = Array.from(context.decodeSamFlagBits(99)); // paired, proper pair, mate reverse, first in pair
    assert.equal(flagBits.some((b) => b.bit === 0x1), true);
    assert.equal(flagBits.some((b) => b.bit === 0x2), true);
    const pairInfo = context.getReadPairOrientationInfo({
      flag: 99,
      is_paired: true,
      is_proper_pair: true,
      is_reverse: false,
      pos: 1000,
      end_pos: 1150,
      mate_pos: 1200,
      insert_size: 350,
    });
    assert.equal(pairInfo.pairCode, 'LR');
    assert.equal(pairInfo.isProperPair, true);

    // 5. Splice junction arc layout keeps all arcs/pills below the top header band (`covY + 23`)
    const proj = context.buildCoordProjector(112, 800);
    const arcs = Array.from(context.layoutSpliceJunctionArcs(
        [
          {start: 10000120, end: 10000180, count: 12, strand: '+'},
          {start: 10000130, end: 10000190, count: 5, strand: '+'},
        ],
        proj,
        112,
        800,
        50,
        74,
        null));
    assert.equal(arcs.length, 2);
    for (const arc of arcs) {
      assert.equal(arc.pillY - arc.ph / 2 >= 50 + 23, true);
    }

    // 6. BED12 multi-row packing and double-click exon drill-down (`zoomToBedElement`)
    const packedBed = context.packBedIntervalsIntoRows(
        [
          {pos: 100, end_pos: 300, name: 'GeneA'},
          {pos: 150, end_pos: 350, name: 'GeneB'},
        ],
        0,
        500);
    assert.equal(packedBed.numRows, 2);

    const bedGene = state.data.bed_tracks[0].intervals[0];
    // First double-click zooms to full gene `[10000111, 10000260]`
    context.zoomToBedElement(bedGene, 10000125);
    assert.equal(state.start, 10000111);
    assert.equal(state.end, 10000260);
    // Second double-click while already on the full gene drills into exon 1 `[10000110, 10000140)` -> 1-based `[10000111, 10000140]`
    context.zoomToBedElement(bedGene, 10000125);
    assert.equal(state.start, 10000111);
    assert.equal(state.end, 10000140);

    // 7. Full canvas render (`renderAllCanvases`) executes cleanly across all track types
    assert.doesNotThrow(() => context.renderAllCanvases());

    // 8. Exporting YAML (`exportCurrentTracksYaml`) includes `vcf_excluded_filters`
    context.exportCurrentTracksYaml();
    assert.equal(createdBlobUrls.length >= 1, true);
    const exportedYaml = await createdBlobUrls[createdBlobUrls.length - 1].text();
    assert.equal(
        exportedYaml.includes('vcf_excluded_filters: "PON,RefCall"'), true);

    // 9. Large (> 64 MiB) local `.gtf.gz` / `.gff3.gz` / `.bed.gz` files prompt for a companion `.tbi` / `.csi` index
    state.localFilesMap.set('gencode.v47.annotation.gtf.gz', {
      name: 'gencode.v47.annotation.gtf.gz',
      size: 70 * 1024 * 1024,
    });
    const missingGtfIdx = context.getMissingLocalCompanionIndexInfo(
        'local://gencode.v47.annotation.gtf.gz');
    assert.notEqual(missingGtfIdx, null);
    assert.equal(missingGtfIdx.shortBadge, '.tbi');
    assert.equal(
        context.isLocalUriReadyForQuery(
            'local://gencode.v47.annotation.gtf.gz'),
        false);

    // Adding the companion `.tbi` file resolves the missing index check
    state.localFilesMap.set('gencode.v47.annotation.gtf.gz.tbi', {
      name: 'gencode.v47.annotation.gtf.gz.tbi',
      size: 512 * 1024,
    });
    assert.equal(
        context.getMissingLocalCompanionIndexInfo(
            'local://gencode.v47.annotation.gtf.gz'),
        null);
    assert.equal(
        context.isLocalUriReadyForQuery(
            'local://gencode.v47.annotation.gtf.gz'),
        true);

    // 10. Keyboard shortcuts `=` / `+` (Zoom In 2x) and `-` / `_` (Zoom Out 2x)
    state.start = 10000101;
    state.end = 10000300; // 200 bp span
    context.syncViewFromStartEnd();
    context.window.dispatchEvent({
      type: 'keydown',
      key: '=',
      target: context.document.body,
    });
    assert.equal(state.end - state.start + 1, 100); // Zoomed in 2x to 100 bp
    context.window.dispatchEvent({
      type: 'keydown',
      key: '+',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(state.end - state.start + 1, 50); // Zoomed in 2x to 50 bp
    context.window.dispatchEvent({
      type: 'keydown',
      key: '-',
      target: context.document.body,
    });
    assert.equal(state.end - state.start + 1, 100); // Zoomed out 2x to 100 bp
    context.window.dispatchEvent({
      type: 'keydown',
      key: '_',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(state.end - state.start + 1, 200); // Zoomed out 2x to 200 bp

    // Typing `-` or `=` inside an `<input>` or holding Ctrl/Cmd does not trigger zoom
    const locusInputEl = context.document.getElementById('locus-input');
    context.window.dispatchEvent({
      type: 'keydown',
      key: '-',
      target: locusInputEl,
    });
    assert.equal(state.end - state.start + 1, 200);
    context.window.dispatchEvent({
      type: 'keydown',
      key: '=',
      ctrlKey: true,
      target: context.document.body,
    });
    assert.equal(state.end - state.start + 1, 200);

    // 11. Keyboard shortcuts `ArrowUp` / `ArrowDown` glide `#pileup-scroll-container` vertically,
    // and `Shift + ArrowUp` / `Shift + ArrowDown` jump between tracks
    const pileupScrollEl =
        context.document.getElementById('pileup-scroll-container');
    pileupScrollEl.scrollTop = 0;
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowDown',
      target: context.document.body,
    });
    assert.equal(pileupScrollEl.scrollTop, 80);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowUp',
      target: context.document.body,
    });
    assert.equal(pileupScrollEl.scrollTop, 0);

    // `Shift + ArrowDown` and `Shift + ArrowUp` jump directly between track `startY` positions
    const layoutForTracks = context.computePileupLayout(state.data);
    assert.equal(layoutForTracks.sections.length >= 3, true);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowDown',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(
        pileupScrollEl.scrollTop, layoutForTracks.sections[1].startY);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowDown',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(
        pileupScrollEl.scrollTop, layoutForTracks.sections[2].startY);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowUp',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(
        pileupScrollEl.scrollTop, layoutForTracks.sections[1].startY);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowUp',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(pileupScrollEl.scrollTop, 0);

    // Pressing `ArrowDown` inside an `<input>` does not scroll the tracks window
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'ArrowDown',
      target: locusInputEl,
    });
    assert.equal(pileupScrollEl.scrollTop, 0);

    // 12. Clicking `Jump to Mate` pins the mate read and keeps the button label as `Jump to Mate`
    const bamReads = state.data.bam_tracks[0].data.reads;
    const read1 = bamReads[0]; // read_1 at pos 10000100, mate_pos 10000250, flag 99
    const mateRead = {
      read_name: 'read_1',
      flag: 147,
      pos: 10000250,
      end_pos: 10000370,
      mapq: 60,
      is_reverse: true,
      is_paired: true,
      is_proper_pair: true,
      is_duplicate: false,
      is_supplementary: false,
      mate_pos: 10000100,
      insert_size: -250,
      haplotype: 1,
      phase_set: 10000000,
      edit_distance: 0,
      read_group: 'rg1',
      aux_tags: {HP: '1', AS: '240'},
      has_methylation: false,
      base_mods: [],
      cigar_summary: '120M',
      read_len: 120,
      left_soft_clip: 0,
      left_soft_clip_bases: '',
      right_soft_clip: 0,
      right_soft_clip_bases: '',
      spans: [{start: 10000250, end: 10000370}],
      mismatches: [],
      insertions: [],
      deletions: [],
      ref_skips: [],
    };
    bamReads.push(mateRead);
    state.data.bam_tracks[0].data._allReads = bamReads.slice();

    state.selectedItem = {type: 'read', data: read1};
    context.renderSelectionCard();
    const selDetailsEl = context.document.getElementById('selection-details');
    assert.equal(
        selDetailsEl.querySelector('.sam-pair-mate-jump-btn'), null,
        'Paired-read diagram must not render a separate Jump to Mate button');
    assert.equal(selDetailsEl.innerHTML.includes('Jump to Mate'), false);
    let jumpMateSeg = selDetailsEl.querySelector('[data-mate-pos]');
    assert.notEqual(jumpMateSeg, null);
    assert.equal(jumpMateSeg.tagName, 'G');
    assert.equal(jumpMateSeg.classList.contains('is-mate-link'), true);
    assert.equal(jumpMateSeg.textContent.includes('MATE'), true);
    assert.equal(jumpMateSeg.textContent.includes('10,000,251'), true);

    // Clicking the clickable MATE segment on R1 pins R2 (`mateRead`) and
    // switches the clickable MATE segment to R1 (`10,000,101`)
    jumpMateSeg.click();
    assert.equal(state.selectedItem.type, 'read');
    assert.equal(state.selectedItem.data.pos, 10000250);
    jumpMateSeg = selDetailsEl.querySelector('[data-mate-pos]');
    assert.notEqual(jumpMateSeg, null);
    assert.equal(jumpMateSeg.tagName, 'G');
    assert.equal(jumpMateSeg.classList.contains('is-mate-link'), true);
    assert.equal(jumpMateSeg.textContent.includes('MATE'), true);
    assert.equal(jumpMateSeg.textContent.includes('10,000,101'), true);

    // Clicking the clickable MATE segment on R2 jumps back and pins R1 (`pos: 10000100`)
    jumpMateSeg.click();
    assert.equal(state.selectedItem.data.pos, 10000100);

    // 13. Keyboard Shortcuts Help Dialog (`?` / `Shift + /` and `Escape`), version badges (`v0.2.0`), and `,`/`<` + `.`/`>` panel toggles
    assert.equal(context.window.SPINDLE_VERSION, '0.2.0');
    assert.equal(
        context.document.getElementById('debug-toggle-version').textContent,
        'v0.2.0');
    assert.equal(
        context.document.getElementById('debug-popover-title').textContent,
        'Spindle Genome Browser v0.2.0 Info');
    assert.equal(
        context.document.getElementById('shortcuts-version-pill').textContent,
        'Spindle v0.2.0');
    const shortcutsModalEl =
        context.document.getElementById('keyboard-shortcuts-modal');
    const debugPopoverEl =
        context.document.getElementById('debug-inspector-popover');
    const debugToggleBtn =
        context.document.getElementById('btn-debug-toggle');
    const shortcutsBtnEl =
        context.document.getElementById('btn-keyboard-shortcuts');
    assert.ok(shortcutsBtnEl, 'Expected #btn-keyboard-shortcuts inside Info popover');
    assert.equal(shortcutsBtnEl.classList.contains('debug-shortcuts-btn'), true);
    assert.equal(shortcutsModalEl.classList.contains('hidden'), true);

    // Opening the lower-left Info popover and clicking 'Keyboard Shortcuts' closes the popover and opens the modal
    debugToggleBtn.click();
    assert.equal(debugPopoverEl.classList.contains('hidden'), false);
    shortcutsBtnEl.click();
    assert.equal(debugPopoverEl.classList.contains('hidden'), true);
    assert.equal(shortcutsModalEl.classList.contains('hidden'), false);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'Escape',
      target: context.document.body,
    });
    assert.equal(shortcutsModalEl.classList.contains('hidden'), true);

    context.window.dispatchEvent({
      type: 'keydown',
      key: '?',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(shortcutsModalEl.classList.contains('hidden'), false);
    context.window.dispatchEvent({
      type: 'keydown',
      key: 'Escape',
      target: context.document.body,
    });
    assert.equal(shortcutsModalEl.classList.contains('hidden'), true);

    const prevLibOpen = Boolean(state.trackLibraryOpen);
    context.window.dispatchEvent({
      type: 'keydown',
      key: ',',
      shiftKey: false,
      target: context.document.body,
    });
    assert.equal(Boolean(state.trackLibraryOpen), !prevLibOpen);
    context.window.dispatchEvent({
      type: 'keydown',
      key: '<',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(Boolean(state.trackLibraryOpen), prevLibOpen);

    const prevSidebarCollapsed = Boolean(state.sidebarCollapsed);
    const workspaceGridEl = context.document.getElementById('workspace-grid');
    const inspectorPanelEl = context.document.getElementById('inspector-panel');
    assert.ok(workspaceGridEl);
    assert.ok(inspectorPanelEl);
    assert.ok(
        indexHtmlSource.includes('<div class="inspector-panel-inner">'),
        'Right sidebar should wrap content in .inspector-panel-inner for fixed-width slide animation');
    assert.ok(
        stylesCssSource.includes('.inspector-panel-inner') &&
            stylesCssSource.includes('translateX(8px)'),
        'Right sidebar CSS should animate .inspector-panel-inner with translateX(8px)');
    context.window.dispatchEvent({
      type: 'keydown',
      key: '.',
      shiftKey: false,
      target: context.document.body,
    });
    assert.equal(Boolean(state.sidebarCollapsed), !prevSidebarCollapsed);
    assert.equal(
        workspaceGridEl.classList.contains('sidebar-collapsed'),
        Boolean(state.sidebarCollapsed));
    assert.equal(
        inspectorPanelEl.classList.contains('is-open'),
        !state.sidebarCollapsed);
    assert.equal(
        inspectorPanelEl.getAttribute('aria-hidden'),
        String(Boolean(state.sidebarCollapsed)));
    context.window.dispatchEvent({
      type: 'keydown',
      key: '>',
      shiftKey: true,
      target: context.document.body,
    });
    assert.equal(Boolean(state.sidebarCollapsed), prevSidebarCollapsed);
    assert.equal(
        workspaceGridEl.classList.contains('sidebar-collapsed'),
        Boolean(state.sidebarCollapsed));
    assert.equal(
        inspectorPanelEl.classList.contains('is-open'),
        !state.sidebarCollapsed);
    assert.equal(
        inspectorPanelEl.getAttribute('aria-hidden'),
        String(Boolean(state.sidebarCollapsed)));
  });

  it('collapses same-name BED / Gene intervals across 3 zoom tiers and supports Auto/Collapsed/Expanded modes', async () => {
    const env = createBrowserEnv();
    const {context, exports, mockRegionData} = env;
    const {state} = exports;

    await new Promise((r) => setTimeout(r, 20));
    state.data = structuredClone(mockRegionData);
    context.prepareTracksData(null, state.data);

    const collapseFn =
        context.collapseBedIntervalsByName ||
        context.window.collapseBedIntervalsByName;
    assert.equal(typeof collapseFn, 'function');

    // 1. Overlapping gene isoforms merge into a single multi-exon locus
    const isoforms = [
      {
        chrom: 'chr17',
        pos: 43044294,
        end_pos: 43125483,
        name: 'BRCA1',
        score: '1000',
        strand: '-',
        thick_start: 43045677,
        thick_end: 43124096,
        blocks: [
          [43044294, 43045802],
          [43047642, 43047703],
          [43124016, 43125483],
        ],
        gene_id: 'ENSG00000012048.23',
        transcript_id: 'ENST00000357654.9',
      },
      {
        chrom: 'chr17',
        pos: 43044294,
        end_pos: 43170245,
        name: 'BRCA1',
        score: '1000',
        strand: '-',
        thick_start: 43045677,
        thick_end: 43168900,
        blocks: [
          [43044294, 43045802],
          [43091434, 43094860],
          [43170000, 43170245],
        ],
        gene_id: 'ENSG00000012048.23',
        transcript_id: 'ENST00000471181.7',
      },
    ];
    const mergedIso = collapseFn(isoforms);
    assert.equal(mergedIso.length, 1);
    assert.equal(mergedIso[0].name, 'BRCA1');
    assert.equal(mergedIso[0].pos, 43044294);
    assert.equal(mergedIso[0].end_pos, 43170245);
    assert.equal(mergedIso[0].thick_start, 43045677);
    assert.equal(mergedIso[0].thick_end, 43168900);
    assert.equal(mergedIso[0]._mergedCount, 2);
    assert.deepEqual(JSON.parse(JSON.stringify(mergedIso[0].blocks)), [
      [43044294, 43045802],
      [43047642, 43047703],
      [43091434, 43094860],
      [43124016, 43125483],
      [43170000, 43170245],
    ]);
    assert.deepEqual(
        JSON.parse(JSON.stringify(mergedIso[0]._mergedTranscripts)), [
          'ENST00000357654.9',
          'ENST00000471181.7',
        ]);

    // 2. Blockless BED4/6 exon rows of the same gene merge into multi-block gene
    // where `_mergedCount` counts isoform chains (1 when non-overlapping, 2 when an
    // overlapping alternative exon is present), rather than counting exons.
    const exonRows = [
      {chrom: 'chr20', pos: 10000100, end_pos: 10000250, name: 'JAG1', strand: '-', blocks: []},
      {chrom: 'chr20', pos: 10001500, end_pos: 10001700, name: 'JAG1', strand: '-', blocks: []},
      {chrom: 'chr20', pos: 10004200, end_pos: 10004600, name: 'JAG1', strand: '-', blocks: []},
    ];
    const mergedExons = collapseFn(exonRows);
    assert.equal(mergedExons.length, 1);
    assert.equal(mergedExons[0]._mergedCount, 1);
    assert.deepEqual(JSON.parse(JSON.stringify(mergedExons[0].blocks)), [
      [10000100, 10000250],
      [10001500, 10001700],
      [10004200, 10004600],
    ]);
    const withAltExon = [
      ...exonRows,
      {chrom: 'chr20', pos: 10001550, end_pos: 10001800, name: 'JAG1', strand: '-', blocks: []},
    ];
    const mergedAltExons = collapseFn(withAltExon);
    assert.equal(mergedAltExons.length, 1);
    assert.equal(mergedAltExons[0]._mergedCount, 2);

    // 3. Distant repeats separated by another feature remain distinct
    const repeats = [
      {chrom: 'chr20', pos: 10000100, end_pos: 10000400, name: 'AluY', strand: '+', blocks: []},
      {chrom: 'chr20', pos: 10001000, end_pos: 10001500, name: 'L1HS', strand: '-', blocks: []},
      {chrom: 'chr20', pos: 10002500, end_pos: 10002800, name: 'AluY', strand: '+', blocks: []},
    ];
    assert.equal(collapseFn(repeats).length, 3);

    // 4. 3-tier layout behavior in computePileupLayout
    const bedTrackItem = state.trackList.find((t) => t.type === 'bed');
    assert.ok(bedTrackItem, 'Expected a BED track in state.trackList');
    const bedDataTrack = state.data.bed_tracks.find(
      (d) => d.uri === bedTrackItem.path,
    );
    assert.ok(bedDataTrack, 'Expected matching bed_tracks entry');
    bedDataTrack.intervals = [
      {
        chrom: 'chr20',
        pos: 10001000,
        end_pos: 10018000,
        name: 'JAG1',
        strand: '-',
        blocks: [[10001000, 10002000], [10017000, 10018000]],
        transcript_id: 'ENST00000254958.10',
      },
      {
        chrom: 'chr20',
        pos: 10001000,
        end_pos: 10019500,
        name: 'JAG1',
        strand: '-',
        blocks: [[10001000, 10002000], [10009000, 10010000], [10019000, 10019500]],
        transcript_id: 'ENST00000423891.6',
      },
      {
        chrom: 'chr20',
        pos: 10001200,
        end_pos: 10018000,
        name: 'JAG1',
        strand: '-',
        blocks: [[10001200, 10002000], [10017000, 10018000]],
        transcript_id: 'ENST00000539812.2',
      },
    ];
    bedDataTrack.bins = [
      {start: 10000000, end: 10250000, count: 3, covered_bp: 18500, is_approx: false},
    ];

    // Tier 1: Zoomed in (25 kb window < 100 kb) in 'auto' mode -> Expanded (3 isoforms)
    bedTrackItem.bedDisplayMode = 'auto';
    state.viewStart0 = 10000000;
    state.viewEnd0 = 10025000;
    context.invalidatePileupCache();
    let layout = context.computePileupLayout(state.data);
    let bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.ok(bedSec);
    assert.equal(bedSec.hasBedBins, false);
    assert.equal(bedSec.isCollapsedView, false);
    assert.equal(bedSec.packedIntervals.length, 3);

    // Tier 1 with 'collapsed' mode -> Collapsed into 1 merged JAG1 block
    bedTrackItem.bedDisplayMode = 'collapsed';
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.hasBedBins, false);
    assert.equal(bedSec.isCollapsedView, true);
    assert.equal(bedSec.packedIntervals.length, 1);
    assert.equal(bedSec.packedIntervals[0]._mergedCount, 3);

    // Tier 2: Intermediate zoom (250 kb window, 100 kb - 5 Mb) in 'auto' mode ->
    // stays in collapsed gene block mode (NOT density histogram!)
    bedTrackItem.bedDisplayMode = 'auto';
    state.viewStart0 = 10000000;
    state.viewEnd0 = 10250000;
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.hasBedBins, false);
    assert.equal(bedSec.isCollapsedView, true);
    assert.equal(bedSec.packedIntervals.length, 1);
    assert.equal(bedSec.packedIntervals[0].name, 'JAG1');
    assert.equal(bedSec.packedIntervals[0]._mergedCount, 3);

    // Tier 2 with 'expanded' mode -> shows all 3 isoforms even at 250 kb
    bedTrackItem.bedDisplayMode = 'expanded';
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.hasBedBins, false);
    assert.equal(bedSec.isCollapsedView, false);
    assert.equal(bedSec.packedIntervals.length, 3);

    // Tier 3a: Macro zoom (6 Mb window >= 1 Mb) with sparse features (<= 1,000) ->
    // Compact 3px horizontal micro-bars instead of binned histogram!
    bedTrackItem.bedDisplayMode = 'auto';
    state.viewStart0 = 10000000;
    state.viewEnd0 = 16000000;
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.hasBedBins, false);
    assert.equal(bedSec.isCompactMicroBed, true);
    assert.equal(bedSec.bedBarH, 3);
    assert.equal(bedSec.bedRowPitch, 5);
    assert.equal(bedSec.packedIntervals.length, 1);

    // Tier 3b: Macro zoom when intervals are empty (`[]`, e.g. > 768 KiB dense BigBed) ->
    // falls back to binned density histogram!
    const savedMacroIvs = bedDataTrack.intervals;
    bedDataTrack.intervals = [];
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.hasBedBins, true);
    bedDataTrack.intervals = savedMacroIvs;

    // 5. Blockless exon BEDs in 'expanded' mode chain non-overlapping exons into
    // isoform rows with `blocks` so intronic connectors are still drawn
    const chainFn = context.window.chainBlocklessExonIntervals;
    assert.equal(typeof chainFn, 'function');
    const chained = chainFn([
      {chrom: 'chr20', pos: 10000100, end_pos: 10000250, name: 'SNAP25', strand: '+', blocks: []},
      {chrom: 'chr20', pos: 10001500, end_pos: 10001700, name: 'SNAP25', strand: '+', blocks: []},
      {chrom: 'chr20', pos: 10001550, end_pos: 10001800, name: 'SNAP25', strand: '+', blocks: []},
      {chrom: 'chr20', pos: 10004200, end_pos: 10004600, name: 'SNAP25', strand: '+', blocks: []},
    ]);
    assert.equal(chained.length, 2, 'Overlapping alternative blockless exons split into 2 isoform chains');
    assert.deepEqual(JSON.parse(JSON.stringify(chained[0].blocks)), [
      [10000100, 10000250],
      [10001500, 10001700],
      [10004200, 10004600],
    ]);
    assert.deepEqual(JSON.parse(JSON.stringify(chained[1].blocks)), [
      [10001550, 10001800],
    ]);

    // 6. Feature Display Mode section in Config sidebar uses standard pill aesthetic
    bedTrackItem.bedDisplayMode = 'auto';
    context.openTrackSettingsInSidebar(bedTrackItem.id);
    const paneHtml = exports.els.sidebarPaneTracks.innerHTML;
    assert.ok(
      paneHtml.includes('class="track-settings-pill-grid cols-4"') &&
          paneHtml.includes('class="track-settings-pill-grid cols-3"'),
      'Expected 4-column Feature Display Mode pill grid and 3-column Histogram Threshold pill grid',
    );
    assert.ok(
      paneHtml.includes('data-ts-action="bed-display-mode" data-val="auto"') &&
          paneHtml.includes(
              'data-ts-action="bed-display-mode" data-val="histogram"') &&
          paneHtml.includes(
              'data-ts-action="bed-hist-threshold" data-val="1000"'),
      'Expected Auto/Histogram display pills and Histogram Threshold pill buttons',
    );
    assert.ok(
      paneHtml.includes('<span>Auto</span>'),
      'Expected Auto pill button label to be "Auto"',
    );
    assert.ok(
      paneHtml.includes('<strong>Auto</strong> shows all isoforms with intronic connectors when zoomed in'),
      'Expected descriptive hint below Feature Display Mode pills',
    );
    assert.ok(
      paneHtml.includes('data-ts-action="bed-value-mode" data-val="auto"'),
      'Expected Auto value mode pill button',
    );
    assert.ok(
      paneHtml.includes('data-ts-action="bed-value-mode" data-val="heatmap"'),
      'Expected Heatmap value mode pill button',
    );
    assert.ok(
      paneHtml.includes('data-ts-action="bed-value-mode" data-val="signal"'),
      'Expected Signal value mode pill button',
    );
    assert.ok(
      paneHtml.includes('Signal Rendering'),
      'Expected BED value/signal section header to be named "Signal Rendering"',
    );
    assert.ok(
      !paneHtml.includes('Value / Signal Rendering (Col 4 / Score)'),
      'Expected old verbose section header to be replaced by "Signal Rendering"',
    );
    assert.ok(
      paneHtml.includes('Inferred Type'),
      'Expected Inferred Type row in Signal Rendering and BED Track Info sections',
    );
    assert.ok(
      paneHtml.includes('Categorical (Col 4)'),
      'Expected named gene BED track to display Categorical (Col 4) inferred type',
    );
    assert.ok(
      paneHtml.includes('Rolling Average Overlay'),
      'Expected Rolling Average Overlay controls in Signal Rendering section',
    );
    assert.ok(
      paneHtml.includes('data-ts-action="signal-rolling-window" data-val="10"'),
      'Expected 10-pt rolling average pill button',
    );
    assert.ok(
      paneHtml.includes('id="sidebar-signal-rolling-window-input"'),
      'Expected custom rolling average window input',
    );

    // 7. 4th-column numeric BED / bedGraph value modes (Auto / Intervals / Heatmap / Signal)
    const normValModeFn = context.window.normalizeBedValueMode;
    const extractNumFn = context.window.extractBedIntervalNumericValue;
    const analyzeNumFn = context.window.analyzeBedTrackNumericValues;
    const resolveEffValModeFn = context.window.resolveEffectiveBedValueMode;
    const heatmapColFn = context.window.computeBedHeatmapColors;
    const normRollWinFn = context.window.normalizeSignalRollingWindow;
    const computeRollAvgFn = context.window.computeSignalRollingAverage;

    assert.equal(normValModeFn('signal'), 'signal');
    assert.equal(normValModeFn('bedgraph'), 'signal');
    assert.equal(normValModeFn('heatmap'), 'heatmap');
    assert.equal(normValModeFn('intervals'), 'intervals');
    assert.equal(normValModeFn('invalid'), 'auto');

    // Named BED with no score -> no numeric values, resolves to 'intervals', inferredType = 'categorical'
    const namedNoScoreIvs = [
      {chrom: 'chr20', pos: 100, end_pos: 200, name: 'JAG1', blocks: []},
      {chrom: 'chr20', pos: 300, end_pos: 400, name: 'SNAP25', blocks: []},
    ];
    const namedInfo = analyzeNumFn(namedNoScoreIvs);
    assert.equal(namedInfo.hasNumericValues, false);
    assert.equal(namedInfo.isPureCol4BedGraph, false);
    assert.equal(namedInfo.inferredType, 'categorical');
    assert.equal(namedInfo.inferredTypeLabel, 'Categorical (Col 4)');
    assert.equal(resolveEffValModeFn('auto', namedInfo), 'intervals');
    assert.equal(resolveEffValModeFn('signal', namedInfo), 'intervals');

    // Named BED with numeric score in col 5 -> categorical col 4 + numeric score col 5
    const namedWithScoreIvs = [
      {chrom: 'chr20', pos: 100, end_pos: 200, name: 'JAG1', score: '500', blocks: []},
      {chrom: 'chr20', pos: 300, end_pos: 400, name: 'SNAP25', score: '900', blocks: []},
    ];
    const namedScoreInfo = analyzeNumFn(namedWithScoreIvs);
    assert.equal(namedScoreInfo.hasNumericValues, true);
    assert.equal(namedScoreInfo.inferredType, 'categorical');
    assert.equal(
      namedScoreInfo.inferredTypeLabel,
      'Categorical (Col 4) · Numeric Score (Col 5)',
    );

    // 4-column numeric BED (bedGraph-style) -> isPureCol4BedGraph = true, 'auto' resolves to 'signal'
    const col4NumericIvs = [
      {chrom: 'chr20', pos: 10002150, end_pos: 10002152, name: '0.125', blocks: []},
      {chrom: 'chr20', pos: 10002180, end_pos: 10002182, name: '0.875', blocks: []},
      {chrom: 'chr20', pos: 10002210, end_pos: 10002212, name: '0.500', blocks: []},
    ];
    assert.deepEqual(JSON.parse(JSON.stringify(extractNumFn(col4NumericIvs[0]))), {
      value: 0.125,
      source: 'col4',
      rawText: '0.125',
    });
    const col4Info = analyzeNumFn(col4NumericIvs);
    assert.equal(col4Info.hasNumericValues, true);
    assert.equal(col4Info.isPureCol4BedGraph, true);
    assert.equal(col4Info.primarySource, 'col4');
    assert.equal(col4Info.inferredType, 'numeric');
    assert.equal(col4Info.inferredTypeLabel, 'Numeric (Col 4)');
    assert.equal(col4Info.minVal, 0.125);
    assert.equal(col4Info.maxVal, 0.875);
    assert.equal(resolveEffValModeFn('auto', col4Info), 'signal');
    assert.equal(resolveEffValModeFn('intervals', col4Info), 'intervals');
    assert.equal(resolveEffValModeFn('heatmap', col4Info), 'heatmap');
    assert.equal(resolveEffValModeFn('signal', col4Info), 'signal');

    // Verify computeBedHeatmapColors returns distinct fill/stroke colors across [minVal, maxVal]
    const lowCol = heatmapColFn(0.125, 0.125, 0.875, 'dark');
    const highCol = heatmapColFn(0.875, 0.125, 0.875, 'dark');
    assert.ok(lowCol.fill.startsWith('rgba('));
    assert.ok(highCol.stroke.startsWith('rgb('));
    assert.notEqual(lowCol.stroke, highCol.stroke);

    // 8. Signal rolling average calculation and layout integration
    assert.equal(normRollWinFn(0), 0);
    assert.equal(normRollWinFn(1), 0);
    assert.equal(normRollWinFn('off'), 0);
    assert.equal(normRollWinFn(5), 5);
    assert.equal(normRollWinFn(999), 500);

    const rollPts = computeRollAvgFn(col4NumericIvs, 3);
    assert.equal(rollPts.length, 3);
    // Point 0: average of [0.125, 0.875] = 0.5
    assert.ok(Math.abs(rollPts[0].value - 0.5) < 1e-6);
    // Point 1 (centered 3-pt): average of [0.125, 0.875, 0.500] = 0.5
    assert.ok(Math.abs(rollPts[1].value - 0.5) < 1e-6);
    // Point 2: average of [0.875, 0.500] = 0.6875
    assert.ok(Math.abs(rollPts[2].value - 0.6875) < 1e-6);
    assert.ok(Math.abs(col4NumericIvs[2]._rollingAvgValue - 0.6875) < 1e-6);
    assert.equal(col4NumericIvs[2]._rollingAvgWindow, 3);

    // Verify computePileupLayout switches to 64px Signal track height on 4-column numeric BED in 'auto' mode
    // and computes rollingAvgPoints when rollingWindow >= 2
    bedDataTrack.intervals = col4NumericIvs;
    bedDataTrack.bins = [];
    bedTrackItem.bedDisplayMode = 'auto';
    bedTrackItem.bedValueMode = 'auto';
    bedTrackItem.rollingWindow = 3;
    state.viewStart0 = 10002100;
    state.viewEnd0 = 10002300;
    context.invalidatePileupCache();
    layout = context.computePileupLayout(state.data);
    bedSec = layout.sections.find((s) => s.type === 'bed');
    assert.equal(bedSec.effBedValueMode, 'signal');
    assert.equal(bedSec.height, 64);
    assert.equal(bedSec.rollingWindow, 3);
    assert.equal(bedSec.rollingAvgPoints.length, 3);

    // Verify Config sidebar displays Numeric (Col 4) and 3-pt rolling average
    context.openTrackSettingsInSidebar(bedTrackItem.id);
    const numPaneHtml = exports.els.sidebarPaneTracks.innerHTML;
    assert.ok(
      numPaneHtml.includes('Numeric (Col 4)'),
      'Expected numeric BED track to display Numeric (Col 4) inferred type',
    );
    assert.ok(
      numPaneHtml.includes('Auto (Signal) · Avg(3)'),
      'Expected Signal Rendering summary pill to include Avg(3)',
    );
  });

  it('filters duplicate reads by default (with Show/Dim/Hide config), formats ins.bases in Inspector, and renders indel length labels on canvas', async () => {
    const {context, exports, document, mockRegionData} = createBrowserEnv();
    const state = exports.state;

    await new Promise((r) => setTimeout(r, 20));
    state.data = structuredClone(mockRegionData);
    context.prepareTracksData(null, state.data);

    // 1. Default dupMode is 'hide' and hideDuplicates is true
    assert.equal(state.dupMode, 'hide');
    assert.equal(state.hideDuplicates, true);

    const bamTrackItem = state.trackList.find((t) => t.type === 'bam');
    assert.ok(bamTrackItem, 'Expected BAM track item in state.trackList');
    assert.equal(bamTrackItem.dupMode, 'hide');
    assert.equal(bamTrackItem.hideDuplicates, true);

    // 2. Add a unique read (with a 4-bp deletion and a 3-bp insertion) and a duplicate read
    const bamDataTrack = state.data.bam_tracks[0];
    const uniqueRead = {
      read_name: 'unique_read_indel',
      flag: 99,
      pos: 10000105,
      end_pos: 10000145,
      mapq: 60,
      is_reverse: false,
      is_paired: true,
      is_proper_pair: true,
      is_duplicate: false,
      is_supplementary: false,
      haplotype: 1,
      cigar_summary: '10M4D10M3I16M',
      read_len: 39,
      spans: [
        {start: 10000105, end: 10000115},
        {start: 10000119, end: 10000145},
      ],
      mismatches: [],
      insertions: [
        {pos: 10000125, length: 3, bases: 'CTG', mean_qual: 36},
      ],
      deletions: [
        {start: 10000115, end: 10000119, length: 4, bases: 'ACGT'},
      ],
      ref_skips: [],
      mean_base_qual: 36,
      row: 0,
    };
    const dupRead = {
      read_name: 'pcr_dup_read',
      flag: 1123, // 99 | 0x400
      pos: 10000105,
      end_pos: 10000145,
      mapq: 60,
      is_reverse: false,
      is_paired: true,
      is_proper_pair: true,
      is_duplicate: true,
      is_supplementary: false,
      haplotype: 1,
      cigar_summary: '40M',
      read_len: 40,
      spans: [{start: 10000105, end: 10000145}],
      mismatches: [],
      insertions: [],
      deletions: [],
      ref_skips: [],
      mean_base_qual: 36,
      row: 0,
    };
    bamDataTrack.data._allReads = [uniqueRead, dupRead];
    bamDataTrack.data.reads = [uniqueRead, dupRead];

    // By default (dupMode: 'hide'), prepareTracksData filters out dupRead
    context.prepareTracksData(null, state.data);
    assert.equal(bamDataTrack.data.reads.length, 1);
    assert.equal(bamDataTrack.data.reads[0].read_name, 'unique_read_indel');

    // Switching dupMode to 'show' retains both reads
    bamTrackItem.dupMode = 'show';
    bamTrackItem.hideDuplicates = false;
    context.prepareTracksData(null, state.data);
    assert.equal(bamDataTrack.data.reads.length, 2);

    // Switching back to 'hide' via context menu / Track Settings hides dupRead again
    bamTrackItem.dupMode = 'hide';
    bamTrackItem.hideDuplicates = true;
    context.prepareTracksData(null, state.data);
    assert.equal(bamDataTrack.data.reads.length, 1);

    // 3. Verify formatInspectorAlleleBoxesHtml uses ins.bases ('+CTG') instead of falling back to '+3bp'
    const alleleBoxesHtml = context.formatInspectorAlleleBoxesHtml(
      {depth: 20, a: 20, c: 0, g: 0, t: 0, n: 0, del: 0},
      'A',
      null,
      bamDataTrack,
      10000125,
    );
    assert.ok(
      alleleBoxesHtml.includes('Ins (+CTG): 1'),
      `Expected Inspector allele pill to render 'Ins (+CTG): 1' from ins.bases, got: ${alleleBoxesHtml}`,
    );

    // 4. Verify renderPileupCanvas draws deletion length ('4') on the 4-bp deletion bridge
    // and insertion length ('3') on the unexpanded 3-bp insertion marker when zoomed in
    state.viewStart0 = 10000100;
    state.viewEnd0 = 10000150; // 50 bp window -> high pxPerBp (~24 px/bp) so gapW and pxPerBp are plenty wide
    state.expandedInsertions = [];
    context.invalidatePileupCache();
    const ctx = document.getElementById('pileup-canvas').getContext('2d');
    ctx.ops = [];
    context.renderPileupCanvas();
    const renderedTexts = ctx.ops
      .filter((op) => op[0] === 'fillText')
      .map((op) => op[1]);
    assert.ok(
      renderedTexts.includes('4'),
      `Expected deletion length label '4' to be drawn on canvas, got: ${JSON.stringify(renderedTexts)}`,
    );
    assert.ok(
      renderedTexts.includes('3'),
      `Expected unexpanded insertion length label '3' to be drawn on canvas, got: ${JSON.stringify(renderedTexts)}`,
    );

    // 5. Verify Read Size / Density aliases ('small' -> 'condensed', 'mini' -> 'super_condensed')
    // and inline SVG icons (R1, P1, S3) plus 'Small'/'Mini' labels in Track Settings pane
    assert.strictEqual(context.normalizeReadSize('small'), 'condensed');
    assert.strictEqual(context.normalizeReadSize('mini'), 'super_condensed');
    context.openTrackSettingsInSidebar(bamTrackItem.id);
    const settingsHtml = document.getElementById('sidebar-pane-tracks').innerHTML;
    assert.ok(
      settingsHtml.includes('data-ts-action="size" data-val="condensed"') &&
        settingsHtml.includes('<span>Small</span>'),
      `Expected Read Size segmented button to display 'Small' label`,
    );
    assert.ok(
      settingsHtml.includes('data-ts-action="size" data-val="super_condensed"') &&
        settingsHtml.includes('<span>Mini</span>'),
      `Expected Read Size segmented button to display 'Mini' label`,
    );
    assert.ok(
      settingsHtml.includes('class="track-btn-inline-icon"') &&
        settingsHtml.includes('class="track-toggle-inline-icon"'),
      `Expected R1, P1, and S3 inline SVG icons to render in Track Settings`,
    );

    // 6. Verify center guide stays fixed at centerX = left + plotW / 2
    // ([centerX - pxPerBp / 2, centerX + pxPerBp / 2] when zoomed in, single line at centerX when zoomed out)
    // and snapViewportToCenterBase() snaps the center base directly into that fixed bracket on mouse release
    const mockCtxZoomIn = {
      ops: [],
      save() {},
      restore() {},
      beginPath() {
        this.ops.push(['beginPath']);
      },
      moveTo(x, y) {
        this.ops.push(['moveTo', x, y]);
      },
      lineTo(x, y) {
        this.ops.push(['lineTo', x, y]);
      },
      stroke() {
        this.ops.push(['stroke']);
      },
      fillRect(x, y, w, h) {
        this.ops.push(['fillRect', x, y, w, h]);
      },
      setLineDash(d) {
        this.ops.push(['setLineDash', d]);
      },
    };
    const projZoomIn = {
      viewStart0: 10000100.3, // fractional viewStart0 during drag
      viewEnd0: 10000140.3,
      pxPerBp: 20,
      xAfter: (pos0) => 112 + (pos0 - 10000100.3) * 20,
      xBefore: (pos0) => 112 + (pos0 - 10000100.3) * 20,
    };
    state.hoverBase0 = null;
    state.hoverIndel = null;
    context.drawProminentCursorAndCenterGuide(
      mockCtxZoomIn,
      {},
      projZoomIn,
      112,
      800,
      0,
      300,
      false,
    );
    const moveTosZoomIn = mockCtxZoomIn.ops.filter((op) => op[0] === 'moveTo');
    assert.strictEqual(
      moveTosZoomIn.length,
      2,
      'Expected two fixed dashed lines bracketing centerX when zoomed in (pxPerBp >= 4.5)',
    );
    // centerX = 112 + 800 / 2 = 512; pxPerBp = 20 -> [502, 522]
    assert.strictEqual(moveTosZoomIn[0][1], 502);
    assert.strictEqual(moveTosZoomIn[1][1], 522);

    const mockCtxZoomOut = {
      ops: [],
      save() {},
      restore() {},
      beginPath() {
        this.ops.push(['beginPath']);
      },
      moveTo(x, y) {
        this.ops.push(['moveTo', x, y]);
      },
      lineTo(x, y) {
        this.ops.push(['lineTo', x, y]);
      },
      stroke() {
        this.ops.push(['stroke']);
      },
      fillRect(x, y, w, h) {
        this.ops.push(['fillRect', x, y, w, h]);
      },
      setLineDash(d) {
        this.ops.push(['setLineDash', d]);
      },
    };
    const projZoomOut = {
      viewStart0: 10000000,
      viewEnd0: 10001000,
      pxPerBp: 1.0,
      xAfter: (pos0) => 112 + (pos0 - 10000000) * 1.0,
      xBefore: (pos0) => 112 + (pos0 - 10000000) * 1.0,
    };
    context.drawProminentCursorAndCenterGuide(
      mockCtxZoomOut,
      {},
      projZoomOut,
      112,
      1000,
      0,
      300,
      false,
    );
    const moveTosZoomOut = mockCtxZoomOut.ops.filter((op) => op[0] === 'moveTo');
    assert.strictEqual(
      moveTosZoomOut.length,
      1,
      'Expected a single fixed dashed line at centerX when zoomed out (pxPerBp < 4.5)',
    );
    // centerX = 112 + 1000 / 2 = 612
    assert.strictEqual(moveTosZoomOut[0][1], 612);

    // Verify snapViewportToCenterBase() snaps the center base to align with [centerX - pxPerBp / 2, centerX + pxPerBp / 2]
    state.viewStart0 = 10000100.2;
    state.viewEnd0 = 10000140.2;
    context.snapViewportToCenterBase();
    const snappedProj = context.buildCoordProjector(112, 800);
    const snappedCenterBase0 = Math.floor((state.viewStart0 + state.viewEnd0) / 2);
    assert.ok(
      Math.abs(snappedProj.xAfter(snappedCenterBase0) - (512 - snappedProj.pxPerBp / 2)) < 1e-6,
      'Expected snapped center base left edge to align with centerX - pxPerBp / 2',
    );

    // 7. Verify BAM track height is maintained across zoom in and zoom out (> 50 kb) when maxHeight > 0 (not Auto)
    bamTrackItem.maxHeight = 500;
    state.viewStart0 = 10000100;
    state.viewEnd0 = 10000150; // 50 bp zoomed in (only 1 read row -> fullRowsHeight < 500)
    context.invalidatePileupCache();
    const layoutFixedZoomIn = context.computePileupLayout(state.data);
    const bamSecZoomIn = layoutFixedZoomIn.sections.find((s) => s.type === 'bam');
    assert.strictEqual(
      bamSecZoomIn.height,
      500,
      'Expected fixed BAM track height (500px) to be maintained when zoomed in with few reads',
    );

    state.viewStart0 = 10000000;
    state.viewEnd0 = 10150000; // 150 kb zoomed out (> 100 kb -> readsSkipped = true)
    context.invalidatePileupCache();
    const layoutFixedZoomOut = context.computePileupLayout(state.data);
    const bamSecZoomOut = layoutFixedZoomOut.sections.find((s) => s.type === 'bam');
    assert.strictEqual(bamSecZoomOut.readsSkipped, true);
    assert.strictEqual(
      bamSecZoomOut.height,
      500,
      'Expected fixed BAM track height (500px) to be maintained when zoomed out past 50 kb',
    );
    bamTrackItem.maxHeight = 0;

    // 8. Verify specific file-format gutter labels (VCF, BED, BigBed, BigWig, bedGraph, BAM, CRAM)
    assert.strictEqual(
      context.getTrackGutterTypeLabel('vcf', 'gs://bucket/calls.vcf.gz'),
      'VCF',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('vcf', 'gs://bucket/calls.bcf'),
      'BCF',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bed', 'gs://bucket/regions.bed.gz'),
      'BED',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bed', 'https://hgdownload.soe.ucsc.edu/genes.bb'),
      'BigBed',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bed', 'gs://bucket/annotations.gff3.gz'),
      'GFF3',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bigwig', 'https://hgdownload.soe.ucsc.edu/phyloP.bw'),
      'BigWig',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bigwig', 'gs://bucket/signal.bedGraph.gz'),
      'bedGraph',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bam', 'gs://bucket/sample.bam'),
      'BAM',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('bam', 'gs://bucket/sample.cram'),
      'CRAM',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('coverage', 'gs://bucket/sample.bam'),
      'Coverage',
    );

    // 9. Verify zoomed-out binned VCF and BED tracks allocate 64px height so the top title pill (y+4..y+20) never overlaps histogram bars (plotTop = y+23)
    const origVariants = state.data.vcf_tracks[0].variants;
    const origIntervals = state.data.bed_tracks[0].intervals;
    state.data.vcf_tracks[0].variants = [];
    state.data.vcf_tracks[0].bins = [
      {start: 10000000, end: 10050000, count: 42},
    ];
    state.data.bed_tracks[0].intervals = [];
    state.data.bed_tracks[0].bins = [
      {start: 10000000, end: 10050000, count: 15, max_score: 0, mean_score: 0},
    ];
    context.invalidatePileupCache();
    const binnedLayout = context.computePileupLayout(state.data);
    const binnedVcfSec = binnedLayout.sections.find((s) => s.type === 'vcf');
    const binnedBedSec = binnedLayout.sections.find((s) => s.type === 'bed');
    assert.strictEqual(binnedVcfSec.hasVcfBins, true);
    assert.strictEqual(binnedVcfSec.height, 64);
    assert.strictEqual(binnedBedSec.hasBedBins, true);
    assert.strictEqual(binnedBedSec.height, 64);
    state.data.vcf_tracks[0].variants = origVariants;
    state.data.vcf_tracks[0].bins = [];
    state.data.bed_tracks[0].intervals = origIntervals;
    state.data.bed_tracks[0].bins = [];

    // 10. Verify automatic stripping of individual per-base quality scores beyond 250 bp and animated zoomByFactor
    const testRead = state.data.bam_tracks[0].data.reads[0];
    testRead.aligned_quals = new Array(150).fill(37);
    state.viewStart0 = 10000100;
    state.viewEnd0 = 10000200; // 100 bp zoomed in (<= 250 bp)
    const closeQualInfo = context.resolveReadBaseAndQualAt(
      testRead,
      10000120,
      state.data,
    );
    assert.strictEqual(closeQualInfo.qual, 37);
    assert.ok(closeQualInfo.compactLabel.includes('Q37'));

    // Zoom out past the per-base quality limit (to 5 kb): individual aligned_quals are stripped and the hover label carries no quality (no read-mean fallback)
    assert.ok(context.window.getMaxPerBaseQualSpanBp() >= 250);
    assert.ok(context.window.getMaxPerBaseQualSpanBp() <= 3000);
    state.viewStart0 = 10000000;
    state.viewEnd0 = 10005000;
    context.stripReadPerBaseQualsIfZoomedOut(state.data);
    assert.strictEqual(testRead.aligned_quals, null);
    assert.strictEqual(state.data.bam_tracks[0]._qualsStripped, true);
    const wideQualInfo = context.resolveReadBaseAndQualAt(
      testRead,
      10000120,
      state.data,
    );
    assert.strictEqual(wideQualInfo.qual, null);
    assert.strictEqual(wideQualInfo.compactLabel.includes('Mean Q'), false);
    assert.strictEqual(/Q\d/.test(wideQualInfo.compactLabel), false);

    // Verify zoomByFactor(0.5) and zoomByFactor(2.0) update viewport bounds cleanly
    state.start = 10000101;
    state.end = 10000300;
    context.syncViewFromStartEnd();
    context.zoomByFactor(0.5);
    assert.strictEqual(state.end - state.start + 1, 100);
    context.zoomByFactor(2.0);
    assert.strictEqual(state.end - state.start + 1, 200);

    // Verify formatInspectorAlleleBoxesHtml displays combined Allele Counts + VAF percentages inside each allele box
    const combinedBoxesHtml = context.formatInspectorAlleleBoxesHtml(
      {depth: 214, a: 0, c: 0, g: 163, t: 51, n: 0, del: 0},
      'T',
      null,
      null,
      10000120,
    );
    assert.ok(
      combinedBoxesHtml.includes('<span class="insp-allele-count">163</span><span class="insp-allele-vaf">76.2%</span>'),
      `Expected G allele box to show count 163 with VAF 76.2% below it, got: ${combinedBoxesHtml}`,
    );
    assert.ok(
      combinedBoxesHtml.includes('<span class="insp-allele-count">51</span><span class="insp-allele-vaf">23.8%</span>'),
      `Expected T REF allele box to show count 51 with VAF 23.8% below it, got: ${combinedBoxesHtml}`,
    );
    assert.ok(
      combinedBoxesHtml.includes('<span class="insp-allele-count">0</span><span class="insp-allele-vaf">0%</span>'),
      `Expected zero-count allele boxes to show count 0 with 0% below it, got: ${combinedBoxesHtml}`,
    );

    // Verify computePileupLayout scales coverage maxDepth by the visible viewport [viewStart0, viewEnd0]
    // rather than an out-of-view overscan buffer peak so the hover outline box matches the bar height
    state.data.bam_tracks[0].data.coverage = [
      {pos: 10000050, depth: 300, a: 300, c: 0, g: 0, t: 0}, // out of visible viewport [10000100, 10000300]
      ...Array.from({length: 201}, (_, idx) => ({
        pos: 10000051 + idx,
        depth: 120,
        a: 120,
        c: 0,
        g: 0,
        t: 0,
      })),
    ];
    state.viewStart0 = 10000100;
    state.viewEnd0 = 10000200;
    context.invalidatePileupCache();
    const covLayout = context.computePileupLayout(state.data);
    const covSec = covLayout.sections.find((s) => s.type === 'coverage');
    assert.ok(covSec, 'Expected coverage section in layout');
    assert.strictEqual(covSec.maxDepth, 120);
    assert.strictEqual(covSec._visMaxDepth, 120);

    // 11. Pangenome track type inference, collapsed vs expanded display rows, layout, rendering, and hit-testing
    assert.strictEqual(
      context.inferTrackTypeFromUri('local://hprc_micb_kir3dl1.grch38.gbz.db'),
      'pangenome',
    );
    assert.strictEqual(
      context.inferTrackTypeFromUri('s3://human-pangenomics/hprc-v1.1-mc-grch38.gbz'),
      'pangenome',
    );
    assert.strictEqual(
      context.inferTrackTypeFromUri('https://example.org/graph.gfa.gz'),
      'pangenome',
    );
    assert.strictEqual(
      context.getTrackBadgeLabel('pangenome', 'local://hprc.gbz.db'),
      'GBZ.DB',
    );
    assert.strictEqual(
      context.getTrackBadgeLabel('pangenome', 's3://bucket/hprc.gbz'),
      'GBZ.DB',
    );
    assert.strictEqual(
      context.resolvePangenomeUri('gs://bucket/hprc-v1.1-mc-grch38.gbz'),
      'gs://bucket/hprc-v1.1-mc-grch38.gbz.db',
    );
    assert.strictEqual(
      context.resolvePangenomeUri('gs://bucket/hprc-v1.1-mc-grch38.gbz.db'),
      'gs://bucket/hprc-v1.1-mc-grch38.gbz.db',
    );
    assert.strictEqual(
      context.getTrackGutterTypeLabel('pangenome', 'local://hprc.gbz.db'),
      'GBZ.DB',
    );

    const sampleWalks = [
      {
        walk_id: 'walk_0',
        label: 'Reference Path (GRCh38#0#chr6)',
        is_reference: true,
        haplotype_count: 1,
        frequency: 1 / 4,
        sample_haplotypes: ['GRCh38#0#chr6'],
        node_steps: ['>10', '>11', '>13'],
        spans: [{start: 31498000, end: 31498060, node_id: '10', orientation: '+'}],
        mismatches: [],
        insertions: [],
        deletions: [],
      },
      {
        walk_id: 'walk_1',
        label: 'Allele Walk #1 (3 haplotypes · 75.0%)',
        is_reference: false,
        haplotype_count: 3,
        frequency: 3 / 4,
        sample_haplotypes: ['HG00438#1', 'HG00438#2', 'HG00621#1'],
        node_steps: ['>10', '>12', '>13'],
        spans: [{start: 31498000, end: 31498060, node_id: '12', orientation: '+'}],
        mismatches: [{pos: 31498020, ref_base: 'C', alt_base: 'T'}],
        insertions: [{pos: 31498035, length: 4, bases: 'GATA'}],
        deletions: [],
      },
    ];
    const collapsedRows = context.buildPangenomeDisplayRows(sampleWalks, 'collapsed', 4);
    assert.strictEqual(collapsedRows.length, 2);
    assert.strictEqual(collapsedRows[0]._row, 0);
    assert.strictEqual(collapsedRows[1]._row, 1);

    const expandedRows = context.buildPangenomeDisplayRows(sampleWalks, 'expanded', 4);
    assert.strictEqual(expandedRows.length, 4);
    assert.strictEqual(expandedRows[1]._displayLabel, 'HG00438#1');
    assert.strictEqual(expandedRows[2]._displayLabel, 'HG00438#2');
    assert.strictEqual(expandedRows[3]._displayLabel, 'HG00621#1');

    state.contig = 'chr6';
    state.start = 31498001;
    state.end = 31498060;
    state.viewStart0 = 31498000;
    state.viewEnd0 = 31498060;
    state.trackList = context.buildNormalizedTrackList([
      {
        id: 'pg-1',
        name: 'HPRC MICB Subgraph',
        type: 'pangenome',
        path: 'local://hprc_micb_kir3dl1.grch38.gbz.db',
        pangenomeDisplayMode: 'collapsed',
      },
    ]);
    state.data = {
      contig: 'chr6',
      contig_length: 170805979,
      start: 31498001,
      end: 31498060,
      start_0based: 31498000,
      end_0based: 31498060,
      ref_seq: 'A'.repeat(60),
      contigs: [{name: 'chr6', length: 170805979}],
      bam_tracks: [],
      vcf_tracks: [],
      bed_tracks: [],
      bigwig_tracks: [],
      pangenome_tracks: [
        {
          track_index: 0,
          uri: 'local://hprc_micb_kir3dl1.grch38.gbz.db',
          resolved_path: 'local://hprc_micb_kir3dl1.grch38.gbz.db',
          file_name: 'hprc_micb_kir3dl1.grch38.gbz.db',
          sample_name: 'HPRC MICB Subgraph',
          format_kind: 'GBZ.DB',
          total_haplotypes: 4,
          distinct_walks: 2,
          node_count: 4,
          edge_count: 4,
          walks: sampleWalks,
          snarls: [
            {
              snarl_id: 'snarl_1',
              start_node: '>10',
              end_node: '>13',
              start: 31498020,
              end: 31498021,
              ref_len: 1,
              max_alt_len: 1,
              bubble_type: 'SNV',
              allele_count: 2,
              total_haplotypes: 4,
              ref_frequency: 0.25,
              alleles: [
                {
                  is_reference: true,
                  weight: 1,
                  frequency: 0.25,
                  sequence: 'C',
                  seq_len: 1,
                  node_steps: ['>11'],
                },
                {
                  is_reference: false,
                  weight: 3,
                  frequency: 0.75,
                  sequence: 'T',
                  seq_len: 1,
                  node_steps: ['>12'],
                },
              ],
            },
          ],
          skipped_zoom: false,
        },
      ],
    };
    context.invalidatePileupCache();
    const pgLayout = context.computePileupLayout(state.data);
    const pgSec = pgLayout.sections.find((s) => s.type === 'pangenome');
    assert.ok(pgSec, 'Expected pangenome section in layout');
    assert.strictEqual(pgSec.displayRows.length, 2);
    assert.strictEqual(
        pgSec.hasSnarlRibbon, true,
        'Expected hasSnarlRibbon === true when visSpan <= 1000 and snarls present');
    assert.strictEqual(pgSec.snarls.length, 1);

    context.renderPileupCanvas();
    const pgProj = context.buildCoordProjector(state.leftMargin, 1000);
    const hitX = pgProj.xAfter(31498020) + 2;

    // 1. Hit-test on the Snarl / Bubble Ribbon band (ryRibbon .. ryRibbon + rhRibbon)
    const snarlHitY = pgSec.snarlRibbonY + 6;
    const snarlHit = context.hitTestPileupAt(
        state.data, hitX, snarlHitY, state.leftMargin, pgProj);
    assert.ok(
        snarlHit.pangenomeSnarl,
        'Expected hitTestPileupAt on snarl ribbon band to hit pangenomeSnarl');
    assert.strictEqual(snarlHit.pangenomeSnarl.snarl.snarl_id, 'snarl_1');
    assert.strictEqual(snarlHit.pangenomeSnarl.snarl.bubble_type, 'SNV');

    // Verify Inspector card renders snarl details using Rust PangenomeSnarlAllele fields (weight, seq_len),
    // stacked allele-frequency bar (.snarl-freq-stacked-bar), interactive allele branch rows (data-snarl-branch-idx),
    // and Copy Node Path / Copy GFA Snippet actions
    state.selectedItem = null;
    state.hoverPangenomeSnarl = snarlHit.pangenomeSnarl;
    context.renderSelectionCard();
    const selHtml = exports.els.selectionDetails.innerHTML;
    assert.ok(
        selHtml.includes('Pangenome Snarl Bubble') &&
            selHtml.includes('snarl_1') && selHtml.includes('3h (75.0%)') &&
            selHtml.includes('snarl-freq-stacked-bar') &&
            selHtml.includes('1bp · T · &gt;12') &&
            selHtml.includes('&gt;10 .. &gt;13') &&
            selHtml.includes('data-snarl-branch-idx="1"') &&
            selHtml.includes('data-copy-snarl-path="1"') &&
            selHtml.includes('data-copy-snarl-gfa="1"'),
        'Expected Inspector selection card to display Pangenome Snarl Bubble details, stacked allele-frequency bar, interactive branch rows, and GFA/node path copy buttons');
    state.hoverPangenomeSnarl = null;

    // Verify that when a snarl is pinned, hovering over a haplotype walk does NOT unpin or overwrite the Snarl Inspector card
    state.selectedItem = {type: 'pangenome_snarl', data: snarlHit.pangenomeSnarl};
    state.hoverPangenomeWalk = {itemId: 'pg-1', walk: sampleWalks[1]};
    context.renderSelectionCard();
    assert.ok(
        exports.els.selectionDetails.innerHTML.includes('Pangenome Snarl Bubble') &&
            exports.els.selectionDetails.innerHTML.includes('Pinned (click bubble to unpin)'),
        'Expected pinned Snarl Inspector card to remain pinned when hovering over haplotype walks');
    state.hoverPangenomeWalk = null;
    state.selectedItem = null;

    // 1b. Verify classifyWalkForSnarl, branch filtering/sorting, formatSnarlNodePathSummary, formatSnarlGfaSnippet,
    // VCF cross-highlighting, and <=50 kb SNARLS ribbon zoom range
    const snarlObj = state.data.pangenome_tracks[0].snarls[0];
    const w0Branch = context.classifyWalkForSnarl(sampleWalks[0], snarlObj);
    const w1Branch = context.classifyWalkForSnarl(sampleWalks[1], snarlObj);
    assert.strictEqual(w0Branch.label, 'REF');
    assert.strictEqual(w0Branch.branchIdx, 0);
    assert.strictEqual(w1Branch.label, 'ALT1');
    assert.strictEqual(w1Branch.branchIdx, 1);

    const nodePathSummary = context.formatSnarlNodePathSummary(snarlObj);
    assert.strictEqual(
        nodePathSummary,
        'REF (25.0%): >10>11>13 | ALT1 (75.0%): >10>12>13');
    const gfaSnippet = context.formatSnarlGfaSnippet(snarlObj, 'chr6');
    assert.ok(
        gfaSnippet.includes('H\tVN:Z:1.1') &&
            gfaSnippet.includes('S\t11\tC') &&
            gfaSnippet.includes('S\t12\tT') &&
            gfaSnippet.includes('W\tGRCh38\t0\tchr6\t31498020\t31498021\t>10>11>13') &&
            gfaSnippet.includes('W\tALT1\t1\tchr6\t31498020\t31498021\t>10>12>13'),
        'Expected formatSnarlGfaSnippet to produce valid GFA v1.1 S/L/W lines');

    // Cross-highlight against active VCF tracks (called vs uncalled, using VcfVariantRecord ref_allele / alt_allele)
    const annotatedCalled = context.annotateSnarlsWithVcfOverlap(
        [snarlObj],
        [
          {
            uri: 'local://sample.vcf.gz',
            sample_name: 'HG002 VCF',
            variants: [
              {pos: 31498020, end_pos: 31498021, ref_allele: 'C', alt_allele: 'T', filter: 'PASS'},
            ],
          },
        ]);
    assert.strictEqual(annotatedCalled[0]._vcfStatus, 'called');
    assert.strictEqual(annotatedCalled[0]._overlappingVcfVariants.length, 1);
    assert.ok(
        annotatedCalled[0]._overlappingVcfVariants[0].summary.includes('C>T'),
        'Expected overlapping VCF summary to format ref_allele>alt_allele');

    // Verify adjacent non-overlapping SNVs (at snStart - 1 or snEnd) do not falsely match
    const annotatedUncalled = context.annotateSnarlsWithVcfOverlap(
        [snarlObj],
        [
          {
            uri: 'local://sample.vcf.gz',
            sample_name: 'HG002 VCF',
            variants: [
              {pos: 31498019, end_pos: 31498020, ref_allele: 'A', alt_allele: 'G', filter: 'PASS'},
              {pos: 31498021, end_pos: 31498022, ref_allele: 'G', alt_allele: 'C', filter: 'PASS'},
            ],
          },
        ]);
    assert.strictEqual(annotatedUncalled[0]._vcfStatus, 'uncalled');

    // Verify SNARLS ribbon remains visible at 25 kb zoom (up to <= 50 kb)
    state.viewStart0 = 31485000;
    state.viewEnd0 = 31510000; // 25 kb window
    context.invalidatePileupCache();
    const pgLayout25kb = context.computePileupLayout(state.data);
    const pgSec25kb = pgLayout25kb.sections.find((s) => s.type === 'pangenome');
    assert.strictEqual(
        pgSec25kb.hasSnarlRibbon, true,
        'Expected hasSnarlRibbon === true across the <= 50 kb pangenome zoom range (tested at 25 kb)');
    state.viewStart0 = 31498000;
    state.viewEnd0 = 31498060;
    context.invalidatePileupCache();

    // 2. Hit-test on Haplotype Walk row 1 below the snarl ribbon
    const hitY = pgSec.startY + pgSec.pgTopPad + 1 * pgSec.pgRowPitch + 4;
    const hit = context.hitTestPileupAt(state.data, hitX, hitY, state.leftMargin, pgProj);
    assert.ok(hit.pangenomeWalk, 'Expected hitTestPileupAt to hit pangenomeWalk on row 1');
    assert.strictEqual(hit.pangenomeWalk.walk.walk_id, 'walk_1');

    // 3. Verify Track Library card badge & button heights are uniformly 22px in styles.css
    for (const sel of [
           '.library-track-category',
           '.library-track-ref-badge',
           '.library-track-btn',
           '.track-type-badge',
         ]) {
      const idx = stylesCssSource.indexOf(`${sel} {`);
      assert.ok(idx >= 0, `Expected ${sel} rule in styles.css`);
      const block = stylesCssSource.slice(idx, stylesCssSource.indexOf('}', idx) + 1);
      assert.ok(
          block.includes('height: 22px;') && block.includes('box-sizing: border-box;'),
          `Expected ${sel} to enforce height: 22px and box-sizing: border-box`);
    }

    // 4. Verify .track-rows-list subgrid reserves right inset for .btn-remove-row
    const rowsListIdx = stylesCssSource.indexOf('.track-rows-list {');
    assert.ok(rowsListIdx >= 0, 'Expected .track-rows-list rule in styles.css');
    const rowsListBlock = stylesCssSource.slice(rowsListIdx, stylesCssSource.indexOf('}', rowsListIdx) + 1);
    assert.ok(
        rowsListBlock.includes('27px 76px minmax(180px, 2.2fr) minmax(140px, 1fr) max-content 24px 28px 26px 33px'),
        'Expected .track-rows-list to reserve 27px left, 24px load-status, and 33px right columns for subgrid padding');

    // 4b. Verify .track-settings-segmented uses display: flex and .track-settings-seg-btn uses flex: 1 1 0
    // so 2-button controls (e.g. Unmodified Calls) each take 1/2 width instead of 1/3 width.
    const segIdx = stylesCssSource.indexOf('.track-settings-segmented {');
    assert.ok(segIdx >= 0, 'Expected .track-settings-segmented rule in styles.css');
    const segBlock = stylesCssSource.slice(segIdx, stylesCssSource.indexOf('}', segIdx) + 1);
    assert.ok(
        segBlock.includes('display: flex;') && !segBlock.includes('repeat(3, 1fr)'),
        'Expected .track-settings-segmented to use display: flex instead of hardcoded 3-column grid');
    const segBtnIdx = stylesCssSource.indexOf('.track-settings-seg-btn {');
    assert.ok(segBtnIdx >= 0, 'Expected .track-settings-seg-btn rule in styles.css');
    const segBtnBlock = stylesCssSource.slice(segBtnIdx, stylesCssSource.indexOf('}', segBtnIdx) + 1);
    assert.ok(
        segBtnBlock.includes('flex: 1 1 0;'),
        'Expected .track-settings-seg-btn to use flex: 1 1 0 so buttons divide width equally');

    // 5. Verify isViewportWellBuffered invalidates when pangenome track has skipped_zoom, _revalidating, or out-of-bounds ref_start..ref_end
    state.pangenomeEntries = [
      {uri: 'gs://bucket/hprc-v1.1-mc-grch38.gbz.db', label: 'HPRC GRCh38'},
    ];
    state.bamEntries = [];
    state.vcfEntries = [];
    state.bedEntries = [];
    state.bigwigEntries = [];
    state.fastaUri = '';
    state.contig = 'chr6';
    state.start = 31498101;
    state.end = 31498300;
    state.data = {
      contig: 'chr6',
      contig_length: 170805979,
      start: 31497001,
      end: 31499500,
      start_0based: 31497000,
      end_0based: 31499500,
      ref_seq: '',
      contigs: [{name: 'chr6', length: 170805979}],
      bam_tracks: [],
      vcf_tracks: [],
      bed_tracks: [],
      bigwig_tracks: [],
      pangenome_tracks: [
        {
          track_index: 0,
          uri: 'gs://bucket/hprc-v1.1-mc-grch38.gbz.db',
          walks: sampleWalks,
          snarls: [],
          ref_start: 31497000,
          ref_end: 31499500,
          skipped_zoom: false,
        },
      ],
    };
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), true,
        'Expected isViewportWellBuffered === true when pangenome track covers viewport with skipped_zoom=false');

    state.data.pangenome_tracks[0].skipped_zoom = true;
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), false,
        'Expected isViewportWellBuffered === false when pangenome track has skipped_zoom=true after zooming out');

    state.data.pangenome_tracks[0].skipped_zoom = false;
    state.data.pangenome_tracks[0]._revalidating = true;
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), false,
        'Expected isViewportWellBuffered === false while pangenome progressive wave is still revalidating');

    state.data.pangenome_tracks[0]._revalidating = false;
    state.data.pangenome_tracks[0].ref_start = 31498150;
    state.data.pangenome_tracks[0].ref_end = 31498250;
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), false,
        'Expected isViewportWellBuffered === false when viewport exceeds pangenome track [ref_start+1, ref_end]');

    // Verify 2x pangenome overscan buffer (`_bufStart0` / `_bufEnd0`) margin check
    // and progressive sub-query wave splitting in `fetchRegion`.
    state.data.pangenome_tracks[0]._bufStart0 = 31498000;
    state.data.pangenome_tracks[0]._bufEnd0 = 31498400;
    state.start = 31498101;
    state.end = 31498300;
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), true,
        'Expected isViewportWellBuffered === true when viewport [31498101, 31498300] has >=15% margin inside 2x pangenome buffer [31498001, 31498400]');
    state.start = 31498010;
    state.end = 31498209;
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), false,
        'Expected isViewportWellBuffered === false when viewport approaches within <15% margin of 2x pangenome buffer left edge');
    delete state.data.pangenome_tracks[0]._bufStart0;
    delete state.data.pangenome_tracks[0]._bufEnd0;
    state.start = 31498101;
    state.end = 31498300;

    // Verify `fetchRegion` dispatches a fast non-pangenome wave (6x overscan) in parallel
    // with a dedicated pangenome progressive sub-query wave (2x overscan).
    const recordedUrls = [];
    const prevFetch = context.fetch;
    context.fetch = async (url) => {
      const urlStr = String(url);
      recordedUrls.push(urlStr);
      const u = new URL(urlStr, 'http://localhost');
      const pgParam = u.searchParams.get('pangenome') || '';
      const qStart = Number(u.searchParams.get('start') || 0);
      const qEnd = Number(u.searchParams.get('end') || 0);
      return {
        ok: true,
        status: 200,
        json: async () => ({
          contig: 'chr6',
          contig_length: 170805979,
          start: qStart,
          end: qEnd,
          start_0based: Math.max(0, qStart - 1),
          end_0based: qEnd,
          ref_seq: pgParam ? '' : 'A'.repeat(Math.max(1, qEnd - qStart + 1)),
          contigs: [{name: 'chr6', length: 170805979}],
          bam_tracks: [],
          vcf_tracks: [],
          bed_tracks: [],
          bigwig_tracks: [],
          pangenome_tracks: pgParam ?
              [{
                track_index: 0,
                uri: pgParam,
                resolved_path: pgParam,
                file_name: 'hprc-v1.1-mc-grch38.gbz.db',
                sample_name: 'HPRC GRCh38',
                format_kind: 'GBZ.DB',
                walks: sampleWalks,
                snarls: [],
                ref_start: Math.max(0, qStart - 1),
                ref_end: qEnd,
                skipped_zoom: false,
                distinct_walks: 3,
                total_haplotypes: 90,
                node_count: 12,
              }] :
              [],
          warnings: [],
          telemetry: {elapsed_ms: 5, io_stats: {range_requests: 1, bytes_fetched: 1024}},
        }),
      };
    };
    state.fastaUri = 'gs://bucket/GRCh38.fa';
    state.pangenomeEntries = [
      {uri: 'gs://bucket/hprc-v1.1-mc-grch38.gbz.db', label: 'HPRC GRCh38'},
    ];
    state.start = 31498001;
    state.end = 31499000; // visSpan = 1000 bp -> 6x pad = 2500 bp, 2x pgPad = 500 bp
    await context.fetchRegion({keepView: true});
    context.fetch = prevFetch;
    state.fastaUri = '';

    assert.strictEqual(
        recordedUrls.length, 2,
        `Expected fetchRegion to split FASTA+Pangenome into 2 parallel sub-queries, got ${recordedUrls.length}`);
    const fastWaveUrl = new URL(recordedUrls[0], 'http://localhost');
    const pgWaveUrl = new URL(recordedUrls[1], 'http://localhost');
    assert.strictEqual(
        fastWaveUrl.searchParams.get('pangenome'), '',
        'Expected fast initial wave to exclude pangenome tracks');
    assert.strictEqual(
        Number(fastWaveUrl.searchParams.get('start')), 31495501,
        'Expected fast initial wave to use 6x overscan start (31498001 - 2500)');
    assert.strictEqual(
        Number(fastWaveUrl.searchParams.get('end')), 31501500,
        'Expected fast initial wave to use 6x overscan end (31499000 + 2500)');
    assert.strictEqual(
        pgWaveUrl.searchParams.get('pangenome'),
        'gs://bucket/hprc-v1.1-mc-grch38.gbz.db',
        'Expected second progressive wave to query the pangenome track');
    assert.strictEqual(
        pgWaveUrl.searchParams.get('fasta'), '',
        'Expected pangenome progressive wave to omit redundant FASTA fetch');
    assert.strictEqual(
        Number(pgWaveUrl.searchParams.get('start')), 31497501,
        'Expected pangenome progressive wave to use 2x overscan start (31498001 - 500)');
    assert.strictEqual(
        Number(pgWaveUrl.searchParams.get('end')), 31499500,
        'Expected pangenome progressive wave to use 2x overscan end (31499000 + 500)');
    assert.strictEqual(
        state.data.pangenome_tracks[0]._bufStart0, 31497500,
        'Expected merged pangenome track to record _bufStart0 = 31497500');
    assert.strictEqual(
        state.data.pangenome_tracks[0]._bufEnd0, 31499500,
        'Expected merged pangenome track to record _bufEnd0 = 31499500');

    // Verify at 45 kb zoom (`visSpan = 45000`), `pgPad` is bounded by `Math.floor((52000 - 45000) / 2) = 3500`
    // so `[pgBufStart, pgBufEnd]` stays centered around `[state.start, state.end]` and covers `state.end`.
    recordedUrls.length = 0;
    context.fetch = async (url) => {
      const urlStr = String(url);
      recordedUrls.push(urlStr);
      const u = new URL(urlStr, 'http://localhost');
      const pgParam = u.searchParams.get('pangenome') || '';
      const qStart = Number(u.searchParams.get('start') || 0);
      const qEnd = Number(u.searchParams.get('end') || 0);
      return {
        ok: true,
        status: 200,
        json: async () => ({
          contig: 'chr6',
          contig_length: 170805979,
          start: qStart,
          end: qEnd,
          start_0based: Math.max(0, qStart - 1),
          end_0based: qEnd,
          ref_seq: pgParam ? '' : 'A',
          contigs: [{name: 'chr6', length: 170805979}],
          bam_tracks: [],
          vcf_tracks: [],
          bed_tracks: [],
          bigwig_tracks: [],
          pangenome_tracks: pgParam ?
              [{
                track_index: 0,
                uri: pgParam,
                resolved_path: pgParam,
                file_name: 'hprc-v1.1-mc-grch38.gbz.db',
                sample_name: 'HPRC GRCh38',
                format_kind: 'GBZ.DB',
                walks: sampleWalks,
                snarls: [],
                ref_start: Math.max(0, qStart - 1),
                ref_end: qEnd,
                skipped_zoom: false,
                distinct_walks: 3,
                total_haplotypes: 90,
                node_count: 12,
              }] :
              [],
          warnings: [],
          telemetry: {elapsed_ms: 5, io_stats: {range_requests: 1, bytes_fetched: 1024}},
        }),
      };
    };
    state.fastaUri = 'gs://bucket/GRCh38.fa';
    state.start = 31480001;
    state.end = 31525000; // visSpan = 45000 bp -> maxPgPad = 3500 bp
    await context.fetchRegion({keepView: true});
    context.fetch = prevFetch;
    state.fastaUri = '';

    const pgWave45kUrl = new URL(recordedUrls[1], 'http://localhost');
    assert.strictEqual(
        Number(pgWave45kUrl.searchParams.get('start')), 31476501,
        'Expected 45 kb pangenome wave start to be centered with 3500 bp pad (31480001 - 3500)');
    assert.strictEqual(
        Number(pgWave45kUrl.searchParams.get('end')), 31528500,
        'Expected 45 kb pangenome wave end to cover state.end with 3500 bp pad (31525000 + 3500)');
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), true,
        'Expected isViewportWellBuffered === true at 45 kb zoom after centered 52 kb pangenome wave');
    state.start = 31498101;
    state.end = 31498300;

    // 6. Verify Pangenome Walk Row Size (Normal / Small / Mini) and Max Track Height / Scrollbar
    state.data.pangenome_tracks[0].ref_start = 31497000;
    state.data.pangenome_tracks[0].ref_end = 31499500;
    state.data.pangenome_tracks[0].walks = Array.from({length: 20}, (_, idx) => ({
      walk_id: idx === 0 ? 'GRCh38#0#chr6' : `HG00${idx}#1#contig_${idx}`,
      label: idx === 0 ? 'REF · GRCh38#0#chr6' : `HG00${idx}#1`,
      is_reference: idx === 0,
      weight: idx === 0 ? 1 : 2,
      frequency: idx === 0 ? 1 / 90 : 2 / 90,
      nodes: ['>101', idx % 2 === 0 ? '>102' : '>103', '>104'],
      sample_haplotypes: idx === 0 ? ['GRCh38#0#chr6'] : [`HG00${idx}#1`],
      spans: [{start: 31498100, end: 31498200}],
      mismatches: [],
      insertions: [],
      deletions: [],
    }));
    state.viewStart0 = 31498100;
    state.viewEnd0 = 31498200;
    const pgItem = {
      id: 'pangenome-size-test',
      type: 'pangenome',
      name: 'HPRC GRCh38',
      path: 'gs://bucket/hprc-v1.1-mc-grch38.gbz.db',
      pangenomeDisplayMode: 'collapsed',
      readSize: 'normal',
      maxHeight: 0,
      scrollTop: 0,
      showSnarlRibbon: true,
    };
    state.trackList = [pgItem];

    let pgSizeLayout = context.computePileupLayout(state.data, {ignoreGutterDrag: true});
    let pgSizeSec = pgSizeLayout.sections.find((s) => s.type === 'pangenome');
    assert.ok(pgSizeSec, 'Expected pangenome section in computePileupLayout');
    assert.strictEqual(pgSizeSec.pgBarH, 11, 'Expected Normal pgBarH === 11');
    assert.strictEqual(pgSizeSec.pgRowPitch, 15, 'Expected Normal pgRowPitch === 15');
    assert.strictEqual(pgSizeSec.isHeightCapped, false, 'Expected uncapped height when 20 rows fit under MAX_BAM_TRACK_HEIGHT_PX');

    pgItem.readSize = 'condensed';
    pgSizeLayout = context.computePileupLayout(state.data, {ignoreGutterDrag: true});
    pgSizeSec = pgSizeLayout.sections.find((s) => s.type === 'pangenome');
    assert.strictEqual(pgSizeSec.pgBarH, 5, 'Expected Small (condensed) pgBarH === 5');
    assert.strictEqual(pgSizeSec.pgRowPitch, 7, 'Expected Small (condensed) pgRowPitch === 7');

    pgItem.readSize = 'super_condensed';
    pgSizeLayout = context.computePileupLayout(state.data, {ignoreGutterDrag: true});
    pgSizeSec = pgSizeLayout.sections.find((s) => s.type === 'pangenome');
    assert.strictEqual(pgSizeSec.pgBarH, 2, 'Expected Mini (super_condensed) pgBarH === 2');
    assert.strictEqual(pgSizeSec.pgRowPitch, 3, 'Expected Mini (super_condensed) pgRowPitch === 3');

    // Cap height to 120px with Normal row size so 20 rows overflow and produce a scrollbar
    pgItem.readSize = 'normal';
    pgItem.maxHeight = 120;
    pgItem.scrollTop = 45;
    pgSizeLayout = context.computePileupLayout(state.data, {ignoreGutterDrag: true});
    pgSizeSec = pgSizeLayout.sections.find((s) => s.type === 'pangenome');
    assert.strictEqual(pgSizeSec.height, 120, 'Expected capped pangenome section height === 120');
    assert.strictEqual(pgSizeSec.isHeightCapped, true, 'Expected isHeightCapped === true when rows overflow maxHeight');
    assert.ok(pgSizeSec.maxScrollY > 0, 'Expected positive maxScrollY when pangenome rows overflow');
    assert.strictEqual(pgSizeSec.scrollY, 45, 'Expected scrollY to reflect clamped item.scrollTop');

    const resizeHit = context.findBamResizeSectionAt(
        pgSizeLayout, state.leftMargin + 50, pgSizeSec.endY);
    assert.ok(
        resizeHit && resizeHit.item.id === pgItem.id,
        'Expected findBamResizeSectionAt to match bottom border of pangenome track');

    const sbGeom = context.getBamScrollbarGeometry(pgSizeSec, state.leftMargin, 800);
    const sbHit = context.findBamScrollbarAt(
        pgSizeLayout, sbGeom.sbX + 2, sbGeom.thumbY + 2, state.leftMargin + 800 + state.rightMargin);
    assert.ok(
        sbHit && sbHit.sec.item.id === pgItem.id,
        'Expected findBamScrollbarAt to match right-edge scrollbar of height-capped pangenome track');

    // Option / Alt + scroll: the whole track area counts, not just the strip.
    const midY = (pgSizeSec.headerY + pgSizeSec.endY) / 2;
    const overTrack = context.window.findScrollableTrackSectionAt(pgSizeLayout, midY);
    assert.ok(overTrack && overTrack.item.id === pgItem.id);
    assert.strictEqual(
        context.window.findScrollableTrackSectionAt(pgSizeLayout, pgSizeSec.endY + 40), null);
    assert.strictEqual(
        context.window.findScrollableTrackSectionAt(pgSizeLayout, pgSizeSec.headerY - 5), null);
    {
      const pileupCanvas = context.document.getElementById('pileup-canvas');
      const wheel = (opts) => {
        const evt = {
          type: 'wheel', deltaX: 0, deltaY: 30, deltaMode: 0,
          clientX: state.leftMargin + 60, clientY: midY,
          ctrlKey: false, metaKey: false, altKey: false, prevented: false,
          preventDefault() { this.prevented = true; },
          ...opts,
        };
        pileupCanvas.dispatchEvent(evt);
        return evt;
      };
      pgItem.scrollTop = 45;
      // Without the modifier the track is left alone and the page scrolls.
      let evt = wheel({});
      assert.strictEqual(pgItem.scrollTop, 45);
      assert.strictEqual(evt.prevented, false);
      // With it, the track under the pointer scrolls, in both directions.
      evt = wheel({altKey: true});
      assert.strictEqual(pgItem.scrollTop, 75);
      assert.strictEqual(evt.prevented, true);
      evt = wheel({altKey: true, deltaY: -50});
      assert.strictEqual(pgItem.scrollTop, 25);
      // At the end of its range it stops there; the page still does not move.
      evt = wheel({altKey: true, deltaY: 100000});
      assert.strictEqual(pgItem.scrollTop, pgSizeSec.maxScrollY);
      evt = wheel({altKey: true, deltaY: 30});
      assert.strictEqual(pgItem.scrollTop, pgSizeSec.maxScrollY);
      assert.strictEqual(evt.prevented, true);
      pgItem.scrollTop = 45;
    }

    const pillSummary = context.formatTrackRowSummaryPill(pgItem);
    assert.ok(
        pillSummary && pillSummary.label &&
            pillSummary.label.includes('11px') &&
            pillSummary.label.includes('120px'),
        `Expected pangenome summary pill to include row size and max height, got: ${JSON.stringify(pillSummary)}`);

    state.trackList = [
      pgItem,
      {
        id: 'pangenome-size-test-2',
        type: 'pangenome',
        name: 'HPRC CHM13',
        path: 'gs://bucket/hprc-v1.1-mc-chm13.gbz.db',
      },
    ];
    context.openTrackSettingsInSidebar(pgItem.id);
    const pgSettingsHtml = exports.els.sidebarPaneTracks ? exports.els.sidebarPaneTracks.innerHTML : '';
    assert.ok(
        pgSettingsHtml.includes('Walk Row Size / Density') &&
            pgSettingsHtml.includes('Max Track Height') &&
            pgSettingsHtml.includes('Apply to All 2 Pangenome Tracks'),
        'Expected Config sidebar for pangenome track to render Walk Row Size / Density and Max Track Height controls');

    // 7. Verify Batch Snapshot Generator modal, multi-format locus parser/validator,
    // BED interval width override vs default width, PKZIP STORE archive builder, and Contact Sheet HTML
    const batchBtn = context.document.getElementById('btn-batch-snapshot');
    const batchModal = context.document.getElementById('batch-snapshot-modal');
    assert.ok(batchBtn, 'Expected #btn-batch-snapshot button in toolbar');
    assert.ok(
        indexHtmlSource.includes(
            'M1 5h2v14H1zm4 0h2v14H5zm17 0H10c-.55 0-1 .45-1 1v12c0 .55.45 1 1 1h12c.55 0 1-.45 1-1V6c0-.55-.45-1-1-1zM11 17l2.5-3.15L15.29 16l2.5-3.22L21 17H11z'),
        'Expected static/index.html to use the Option B Burst Capture SVG path');
    assert.ok(batchModal, 'Expected #batch-snapshot-modal dialog in DOM');
    assert.strictEqual(batchModal.classList.contains('hidden'), true);

    const parseBatch = context.window.parseAndValidateBatchLoci;
    assert.strictEqual(typeof parseBatch, 'function');

    const refContigs = [
      {name: 'chr20', length: 64444167},
      {name: 'chr6', length: 170805979},
    ];
    const mixedInput = [
      '##fileformat=VCFv4.2',
      '#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO',
      'chr20\t10002245\trs123\tA\tG\t60\tPASS\tDP=42',
      'chr20:10,005,000  Point_Site',
      '20\t10002130\t10002360\tJAG1_Exon4',
      'chr6:31,498,101-31,498,400  MICA_Region',
      'chr20:500-200',
      'chr20\t5000\t4000\tBadBed',
      'chr99:1000',
      'not_a_coordinate',
    ].join('\n');

    // (a) With bedOverridesWidth: true (default) and defaultWindowWidth: 200
    const batchRes1 = parseBatch(
        mixedInput,
        {
          defaultWindowWidth: 200,
          bedOverridesWidth: true,
          intervalPaddingBp: 0,
          maxLoci: 200,
        },
        refContigs);
    assert.strictEqual(batchRes1.skippedHeaderLines, 2);
    assert.strictEqual(batchRes1.validLoci.length, 5);
    assert.strictEqual(batchRes1.errors.length, 3);
    assert.strictEqual(batchRes1.contigWarningsCount, 1);

    // Row 0: VCF line (`chr20\t10002245\trs123\tA\tG...`) -> centered in 200 bp window
    assert.strictEqual(batchRes1.validLoci[0].kind, 'vcf');
    assert.strictEqual(batchRes1.validLoci[0].contig, 'chr20');
    assert.strictEqual(batchRes1.validLoci[0].focusPos1, 10002245);
    assert.strictEqual(batchRes1.validLoci[0].start, 10002145);
    assert.strictEqual(batchRes1.validLoci[0].end, 10002344);
    assert.strictEqual(batchRes1.validLoci[0].spanBp, 200);
    assert.strictEqual(batchRes1.validLoci[0].label, 'rs123 A>G');

    // Row 1: Single-base coordinate (`chr20:10,005,000`) -> centered in 200 bp window
    assert.strictEqual(batchRes1.validLoci[1].kind, 'point');
    assert.strictEqual(batchRes1.validLoci[1].contig, 'chr20');
    assert.strictEqual(batchRes1.validLoci[1].focusPos1, 10005000);
    assert.strictEqual(batchRes1.validLoci[1].start, 10004900);
    assert.strictEqual(batchRes1.validLoci[1].end, 10005099);
    assert.strictEqual(batchRes1.validLoci[1].spanBp, 200);
    assert.strictEqual(batchRes1.validLoci[1].label, 'Point_Site');

    // Row 2: BED line (`20\t10002130\t10002360\tJAG1_Exon4`) -> normalized to `chr20`,
    // 1-based `[10002131, 10002360]` = 230 bp (overrides 200 bp default!)
    assert.strictEqual(batchRes1.validLoci[2].kind, 'bed');
    assert.strictEqual(batchRes1.validLoci[2].contig, 'chr20');
    assert.strictEqual(batchRes1.validLoci[2].start, 10002131);
    assert.strictEqual(batchRes1.validLoci[2].end, 10002360);
    assert.strictEqual(batchRes1.validLoci[2].spanBp, 230);
    assert.strictEqual(batchRes1.validLoci[2].label, 'JAG1_Exon4');

    // Row 3: Region line (`chr6:31,498,101-31,498,400`) -> 300 bp
    assert.strictEqual(batchRes1.validLoci[3].kind, 'region');
    assert.strictEqual(batchRes1.validLoci[3].spanBp, 300);

    // Row 4: `chr99:1000` -> valid syntax, `contigMatched: false`
    assert.strictEqual(batchRes1.validLoci[4].contig, 'chr99');
    assert.strictEqual(batchRes1.validLoci[4].contigMatched, false);

    // (b) With bedOverridesWidth: false and defaultWindowWidth: 500 -> BED line uses 500 bp default
    const batchRes2 = parseBatch(
        '20\t10002130\t10002360\tJAG1_Exon4',
        {
          defaultWindowWidth: 500,
          bedOverridesWidth: false,
          intervalPaddingBp: 0,
          maxLoci: 200,
        },
        refContigs);
    assert.strictEqual(batchRes2.validLoci.length, 1);
    assert.strictEqual(batchRes2.validLoci[0].spanBp, 500);

    // (c) With bedOverridesWidth: true and intervalPaddingBp: 50 -> BED line expands by +-50 bp (230 + 100 = 330 bp)
    const batchRes3 = parseBatch(
        '20\t10002130\t10002360\tJAG1_Exon4',
        {
          defaultWindowWidth: 200,
          bedOverridesWidth: true,
          intervalPaddingBp: 50,
          maxLoci: 200,
        },
        refContigs);
    assert.strictEqual(batchRes3.validLoci[0].start, 10002081);
    assert.strictEqual(batchRes3.validLoci[0].end, 10002410);
    assert.strictEqual(batchRes3.validLoci[0].spanBp, 330);

    // (d) Verify PKZIP STORE archive builder and Contact Sheet HTML generator
    const sampleData = new TextEncoder().encode('hello spindle zip');
    const zipBytes = context.window.buildStoreZipBytes([
      {name: 'index.html', data: sampleData},
      {name: '001_chr20_100_299.png', data: new Uint8Array([137, 80, 78, 71])},
    ]);
    assert.ok(zipBytes instanceof Uint8Array && zipBytes.byteLength > 100);
    const zipView = new DataView(zipBytes.buffer);
    assert.strictEqual(zipView.getUint32(0, true), 0x04034b50, 'Expected PKZIP local file header signature');
    assert.strictEqual(
        zipView.getUint32(zipBytes.byteLength - 22, true), 0x06054b50,
        'Expected PKZIP end of central directory signature');

    const sheetHtml = context.window.buildBatchContactSheetHtml(
        [
          {
            contig: 'chr20',
            start: 10002131,
            end: 10002360,
            spanBp: 230,
            kind: 'bed',
            label: 'JAG1_Exon4 </script>',
            fileName: '001_chr20_10002131_10002360_JAG1_Exon4.png',
          },
        ],
        {subtitle: 'HG002 Trio', fastaUri: 'gs://bucket/ref.fa'});
    assert.ok(
        sheetHtml.includes('001_chr20_10002131_10002360_JAG1_Exon4.png') &&
            sheetHtml.includes('JAG1_Exon4 &lt;/script&gt;') &&
            sheetHtml.includes('\\u003c/script\\u003e') &&
            sheetHtml.includes('HG002 Trio') &&
            sheetHtml.includes('class="lightbox-actions"') &&
            sheetHtml.includes('id="lightbox-subcaption"') &&
            !sheetHtml.includes('id="theme-btn"') &&
            !sheetHtml.includes('data-theme="dark"'),
        'Expected Contact Sheet HTML to be Light Mode only and include aligned lightbox actions, wrapped subcaption, and safely escaped label');

    // 8. Verify duplicate BAM tracks can be configured (sorted/grouped/filtered)
    // independently while cross-track read identity (`isSameRead`) matches the
    // same alignment across duplicate tracks for multi-track hover highlighting.
    const rawSharedBam = {
      track_index: 0,
      uri: 'gs://bucket/shared.bam',
      file_name: 'shared.bam',
      sample_name: 'Shared Sample',
      data: {
        reads: [
          {
            read_name: 'read_alpha',
            pos: 1000,
            end_pos: 1080,
            flag: 0,
            mapq: 10,
            haplotype: 2,
            is_reverse: false,
            spans: [{start: 1000, end: 1080, read_start: 0}],
          },
          {
            read_name: 'read_beta',
            pos: 1000,
            end_pos: 1080,
            flag: 16,
            mapq: 60,
            haplotype: 1,
            is_reverse: true,
            spans: [{start: 1000, end: 1080, read_start: 0}],
          },
        ],
      },
    };
    const bamItemUpper = {
      id: 'bam_upper',
      type: 'bam',
      name: 'Shared BAM',
      path: 'gs://bucket/shared.bam',
      groupBy: 'none',
      sortBy: 'mapq',
    };
    const bamItemLower = {
      id: 'bam_lower',
      type: 'bam',
      name: 'Shared BAM (2)',
      path: 'gs://bucket/shared.bam',
      groupBy: 'haplotype',
      sortBy: 'start',
    };
    const packedUpper = context.window.getPackedBamTrackForItem(
        rawSharedBam, bamItemUpper, null, {start_0based: 950, ref_seq: ''});
    const packedLower = context.window.getPackedBamTrackForItem(
        rawSharedBam, bamItemLower, null, {start_0based: 950, ref_seq: ''});
    assert.notStrictEqual(
        packedUpper, packedLower,
        'Expected each duplicate BAM track item to receive its own packed view');
    assert.strictEqual(
        packedUpper.data.hap_groups.length, 1,
        'Upper BAM track (groupBy: none) should have 1 ungrouped section');
    assert.strictEqual(
        packedLower.data.hap_groups.length, 2,
        'Lower duplicate BAM track (groupBy: haplotype) should have 2 HP groups');
    const alphaUpper =
        packedUpper.data.reads.find((r) => r.read_name === 'read_alpha');
    const alphaLower =
        packedLower.data.reads.find((r) => r.read_name === 'read_alpha');
    assert.ok(alphaUpper && alphaLower);
    assert.strictEqual(alphaUpper._itemId, 'bam_upper');
    assert.strictEqual(alphaLower._itemId, 'bam_lower');
    assert.strictEqual(
        context.window.isSameRead(alphaUpper, alphaLower), true,
        'Expected isSameRead to match the same alignment across duplicate BAM tracks');
  });

  it('keeps expanded insertions visible and C0-continuous while scrolling off the left edge', () => {
    const env = createBrowserEnv();
    const {context, exports} = env;
    const state = exports.state;
    state.contig = 'chr20';
    state.data = {
      contig: 'chr20',
      contig_length: 64444167,
      start_0based: 980,
      end_0based: 1060,
      ref_seq: 'A'.repeat(80),
      tracks: [
        {
          track_index: 0,
          uri: 'gs://bucket/sample.bam',
          sample_name: 'HG002',
          file_name: 'sample.bam',
          data: {
            reads: [
              {
                read_name: 'ins_read_1',
                pos: 990,
                end_pos: 1030,
                row: 0,
                mapq: 60,
                spans: [{start: 990, end: 1030}],
                insertions: [{pos: 1000, length: 10, bases: 'ACGTACGTAC'}],
                deletions: [],
                mismatches: [],
              },
            ],
          },
        },
      ],
    };
    state.expandedInsertions = [{contig: 'chr20', pos: 1000, length: 10}];

    const left = 112;
    const plotW = 900;
    const bpSpan = 20;

    // 1. Just before the leftmost edge of the insertion reaches `left` (`viewStart0 = 999.99`):
    state.viewStart0 = 999.99;
    state.viewEnd0 = 999.99 + bpSpan;
    const projBefore = context.buildCoordProjector(left, plotW);

    // 2. Exactly at `viewStart0 = 1000.0`:
    state.viewStart0 = 1000.0;
    state.viewEnd0 = 1000.0 + bpSpan;
    const projAt = context.buildCoordProjector(left, plotW);

    // 3. Just after `viewStart0` crosses `1000.0` (`viewStart0 = 1000.01`):
    state.viewStart0 = 1000.01;
    state.viewEnd0 = 1000.01 + bpSpan;
    const projAfter = context.buildCoordProjector(left, plotW);

    assert.strictEqual(
        projAfter.expansions.length, 1,
        'Expanded insertion must NOT close as soon as viewStart0 crosses exp.pos');
    assert.ok(
        projAfter.xAfter(1000) > left + 250,
        'Right edge of the 10-bp expanded insertion should still be well inside the viewport just after viewStart0 crosses exp.pos');

    // Verify C0 continuity across `viewStart0 = 1000` (no jump in xAfter(1000), xAfter(1005), or pxPerBp)
    assert.ok(
        Math.abs(projAfter.pxPerBp - projBefore.pxPerBp) < 0.05,
        'pxPerBp should vary smoothly across viewStart0 = exp.pos without jumping');
    assert.ok(
        Math.abs(projAfter.xAfter(1000) - projAt.xAfter(1000)) < 1.0 &&
            Math.abs(projAt.xAfter(1000) - projBefore.xAfter(1000)) < 1.0,
        'xAfter(exp.pos) should move smoothly by < 1px across a 0.01 bp step at exp.pos');
    assert.ok(
        Math.abs(projAfter.xAfter(1005) - projBefore.xAfter(1005)) < 1.5,
        'Downstream coordinates xAfter(1005) must not jump when viewStart0 crosses exp.pos');

    // Verify the insertion width `xAfter(1000) - xBefore(1000)` remains `10 * pxPerBp` while scrolling off the left edge
    state.viewStart0 = 1003.0;
    state.viewEnd0 = 1003.0 + bpSpan;
    const projMid = context.buildCoordProjector(left, plotW);
    assert.strictEqual(projMid.expansions.length, 1);
    assert.ok(
        projMid.xBefore(1000) < left && projMid.xAfter(1000) > left,
        'At viewStart0 = 1003, the 10-bp insertion should straddle the left plot border');
    assert.ok(
        Math.abs(
            (projMid.xAfter(1000) - projMid.xBefore(1000)) -
            10 * projMid.pxPerBp) < 1e-6,
        'Expanded insertion width must remain 10 * pxPerBp while scrolling off the left edge');

    // Verify splitSpan still includes the read segment starting at 1000 (`xAfter(1000) > left`)
    const segs = projMid.splitSpan(990, 1030);
    assert.ok(segs.length >= 1);
    assert.ok(
        Math.abs(segs[0].x1 - projMid.xAfter(1000)) < 1e-6,
        'Read segment after the partially-visible insertion should start flush at xAfter(1000)');

    // Verify xToCoord maps pixels inside `[left, xAfter(1000)]` to the remaining visible insertion bases
    const hitIns = projMid.xToCoord(left + 5);
    assert.ok(
        hitIns.expandedIns && hitIns.expandedIns.pos === 1000 &&
            hitIns.insBaseIdx >= 0 && hitIns.insBaseIdx < 10,
        'xToCoord should resolve visible insertion bases while scrolling off the left edge');

    // Verify `snapViewportToCenterBase()` converges to <0.01px alignment with
    // `[centerX - pxPerBp / 2, centerX + pxPerBp / 2]` even when an expanded
    // insertion is ramping on the left edge (`viewStart0 = 1003.4`) or after a
    // fractional zoom span (`20.34`).
    const cssW = context.getViewportCanvasCssWidth();
    const snapPlotW = Math.max(100, cssW - left - state.rightMargin);
    const centerX = left + snapPlotW / 2;
    state.viewStart0 = 1003.4;
    state.viewEnd0 = 1003.4 + 20.34;
    context.snapViewportToCenterBase();
    const projSnapped = context.buildCoordProjector(left, snapPlotW);
    const snappedCenterCoord = projSnapped.xToCoord(centerX);
    const snappedBaseLeftX = projSnapped.xAfter(snappedCenterCoord.base0);
    const guideLeftX = centerX - projSnapped.pxPerBp / 2;
    assert.ok(
        Math.abs(snappedBaseLeftX - guideLeftX) < 0.01,
        `Expected snapViewportToCenterBase() to align center base with center guide within 0.01px, got diff=${
            Math.abs(snappedBaseLeftX - guideLeftX)}`);

    // 4. Right-edge scrolling: when dragging right (viewport moving left so
    // `viewEnd0` crosses below `exp.pos = 1000`), at `viewEnd0 = 1000.0` all 10
    // inserted bases are still on screen (`[left + plotW - 10 * pxPerBp,
    // left + plotW]`). Crossing below `1000.0` (`viewEnd0 = 999.99`) must NOT
    // close the insertion or jump `xBefore(1000)` / `pxPerBp`.
    state.viewStart0 = 980.01;
    state.viewEnd0 = 980.01 + bpSpan;  // 1000.01
    const projRightBefore = context.buildCoordProjector(left, plotW);

    state.viewStart0 = 980.0;
    state.viewEnd0 = 980.0 + bpSpan;  // 1000.0
    const projRightAt = context.buildCoordProjector(left, plotW);

    state.viewStart0 = 979.99;
    state.viewEnd0 = 979.99 + bpSpan;  // 999.99
    const projRightAfter = context.buildCoordProjector(left, plotW);

    assert.strictEqual(
        projRightAfter.expansions.length, 1,
        'Expanded insertion must NOT close as soon as viewEnd0 crosses below exp.pos');
    assert.ok(
        projRightAfter.xBefore(1000) < left + plotW - 250,
        'Left edge of the 10-bp expanded insertion should still be well inside the right plot border just after viewEnd0 crosses exp.pos');
    assert.ok(
        Math.abs(projRightAfter.pxPerBp - projRightBefore.pxPerBp) < 0.05,
        'pxPerBp should vary smoothly across viewEnd0 = exp.pos without jumping');
    assert.ok(
        Math.abs(projRightAfter.xBefore(1000) - projRightAt.xBefore(1000)) <
                1.0 &&
            Math.abs(projRightAt.xBefore(1000) - projRightBefore.xBefore(1000)) <
                1.0,
        'xBefore(exp.pos) should move smoothly by < 1px across a 0.01 bp step at viewEnd0 = exp.pos');

    // Halfway off the right edge (`viewEnd0 = 997.0`, `v = 3.0`): the insertion
    // straddles `left + plotW` and retains its full `10 * pxPerBp` width.
    state.viewStart0 = 977.0;
    state.viewEnd0 = 977.0 + bpSpan;  // 997.0
    const projRightMid = context.buildCoordProjector(left, plotW);
    assert.strictEqual(projRightMid.expansions.length, 1);
    assert.ok(
        projRightMid.xBefore(1000) < left + plotW &&
            projRightMid.xAfter(1000) > left + plotW,
        'At viewEnd0 = 997, the 10-bp insertion at 1000 should straddle the right plot border');
    assert.ok(
        Math.abs(
            (projRightMid.xAfter(1000) - projRightMid.xBefore(1000)) -
            10 * projRightMid.pxPerBp) < 1e-6,
        'Expanded insertion width must remain 10 * pxPerBp while scrolling off the right edge');
    assert.ok(
        projRightMid.maxVisEnd0 >= 1001,
        'maxVisEnd0 must include coordinates up to the right-edge expanded insertion');

    const rightSegs = projRightMid.splitSpan(990, 1030);
    assert.ok(rightSegs.length >= 1);
    assert.ok(
        Math.abs(rightSegs[0].x2 - projRightMid.xBefore(1000)) < 1e-6,
        'Read segment before the partially-visible right-edge insertion should reach xBefore(1000)');

    const hitRightIns = projRightMid.xToCoord(left + plotW - 5);
    assert.ok(
        hitRightIns.expandedIns && hitRightIns.expandedIns.pos === 1000 &&
            hitRightIns.insBaseIdx >= 0 && hitRightIns.insBaseIdx < 10,
        'xToCoord should resolve visible insertion bases while scrolling off the right edge');

    // Verify `snapViewportToCenterBase()` also converges to <0.01px alignment
    // while an expanded insertion is ramping off the right edge.
    state.viewStart0 = 977.3;
    state.viewEnd0 = 977.3 + 20.0;
    context.snapViewportToCenterBase();
    const projRightSnapped = context.buildCoordProjector(left, snapPlotW);
    const rightSnappedCenterCoord = projRightSnapped.xToCoord(centerX);
    const rightSnappedBaseLeftX =
        projRightSnapped.xAfter(rightSnappedCenterCoord.base0);
    const rightGuideLeftX = centerX - projRightSnapped.pxPerBp / 2;
    assert.ok(
        Math.abs(rightSnappedBaseLeftX - rightGuideLeftX) < 0.01,
        `Expected snapViewportToCenterBase() to align center base within 0.01px on right-edge ramp, got diff=${
            Math.abs(rightSnappedBaseLeftX - rightGuideLeftX)}`);
  });

  it('renders supplementary alignments (SA:Z:) with true 1-based coordinates, arrow jump buttons, and jump-and-pin navigation', async () => {
    const env = createBrowserEnv();
    const {context, exports} = env;
    const {state, els} = exports;
    await new Promise((r) => setTimeout(r, 10));

    // 1. Verify `parseSaTagEntries` populates `pos`, `pos1`, `end1`, `spanBp`, and `locus`
    const saRaw =
        'chr7,55123456,-,13840S55=1I108=1D100=,60,2;chr3,12345678,+,7371S457=16I106=2X,50,1;';
    const parsedEntries = context.parseSaTagEntries(saRaw);
    assert.strictEqual(parsedEntries.length, 2);
    assert.strictEqual(parsedEntries[0].rname, 'chr7');
    assert.strictEqual(parsedEntries[0].pos, 55123456);
    assert.strictEqual(parsedEntries[0].pos1, 55123456);
    assert.strictEqual(parsedEntries[0].spanBp, 55 + 108 + 1 + 100);
    assert.strictEqual(
        parsedEntries[0].locus, `chr7:55123456-${55123456 + 264 - 1}`);
    assert.strictEqual(parsedEntries[1].rname, 'chr3');
    assert.strictEqual(parsedEntries[1].pos, 12345678);
    assert.strictEqual(parsedEntries[1].pos1, 12345678);

    // 2. Verify `renderSelectionCard` renders `.sa-breakpoint-btn` with real 1-based coordinates (never `:0`),
    //    the `.sa-jump-arrow-pill` arrow button, and hover tooltip `"Jump to supplementary alignment..."`
    const primaryRead = {
      read_name: 'chimeric_read_1',
      pos: 10002300,
      end_pos: 10002500,
      read_len: 15000,
      mapq: 60,
      mean_base_qual: 35,
      is_reverse: false,
      flag: 0,
      cigar_summary: '200=14800S',
      sa_tag: saRaw,
      spans: [{start: 10002300, end: 10002500}],
      mismatches: [],
      insertions: [],
      deletions: [],
      _sampleName: 'HG002 PacBio',
      _trackIndex: 0,
    };
    state.contig = 'chr20';
    state.start = 10002201;
    state.end = 10002400;
    state.selectedItem = {type: 'read', data: primaryRead};
    context.renderSelectionCard();

    const html = els.selectionDetails.innerHTML;
    assert.ok(
        html.includes('chr7:55,123,456 (-)'),
        'Inspector must display 1-based supplementary coordinate chr7:55,123,456 (-) instead of chr7:0 (-)');
    assert.ok(
        html.includes('chr3:12,345,678 (+)'),
        'Inspector must display second supplementary coordinate chr3:12,345,678 (+)');
    assert.ok(
        !html.includes('chr7:0 ') && !html.includes('chr3:0 '),
        'Inspector must never format SA:Z: position as :0');
    assert.ok(
        html.includes('sa-jump-arrow-pill') &&
            html.includes('Jump to supplementary alignment (chr7:55,123,456)'),
        'Supplementary alignment row must include an arrow jump button with hover tooltip');

    // 3. Verify `findMateReadInBamTracks` with `allowSupplementary = true` locates supplementary alignments
    const suppReadOnChr7 = {
      read_name: 'chimeric_read_1',
      pos: 55123455,  // 0-based for 1-based 55123456
      end_pos: 55123719,
      read_len: 15000,
      mapq: 60,
      is_reverse: true,
      is_supplementary: true,
      flag: 0x810,
      sa_tag: 'chr20,10002301,+,200=14800S,60,0;',
      spans: [{start: 55123455, end: 55123719}],
      mismatches: [],
      insertions: [],
      deletions: [],
    };
    const mockBamTracks = [
      {
        track_index: 0,
        sample_name: 'HG002 PacBio',
        file_name: 'hg002.bam',
        data: {
          reads: [suppReadOnChr7],
          _allReads: [suppReadOnChr7],
        },
      },
    ];
    assert.strictEqual(
        context.findMateReadInBamTracks(
            mockBamTracks, 'chimeric_read_1', 55123455, 10002300, 0, 0, false),
        null,
        'findMateReadInBamTracks should skip supplementary reads when allowSupplementary is false');
    const foundSupp = context.findMateReadInBamTracks(
        mockBamTracks, 'chimeric_read_1', 55123455, 10002300, 0, 0, true);
    assert.strictEqual(
        foundSupp, suppReadOnChr7,
        'findMateReadInBamTracks should return the supplementary read when allowSupplementary is true');
  });

  it('chains TSD-overlapping split reads onto the same row, renders the Split-Read Query Ribbon SVG, and detects Split-Read / TSD Breakpoint Hotspots', async () => {
    const env = createBrowserEnv();
    const {context, exports} = env;
    const {state, els} = exports;
    await new Promise((r) => setTimeout(r, 10));

    // Construct a realistic mobile-element insertion locus modeled on
    // chr7:62,334,057-62,334,070 (14 bp TSD `CAACATGCATTCTT` with middle
    // ~6,495 bp mapping to chr3:89,460,367).
    const bufStart0 = 62333750;
    const tsdStart0 = 62334056;  // 1-based 62,334,057
    const tsdEnd0 = 62334070;    // 1-based 62,334,070 (14 bp TSD)
    const prefixLen = tsdStart0 - bufStart0;
    const refSeq =
        'A'.repeat(prefixLen) + 'CAACATGCATTCTT' + 'G'.repeat(300);

    const leftSeg1 = {
      read_name: 'm84039_ccs_100991188/ccs',
      pos: 62328547,
      end_pos: tsdEnd0,  // 62334070
      read_len: 17912,
      mapq: 60,
      mean_base_qual: 38,
      is_reverse: true,
      is_supplementary: false,
      flag: 0x10,
      haplotype: 1,
      left_soft_clip: 0,
      right_soft_clip: 12377,
      right_soft_clip_bases: 'TTTTTTTTTT',
      cigar_summary: '5523=12377S',
      sa_tag:
          'chr3,89460367,+,5892S6495=5525S,60,12;chr7,62334057,-,12008S5904=,60,5;',
      spans: [{start: 62328547, end: tsdEnd0}],
      mismatches: [],
      insertions: [],
      deletions: [],
      _sampleName: 'HG002 PacBio Revio',
      _trackIndex: 0,
    };
    const rightSeg1 = {
      read_name: 'm84039_ccs_100991188/ccs',
      pos: tsdStart0,  // 62334056 (overlaps leftSeg1 by 14 bp!)
      end_pos: 62339957,
      read_len: 17912,
      mapq: 60,
      mean_base_qual: 38,
      is_reverse: true,
      is_supplementary: true,
      flag: 0x810,
      haplotype: 1,
      left_soft_clip: 12008,
      left_soft_clip_bases: 'AAAAAAAAAAAA',
      right_soft_clip: 0,
      cigar_summary: '12008S5904=',
      sa_tag:
          'chr7,62328548,-,5523=12377S,60,8;chr3,89460367,+,5892S6495=5525S,60,12;',
      spans: [{start: tsdStart0, end: 62339957}],
      mismatches: [],
      insertions: [],
      deletions: [],
      _sampleName: 'HG002 PacBio Revio',
      _trackIndex: 0,
    };
    const leftSeg2 = {
      ...leftSeg1,
      read_name: 'm84039_ccs_200991188/ccs',
      haplotype: 2,
      spans: [{start: 62328547, end: tsdEnd0}],
    };
    const rightSeg2 = {
      ...rightSeg1,
      read_name: 'm84039_ccs_200991188/ccs',
      haplotype: 2,
      spans: [{start: tsdStart0, end: 62339957}],
    };
    const spanningInsRead = {
      read_name: 'm84039_ccs_193725327/ccs',
      pos: 62330000,
      end_pos: 62338000,
      read_len: 14495,
      mapq: 60,
      mean_base_qual: 39,
      is_reverse: false,
      is_supplementary: false,
      flag: 0,
      haplotype: 1,
      left_soft_clip: 0,
      right_soft_clip: 0,
      cigar_summary: '4056=6495I3944=',
      sa_tag: null,
      spans: [{start: 62330000, end: 62338000}],
      mismatches: [],
      insertions: [{pos: tsdStart0, length: 6495, bases: 'T'.repeat(6495)}],
      deletions: [],
      _sampleName: 'HG002 PacBio Revio',
      _trackIndex: 0,
    };

    state.contig = 'chr7';
    state.start = 62333754;
    state.end = 62334280;
    context.syncViewFromStartEnd();

    // 1. Verify Feature 1: `packReadsForBamTrack` with `linkSupplementary = true`
    //    chains the 14 bp TSD-overlapping split segments onto the same row
    const bamData = {
      reads: [leftSeg1, rightSeg1, leftSeg2, rightSeg2, spanningInsRead],
      _allReads: [leftSeg1, rightSeg1, leftSeg2, rightSeg2, spanningInsRead],
      coverage: [],
    };
    const mockTrack = {
      track_index: 0,
      uri: 'gs://mock/hg002.bam',
      sample_name: 'HG002 PacBio Revio',
      file_name: 'hg002.bam',
      data: bamData,
    };
    context.packReadsForBamTrack(mockTrack, null, {
      groupBy: 'haplotype',
      sortBy: 'start',
      linkSupplementary: true,
      showSoftClips: true,
    });
    assert.strictEqual(
        leftSeg1.row, rightSeg1.row,
        'Split segments overlapping by a 14 bp TSD must be chained onto the same row when linkSupplementary is enabled');
    assert.strictEqual(
        leftSeg2.row, rightSeg2.row,
        'Second split read pair overlapping by a 14 bp TSD must also share a single row');
    assert.notStrictEqual(
        leftSeg1.row, leftSeg2.row,
        'Different reads in different haplotype groups must be on distinct rows');
    assert.ok(
        Array.isArray(bamData.supp_links) && bamData.supp_links.length === 2,
        `Expected 2 supp_links for the 2 TSD-overlapping split reads, got ${
            bamData.supp_links ? bamData.supp_links.length : 0}`);
    const sLink0 = bamData.supp_links[0];
    assert.strictEqual(sLink0.tsdOverlapBp, 14);
    assert.strictEqual(sLink0.bridgeStart, tsdStart0);
    assert.strictEqual(sLink0.bridgeEnd, tsdEnd0);
    assert.ok(
        sLink0.transSa && sLink0.transSa.rname === 'chr3' &&
            sLink0.transSa.pos1 === 89460367,
        'sLink.transSa must identify the middle chr3:89460367 SA:Z: segment');
    assert.strictEqual(sLink0.junctionLabel, '+6.5kb→chr3');

    // 2. Verify Feature 2: `buildSplitReadQueryRibbon` and `renderSelectionCard`
    //    render the interactive SVG Split-Read Query Ribbon diagram
    state.data = {
      contig: 'chr7',
      contig_length: 159345973,
      start_0based: bufStart0,
      end_0based: bufStart0 + refSeq.length,
      ref_seq: refSeq,
      bam_tracks: [
        {
          track_index: 0,
          uri: 'gs://mock/hg002.bam',
          sample_name: 'HG002 PacBio Revio',
          file_name: 'hg002.bam',
          data: bamData,
        },
      ],
      vcf_tracks: [],
      bed_tracks: [],
      bigwig_tracks: [],
      pangenome_tracks: [],
    };
    const ribbon = context.buildSplitReadQueryRibbon(leftSeg1, state.data);
    assert.ok(ribbon, 'buildSplitReadQueryRibbon must return a ribbon model');
    assert.strictEqual(ribbon.segments.length, 3);
    assert.strictEqual(ribbon.eventType, 'trans_insertion');
    assert.strictEqual(ribbon.tsdBp, 14);
    assert.strictEqual(ribbon.tsdSeq, 'CAACATGCATTCTT');
    assert.ok(
        ribbon.eventLabel.includes('Trans-Mapped Ins') &&
            ribbon.eventLabel.includes('chr3') &&
            ribbon.eventLabel.includes('14 bp TSD'),
        `Unexpected ribbon eventLabel: ${ribbon.eventLabel}`);

    state.selectedItem = {type: 'read', data: leftSeg1};
    context.renderSelectionCard();
    const inspectorHtml = els.selectionDetails.innerHTML;
    assert.ok(
        inspectorHtml.includes('sa-query-ribbon-card') &&
            inspectorHtml.includes('sa-query-ribbon-svg'),
        'Read Inspector must render the Split-Read Query Ribbon SVG card');
    assert.ok(
        inspectorHtml.includes('CAACATGCATTCTT') &&
            inspectorHtml.includes('Trans-Mapped Ins'),
        'Read Inspector ribbon must display the TSD sequence CAACATGCATTCTT and topology badge');
    assert.ok(
        !inspectorHtml.includes('THIS (') &&
            inspectorHtml.includes('sa-query-ribbon-legend') &&
            inspectorHtml.includes('<strong>Current</strong> (solid)') &&
            inspectorHtml.includes('Segment (dashed · click to jump)'),
        'Read Inspector ribbon must show the chromosome on the current segment arrow and render Current / Segment legend below the SVG');
    assert.ok(
        inspectorHtml.includes('@ 62.3 Mb') &&
            inspectorHtml.includes('@ 89.5 Mb') &&
            !inspectorHtml.includes('q:1..'),
        'Read Inspector ribbon labels below the SVG must show approximate Mb/kb locations instead of tiny q:1.. offsets');
    assert.ok(
        inspectorHtml.includes('sa-current-seg-pill') &&
            inspectorHtml.includes('#1 · chr7:62,328,548 (-)') &&
            inspectorHtml.includes('#2 · chr3:89,460,367 (+)') &&
            inspectorHtml.includes('#3 · chr7:62,334,057 (-)') &&
            inspectorHtml.includes('MAPQ 60 · NM 12') &&
            !inspectorHtml.includes('CIGAR:'),
        'Below the ribbon, the expanded segment cards must list all segments (including the Current segment) with full Span, Read interval, MAPQ, and NM without CIGAR');

    // Verify that toggling between opposite-strand Primary (-) and Supplementary (+)
    // segments of an inverted split read (m84005_220827_014912_s1/247205713/ccs)
    // keeps the exact same left-to-right segment order (#1 Primary, #2 Supp)
    const invPrimarySeg = {
      read_name: 'm84005_220827_014912_s1/247205713/ccs',
      pos: 62442968,
      end_pos: 62456779,
      read_len: 16211,
      mapq: 60,
      is_reverse: true,
      is_supplementary: false,
      flag: 16,
      left_soft_clip: 0,
      right_soft_clip: 2398,
      cigar_summary: '13813=2398S',
      sa_tag: 'chr7,62308626,+,2398=13813S,60,273;',
      aux_tags: {NM: '31'},
      spans: [{start: 62442968, end: 62456779}],
    };
    const invSuppSeg = {
      read_name: 'm84005_220827_014912_s1/247205713/ccs',
      pos: 62308625,
      end_pos: 62310713,
      read_len: 16211,
      mapq: 60,
      is_reverse: false,
      is_supplementary: true,
      flag: 2048,
      left_soft_clip: 0,
      right_soft_clip: 13813,
      cigar_summary: '2398=13813S',
      sa_tag: 'chr7,62442969,-,13813=2398S,60,31;',
      aux_tags: {NM: '273'},
      spans: [{start: 62308625, end: 62310713}],
    };
    const ribbonFromPrimary =
        context.buildSplitReadQueryRibbon(invPrimarySeg, state.data);
    const ribbonFromSupp =
        context.buildSplitReadQueryRibbon(invSuppSeg, state.data);
    assert.strictEqual(
        ribbonFromPrimary.segments[0].pos1, ribbonFromSupp.segments[0].pos1,
        'Segment #1 must remain chr7:62,442,969 (-) regardless of whether Primary or Supplementary is selected');
    assert.strictEqual(
        ribbonFromPrimary.segments[1].pos1, ribbonFromSupp.segments[1].pos1,
        'Segment #2 must remain chr7:62,308,626 (+) regardless of whether Primary or Supplementary is selected');
    assert.strictEqual(ribbonFromPrimary.segments[0].isPrimary, true);
    assert.strictEqual(ribbonFromSupp.segments[0].isPrimary, true);
    assert.strictEqual(ribbonFromSupp.segments[1].isPrimary, false);
    assert.strictEqual(ribbonFromPrimary.segments[0].isThis, true);
    assert.strictEqual(ribbonFromSupp.segments[1].isThis, true);

    // 3. Verify Feature 3: `computeSplitBreakpointHotspots` detects the 14 bp
    //    TSD breakpoint cluster and summarizes the consensus SA target & CIGAR insertions
    const hotspots = context.computeSplitBreakpointHotspots(
        bamData.reads, bufStart0, bufStart0 + 500, refSeq, bufStart0, 'chr7');
    assert.strictEqual(hotspots.length, 1);
    const hs = hotspots[0];
    assert.strictEqual(hs.start0, tsdStart0);
    assert.strictEqual(hs.end0, tsdEnd0);
    assert.strictEqual(hs.tsdBp, 14);
    assert.strictEqual(hs.tsdSeq, 'CAACATGCATTCTT');
    assert.strictEqual(hs.totalSplitReads, 2);
    assert.strictEqual(hs.leftClipCount, 2);
    assert.strictEqual(hs.rightClipCount, 2);
    assert.strictEqual(hs.cigarInsCount, 1);
    assert.strictEqual(hs.cigarInsMedianBp, 6495);
    assert.ok(
        hs.primaryTarget && hs.primaryTarget.rname === 'chr3' &&
            hs.primaryTarget.pos1 === 89460367,
        'Hotspot primaryTarget must resolve to chr3:89460367');

    // Verify rendering the pinned Split-Read / TSD Breakpoint Hotspot card in the Inspector
    state.selectedItem = {
      type: 'split_hotspot',
      data: {
        itemId: 'bam-0',
        trackLabel: 'HG002 PacBio Revio',
        hotspot: hs,
      },
    };
    context.renderSelectionCard();
    const hsHtml = els.selectionDetails.innerHTML;
    assert.ok(
        hsHtml.includes('Split-Read / TSD Breakpoint') &&
            hsHtml.includes('chr3:89,460,367 (+)') &&
            hsHtml.includes('CAACATGCATTCTT'),
        'Split-Read Breakpoint Hotspot Inspector card must display consensus SA target and TSD sequence');

    // Verify `isViewportWellBuffered(0.75)` stays true across 33-50 kb viewports
    // when `expectedBamPad` is capped by `25,000 bp` / `(96,000 - visSpan) / 2`
    // (preventing pan request storms on every drag pixel).
    state.contig = 'chr2';
    state.start = 100001;
    state.end = 145000; // visSpan = 45,000 bp; expectedBamPad = 25,000 bp; marginBp = 12,500 bp
    state.fastaUri = '';
    state.bamEntries = [{uri: 'gs://bucket/sample.bam', label: 'Sample', maxReads: 2500}];
    state.vcfEntries = [];
    state.bedEntries = [];
    state.bigwigEntries = [];
    state.pangenomeEntries = [];
    state.data = {
      contig: 'chr2',
      contig_length: 242193529,
      start: 75001,
      end: 170000,
      start_0based: 75000,
      end_0based: 170000,
      ref_seq: '',
      contigs: [{name: 'chr2', length: 242193529}],
      bam_tracks: [{
        track_index: 0,
        uri: 'gs://bucket/sample.bam',
        data: {reads: [], coverage: []},
      }],
      vcf_tracks: [],
      bed_tracks: [],
      bigwig_tracks: [],
      pangenome_tracks: [],
    };
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), true,
        '45 kb viewport centered inside 95 kb BAM buffer must be considered well-buffered');
    state.start = 110001;
    state.end = 155000; // 15,000 bp right margin >= 12,500 bp
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), true,
        'Panning 10 kb within 45 kb viewport must remain well-buffered without re-fetching');
    state.start = 115001;
    state.end = 160000; // 10,000 bp right margin < 12,500 bp
    assert.strictEqual(
        context.isViewportWellBuffered(0.75), false,
        'Panning within 12.5 kb of buffer edge must trigger background prefetch');
  });

  it('keeps black outline on pinned reads, matches pin badge/button heights, pins clicked Read Query Map segments across contigs, and renders clean BAM sticky toolbars',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, document} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Verify PINNED badge and Unpin button share identical height (20px)
       //    and inline-flex box alignment in styles.css
       const collectCssDeclarationsForClass = (cls) => {
         const out = [];
         const ruleRe = /([^{}]+)\{([^}]*)\}/g;
         let m;
         while ((m = ruleRe.exec(stylesCssSource)) !== null) {
           const selectors = m[1].split(',').map((s) => s.trim());
           if (selectors.includes(cls)) {
             out.push(m[2]);
           }
         }
         return out.join('\n');
       };
       const pinBadgeCss = collectCssDeclarationsForClass('.pin-status-badge');
       const unpinBtnCss = collectCssDeclarationsForClass('.btn-unpin');
       assert.ok(
           pinBadgeCss && unpinBtnCss,
           'Both .pin-status-badge and .btn-unpin CSS rules must exist');
       for (const [ruleName, cssBody] of [
                ['.pin-status-badge', pinBadgeCss],
                ['.btn-unpin', unpinBtnCss],
            ]) {
         assert.ok(
             /display:\s*inline-flex\b/.test(cssBody) &&
                 /align-items:\s*center\b/.test(cssBody) &&
                 /height:\s*20px\b/.test(cssBody) &&
                 /box-sizing:\s*border-box\b/.test(cssBody) &&
                 /line-height:\s*1\b/.test(cssBody) &&
                 /border:\s*1px\s+solid\b/.test(cssBody),
             `${ruleName} must enforce inline-flex + height: 20px + box-sizing: border-box + line-height: 1 + 1px border; got: ${
                 cssBody}`);
       }

       // 2. Set up a 3-segment split read (`chr7` -> `chr3` -> `chr7`) with a
       //    14 bp TSD overlap and verify:
       //    (a) Pinned read retains `#000000` black outline on static pileup
       //        canvas AND when hovered (and drawn after overlapping sibling
       //        reads so `#000000` is never overdrawn).
       //    (b) BAM sticky toolbar (`#bam-sticky-headers-layer`) shows only the
       //        track name, color/mod legend, and `N reads in view` (no
       //        `Ungrouped`, `Group:`, `Sort:`, `Size:`, `No Dups`, etc.).
       //    (c) Clicking another segment in the SVG Read Query Map (`<g>`)
       //        immediately makes that segment the pinned `Current` segment
       //        (even cross-chromosome and zoomed out > 50 kb, or with `..`
       //        truncated `cigar_summary`), survives Wave 1 `_revalidating`,
       //        and upgrades cleanly to the loaded BAM record on Wave 2.
       const leftSeg = {
         read_name: 'm84039_ccs_100991188/ccs',
         pos: 62328547,
         end_pos: 62334070,
         read_len: 17900,
         mapq: 60,
         mean_base_qual: 38,
         is_reverse: true,
         is_supplementary: false,
         flag: 0x10,
         haplotype: 1,
         left_soft_clip: 0,
         right_soft_clip: 12377,
         // Simulate Rust truncated cigar_summary (`..`) on a complex long read
         cigar_summary: '2500=1X..3022=12377S',
         sa_tag:
             'chr3,89460367,+,5892S6495=5513S,60,12;chr7,62334057,-,11996S5904=,60,5;',
         spans: [{start: 62328547, end: 62334070}],
         mismatches: [],
         insertions: [],
         deletions: [],
         has_methylation: true,
         base_mods: [],
         _sampleName: 'HG002 PacBio Revio',
         _trackIndex: 0,
       };
       const rightSegOnChr7 = {
         read_name: 'm84039_ccs_100991188/ccs',
         pos: 62334056,
         end_pos: 62339960,
         read_len: 17900,
         mapq: 60,
         mean_base_qual: 38,
         is_reverse: true,
         is_supplementary: true,
         flag: 0x810,
         haplotype: 1,
         left_soft_clip: 11996,
         right_soft_clip: 0,
         cigar_summary: '11996S5904=',
         sa_tag:
             'chr7,62328548,-,5523=12377S,60,8;chr3,89460367,+,5892S6495=5513S,60,12;',
         spans: [{start: 62334056, end: 62339960}],
         mismatches: [],
         insertions: [],
         deletions: [],
         has_methylation: true,
         base_mods: [],
         _sampleName: 'HG002 PacBio Revio',
         _trackIndex: 0,
       };
       const midSegOnChr3 = {
         read_name: 'm84039_ccs_100991188/ccs',
         pos: 89460366,
         end_pos: 89466861,
         read_len: 17900,
         mapq: 60,
         mean_base_qual: 39,
         is_reverse: false,
         is_supplementary: true,
         flag: 0x800,
         haplotype: 1,
         left_soft_clip: 5892,
         right_soft_clip: 5513,
         cigar_summary: '5892S6495=5513S',
         sa_tag:
             'chr7,62328548,-,5523=12377S,60,8;chr7,62334057,-,11996S5904=,60,5;',
         spans: [{start: 89460366, end: 89466861}],
         mismatches: [],
         insertions: [],
         deletions: [],
         has_methylation: true,
         base_mods: [],
         _sampleName: 'HG002 PacBio Revio',
         _trackIndex: 0,
       };

       state.fastaUri = 'gs://mock/GRCh38.fa';
       state.bamEntries = [{
         uri: 'gs://mock/hg002.bam',
         label: 'HG002 PacBio Revio',
         maxReads: 2500,
       }];
       state.vcfEntries = [];
       state.bedEntries = [];
       state.bigwigEntries = [];
       state.pangenomeEntries = [];
       state.trackList = [
         {id: 'ruler', type: 'ruler', name: 'Ruler', hidden: false},
         {id: 'reference', type: 'reference', name: 'Reference', hidden: false},
         {
           id: 'bam-0',
           type: 'bam',
           path: 'gs://mock/hg002.bam',
           name: 'HG002 PacBio Revio',
           hidden: false,
           colorMode: 'strand',
           groupBy: 'haplotype',
           sortBy: 'base',
           readSize: 'condensed',
           dupMode: 'hide',
           hideDuplicates: true,
           minMapq: 20,
           baseMods: 'all',
           linkSupplementary: true,
         },
       ];

       const chr7Data = {
         contig: 'chr7',
         contig_length: 159345973,
         start: 62328001,
         end: 62341000,
         start_0based: 62328000,
         end_0based: 62341000,
         window_bp: 13000,
         ref_seq: '',
         contigs: [
           {name: 'chr3', length: 198295559},
           {name: 'chr7', length: 159345973},
         ],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://mock/hg002.bam',
             resolved_path: 'gs://mock/hg002.bam',
             file_name: 'hg002.bam',
             sample_name: 'HG002 PacBio Revio',
             data: {
               reads: [leftSeg, rightSegOnChr7],
               coverage: [],
               total_reads_in_region: 2,
               sampled: false,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         pangenome_tracks: [],
       };

       state.contig = 'chr7';
       state.start = 62333801;
       state.end = 62334300;
       context.syncViewFromStartEnd();
       state.data = chr7Data;
       context.prepareTracksData(null, state.data);

       // Pin `leftSeg` and verify `#000000` black outline on static pileup
       // canvas AND when hovered
       state.selectedItem = {type: 'read', data: leftSeg};
       state.hoverRead = null;
       context.renderSelectionCard();
       assert.strictEqual(
           els.selectionPinBadge.classList.contains('hidden'), false,
           'PINNED badge must be visible when a read is selected');
       assert.strictEqual(
           els.btnUnpinSelection.classList.contains('hidden'), false,
           'Unpin button must be visible when a read is selected');

       context.invalidatePileupCache();
       const pileupCtx =
           document.getElementById('pileup-canvas').getContext('2d');
       pileupCtx.ops = [];
       context.renderPileupCanvas();
       const staticBlackStrokes = pileupCtx.ops.filter(
           (op) => (op[0] === 'stroke' && op[1] === '#000000') ||
               (op[0] === 'strokeRect' && op[5] === '#000000'));
       assert.ok(
           staticBlackStrokes.length >= 1,
           `Pinned read must render a #000000 black outline on the pileup canvas; ops=${
               JSON.stringify(pileupCtx.ops.filter((o) => o[0].startsWith('stroke')))}`);

       // Hovering the pinned read must STILL stroke `#000000` on the viewport
       // hover overlay (`#pileup-tooltip-canvas`) without re-blitting the
       // full-height `#pileup-canvas`.
       const tipCanvas = document.getElementById('pileup-tooltip-canvas');
       const tipCtx = tipCanvas ? tipCanvas.getContext('2d') : pileupCtx;
       state.hoverRead = leftSeg;
       pileupCtx.ops = [];
       tipCtx.ops = [];
       context.renderPileupCanvas();
       const hoverPinnedBlackStrokes = tipCtx.ops.filter(
           (op) => (op[0] === 'stroke' && op[1] === '#000000') ||
               (op[0] === 'strokeRect' && op[5] === '#000000'));
       assert.ok(
           hoverPinnedBlackStrokes.length >= 1,
           'Hovering a pinned read must retain its #000000 black outline');
       if (tipCanvas) {
         assert.strictEqual(
             pileupCtx.ops.length, 0,
             'Hovering on a static-cache hit must not re-blit #pileup-canvas');
       }
       state.hoverRead = null;

       // Verify BAM sticky toolbar (`#bam-sticky-headers-layer`) contains ONLY
       // track name, legend, and `2 reads in view` (no Group/Sort/Size/Filter
       // configuration tags)
       const bamStickyLayer =
           document.getElementById('bam-sticky-headers-layer');
       const stickyHtml = bamStickyLayer ? bamStickyLayer.innerHTML : '';
       const stickyChildrenHtml = bamStickyLayer ?
           bamStickyLayer.children.map((c) => c.innerHTML).join('\n') :
           '';
       const combinedStickyHtml = `${stickyHtml}\n${stickyChildrenHtml}`;
       assert.ok(
           combinedStickyHtml.includes('HG002 PacBio Revio') &&
               combinedStickyHtml.includes('bam-sticky-legend-group') &&
               combinedStickyHtml.includes('2 reads in view'),
           `BAM sticky toolbar must include track title, legend, and read count; got: ${
               combinedStickyHtml}`);
       for (const forbiddenToken of [
                'Ungrouped',
                'Group:',
                'Sort:',
                'Size:',
                'No Dups',
                'MAPQ',
                'Compact',
                'Squished',
            ]) {
         assert.ok(
             !combinedStickyHtml.includes(forbiddenToken),
             `BAM sticky toolbar must NOT include display configuration label '${
                 forbiddenToken}'; got: ${combinedStickyHtml}`);
       }

       // Verify same-contig 3-segment jump (`#1` -> `#3` when both are already
       // loaded in `chr7` BAM buffer) immediately pins `rightSegOnChr7` (`#3`)
       const origFetch = context.fetch;
       const origWinFetch = context.window.fetch;
       let resolveWave1 = null;
       let resolveWave2 = null;
       let regionFetchCount = 0;
       const gatedFetch = async (url) => {
         const u = String(url);
         if (!u.startsWith('/api/region')) {
           return origFetch(url);
         }
         regionFetchCount += 1;
         const parsedUrl = new URL(u, 'https://localhost:8080');
         const reqContig = parsedUrl.searchParams.get('contig') || state.contig;
         const reqBam = parsedUrl.searchParams.get('bam') || '';
         const reqStart = Number(parsedUrl.searchParams.get('start') || 1);
         const reqEnd = Number(parsedUrl.searchParams.get('end') || 1000);
         if (reqContig === 'chr3') {
           if (!reqBam) {
             await new Promise((res) => {
               resolveWave1 = res;
             });
             return {
               ok: true,
               status: 200,
               async json() {
                 return {
                   contig: 'chr3',
                   contig_length: 198295559,
                   start: reqStart,
                   end: reqEnd,
                   start_0based: reqStart - 1,
                   end_0based: reqEnd,
                   window_bp: reqEnd - reqStart + 1,
                   ref_seq: '',
                   contigs: chr7Data.contigs,
                   bam_tracks: [],
                   vcf_tracks: [],
                   bed_tracks: [],
                   bigwig_tracks: [],
                   pangenome_tracks: [],
                 };
               },
             };
           }
           await new Promise((res) => {
             resolveWave2 = res;
           });
           return {
             ok: true,
             status: 200,
             async json() {
               return {
                 contig: 'chr3',
                 contig_length: 198295559,
                 start: reqStart,
                 end: reqEnd,
                 start_0based: reqStart - 1,
                 end_0based: reqEnd,
                 window_bp: reqEnd - reqStart + 1,
                 ref_seq: '',
                 contigs: chr7Data.contigs,
                 bam_tracks: [
                   {
                     track_index: 0,
                     uri: 'gs://mock/hg002.bam',
                     resolved_path: 'gs://mock/hg002.bam',
                     file_name: 'hg002.bam',
                     sample_name: 'HG002 PacBio Revio',
                     data: {
                       reads: [midSegOnChr3],
                       coverage: [],
                       total_reads_in_region: 1,
                       sampled: false,
                     },
                   },
                 ],
                 vcf_tracks: [],
                 bed_tracks: [],
                 bigwig_tracks: [],
                 pangenome_tracks: [],
               };
             },
           };
         }
         return {
           ok: true,
           status: 200,
           async json() {
             return chr7Data;
           },
         };
       };
       context.fetch = gatedFetch;
       context.window.fetch = gatedFetch;
       try {
         context.renderSelectionCard();
         const svgSegLinksSameChr =
             els.selectionDetails.querySelectorAll('.sa-ribbon-seg');
         const seg3SvgLink = svgSegLinksSameChr.find(
             (el) => el.getAttribute('data-sa-rname') === 'chr7' &&
                 Number(el.getAttribute('data-sa-pos1')) === 62334057);
         assert.ok(
             seg3SvgLink,
             'Read Query Map SVG must expose a clickable <g> element for segment #3 (chr7:62,334,057)');
         seg3SvgLink.click();
         assert.ok(
             state.selectedItem && state.selectedItem.data &&
                 !state.selectedItem.data._provisionalSaPin &&
                 state.selectedItem.data.pos === 62334056 &&
                 state.selectedItem.data.flag === 0x810 &&
                 state.selectedItem.data._contig === 'chr7',
             'Clicking loaded same-contig segment #3 must immediately pin the loaded chr7:62,334,057 segment');
         assert.strictEqual(
             state.pendingPinMate, null,
             'Immediate same-contig segment pin must not leave pendingPinMate dangling');
         await new Promise((r) => setTimeout(r, 15));

         // Now zoom out to 100 kb (> 50 kb MAX_READ_LOADING_SPAN_BP) and click
         // cross-chromosome segment #2 (`chr3:89,460,367`) in the SVG Read
         // Query Map!
         state.selectedItem = {type: 'read', data: leftSeg};
         state.start = 62290001;
         state.end = 62390000;  // 100 kb span
         context.syncViewFromStartEnd();
         context.renderSelectionCard();

         const svgSegLinksCross =
             els.selectionDetails.querySelectorAll('.sa-ribbon-seg');
         const seg2SvgLink = svgSegLinksCross.find(
             (el) => el.getAttribute('data-sa-rname') === 'chr3' &&
                 Number(el.getAttribute('data-sa-pos1')) === 89460367);
         assert.ok(
             seg2SvgLink,
             'Read Query Map SVG must expose a clickable <g> element for segment #2 (chr3:89,460,367)');
         seg2SvgLink.click();

         // Immediately (BEFORE Wave 1 or Wave 2 resolves!):
         assert.strictEqual(state.contig, 'chr3');
         assert.ok(
             state.end - state.start + 1 <= 100000,
             `Jumping to an SA segment while zoomed out must clamp span <= 100 kb so reads load, got ${
                 state.end - state.start + 1}`);
         assert.ok(
             state.selectedItem && state.selectedItem.type === 'read' &&
                 state.selectedItem.data._provisionalSaPin === true &&
                 state.selectedItem.data._contig === 'chr3' &&
                 state.selectedItem.data.pos === 89460366,
             'Clicking unloaded cross-contig segment #2 must immediately pin a provisional read on chr3:89,460,367');
         assert.ok(
             state.pendingPinMate &&
                 state.pendingPinMate.targetContig === 'chr3' &&
                 state.pendingPinMate.targetPos0 === 89460366,
             'pendingPinMate must track targetContig=chr3 and targetPos0=89460366');

         // Verify the Read Query Map in the Inspector ALREADY highlights #2
         // (`chr3:89,460,367`) as CURRENT and keeps all 3 segments (#1, #2, #3)
         const provisionalRibbon = context.buildSplitReadQueryRibbon(
             state.selectedItem.data, state.data);
         assert.strictEqual(
             provisionalRibbon.segments.length, 3,
             'Provisional pinned segment must preserve all 3 segments even when source cigar_summary had `..` truncation');
         assert.strictEqual(
             provisionalRibbon.segments[1].rname, 'chr3',
             'Segment #2 in provisional ribbon must be chr3');
         assert.strictEqual(
             provisionalRibbon.segments[1].isThis, true,
             'Segment #2 (chr3) must immediately become Current (isThis=true) on click');

         // Release Progressive Wave 1 (`chr3` FASTA arrives while BAM track is
         // still `_loading: true` / `_revalidating: true`):
         await new Promise((r) => setTimeout(r, 10));
         assert.ok(resolveWave1, 'fetchRegion must issue Wave 1 FASTA query');
         resolveWave1();
         await new Promise((r) => setTimeout(r, 15));
         assert.ok(
             state.pendingPinMate !== null &&
                 state.selectedItem.data._provisionalSaPin === true,
             'Wave 1 with placeholder/revalidating BAM tracks must keep pendingPinMate alive until real chr3 reads arrive');

         // Release Wave 2 (`chr3` BAM reads arrive):
         assert.ok(resolveWave2, 'fetchRegion must issue Wave 2 BAM query');
         resolveWave2();
         await new Promise((r) => setTimeout(r, 20));
         assert.strictEqual(
             state.pendingPinMate, null,
             'Wave 2 arrival must resolve and clear pendingPinMate');
         assert.ok(
             state.selectedItem && state.selectedItem.data &&
                 !state.selectedItem.data._provisionalSaPin &&
                 state.selectedItem.data.pos === 89460366 &&
                 state.selectedItem.data.end_pos === 89466861 &&
                 state.selectedItem.data._contig === 'chr3',
             'Wave 2 arrival must upgrade state.selectedItem.data from provisional to the loaded midSegOnChr3 BamReadRecord with _contig = chr3');

         // Finally, from `midSegOnChr3` (#2 on chr3), click `#3` (`chr7:62,334,057`)
         // and verify `#3` immediately becomes the pinned Current segment with
         // all 3 segments preserved!
         const svgSegLinksFromChr3 =
             els.selectionDetails.querySelectorAll('.sa-ribbon-seg');
         const seg3FromChr3 = svgSegLinksFromChr3.find(
             (el) => el.getAttribute('data-sa-rname') === 'chr7' &&
                 Number(el.getAttribute('data-sa-pos1')) === 62334057);
         assert.ok(
             seg3FromChr3,
             'Inspector on chr3 must expose clickable <g> for segment #3 (chr7:62,334,057)');
         seg3FromChr3.click();
         const ribbonAfterJump3 = context.buildSplitReadQueryRibbon(
             state.selectedItem.data, state.data);
         assert.strictEqual(ribbonAfterJump3.segments.length, 3);
         assert.strictEqual(ribbonAfterJump3.segments[0].isPrimary, true);
         assert.strictEqual(ribbonAfterJump3.segments[2].rname, 'chr7');
         assert.strictEqual(ribbonAfterJump3.segments[2].pos1, 62334057);
         assert.strictEqual(
             ribbonAfterJump3.segments[2].isThis, true,
             'Jumping from Supp #2 (chr3) to Supp #3 (chr7) must immediately pin Supp #3 as Current');
         assert.ok(regionFetchCount >= 2);
         await new Promise((r) => setTimeout(r, 15));
       } finally {
         context.fetch = origFetch;
         context.window.fetch = origWinFetch;
       }
     });

  it('makes paired-read SVG mate segment clickable (including unloaded cross-chr toggle-back) and prevents Inspector read-name wrapping',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Verify read-name and paired-read segment CSS rules in styles.css
       const collectCssDeclarationsForSelector = (sel) => {
         const out = [];
         const ruleRe = /([^{}]+)\{([^}]*)\}/g;
         let m;
         while ((m = ruleRe.exec(stylesCssSource)) !== null) {
           const selectors = m[1].split(',').map((s) => s.trim());
           if (selectors.includes(sel)) {
             out.push(m[2]);
           }
         }
         return out.join('\n');
       };

       const labelRowCss =
           collectCssDeclarationsForSelector('.selected-read-label-row');
       assert.ok(
           /font-size:\s*(?:9(?:\.5)?|10)px\b/.test(labelRowCss) &&
               /white-space:\s*nowrap\b/.test(labelRowCss),
           `.selected-read-label-row must use compact <=10px nowrap typography; got: ${
               labelRowCss}`);

       const selReadNameCss = `${
           collectCssDeclarationsForSelector('.selected-read-name-value')}\n${
           collectCssDeclarationsForSelector(
               '.selected-read-name-value.is-read-name')}`;
       assert.ok(
           /font-size:\s*(?:9(?:\.5)?|10)px\b/.test(selReadNameCss) &&
               /white-space:\s*nowrap\b/.test(selReadNameCss) &&
               /overflow:\s*hidden\b/.test(selReadNameCss) &&
               /text-overflow:\s*ellipsis\b/.test(selReadNameCss),
           `.selected-read-name-value.is-read-name must prevent multi-line wrapping with <=10px font-size + nowrap + ellipsis; got: ${
               selReadNameCss}`);

       const inspReadNameCss =
           collectCssDeclarationsForSelector('.insp-read-name-val');
       assert.ok(
           /font-size:\s*(?:9(?:\.5)?|10)px\b/.test(inspReadNameCss) &&
               /white-space:\s*nowrap\b/.test(inspReadNameCss) &&
               /overflow:\s*hidden\b/.test(inspReadNameCss) &&
               /text-overflow:\s*ellipsis\b/.test(inspReadNameCss),
           `.insp-read-name-val must prevent multi-line wrapping with <=10px font-size + nowrap + ellipsis; got: ${
               inspReadNameCss}`);

       const mateLinkHoverCss = collectCssDeclarationsForSelector(
           '.sam-pair-seg.is-mate-link:hover polygon');
       assert.ok(
           /fill-opacity:\s*0\.4\b/.test(mateLinkHoverCss),
           `.sam-pair-seg.is-mate-link:hover polygon must highlight on hover; got: ${
               mateLinkHoverCss}`);

       // 2. Test long Illumina read name tooltip + single-line class, and
       //    cross-chromosome paired-end read clicking (and toggling back before
       //    mate loads) without any `Jump to Mate` button
       const illuminaReadName = 'A00744:46:HV3C3DSXX:2:1467:10511:5321';
       const r2OnChr7 = {
         read_name: illuminaReadName,
         pos: 10001059,
         end_pos: 10001209,
         read_len: 150,
         mapq: 60,
         mean_base_qual: 37,
         flag: 0x83, // paired + proper + R2 (forward), mate reverse on chr3
         is_paired: true,
         is_proper_pair: false,
         is_reverse: false,
         is_mate_reverse: true,
         is_mate_unmapped: false,
         is_read1: false,
         is_read2: true,
         is_duplicate: false,
         is_supplementary: false,
         mate_pos: 89460366,
         mate_contig: 'chr3',
         insert_size: 0,
         cigar_summary: '150M',
         left_soft_clip: 0,
         right_soft_clip: 0,
         spans: [{start: 10001059, end: 10001209}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         aux_tags: {},
         base_mods: [],
         _contig: 'chr7',
         _trackIndex: 0,
       };

       state.contig = 'chr7';
       state.start = 10000900;
       state.end = 10001500;
       context.syncViewFromStartEnd();
       state.data = {
         contig: 'chr7',
         contig_length: 159345973,
         start_0based: 10000000,
         end_0based: 10003000,
         window_bp: 3000,
         ref_seq: '',
         contigs: [
           {name: 'chr3', length: 198295559},
           {name: 'chr7', length: 159345973},
         ],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://mock/illumina.bam',
             resolved_path: 'gs://mock/illumina.bam',
             file_name: 'illumina.bam',
             sample_name: 'HG002 Illumina',
             data: {
               reads: [r2OnChr7],
               coverage: [],
               total_reads_in_region: 1,
               sampled: false,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         pangenome_tracks: [],
       };
       context.prepareTracksData(null, state.data);

       const origFetch = context.fetch;
       const origWinFetch = context.window.fetch;
       context.fetch = () => new Promise(() => {}); // hold network fetch open
       context.window.fetch = context.fetch;
       try {
         state.selectedItem = {type: 'read', data: r2OnChr7};
         context.renderSelectionCard();
         context.updateCursorInspector(10001060);

         assert.strictEqual(
             els.inspReadName.textContent, illuminaReadName,
             '#insp-read-name must display full Illumina read name');
         assert.strictEqual(
             els.inspReadName.title, illuminaReadName,
             '#insp-read-name must expose full Illumina read name in title tooltip');

         const readNameBannerVal = els.selectionDetails.querySelector(
             '.selected-read-name-value.is-read-name');
         assert.ok(
             readNameBannerVal,
             'Read Inspector banner must render .selected-read-name-value.is-read-name');
         assert.strictEqual(
             readNameBannerVal.getAttribute('title'), illuminaReadName,
             '.selected-read-name-value.is-read-name must carry full read name title tooltip');

         assert.strictEqual(
             els.selectionDetails.querySelector('.sam-pair-mate-jump-btn'),
             null, 'Separate Jump to Mate button must be removed');
         const pairSegsBefore =
             els.selectionDetails.querySelectorAll('.sam-pair-seg');
         assert.strictEqual(pairSegsBefore.length, 2);
         assert.strictEqual(
             pairSegsBefore[0].classList.contains('is-current'), true,
             'Left THIS segment must start as is-current');
         assert.strictEqual(
             pairSegsBefore[1].classList.contains('is-mate-link'), true,
             'Right MATE segment must start as clickable is-mate-link');

         // Click right MATE segment (`chr3:89,460,367`) while fetch is held open
         pairSegsBefore[1].click();
         assert.strictEqual(state.contig, 'chr3');
         assert.strictEqual(r2OnChr7._toggledToMate, true);
         assert.ok(
             state.pendingPinMate &&
                 state.pendingPinMate.targetContig === 'chr3' &&
                 state.pendingPinMate.targetPos0 === 89460366,
             'Clicking cross-chr MATE segment must register pendingPinMate for chr3:89460367');

         // While at unloaded mate locus (`_toggledToMate === true`), right MATE
         // segment is active and left THIS segment becomes clickable to jump back!
         const pairSegsAtMate =
             els.selectionDetails.querySelectorAll('.sam-pair-seg');
         assert.strictEqual(pairSegsAtMate.length, 2);
         assert.strictEqual(
             pairSegsAtMate[0].classList.contains('is-mate-link'), true,
             'While viewing unloaded mate locus, left THIS segment must become clickable to jump back');
         assert.strictEqual(
             pairSegsAtMate[1].classList.contains('is-current'), true,
             'While viewing unloaded mate locus, right MATE segment must be highlighted as is-current');

         pairSegsAtMate[0].click();
         assert.strictEqual(state.contig, 'chr7');
         assert.strictEqual(r2OnChr7._toggledToMate, false);

         // Unmapped mate (`0x8`) must render `is-unmapped` and zero `[data-mate-pos]` links
         const unmappedMateRead = {
           ...r2OnChr7,
           flag: 0x49, // paired + R1 + mate unmapped (0x8)
           is_mate_unmapped: true,
           mate_pos: null,
           mate_contig: '',
         };
         state.selectedItem = {type: 'read', data: unmappedMateRead};
         context.renderSelectionCard();
         assert.strictEqual(
             els.selectionDetails.querySelector('[data-mate-pos]'), null,
             'Unmapped mate diagram must not expose clickable [data-mate-pos]');
       const unmappedSeg =
           els.selectionDetails.querySelector('.sam-pair-seg.is-unmapped');
       assert.ok(
           unmappedSeg,
           'Unmapped mate diagram must render .sam-pair-seg.is-unmapped');
       } finally {
         context.fetch = origFetch;
         context.window.fetch = origWinFetch;
       }
     });

  it('chains inline inverted split-read segments on the same row by default, draws 5\'->3\' directional chevron (< / >) indicators, and resolves coordinate-sorted SA primary segments',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, document} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Default `linkSupplementary` is true, omitted `ls` in Share payloads
       //    defaults to true, and explicit `ls: false` round-trips cleanly.
       assert.strictEqual(
           state.linkSupplementary, true,
           'state.linkSupplementary must default to true');
       context.applyStatelessStatePayload({
         pre: 'test_preset_grch38',
         tr: [{n: 'HG002 PacBio Revio', t: 'bam', p: 'gs://mock/hg002.bam'}],
       });
       assert.strictEqual(
           state.trackList[0].linkSupplementary, true,
           'Omitted `ls` in stateless Share payload must default linkSupplementary to true');
       state.trackList[0].linkSupplementary = false;
       const shareDisabled = context.buildStatelessShareState();
       assert.strictEqual(
           shareDisabled.tr[0].ls, false,
           'Explicitly disabled linkSupplementary must serialize `ls: false`');
       context.applyStatelessStatePayload(shareDisabled);
       assert.strictEqual(
           state.trackList[0].linkSupplementary, false,
           'Applying `ls: false` Share payload must preserve linkSupplementary === false');
       // Re-enable default inline split-read chaining for pileup verification
       state.trackList[0].linkSupplementary = true;

       // 2. Construct realistic chr20:10806567-10809129 HP1 618 bp inversion
       //    reads for both + / - / + (`48956682/ccs`) and - / + / - (`206242925/ccs`)
       const fwdReadName = 'm84005_220827_014912_s1/48956682/ccs';
       const seg1 = {
         read_name: fwdReadName,
         pos: 10803667,
         end_pos: 10807816,
         read_len: 19337,
         mapq: 60,
         mean_base_qual: 38,
         flag: 0x800,
         is_paired: false,
         is_proper_pair: false,
         is_reverse: false,
         is_mate_reverse: false,
         is_mate_unmapped: false,
         is_read1: false,
         is_read2: false,
         is_duplicate: false,
         is_supplementary: true,
         mate_pos: null,
         mate_contig: '',
         insert_size: 0,
         haplotype: 1,
         // Coordinate-sorted SA:Z: lists supplementary inverted seg2 BEFORE
         // primary seg3 (`10808435,+`)!
         sa_tag:
             'chr20,10807817,-,14570S618=4149S,60,6;chr20,10808435,+,4767S14570=,60,0;',
         cigar_summary: '4149=15188S',
         left_soft_clip: 0,
         right_soft_clip: 15188,
         spans: [{start: 10803667, end: 10807816}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         aux_tags: {HP: '1'},
         base_mods: [],
         _contig: 'chr20',
         _trackIndex: 0,
       };
       const seg2 = {
         ...seg1,
         pos: 10807816,
         end_pos: 10808434,
         flag: 0x810,
         is_reverse: true,
         is_supplementary: true,
         sa_tag:
             'chr20,10803668,+,4149=15188S,60,1;chr20,10808435,+,4767S14570=,60,0;',
         cigar_summary: '14570S618=4149S',
         left_soft_clip: 14570,
         right_soft_clip: 4149,
         spans: [{start: 10807816, end: 10808434}],
       };
       const seg3 = {
         ...seg1,
         pos: 10808434,
         end_pos: 10823004,
         flag: 0,
         is_reverse: false,
         is_supplementary: false,
         sa_tag:
             'chr20,10803668,+,4149=15188S,60,1;chr20,10807817,-,14570S618=4149S,60,6;',
         cigar_summary: '4767S14570=',
         left_soft_clip: 4767,
         right_soft_clip: 0,
         spans: [{start: 10808434, end: 10823004}],
       };

       const revReadName = 'm84005_220827_014912_s1/206242925/ccs';
       const rSeg1 = {
         ...seg1,
         read_name: revReadName,
         pos: 10796050,
         end_pos: 10807816,
         read_len: 18984,
         flag: 0x10,
         is_reverse: true,
         is_supplementary: false,
         sa_tag:
             'chr20,10807817,+,6600S618=11766S,60,6;chr20,10808435,-,12384S6600=,60,0;',
         cigar_summary: '11766=7218S',
         left_soft_clip: 0,
         right_soft_clip: 7218,
         spans: [{start: 10796050, end: 10807816}],
       };
       const rSeg2 = {
         ...rSeg1,
         pos: 10807816,
         end_pos: 10808434,
         flag: 0x800,
         is_reverse: false,
         is_supplementary: true,
         sa_tag:
             'chr20,10796051,-,11766=7218S,60,1;chr20,10808435,-,12384S6600=,60,0;',
         cigar_summary: '6600S618=11766S',
         left_soft_clip: 6600,
         right_soft_clip: 11766,
         spans: [{start: 10807816, end: 10808434}],
       };
       const rSeg3 = {
         ...rSeg1,
         pos: 10808434,
         end_pos: 10815034,
         flag: 0x810,
         is_reverse: true,
         is_supplementary: true,
         sa_tag:
             'chr20,10796051,-,11766=7218S,60,1;chr20,10807817,+,6600S618=11766S,60,6;',
         cigar_summary: '12384S6600=',
         left_soft_clip: 12384,
         right_soft_clip: 0,
         spans: [{start: 10808434, end: 10815034}],
       };

       const chr20Data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 10806567,
         end: 10809129,
         start_0based: 10806566,
         end_0based: 10809129,
         window_bp: 2563,
         ref_seq: 'A'.repeat(2563),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://mock/hg002.bam',
             resolved_path: 'gs://mock/hg002.bam',
             file_name: 'hg002.bam',
             sample_name: 'HG002 PacBio Revio',
             data: {
               reads: [seg1, seg2, seg3, rSeg1, rSeg2, rSeg3],
               coverage: [],
               num_rows: 2,
               total_reads_in_window: 6,
               has_haplotype_tags: true,
               has_sa_tags: true,
               available_aux_tags: ['HP', 'SA'],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         pangenome_tracks: [],
       };

       state.contig = 'chr20';
       state.start = 10806567;
       state.end = 10809129;
       context.syncViewFromStartEnd();
       state.data = chr20Data;
       context.prepareTracksData(null, state.data);

       // Both 3-segment inversion reads must pack inline on single rows!
       assert.strictEqual(
           seg1.row, seg2.row,
           '+/-/+ left flank and inverted middle segment must share the same row');
       assert.strictEqual(
           seg2.row, seg3.row,
           '+/-/+ inverted middle segment and right flank must share the same row');
       assert.strictEqual(
           rSeg1.row, rSeg2.row,
           '-/+/- left flank and inverted middle segment must share the same row');
       assert.strictEqual(
           rSeg2.row, rSeg3.row,
           '-/+/- inverted middle segment and right flank must share the same row');
       assert.notStrictEqual(
           seg1.row, rSeg1.row,
           'Distinct spanning reads must occupy separate rows');

       // Only the 618 bp middle segments (`seg2` and `rSeg2`) are inverted
       assert.strictEqual(seg1._isInvertedSplitSeg, false);
       assert.strictEqual(seg2._isInvertedSplitSeg, true);
       assert.strictEqual(seg3._isInvertedSplitSeg, false);
       assert.strictEqual(rSeg1._isInvertedSplitSeg, false);
       assert.strictEqual(rSeg2._isInvertedSplitSeg, true);
       assert.strictEqual(rSeg3._isInvertedSplitSeg, false);

       // Verify all 4 split junctions carry `isInversion: true`, `queryGapBp: 0`,
       // and no false `transSa` match
       const suppLinks = chr20Data.bam_tracks[0].data.supp_links || [];
       assert.strictEqual(
           suppLinks.length, 4,
           'Two 3-segment inline reads must produce 4 split junctions');
       for (const sLink of suppLinks) {
         assert.strictEqual(
             sLink.isInversion, true,
             'Opposite-strand split junction must set isInversion === true');
         assert.strictEqual(
             sLink.queryGapBp, 0,
             'Blunt-end 5\'->3\' molecule coordinates must report 0 bp queryGapBp');
         assert.strictEqual(
             sLink.transSa, null,
             'Reverse-complemented middle segment must not falsely match downstream flank as transSa');
       }

       // Verify `buildSplitReadQueryRibbon` identifies `seg3` (`10808435,+`) as
       // `isPrimary === true` even though `seg2` came first in `seg1.sa_tag`!
       const ribbonFromSeg1 =
           context.buildSplitReadQueryRibbon(seg1, state.data);
       assert.strictEqual(ribbonFromSeg1.segments.length, 3);
       const primInRibbon =
           ribbonFromSeg1.segments.find((s) => s.isPrimary === true);
       assert.ok(primInRibbon, 'Ribbon must identify a Primary segment');
       assert.strictEqual(
           primInRibbon.pos1, 10808435,
           'Ground-truth primary alignment seg3 (10808435,+) must be marked Primary despite coordinate-sorted SA:Z:');

       // Verify dark-mode and light-mode canvas rendering of inversion border +
       // 5'->3' directional `<` / `>` chevron strokes, BAM sticky legend badge,
       // and hover tooltips
       state.theme = 'dark';
       context.syncThemeToggleButtonUI('dark');
       context.invalidatePileupCache();
       const pileupCtx =
           document.getElementById('pileup-canvas').getContext('2d');
       pileupCtx.recordPaths = true;
       pileupCtx.strokedPaths = [];
       pileupCtx.filledPaths = [];
       pileupCtx.ops = [];
       context.renderPileupCanvas();
       const darkStrokes =
           pileupCtx.ops.filter((op) => op[0] === 'stroke').map((op) => op[1]);
       assert.ok(
           darkStrokes.includes('#c084fc'),
           `Dark mode pileup must stroke #c084fc inversion outline; got: ${
               JSON.stringify(darkStrokes)}`);
       assert.ok(
           darkStrokes.includes('#f3e8ff') && darkStrokes.includes('#6b21a8'),
           `Dark mode pileup must stroke #f3e8ff lip + #6b21a8 full-height chevron (< / >) seams; got: ${
               JSON.stringify(darkStrokes)}`);

       // Verify subtle directional cast-shadow polygons (`filledPaths` with
       // 6-vertex V-band subpaths) are drawn for overlapping segments
       const shadowBands =
           (pileupCtx.filledPaths || [])
               .filter((p) => p.fillStyle === '#020617')
               .flatMap((p) => p.subpaths.filter((sp) => sp.length === 6));
       assert.ok(
           shadowBands.length >= 4,
           `Inverted segments must render feathered 6-vertex cast-shadow bands; got ${
               shadowBands.length}`);

       // Mathematically verify full-height Option A chevron directions:
       // - `seg2` (`is_reverse: true`, `-` strand inside +/-/+) draws `<`
       //   (`x_tip < x_arms`, `y_top < y_tip < y_bot`, `y_bot - y_top === 10`)
       // - `rSeg2` (`is_reverse: false`, `+` strand inside -/+/-) draws `>`
       //   (`x_tip > x_arms`, `y_top < y_tip < y_bot`, `y_bot - y_top === 10`)
       const chevronPaths =
           (pileupCtx.strokedPaths || [])
               .filter((p) => p.strokeStyle === '#6b21a8')
               .flatMap((p) => p.subpaths.filter((sp) => sp.length === 3));
       assert.ok(
           chevronPaths.length >= 2,
           'Must stroke 3-vertex chevron subpaths for both inverted segments');
       let sawLeftPointingChevron = false;
       let sawRightPointingChevron = false;
       for (const [[x0, y0], [xTip, yTip], [x2, y2]] of chevronPaths) {
         assert.ok(
             y0 < yTip && yTip < y2,
             `Chevron must be oriented horizontally (top -> middle tip -> bottom); got y=(${
                 y0}, ${yTip}, ${y2})`);
         assert.ok(
             Math.abs((y2 - y0) - 10) < 1e-6 &&
                 Math.abs(yTip - (y0 + y2) / 2) < 1e-6,
             `Chevron must touch exact top and bottom of normal 10px read; got y=(${
                 y0}, ${yTip}, ${y2})`);
         if (xTip < x0 && xTip < x2) {
           sawLeftPointingChevron = true;
         } else if (xTip > x0 && xTip > x2) {
           sawRightPointingChevron = true;
         } else {
           assert.fail(`Unexpected chevron x vertices: (${x0}, ${xTip}, ${x2})`);
         }
       }
       assert.strictEqual(
           sawLeftPointingChevron, true,
           '- strand inverted segment (seg2 in +/-/+) must draw left-pointing < chevrons');
       assert.strictEqual(
           sawRightPointingChevron, true,
           '+ strand inverted segment (rSeg2 in -/+/-) must draw right-pointing > chevrons');
       pileupCtx.recordPaths = false;

       const bamStickyLayer =
           document.getElementById('bam-sticky-headers-layer');
       const combinedStickyHtml = bamStickyLayer ?
           `${bamStickyLayer.innerHTML}\n${
               bamStickyLayer.children.map((c) => c.innerHTML).join('\n')}` :
           '';
       assert.ok(
           combinedStickyHtml.includes('bam-sticky-inv-badge') &&
               combinedStickyHtml.includes('Inverted'),
           `BAM sticky toolbar must include '<> Inverted' legend item when inverted segments are visible; got: ${
               combinedStickyHtml}`);

       // Hovering `seg2` (`-` inverted) adds ` · < INV` and hovering `rSeg2`
       // (`+` inverted) adds ` · > INV` to the floating read pill; hovering an
       // inversion breakpoint renders `Hovered Inversion Breakpoint (<>)` in
       // the Inspector and `INVERSION BREAKPOINT (<>)` on canvas!
       const tooltipCtx =
           document.getElementById('pileup-tooltip-canvas').getContext('2d');
       state.selectedItem = null;
       state.hoverRead = seg2;
       state.hoverIndel = null;
       tooltipCtx.ops = [];
       context.renderPileupCanvas();
       const readHoverTextsMinus =
           tooltipCtx.ops.filter((op) => op[0] === 'fillText')
               .map((op) => op[1]);
       assert.ok(
           readHoverTextsMinus.some((t) => t.includes('< INV')),
           `Hovering - inverted segment must include '< INV' in floating read pill; got: ${
               JSON.stringify(readHoverTextsMinus)}`);

       state.hoverRead = rSeg2;
       tooltipCtx.ops = [];
       context.renderPileupCanvas();
       const readHoverTextsPlus =
           tooltipCtx.ops.filter((op) => op[0] === 'fillText')
               .map((op) => op[1]);
       assert.ok(
           readHoverTextsPlus.some((t) => t.includes('> INV')),
           `Hovering + inverted segment must include '> INV' in floating read pill; got: ${
               JSON.stringify(readHoverTextsPlus)}`);

       const fwdLeftLink =
           suppLinks.find((sl) => sl.r1 === seg1 && sl.r2 === seg2);
       assert.ok(fwdLeftLink, 'Must find split_junction linking seg1 -> seg2');
       state.selectedItem = {type: 'read', data: seg1};
       state.hoverRead = seg2;
       state.hoverIndel =
           {type: 'split_junction', read: seg2, sLink: fwdLeftLink};
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes(
               'Hovered Inversion Breakpoint (&lt;&gt;)') ||
               els.selectionDetails.innerHTML.includes(
                   'Hovered Inversion Breakpoint (<>)'),
           'Inspector callout must label hovered opposite-strand junction as Hovered Inversion Breakpoint (<>)');
       tooltipCtx.ops = [];
       context.renderPileupCanvas();
       const fillTexts = tooltipCtx.ops.filter((op) => op[0] === 'fillText')
                             .map((op) => op[1]);
       assert.ok(
           fillTexts.some((t) => t.includes('INVERSION BREAKPOINT (<>)')),
           `Hovering inversion junction must render 'INVERSION BREAKPOINT (<>)' tooltip; got: ${
               JSON.stringify(fillTexts)}`);
       state.selectedItem = null;
       state.hoverRead = null;
       state.hoverIndel = null;

       // Verify light-mode palette strokes (`#9333ea` outline + `#2e1065` seams)
       state.theme = 'light';
       context.syncThemeToggleButtonUI('light');
       context.invalidatePileupCache();
       pileupCtx.recordPaths = true;
       pileupCtx.filledPaths = [];
       pileupCtx.ops = [];
       context.renderPileupCanvas();
       const lightStrokes =
           pileupCtx.ops.filter((op) => op[0] === 'stroke').map((op) => op[1]);
       assert.ok(
           lightStrokes.includes('#9333ea'),
           `Light mode pileup must stroke #9333ea inversion outline; got: ${
               JSON.stringify(lightStrokes)}`);
       assert.ok(
           lightStrokes.includes('#7e22ce'),
           `Light mode pileup must stroke #7e22ce 5'->3' chevron (< / >) seams; got: ${
               JSON.stringify(lightStrokes)}`);
       const lightShadowBands =
           (pileupCtx.filledPaths || [])
               .filter((p) => p.fillStyle === '#0f172a')
               .flatMap((p) => p.subpaths.filter((sp) => sp.length === 6));
       assert.ok(
           lightShadowBands.length >= 4,
           `Light mode must render feathered 6-vertex cast-shadow bands; got ${
               lightShadowBands.length}`);
       pileupCtx.recordPaths = false;
     });

  it('defaults to light mode, persists user #btn-theme toggles in localStorage, and never lets YAML, presets, or share URLs overwrite theme',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, document, createdBlobUrls} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Verify `#btn-theme` has `btn`, `btn-ghost`, and `btn-icon-text`
       //    matching sibling header buttons (`#btn-share-link`, `#btn-toggle-sidebar`)
       assert.ok(els.btnTheme, '#btn-theme must exist');
       assert.ok(els.themeToggleIcon, '#theme-toggle-icon SVG must exist');
       assert.ok(els.themeToggleLabel, '#theme-toggle-label span must exist');
       for (const cls of ['btn', 'btn-ghost', 'btn-icon-text']) {
         assert.strictEqual(
             els.btnTheme.classList.contains(cls), true,
             `#btn-theme must include class '${cls}' so its height matches sibling header buttons`);
       }

       // 2. Initial default light theme shows moon icon + `Dark Mode`
       assert.strictEqual(state.theme, 'light');
       assert.strictEqual(
           document.documentElement.getAttribute('data-theme'), 'light');
       assert.strictEqual(
           els.themeToggleIcon.getAttribute('data-icon'), 'moon',
           'Light mode must display moon icon to switch to Dark Mode');
       assert.ok(
           els.themeToggleIcon.innerHTML.includes('M12 3a9 9 0 1 0 9 9'),
           'Moon SVG path must be rendered inside #theme-toggle-icon');
       assert.strictEqual(els.themeToggleLabel.textContent, 'Dark Mode');

       // 3. Clicking `#btn-theme` switches to dark mode with sun icon + `Light Mode` and saves to localStorage
       els.btnTheme.click();
       assert.strictEqual(state.theme, 'dark');
       assert.strictEqual(
           document.documentElement.getAttribute('data-theme'), 'dark');
       assert.strictEqual(
           els.themeToggleIcon.getAttribute('data-icon'), 'sun',
           'Dark mode must display sun icon to switch to Light Mode');
       assert.strictEqual(els.themeToggleLabel.textContent, 'Light Mode');
       assert.strictEqual(
           context.window.localStorage.getItem('spindle.theme.v1'), 'dark');

       // 4. External configs (view, presets, YAML, Share URLs) must NEVER overwrite user theme
       context.applyViewConfigSection({theme: 'light'});
       assert.strictEqual(state.theme, 'dark');
       context.applyPreset({
         id: 'test_preset',
         name: 'Test Preset',
         fasta_uri: 'gs://bucket/ref.fa',
         default_contig: 'chr20',
         default_start: 10000100,
         default_end: 10000200,
         view: {theme: 'light'},
         track_list: [],
       });
       assert.strictEqual(state.theme, 'dark');
       context.applyTracksYamlConfig({
         meta: {region: 'chr20:10,000,100-10,000,200'},
         fasta_uri: 'gs://bucket/ref.fa',
         view: {theme: 'light'},
         track_list: [],
       });
       assert.strictEqual(state.theme, 'dark');
       context.applyStatelessStatePayload({
         reg: 'chr20:10000100-10000200',
         vw: {th: 'light'},
       });
       assert.strictEqual(state.theme, 'dark');
       assert.strictEqual(
           document.documentElement.getAttribute('data-theme'), 'dark');

       // 5. Clicking `#btn-theme` toggles back to light mode, and dark YAML configs still cannot overwrite it
       els.btnTheme.click();
       assert.strictEqual(state.theme, 'light');
       assert.strictEqual(
           els.themeToggleIcon.getAttribute('data-icon'), 'moon');
       assert.strictEqual(els.themeToggleLabel.textContent, 'Dark Mode');
       assert.strictEqual(
           context.window.localStorage.getItem('spindle.theme.v1'), 'light');

       context.applyTracksYamlConfig({
         meta: {region: 'chr20:10,000,100-10,000,200'},
         fasta_uri: 'gs://bucket/ref.fa',
         view: {theme: 'dark'},
         track_list: [],
       });
       assert.strictEqual(state.theme, 'light');

       // 6. Exported Share URLs and YAMLs omit theme
       const shareObj = context.buildStatelessShareState();
       assert.strictEqual(shareObj.vw.th, undefined);
       createdBlobUrls.length = 0;
       context.exportCurrentTracksYaml();
       assert.ok(createdBlobUrls.length >= 1);
       const exportedYaml =
           await createdBlobUrls[createdBlobUrls.length - 1].text();
       assert.strictEqual(
           exportedYaml.includes('theme:'), false,
           'Exported YAML must not include user-owned theme');
     });

  it('labels mixed-strand non-paired split reads as Multi when grouping by strand and places Base Modifications above Color/Group/Sort in Config and context menu',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       context.applyStatelessStatePayload({
         pre: 'test_preset_grch38',
         tr: [
           {
             n: 'HG002 PacBio Revio',
             t: 'bam',
             p: 'gs://mock/pacbio.bam',
             gb: 'strand',
           },
           {
             n: 'HG002 Illumina Paired',
             t: 'bam',
             p: 'gs://mock/illumina.bam',
             gb: 'strand',
             pr: true,
           },
         ],
       });

       const pbBamItem =
           state.trackList.find((t) => t.path === 'gs://mock/pacbio.bam');
       const ilmnBamItem =
           state.trackList.find((t) => t.path === 'gs://mock/illumina.bam');
       assert.ok(pbBamItem && ilmnBamItem);

       // 1. Verify section ordering in Config sidebar (`renderTrackSettingsPane`)
       //    and right-click context menu (`openTrackContextMenu`):
       //    `Base Modifications (MM/ML)` -> `Color Reads By` -> `Group Reads By` -> `Sort Reads By`
       context.openTrackSettingsInSidebar(pbBamItem.id);
       const configHtml = els.sidebarPaneTracks.innerHTML;
       const cfgModsIdx = configHtml.indexOf('Base Modifications (MM/ML)');
       const cfgColorIdx = configHtml.indexOf('Color Reads By');
       const cfgGroupIdx = configHtml.indexOf('Group Reads By');
       const cfgSortIdx = configHtml.indexOf('Sort Reads By');
       assert.ok(
           cfgModsIdx >= 0 && cfgColorIdx > cfgModsIdx &&
               cfgGroupIdx > cfgColorIdx && cfgSortIdx > cfgGroupIdx,
           `Config sidebar must order Base Modifications before Color/Group/Sort; indices=${
               JSON.stringify(
                   {cfgModsIdx, cfgColorIdx, cfgGroupIdx, cfgSortIdx})}`);

       context.openTrackContextMenu(pbBamItem, 120, 120);
       const ctxHtml = els.trackContextMenu.innerHTML;
       const ctxModsIdx = ctxHtml.indexOf('Base Modifications (MM/ML)');
       const ctxColorIdx = ctxHtml.indexOf('Color Reads By');
       const ctxGroupIdx = ctxHtml.indexOf('Group Reads By');
       const ctxSortIdx = ctxHtml.indexOf('Sort Reads By');
       assert.ok(
           ctxModsIdx >= 0 && ctxColorIdx > ctxModsIdx &&
               ctxGroupIdx > ctxColorIdx && ctxSortIdx > ctxGroupIdx,
           `Right-click context menu must order Base Modifications before Color/Group/Sort; indices=${
               JSON.stringify(
                   {ctxModsIdx, ctxColorIdx, ctxGroupIdx, ctxSortIdx})}`);

       // 2. Verify `groupBy === 'strand'` labels non-paired PacBio split reads
       //    with mixed `+`/`-` segments as `Multi` (not `Paired (+/-)`), while
       //    genuine linked paired-end reads (`pairReads: true`) remain `Paired (+/-)`.
       const pbFwdOnly = {
         read_name: 'm84005/1/ccs',
         pos: 10806600,
         end_pos: 10807500,
         read_len: 900,
         mapq: 60,
         flag: 0,
         is_paired: false,
         is_proper_pair: false,
         is_reverse: false,
         is_supplementary: false,
         sa_tag: '',
         cigar_summary: '900=',
         left_soft_clip: 0,
         right_soft_clip: 0,
         spans: [{start: 10806600, end: 10807500}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         aux_tags: {},
         base_mods: [],
         _contig: 'chr20',
         _trackIndex: 0,
       };
       const pbRevOnly = {
         ...pbFwdOnly,
         read_name: 'm84005/2/ccs',
         flag: 0x10,
         is_reverse: true,
       };
       const pbInvSeg1 = {
         ...pbFwdOnly,
         read_name: 'm84005/3/ccs',
         pos: 10806600,
         end_pos: 10807816,
         read_len: 3000,
         flag: 0,
         is_reverse: false,
         is_supplementary: false,
         sa_tag: 'chr20,10807817,-,1184S618=1198S,60,0;',
         cigar_summary: '1216=1784S',
         right_soft_clip: 1784,
         spans: [{start: 10806600, end: 10807816}],
       };
       const pbInvSeg2 = {
         ...pbFwdOnly,
         read_name: 'm84005/3/ccs',
         pos: 10807816,
         end_pos: 10808434,
         read_len: 3000,
         flag: 0x810,
         is_reverse: true,
         is_supplementary: true,
         sa_tag: 'chr20,10806601,+,1216=1784S,60,0;',
         cigar_summary: '1184S618=1198S',
         left_soft_clip: 1184,
         right_soft_clip: 1198,
         spans: [{start: 10807816, end: 10808434}],
       };

       const ilmnR1 = {
         ...pbFwdOnly,
         read_name: 'A00744:1:RPAIR',
         pos: 10806800,
         end_pos: 10806950,
         read_len: 150,
         flag: 0x63,
         is_paired: true,
         is_proper_pair: true,
         is_reverse: false,
         is_mate_reverse: true,
         is_read1: true,
         mate_pos: 10807100,
         mate_contig: 'chr20',
         insert_size: 450,
         spans: [{start: 10806800, end: 10806950}],
         _trackIndex: 1,
       };
       const ilmnR2 = {
         ...ilmnR1,
         pos: 10807100,
         end_pos: 10807250,
         flag: 0x93,
         is_reverse: true,
         is_mate_reverse: false,
         is_read1: false,
         is_read2: true,
         mate_pos: 10806800,
         insert_size: -450,
         spans: [{start: 10807100, end: 10807250}],
       };

       state.contig = 'chr20';
       state.start = 10806567;
       state.end = 10809129;
       context.syncViewFromStartEnd();
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 10806567,
         end: 10809129,
         start_0based: 10806566,
         end_0based: 10809129,
         window_bp: 2563,
         ref_seq: 'A'.repeat(2563),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://mock/pacbio.bam',
             resolved_path: 'gs://mock/pacbio.bam',
             file_name: 'pacbio.bam',
             sample_name: 'HG002 PacBio Revio',
             data: {
               reads: [pbFwdOnly, pbRevOnly, pbInvSeg1, pbInvSeg2],
               coverage: [],
               num_rows: 3,
               total_reads_in_window: 4,
               has_sa_tags: true,
               available_aux_tags: ['SA'],
             },
           },
           {
             track_index: 1,
             uri: 'gs://mock/illumina.bam',
             resolved_path: 'gs://mock/illumina.bam',
             file_name: 'illumina.bam',
             sample_name: 'HG002 Illumina Paired',
             data: {
               reads: [ilmnR1, ilmnR2],
               coverage: [],
               num_rows: 1,
               total_reads_in_window: 2,
               has_sa_tags: false,
               available_aux_tags: [],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         pangenome_tracks: [],
       };
       context.prepareTracksData(null, state.data);

       const pbGroups = state.data.bam_tracks[0].data.hap_groups || [];
       const pbGroupLabels = Array.from(pbGroups, (g) => g.label);
       assert.deepStrictEqual(
           pbGroupLabels, ['Forward (+)', 'Reverse (-)', 'Multi'],
           `PacBio strand grouping must label mixed-strand split reads as 'Multi' (not 'Paired (+/-)'); got: ${
               JSON.stringify(pbGroupLabels)}`);
       assert.strictEqual(
           pbGroups[2].id, 'strand:multi',
           'Mixed-strand non-paired split unit must use bucket id strand:multi');

       const ilmnGroups = state.data.bam_tracks[1].data.hap_groups || [];
       assert.strictEqual(ilmnGroups.length, 1);
       assert.strictEqual(
           ilmnGroups[0].id, 'strand:pair',
           'Linked paired-end mate unit must retain bucket id strand:pair');
       assert.strictEqual(
           ilmnGroups[0].label, 'Paired (+/-)',
           'Linked paired-end mate unit must retain label Paired (+/-)');
     });

  it('consolidates Read Minimap with soft-clip segments below SAM FLAG for all reads, truncates soft-clip sequences to 10 chars with Copy buttons, and renders coverage tooltips on the top-z-index overlay canvas',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, document} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       const copiedTexts = [];
       const mockWriteText = async (txt) => {
         copiedTexts.push(String(txt));
       };
       context.navigator.clipboard.writeText = mockWriteText;
       context.window.navigator.clipboard.writeText = mockWriteText;

       // 1. Clean single-end read (no SA:Z:, not paired, 0 soft-clipping) MUST
       //    still render the unified `.read-minimap-card` directly below `SAM FLAG`
       //    and above `Haplotype / Phase`.
       const cleanRead = {
         read_name: 'm84005_clean_hifi/101/ccs',
         pos: 10000100,
         end_pos: 10002100,
         read_len: 2000,
         mapq: 60,
         mean_base_qual: 39,
         flag: 0,
         is_paired: false,
         is_proper_pair: false,
         is_reverse: false,
         is_supplementary: false,
         haplotype: 1,
         sa_tag: '',
         cigar_summary: '2000=',
         left_soft_clip: 0,
         left_soft_clip_bases: '',
         right_soft_clip: 0,
         right_soft_clip_bases: '',
         edit_distance: 0,
         spans: [{start: 10000100, end: 10002100}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         aux_tags: {HP: '1'},
         base_mods: [],
         _contig: 'chr20',
         _trackIndex: 0,
       };

       state.selectedItem = {type: 'read', data: cleanRead};
       context.renderSelectionCard();
       const cleanHtml = els.selectionDetails.innerHTML;
       const cleanSamIdx = cleanHtml.indexOf('SAM FLAG');
       const cleanMinimapIdx = cleanHtml.indexOf('read-minimap-card');
       const cleanHpIdx = cleanHtml.indexOf('Haplotype / Phase');
       assert.ok(
           cleanSamIdx >= 0 && cleanMinimapIdx > cleanSamIdx &&
               cleanHpIdx > cleanMinimapIdx,
           `Clean alignment must render Read Minimap directly below SAM FLAG and before Haplotype / Phase; indices=${
               JSON.stringify({cleanSamIdx, cleanMinimapIdx, cleanHpIdx})}`);
       assert.ok(
           cleanHtml.includes('End-to-End (+)') &&
               !cleanHtml.includes('minimap-softclip-poly'),
           'Clean forward alignment must show End-to-End (+) badge and zero soft-clip polygons');

       // 2. Soft-clipped forward read (`+` strand):
       //    - Left 35S (`5'` flat end): 4-vertex rectangular `.minimap-softclip-poly`
       //      flush against flat vertical face of 4-vertex `.minimap-aligned-poly`
       //    - Right 22S (`3'` pointed end): 5-vertex pointed `.minimap-softclip-poly`
       //      with `fill-opacity="0"` and `stroke-dasharray` extending into the tip!
       //    - Inspector Soft Clipping section truncates both sequences to 10 chars + `…`
       //      and exposes `[data-copy-soft-clip="left"]` & `[data-copy-soft-clip="right"]`.
       const leftScSeq = 'ACGTACGTACGGGGGGGGGGTTTTTTTTTTCCCCC';   // 35 bp
       const rightScSeq = 'TTAACCGGTTAACCGGTTAACC';                // 22 bp
       const softClippedRead = {
         ...cleanRead,
         read_name: 'm84005_softclipped/202/ccs',
         read_len: 2057,
         cigar_summary: '35S2000=22S',
         left_soft_clip: 35,
         left_soft_clip_bases: leftScSeq,
         right_soft_clip: 22,
         right_soft_clip_bases: rightScSeq,
       };

       state.selectedItem = {type: 'read', data: softClippedRead};
       context.renderSelectionCard();
       const scHtml = els.selectionDetails.innerHTML;

       // Verify geometry of aligned core (4 flat vertices) vs left soft-clip (4
       // flat vertices) vs right pointed 3' soft-clip (5 vertices)
       const corePolyMatch = scHtml.match(
           /<polygon class="minimap-aligned-poly" points="([^"]+)"/);
       assert.ok(corePolyMatch, 'Must render .minimap-aligned-poly');
       const corePts = corePolyMatch[1].trim().split(/\s+/);
       assert.strictEqual(
           corePts.length, 4,
           `Aligned core bounded by left & right soft clips must have flat vertical faces (4 vertices); got ${
               corePolyMatch[1]}`);

       const scPolyMatches = [
         ...scHtml.matchAll(
             /<polygon class="minimap-softclip-poly" points="([^"]+)"([^>]*)\/>/g),
       ];
       assert.strictEqual(
           scPolyMatches.length, 2,
           'Read with both left and right soft clips must render 2 .minimap-softclip-poly elements');
       const leftScPts = scPolyMatches[0][1].trim().split(/\s+/);
       const rightScPts = scPolyMatches[1][1].trim().split(/\s+/);
       assert.strictEqual(
           leftScPts.length, 4,
           `5' left soft-clip on forward read must be a 4-vertex rectangle flush against aligned core; got ${
               scPolyMatches[0][1]}`);
       assert.strictEqual(
           rightScPts.length, 5,
           `3' pointed-end right soft-clip on forward read must extend into 5-vertex triangle tip; got ${
               scPolyMatches[1][1]}`);
       assert.ok(
           scPolyMatches[1][2].includes('fill-opacity="0"') &&
               scPolyMatches[1][2].includes('stroke-dasharray='),
           'Soft-clip polygon must have transparent fill (fill-opacity="0") and dashed stroke');

       // Verify 10-character sequence truncation + Copy buttons in Inspector
       assert.ok(
           !scHtml.includes(leftScSeq) && !scHtml.includes(rightScSeq),
           'Untruncated >10bp soft-clip sequences must NOT be dumped directly into Inspector HTML');
       assert.ok(
           scHtml.includes('ACGTACGTAC…') && scHtml.includes('TTAACCGGTT…'),
           `Soft-clip sequences must truncate to 10 characters + ellipsis; got: ${
               scHtml}`);

       const copyLeftBtn = els.selectionDetails.querySelector(
           '[data-copy-soft-clip="left"]');
       const copyRightBtn = els.selectionDetails.querySelector(
           '[data-copy-soft-clip="right"]');
       assert.ok(
           copyLeftBtn && copyRightBtn,
           'Inspector must render Copy buttons for left and right soft-clip sequences');
       copyLeftBtn.click();
       await new Promise((r) => setTimeout(r, 5));
       copyRightBtn.click();
       await new Promise((r) => setTimeout(r, 5));
       assert.deepStrictEqual(
           copiedTexts, [leftScSeq, rightScSeq],
           'Clicking left and right Copy buttons must copy full untruncated soft-clip sequences');

       // 3. Split / supplementary (`SA:Z:`) read renders ONE unified
       //    `.read-minimap-card` right below `SAM FLAG` (no duplicate diagram inside
       //    `Supplementary (SA:Z:)`), and Paired-End read also renders below `SAM FLAG`.
       const splitRead = {
         ...cleanRead,
         read_name: 'm84005_split/303/ccs',
         read_len: 4200,
         cigar_summary: '120S2000=2080S',
         left_soft_clip: 120,
         right_soft_clip: 2080,
         sa_tag: 'chr3,89460367,+,2120S1950=130S,60,2;',
       };
       state.selectedItem = {type: 'read', data: splitRead};
       context.renderSelectionCard();
       const splitHtml = els.selectionDetails.innerHTML;
       const minimapCardMatches = splitHtml.match(/read-minimap-card/g) || [];
       assert.strictEqual(
           minimapCardMatches.length, 1,
           'Split read must render exactly ONE consolidated Read Minimap card (not duplicated in SA:Z: section)');
       const splitSamIdx = splitHtml.indexOf('SAM FLAG');
       const splitMapIdx = splitHtml.indexOf('read-minimap-card');
       const splitHpIdx = splitHtml.indexOf('Haplotype / Phase');
       const splitSaIdx = splitHtml.indexOf('Supplementary (SA:Z:)');
       assert.ok(
           splitSamIdx >= 0 && splitMapIdx > splitSamIdx &&
               splitHpIdx > splitMapIdx && splitSaIdx > splitHpIdx,
           'Split-read Read Minimap must sit directly below SAM FLAG above Haplotype / Phase');
       assert.ok(
           splitHtml.includes('minimap-softclip-poly'),
           'Split read with outer unaligned 120S / 130S ends must render soft-clip polygons in Read Minimap');

       // 4. Verify hover coverage tooltip renders on `#pileup-tooltip-canvas`
       //    with highest z-index (`z-index: 9999` > `.bam-sticky-headers-layer` `3`)
       const extractZIndex = (selector) => {
         const re = new RegExp(
             `${selector.replace('.', '\\.')}\\s*\\{([^}]*)\\}`, 'm');
         const m = stylesCssSource.match(re);
         if (!m) return null;
         const zm = m[1].match(/z-index:\s*(\d+)/);
         return zm ? Number(zm[1]) : null;
       };
       const stickyZ = extractZIndex('.bam-sticky-headers-layer');
       const tooltipZ = extractZIndex('.pileup-tooltip-canvas');
       const contextMenuZ = extractZIndex('.track-context-menu');
       assert.ok(
           stickyZ !== null && tooltipZ !== null && contextMenuZ !== null &&
               tooltipZ > stickyZ && tooltipZ < contextMenuZ,
           `.pileup-tooltip-canvas z-index (${tooltipZ}) must exceed .bam-sticky-headers-layer (${stickyZ}) while staying below .track-context-menu (${contextMenuZ})`);

       const covBin = {
         pos: 10000110,
         depth: 42,
         a: 40,
         c: 2,
         g: 0,
         t: 0,
         n: 0,
         del: 0,
         ins: 0,
       };
       state.hoverCoverage = {
         itemId: state.trackList.find((t) => t.type === 'coverage')?.id || '',
         trackLabel: 'HG002 Coverage',
         base0: 10000110,
         refBase: 'A',
         bin: covBin,
         x: 320,
         startY: 0,
         endY: 48,
       };
       const mainPileupCtx =
           document.getElementById('pileup-canvas').getContext('2d');
       const overlayTipCtx =
           document.getElementById('pileup-tooltip-canvas').getContext('2d');
       mainPileupCtx.ops = [];
       overlayTipCtx.ops = [];
       context.renderPileupCanvas();
       const tipTexts = overlayTipCtx.ops.filter((op) => op[0] === 'fillText')
                            .map((op) => op[1]);
       const underTexts = mainPileupCtx.ops.filter((op) => op[0] === 'fillText')
                              .map((op) => op[1]);
       assert.ok(
           tipTexts.some((t) => t.includes('COVERAGE & VAF')),
           `#pileup-tooltip-canvas must draw COVERAGE & VAF tooltip above sticky BAM toolbar; got: ${
               JSON.stringify(tipTexts)}`);
       assert.ok(
           !underTexts.some((t) => t.includes('COVERAGE & VAF')),
           '#pileup-canvas underneath .bam-sticky-headers-layer must NOT draw duplicate COVERAGE & VAF tooltip');
       state.hoverCoverage = null;
     });

  it('styles #btn-zoom-selected-bed (.ts-action-btn) for dark and light themes and ensures every <button> class in index.html and app.js is defined in styles.css',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Audit every static `<button ... class="...">` in `index.html` and
       //    `app.js` against defined class selectors in `styles.css` so no
       //    browser-default unstyled gray buttons can ever appear.
       const definedCssClasses = new Set(
           Array.from(
               stylesCssSource.matchAll(/\.([a-zA-Z0-9_-]+)/g), (m) => m[1]));
       assert.strictEqual(
           definedCssClasses.has('ts-action-btn'), true,
           '.ts-action-btn must be styled in styles.css');
       assert.ok(
           /\[data-theme="light"\]\s+\.ts-action-btn\b/.test(stylesCssSource),
           'styles.css must include light-theme styling for .ts-action-btn');

       for (const [label, src] of [
                ['index.html', indexHtmlSource],
                ['app.js', appJsSource],
            ]) {
         const btnClassRe = /<button\b[^>]*\bclass="([^"]+)"/g;
         let m;
         while ((m = btnClassRe.exec(src)) !== null) {
           const stripped = m[1].replace(/\$\{[\s\S]*?\}/g, ' ');
           const tokens =
               stripped.split(/\s+/).filter((t) => t && !t.includes('$'));
           if (tokens.length === 0) continue;
           assert.ok(
               tokens.some((t) => definedCssClasses.has(t)),
               `${label} has <button> with no defined CSS class in styles.css: ${
                   JSON.stringify(tokens)}`);
         }
       }

       // 2. Render BED interval in Inspector and verify `#btn-zoom-selected-bed`
       //    renders with `.ts-action-btn`, zoom SVG icon, and zooms viewport on click.
       const bedInterval = {
         chrom: 'chr20',
         pos: 9980284,
         end_pos: 10043602,
         name: 'ANKEF1',
         score: 1000,
         strand: '+',
         thick_start: 9980350,
         thick_end: 10043400,
         blocks: [[9980284, 9980600], [10043200, 10043602]],
       };
       state.selectedItem = {type: 'bed', data: bedInterval};
       context.renderSelectionCard();
       const zoomBtn =
           els.selectionDetails.querySelector('#btn-zoom-selected-bed');
       assert.ok(zoomBtn, 'BED selection card must render #btn-zoom-selected-bed');
       assert.strictEqual(
           zoomBtn.classList.contains('ts-action-btn'), true,
           '#btn-zoom-selected-bed must carry themed .ts-action-btn class');
       assert.ok(
           els.selectionDetails.innerHTML.includes(
               '(chr20:9,980,285-10,043,602)'),
           'Zoom button must display formatted 1-based BED interval span');

       zoomBtn.click();
       assert.ok(
           state.start <= 9980285 && state.end >= 10043602,
           `Clicking #btn-zoom-selected-bed must zoom viewport to encompass chr20:9,980,285-10,043,602; got ${
               state.start}-${state.end}`);
     });

  it('generalizes Pair Orientation to Read Orientation across coloring, grouping, sorting, menus, legend, and Inspector',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       const baseRead = (overrides) => ({
         read_name: 'r_test',
         flag: 0,
         pos: 10000100,
         end_pos: 10000250,
         mapq: 60,
         is_reverse: false,
         is_paired: false,
         is_proper_pair: false,
         is_duplicate: false,
         is_supplementary: false,
         mate_pos: null,
         insert_size: 0,
         haplotype: 1,
         cigar_summary: '150M',
         read_len: 150,
         left_soft_clip: 0,
         right_soft_clip: 0,
         spans: [{start: 10000100, end: 10000250}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         ...overrides,
       });

       // 1. Verify all 12 Read Orientation classifications
       const rSplitInv = baseRead({
         read_name: 'r_split_inv',
         sa_tag: 'chr20,10000500,-,150M,60,0;',
       });
       const rTransSa = baseRead({
         read_name: 'r_trans_sa',
         sa_tag: 'chr7,55000000,+,150M,60,0;',
       });
       const rInterChrMate = baseRead({
         read_name: 'r_inter_mate',
         flag: 0x1 | 0x40,
         is_paired: true,
         mate_pos: 20000,
         mate_contig: 'chr3',
       });
       const rSplitSa = baseRead({
         read_name: 'r_split_sa',
         sa_tag: 'chr20,10000800,+,150M,60,0;',
       });
       const rMateUnmapped = baseRead({
         read_name: 'r_unmapped_mate',
         flag: 0x1 | 0x8 | 0x40,
         is_paired: true,
       });
       const rSameStrand = baseRead({
         read_name: 'r_same_strand',
         flag: 0x1 | 0x40,
         is_paired: true,
         mate_pos: 10000400,
         insert_size: 450,
       });
       const rOutward = baseRead({
         read_name: 'r_outward',
         flag: 0x1 | 0x10 | 0x40,
         is_paired: true,
         is_reverse: true,
         mate_pos: 10000400,
         insert_size: 450,
       });
       const rLargeTlen = baseRead({
         read_name: 'r_large_tlen',
         flag: 0x1 | 0x20 | 0x40,
         is_paired: true,
         is_proper_pair: false,
         mate_pos: 10005000,
         insert_size: 5050,
       });
       const rNonProper = baseRead({
         read_name: 'r_non_proper',
         flag: 0x1 | 0x20 | 0x40,
         is_paired: true,
         is_proper_pair: false,
         mate_pos: 10000180,
         insert_size: 230,
       });
       const rSecondary = baseRead({
         read_name: 'r_secondary',
         flag: 0x100,
         is_secondary: true,
       });
       const rSoftClipped = baseRead({
         read_name: 'r_soft_clip',
         cigar_summary: '45S105M',
         left_soft_clip: 45,
       });
       const rSmallBenignClip = baseRead({
         read_name: 'r_small_clip',
         cigar_summary: '4S146M',
         left_soft_clip: 4,
       });
       const rProperPair = baseRead({
         read_name: 'r_proper',
         flag: 0x1 | 0x2 | 0x20 | 0x40,
         is_paired: true,
         is_proper_pair: true,
         mate_pos: 10000300,
         insert_size: 350,
       });
       const rNormalLong = baseRead({
         read_name: 'r_normal_long',
         end_pos: 10015100,
         read_len: 15000,
         cigar_summary: '40S14960M',
         left_soft_clip: 40,
       });

       assert.strictEqual(
           context.classifyReadOrientation(rSplitInv, 'chr20').code,
           'split_inv');
       assert.strictEqual(
           context.classifyReadOrientation(rTransSa, 'chr20').code,
           'inter_chr');
       assert.strictEqual(
           context.classifyReadOrientation(rInterChrMate, 'chr20').code,
           'inter_chr');
       assert.strictEqual(
           context.classifyReadOrientation(rSplitSa, 'chr20').code, 'split_sa');
       assert.strictEqual(
           context.classifyReadOrientation(rMateUnmapped, 'chr20').code,
           'mate_unmapped');
       assert.strictEqual(
           context.classifyReadOrientation(rSameStrand, 'chr20').code,
           'same_strand');
       assert.strictEqual(
           context.classifyReadOrientation(rOutward, 'chr20').code, 'outward');
       assert.strictEqual(
           context.classifyReadOrientation(rLargeTlen, 'chr20').code,
           'large_tlen');
       assert.strictEqual(
           context.classifyReadOrientation(rNonProper, 'chr20').code,
           'discordant_pair');
       assert.strictEqual(
           context.classifyReadOrientation(rSecondary, 'chr20').code,
           'secondary');
       assert.strictEqual(
           context.classifyReadOrientation(rSoftClipped, 'chr20').code,
           'soft_clipped');
       assert.strictEqual(
           context.classifyReadOrientation(rSmallBenignClip, 'chr20').code,
           'normal');
       assert.strictEqual(
           context.classifyReadOrientation(rProperPair, 'chr20').code,
           'proper_pair');
       assert.strictEqual(
           context.classifyReadOrientation(rNormalLong, 'chr20').code,
           'normal');

       // 2. Grouping by `'orientation'` (and legacy `'pairing'` alias) places
       //    concordant `Proper Pair` and `Normal` baselines FIRST at the top
       //    of the BAM track, followed by anomalous orientation classes.
       const mockTrack = {
         sample_name: 'S1',
         file_name: 's1.bam',
         track_index: 0,
         data: {
           reads: [
             rNormalLong,
             rProperPair,
             rLargeTlen,
             rOutward,
             rSameStrand,
             rMateUnmapped,
             rSplitSa,
             rInterChrMate,
             rSplitInv,
             rSoftClipped,
             rSecondary,
             rNonProper,
           ],
         },
       };
       context.packReadsForBamTrack(mockTrack, null, {
         groupBy: 'orientation',
         sortBy: 'start',
         hideSupplementary: false,
         contig: 'chr20',
       });
       const groupLabels =
           Array.from(mockTrack.data.hap_groups, (g) => g.label);
       assert.deepStrictEqual(groupLabels, [
         'Proper Pair',
         'Normal',
         'Split Inv (<>)',
         'Inter-Chr',
         'Split (SA)',
         'Mate Unmapped',
         'Same-Strand',
         'Outward (<-->)',
         'Large TLEN',
         'Non-Proper',
         'Secondary',
         'Soft-Clipped',
       ]);

       // Legacy `'pairing'` alias normalizes to `'orientation'`
       assert.strictEqual(
           context.normalizeBamGroupBy('pairing'), 'orientation');
       assert.strictEqual(
           context.normalizeBamColorMode('insert_size'), 'orientation');

       // 3. Coloring by `'orientation'` distinguishes anomalies from concordant
       //    reads and populates dynamic BAM toolbar legend
       const pal = context.getPalette('dark');
       const colNormal = context.getReadColor(rProperPair, pal, 'orientation');
       const colInv = context.getReadColor(rSplitInv, pal, 'orientation');
       const colLarge = context.getReadColor(rLargeTlen, pal, 'orientation');
       const colOutward = context.getReadColor(rOutward, pal, 'orientation');
       assert.notStrictEqual(colNormal, colInv);
       assert.notStrictEqual(colNormal, colLarge);
       assert.notStrictEqual(colInv, colOutward);

       const legend = Array.from(context.getBamToolbarColorLegend(
           {colorMode: 'orientation'}, [rProperPair, rSplitInv, rLargeTlen],
           pal));
       assert.strictEqual(legend[0].title, 'Color: Read Orient');
       assert.deepStrictEqual(
           Array.from(legend[0].items, (it) => it.label),
           ['Split Inv', 'Large TLEN', 'Proper Pair']);

       // 4. Sorting by `'orientation'` within `groupBy: 'haplotype'` floats
       //    anomalous reads to row 0 above concordant overlapping reads
       const sortTrack = {
         sample_name: 'S1',
         file_name: 's1.bam',
         track_index: 0,
         data: {
           reads: [rProperPair, rLargeTlen, rSplitInv],
         },
       };
       context.packReadsForBamTrack(sortTrack, null, {
         groupBy: 'haplotype',
         sortBy: 'orientation',
         contig: 'chr20',
       });
       assert.strictEqual(rSplitInv.row, 0);
       assert.strictEqual(rLargeTlen.row, 1);
       assert.strictEqual(rProperPair.row, 2);

       // 5. UI Config sidebar and right-click context menu show enabled
       //    `Read Orientation` options even on unpaired single-end/long-read
       //    BAM tracks (no legacy `Pair Orient` / `Pair Orientation` labels)
       const unpairedBamTrack = state.data.bam_tracks[0];
       unpairedBamTrack.uri = 'gs://bucket/unpaired_pacbio.bam';
       unpairedBamTrack.data.reads = [rNormalLong];
       unpairedBamTrack.data._allReads = [rNormalLong];

       const bamItem = state.trackList.find((t) => t.type === 'bam');
       bamItem.path = 'gs://bucket/unpaired_pacbio.bam';
       bamItem.colorMode = 'orientation';
       bamItem.groupBy = 'orientation';
       bamItem.sortBy = 'orientation';
       const eff = context.getEffectiveBamTrackConfig(bamItem, state.data);
       assert.strictEqual(eff.colorMode, 'orientation');
       assert.strictEqual(eff.groupBy, 'orientation');
       assert.strictEqual(eff.sortBy, 'orientation');

       state.selectedSettingsTrackId = bamItem.id;
       context.renderTrackSettingsPane();
       const settingsHtml = els.sidebarPaneTracks.innerHTML;
       assert.strictEqual(
           settingsHtml.includes('Pair Orient'), false,
           'Config sidebar must replace Pair Orient with Read Orientation');
       assert.strictEqual(settingsHtml.includes('Read Orientation'), true);
       const orientBtns = els.sidebarPaneTracks.querySelectorAll(
           '[data-val="orientation"]');
       assert.strictEqual(
           orientBtns.length, 3,
           'Config sidebar must offer Read Orientation under Color, Group, and Sort');
       for (const btn of orientBtns) {
         assert.strictEqual(
             btn.getAttribute('disabled'), null,
             'Read Orientation button must stay enabled on unpaired long-read tracks');
         assert.strictEqual(btn.classList.contains('is-disabled'), false);
       }

       context.openTrackContextMenu(bamItem, 120, 120);
       const ctxMenuEl = context.document.getElementById('track-context-menu');
       assert.strictEqual(
           ctxMenuEl.innerHTML.includes('Pair Orientation'), false,
           'Context menu must replace Pair Orientation with Read Orientation');
       const ctxOrientBtns =
           ctxMenuEl.querySelectorAll('[data-val="orientation"]');
       assert.strictEqual(ctxOrientBtns.length, 3);
       for (const btn of ctxOrientBtns) {
         assert.strictEqual(btn.getAttribute('disabled'), null);
       }

       // 6. Read Inspector displays the Read Orientation row
       state.selectedItem = {type: 'read', data: rMateUnmapped};
       context.renderSelectionCard();
       assert.strictEqual(
           els.selectionDetails.innerHTML.includes('Read Orientation'), true);
       assert.strictEqual(
           els.selectionDetails.innerHTML.includes(
               'Mate Unmapped (0x8 · One-End Anchored)'),
           true);
     });

  it('incorporates CIGAR N reference skip regions into single, paired-end, and split-read Read Minimaps',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Single / Iso-Seq spliced read with 3 exons, 2 `ref_skips`, and 5'
       //    soft-clip overhang
       const splicedIsoRead = {
         read_name: 'isoseq_3exons',
         flag: 0,
         pos: 10000000,
         end_pos: 10003750,
         mapq: 60,
         is_reverse: false,
         is_paired: false,
         is_proper_pair: false,
         cigar_summary: '20S200M2400N150M800N200M',
         read_len: 570,
         left_soft_clip: 20,
         right_soft_clip: 0,
         ref_skips: [
           {start: 10000200, end: 10002600, length: 2400},
           {start: 10002750, end: 10003550, length: 800},
         ],
         aux_tags: {XS: '+'},
       };
       const singleHtml =
           context.renderReadMinimapHtml(splicedIsoRead, state.data);
       assert.strictEqual(
           (singleHtml.match(/class="minimap-aligned-poly"/g) || []).length, 3,
           '3-exon spliced read must render 3 exon polygons');
       assert.strictEqual(
           (singleHtml.match(/class="minimap-skip-connector"/g) || []).length,
           2,
           '3-exon spliced read must render 2 skip connectors');
       assert.strictEqual(
           (singleHtml.match(/class="minimap-softclip-poly"/g) || []).length, 1,
           '5-prime soft-clip overhang must still render alongside exons/skips');
       assert.strictEqual(
           singleHtml.includes('Spliced (3 exons · 2 skips) + Clip'), true);
       assert.strictEqual(singleHtml.includes('2.4kN'), true);
       assert.strictEqual(singleHtml.includes('800N'), true);
       assert.strictEqual(
           singleHtml.includes('sa-legend-swatch is-skip'), true);

       // Dense 8-exon read renders pill backdrop behind inner label for contrast
       const denseExonRead = {
         read_name: 'isoseq_dense',
         flag: 16,
         pos: 10000000,
         end_pos: 10010000,
         mapq: 60,
         is_reverse: true,
         is_paired: false,
         cigar_summary: '50M1000N50M1000N..50M',
         read_len: 400,
         left_soft_clip: 0,
         right_soft_clip: 0,
         ref_skips: [
           {start: 10000050, end: 10001050, length: 1000},
           {start: 10001100, end: 10002100, length: 1000},
           {start: 10002150, end: 10003150, length: 1000},
           {start: 10003200, end: 10004200, length: 1000},
           {start: 10004250, end: 10005250, length: 1000},
           {start: 10005300, end: 10006300, length: 1000},
           {start: 10006350, end: 10009950, length: 3600},
         ],
       };
       const denseHtml =
           context.renderReadMinimapHtml(denseExonRead, state.data);
       assert.strictEqual(
           (denseHtml.match(/class="minimap-aligned-poly"/g) || []).length, 8);
       assert.strictEqual(
           denseHtml.includes('minimap-label-backdrop'), true,
           'Dense multi-exon read must render a backdrop pill behind inner text');

       // 2. Paired-end RNA-seq read (`R1` spliced across 1 intron, `R2` unspliced)
       const rnaPairR1 = {
         read_name: 'rnaseq_pair_1',
         flag: 99,
         pos: 10000100,
         end_pos: 10001950,
         mapq: 60,
         is_reverse: false,
         is_paired: true,
         is_proper_pair: true,
         mate_pos: 10002050,
         insert_size: 2100,
         cigar_summary: '70M1700N80M',
         read_len: 150,
         left_soft_clip: 0,
         right_soft_clip: 0,
         ref_skips: [{start: 10000170, end: 10001870, length: 1700}],
       };
       const pairedHtml =
           context.renderReadMinimapHtml(rnaPairR1, state.data);
       assert.strictEqual(
           (pairedHtml.match(/class="minimap-aligned-poly"/g) || []).length, 3,
           'Spliced R1 (2 exons) + unspliced R2 (1 exon) must render 3 exon polygons');
       assert.strictEqual(
           (pairedHtml.match(/class="minimap-skip-connector"/g) || []).length,
           1);
       assert.strictEqual(
           pairedHtml.includes('sa-legend-swatch is-skip'), true);

       // 3. Split / chimeric `SA:Z:` fusion read where the unloaded `SA:Z:`
       //    partner segment has a CIGAR `N` splice skip (`70M1900N80M`)
       const fusionRead = {
         read_name: 'fusion_rna_1',
         flag: 0,
         pos: 10000100,
         end_pos: 10000220,
         mapq: 60,
         is_reverse: false,
         is_paired: false,
         cigar_summary: '120M150S',
         read_len: 270,
         left_soft_clip: 0,
         right_soft_clip: 150,
         sa_tag: 'chr7,55000100,+,120S70M1900N80M,60,0;',
         ref_skips: [],
       };
       const splitHtml =
           context.renderReadMinimapHtml(fusionRead, state.data);
       assert.strictEqual(
           (splitHtml.match(/class="minimap-aligned-poly"/g) || []).length, 3,
           'Unspliced seg 1 (1 exon) + spliced SA seg 2 (2 exons) must render 3 exon polygons');
       assert.strictEqual(
           (splitHtml.match(/class="minimap-skip-connector"/g) || []).length,
           1,
           'SA:Z: segment CIGAR N skip must render a skip connector in the minimap');
       assert.strictEqual(splitHtml.includes('sa-legend-swatch is-skip'), true);
     });

  it('keeps modals open when a drag starts inside the modal (e.g. #batch-loci-textarea) and releases on the backdrop, closing only when press starts and ends outside',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 10));

       const batchModal =
           context.document.getElementById('batch-snapshot-modal');
       const batchTextarea =
           context.document.getElementById('batch-loci-textarea');
       assert.ok(batchModal, 'Expected #batch-snapshot-modal');
       assert.ok(batchTextarea, 'Expected #batch-loci-textarea');

       context.toggleBatchSnapshotModal(true);
       assert.strictEqual(batchModal.classList.contains('hidden'), false);

       // 1. Press (`mousedown`) inside `#batch-loci-textarea`, drag outside,
       //    and release (`mouseup` + `click`) on `batchModal` backdrop -> MUST
       //    stay open!
       batchModal.dispatchEvent({type: 'mousedown', target: batchTextarea});
       batchModal.dispatchEvent({type: 'mouseup', target: batchModal});
       batchModal.dispatchEvent({type: 'click', target: batchModal});
       assert.strictEqual(
           batchModal.classList.contains('hidden'), false,
           'Batch modal must NOT close when mousedown started inside textarea');

       // 2. Press on backdrop, drag into `#batch-loci-textarea`, release inside
       //    -> MUST stay open!
       batchModal.dispatchEvent({type: 'mousedown', target: batchModal});
       batchModal.dispatchEvent({type: 'mouseup', target: batchTextarea});
       batchModal.dispatchEvent({type: 'click', target: batchModal});
       assert.strictEqual(
           batchModal.classList.contains('hidden'), false,
           'Batch modal must NOT close when mouseup ended inside modal');

       // 3. Subsequent click started AND released directly on `batchModal`
       //    backdrop -> MUST close!
       batchModal.dispatchEvent({type: 'mousedown', target: batchModal});
       batchModal.dispatchEvent({type: 'mouseup', target: batchModal});
       batchModal.dispatchEvent({type: 'click', target: batchModal});
       assert.strictEqual(
           batchModal.classList.contains('hidden'), true,
           'Batch modal must close when click started and ended on backdrop');

       // 4. Verify Keyboard Shortcuts modal and GCS Auth modal share the same
       //    inside-drag backdrop protection
       const shortcutsModal =
           context.document.getElementById('keyboard-shortcuts-modal');
       const shortcutsCloseBtn =
           context.document.getElementById('btn-keyboard-shortcuts-close');
       context.document.getElementById('btn-keyboard-shortcuts').click();
       assert.strictEqual(shortcutsModal.classList.contains('hidden'), false);
       shortcutsModal.dispatchEvent(
           {type: 'mousedown', target: shortcutsCloseBtn});
       shortcutsModal.dispatchEvent(
           {type: 'mouseup', target: shortcutsModal});
       shortcutsModal.dispatchEvent({type: 'click', target: shortcutsModal});
       assert.strictEqual(shortcutsModal.classList.contains('hidden'), false);
       shortcutsModal.dispatchEvent(
           {type: 'mousedown', target: shortcutsModal});
       shortcutsModal.dispatchEvent(
           {type: 'mouseup', target: shortcutsModal});
       shortcutsModal.dispatchEvent({type: 'click', target: shortcutsModal});
       assert.strictEqual(shortcutsModal.classList.contains('hidden'), true);
     });

  it('loads preset bookmarks using region field, opens view.sidebar_tab, and honors #spindle-default-preset-meta',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Simulate stale preset bookmarks + a user-saved custom bookmark in
       //    localStorage before switching to a guided tutorial preset.
       context.window.localStorage.setItem(
           'spindle.bookmarks.v1', JSON.stringify([
             {
               id: 'bm-preset-1',
               name: 'Old Preset Stop',
               locus: 'chr20:100-200',
               notes: '',
             },
             {
               id: 'bm-1700000000-42',
               name: 'My Custom Locus',
               locus: 'chr20:500,000-500,200',
               notes: 'user note',
             },
           ]));

       const tutorialPreset = {
         id: 'interactive_tutorial',
         name: 'Interactive Tutorial',
         badge: 'Guided Tour',
         fasta_uri: 'https://example.org/GRCh38.fa',
         default_contig: 'chr20',
         default_start: 10002130,
         default_end: 10002360,
         view: {
           theme: 'dark',
           sidebar_collapsed: false,
           sidebar_tab: 'bookmarks',
         },
         track_list: [
           {
             name: 'HG002 Revio',
             type: 'bam',
             path: 'https://example.org/sample.bam',
             color_mode: 'haplotype',
             base_mods: 'all',
           },
         ],
         bookmarks: [
           {
             name: '1. Stop One',
             region: 'chr20:10,002,130-10,002,360',
             notes: 'First stop',
           },
           {
             name: '2. Stop Two',
             region: 'chr20:10,806,692-10,809,603',
             notes: 'Second stop',
           },
         ],
       };
       state.presets.push(tutorialPreset);
       context.applyPreset(tutorialPreset);

       assert.strictEqual(
           state.activeSidebarTab, 'bookmarks',
           'applyPreset with view.sidebar_tab="bookmarks" must activate Bookmarks tab');
       assert.strictEqual(state.bookmarks.length, 3);
       assert.strictEqual(state.bookmarks[0].name, '1. Stop One');
       assert.strictEqual(
           state.bookmarks[0].locus, 'chr20:10,002,130-10,002,360');
       assert.strictEqual(state.bookmarks[1].name, '2. Stop Two');
       assert.strictEqual(state.bookmarks[2].name, 'My Custom Locus');

       // 2. Stepping forward with `]` from Stop 1 advances directly to Stop 2
       context.stepBookmark(1);
       assert.strictEqual(state.start, 10806692);
       assert.strictEqual(state.end, 10809603);

       // 3. Verify `#spindle-default-preset-meta` selects the bundled default
       //    preset on startup when no `?preset=` query param is set
       const metaEl = context.document.createElement('META');
       metaEl.setAttribute('id', 'spindle-default-preset-meta');
       metaEl.setAttribute('name', 'spindle-default-preset');
       metaEl.setAttribute('content', 'interactive_tutorial');
       context.document.elementsById.set('spindle-default-preset-meta', metaEl);
       context.window.localStorage.setItem(
           'spindle.ui_pane_state.v1',
           JSON.stringify(
               {activeSidebarTab: 'inspector', sidebarCollapsed: true}));
       state.activePreset = null;
       await context.initApp();
       assert.strictEqual(state.activePreset.id, 'interactive_tutorial');
       assert.strictEqual(state.activeSidebarTab, 'bookmarks');
       assert.strictEqual(state.sidebarCollapsed, false);

       // 4. Verify explicit companion coverage tracks in YAML presets preserve
       //    showSpliceJunctions=true even when normalized before state.data loads
       state.data = null;
       const normalizedRnaseq = context.buildNormalizedTrackList([
         {
           name: 'HG005 Illumina mRNA-seq',
           type: 'bam',
           path: 'https://example.org/mrna.bam',
           show_splice_junctions: true,
         },
         {
           name: 'HG005 Illumina mRNA-seq Coverage',
           type: 'coverage',
           parent: 'HG005 Illumina mRNA-seq',
         },
       ]);
       assert.strictEqual(normalizedRnaseq[0].showSpliceJunctions, true);
       assert.strictEqual(normalizedRnaseq[1].showSpliceJunctions, true);

       // 5. Verify Gene / BED search (`queryBedFeatureAutocomplete`) searches
       //    both visible and hidden `.bb`/`.bed` tracks and shows a helpful
       //    hint when no searchable Gene / BED features are indexed.
       state.bedEntries = [];
       state.trackList = [
         {
           id: 'hidden-mane',
           name: 'MANE Select Genes (v1.0)',
           type: 'bed',
           path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
           hidden: true,
         },
       ];
       const searchableBeds = context.getSearchableBedEntries();
       assert.strictEqual(searchableBeds.length, 1);
       assert.strictEqual(searchableBeds[0].label, 'MANE Select Genes (v1.0)');

       const origFetch = context.fetch;
       let capturedUrl = '';
       context.fetch = async (url) => {
         capturedUrl = String(url);
         return {
           ok: true,
           status: 200,
           json: async () => ({
             matches: [
               {
                 name: 'RBCK1',
                 chrom: 'chr20',
                 start: 408144,
                 end: 431306,
                 length_bp: 23163,
                 interval_count: 12,
                 strand: '+',
                 track_name: 'MANE Select Genes (v1.0)',
                 file_name: 'mane.1.0.bb',
               },
             ],
             total_indexed_features: 19120,
           }),
         };
       };
       try {
         const acMatches =
             await context.queryBedFeatureAutocomplete('RBCK1');
         assert.strictEqual(acMatches.length, 1);
         assert.strictEqual(acMatches[0].name, 'RBCK1');
         assert.ok(capturedUrl.includes('mane.1.0.bb'));
         const acEl = context.document.getElementById('locus-autocomplete');
         assert.ok(!acEl.classList.contains('hidden'));
         assert.ok(acEl.innerHTML.includes('RBCK1'));

         // Empty index hint when no gene/BED track is loaded
         state.trackList = [];
         state.bedEntries = [];
         const noTrackMatches =
             await context.queryBedFeatureAutocomplete('RBCK1');
         assert.strictEqual(noTrackMatches.length, 0);
         assert.ok(!acEl.classList.contains('hidden'));
         assert.ok(acEl.innerHTML.includes(
             'No Gene / BED track loaded'));
       } finally {
         context.fetch = origFetch;
       }
     });

  it('enables Sashimi splice junction arcs by default across BAM/Coverage tracks even before visiting a spliced locus',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, createdBlobUrls} = env;
       const {state} = exports;

       // Build BAM + Coverage tracks with no `show_splice_junctions` specified
       // and no loaded `splice_junctions` in the current intergenic region.
       state.data = {
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             uri: 'https://example.org/rnaseq.bam',
             file_name: 'rnaseq.bam',
             data: {
               reads: [],
               coverage: [],
               splice_junctions: [],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'Sample RNA-seq',
           type: 'bam',
           path: 'https://example.org/rnaseq.bam',
         },
       ]);
       const bamTrack = state.trackList[0];
       const covTrack = state.trackList[1];
       assert.strictEqual(bamTrack.showSpliceJunctions, true);
       assert.strictEqual(covTrack.showSpliceJunctions, true);

       const effSj =
           context.getEffectiveSpliceJunctionConfig(covTrack, bamTrack);
       assert.strictEqual(effSj.showSpliceJunctions, true);
       assert.strictEqual(effSj.hasSpliceJunctions, false);

       // Config sidebar keeps Sashimi checkbox checked & enabled in non-spliced window
       context.openTrackSettingsInSidebar(covTrack.id);
       const covHtml =
           context.document.getElementById('sidebar-pane-tracks').innerHTML;
       assert.ok(covHtml.includes('id="sidebar-cov-show-splice-junctions" checked'));
       assert.ok(!covHtml.includes('id="sidebar-cov-show-splice-junctions" checked disabled'));

       // Exporting YAML at an intergenic region must NOT emit `show_splice_junctions: false`
       context.exportCurrentTracksYaml();
       const yamlOut = await createdBlobUrls[createdBlobUrls.length - 1].text();
       assert.ok(!yamlOut.includes('show_splice_junctions: false'));

       // Verify `#btn-batch-start` uses non-wrapping single-line singular/plural
       // locus count labels (`Generate Batch (1 locus)` / `Generate Batch (2 loci)`)
       // while preserving its download icon SVG.
       const batchTextarea =
           context.document.getElementById('batch-loci-textarea');
       const batchStartBtn = context.document.getElementById('btn-batch-start');
       const batchStartLabel =
           context.document.getElementById('btn-batch-start-label');
       assert.ok(batchStartBtn && batchStartLabel);
       batchTextarea.value = '';
       context.updateBatchValidationUI();
       assert.strictEqual(batchStartBtn.disabled, true);
       assert.strictEqual(batchStartLabel.textContent, 'Generate Batch');
       batchTextarea.value = 'chr20:10,002,130-10,002,360';
       context.updateBatchValidationUI();
       assert.strictEqual(batchStartBtn.disabled, false);
       assert.strictEqual(
           batchStartLabel.textContent, 'Generate Batch (1 locus)');
       batchTextarea.value =
           'chr20:10,002,130-10,002,360\nchr20:10,638,800-10,640,200';
       context.updateBatchValidationUI();
       assert.strictEqual(
           batchStartLabel.textContent, 'Generate Batch (2 loci)');

       // Verify `#preset-subtitle` hides cleanly when the Track Library opens
       // (preventing header button collision) and restores when closed.
       const appMainEl = context.document.getElementById('app-main');
       const subEl = context.document.getElementById('preset-subtitle');
       context.setHeaderSubtitle('Guided 6-stop tour across public PacBio');
       context.setTrackLibraryOpen(false, {skipSync: true});
       assert.strictEqual(appMainEl.classList.contains('is-library-open'), false);
       assert.strictEqual(subEl.classList.contains('is-space-hidden'), false);

       context.setTrackLibraryOpen(true, {skipSync: true});
       assert.strictEqual(appMainEl.classList.contains('is-library-open'), true);
       assert.strictEqual(subEl.classList.contains('is-space-hidden'), true);
       assert.strictEqual(
           context.document.getElementById('brand-group').title,
           'Guided 6-stop tour across public PacBio');

       context.setTrackLibraryOpen(false, {skipSync: true});
       assert.strictEqual(appMainEl.classList.contains('is-library-open'), false);
       assert.strictEqual(subEl.classList.contains('is-space-hidden'), false);

       // Also verify narrow-window geometric collision guard hides subtitle
       // (and hides `.brand-text` if even the title would clip mid-letter)
       const topbarEl = context.document.getElementById('app-topbar');
       const brandEl = context.document.getElementById('brand-group');
       const telEl = context.document.getElementById('telemetry-bar');
       const origTopbarRect = topbarEl.getBoundingClientRect;
       const origBrandRect = brandEl.getBoundingClientRect;
       const origTelRect = telEl.getBoundingClientRect;
       try {
         topbarEl.getBoundingClientRect = () =>
             ({left: 0, top: 0, width: 900, height: 45});
         brandEl.getBoundingClientRect = () =>
             ({left: 16, top: 0, width: 220, height: 36});
         telEl.getBoundingClientRect = () =>
             ({left: 330, top: 0, width: 550, height: 28});
         context.syncHeaderSubtitleCollisionUI();
         assert.strictEqual(subEl.classList.contains('is-space-hidden'), true);
         assert.strictEqual(
             brandEl.classList.contains('is-title-space-hidden'), false);

         // Very tight header (e.g. standalone 9-button toolbar + open Library at 1280px)
         telEl.getBoundingClientRect = () =>
             ({left: 72, top: 0, width: 810, height: 28});
         context.syncHeaderSubtitleCollisionUI();
         assert.strictEqual(subEl.classList.contains('is-space-hidden'), true);
         assert.strictEqual(
             brandEl.classList.contains('is-title-space-hidden'), true);

         topbarEl.getBoundingClientRect = () =>
             ({left: 0, top: 0, width: 1280, height: 45});
         telEl.getBoundingClientRect = () =>
             ({left: 680, top: 0, width: 550, height: 28});
         context.syncHeaderSubtitleCollisionUI();
         assert.strictEqual(subEl.classList.contains('is-space-hidden'), false);
         assert.strictEqual(
             brandEl.classList.contains('is-title-space-hidden'), false);
       } finally {
         topbarEl.getBoundingClientRect = origTopbarRect;
         brandEl.getBoundingClientRect = origBrandRect;
         telEl.getBoundingClientRect = origTelRect;
       }
     });

  it('exposes Remove Track in right-click track context menu across BAM, Coverage, BED, VCF, and BigWig tracks',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));

       const state = context.__testExports.state;
       const ctxMenu = context.document.getElementById('track-context-menu');

       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'PacBio BAM',
           type: 'bam',
           path: 'gs://bucket/sample.bam',
         },
         {
           name: 'MANE Genes',
           type: 'bed',
           path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
         },
         {
           name: 'PhyloP',
           type: 'bigwig',
           path: 'https://hgdownload.soe.ucsc.edu/goldenPath/hg38/phyloP100way/hg38.phyloP100way.bw',
         },
       ]);
       context.ensureTrailingBlankTrackRow();
       context.syncDerivedTrackEntriesFromList();

       const bedItem = state.trackList.find((t) => t.type === 'bed');
       assert.ok(bedItem, 'Expected BED track');
       context.openTrackContextMenu(bedItem, 120, 120);
       assert.strictEqual(ctxMenu.classList.contains('hidden'), false);
       const removeBedBtn =
           ctxMenu.querySelector('[data-action="remove-track"]');
       assert.ok(removeBedBtn, 'Expected Remove Track button on BED context menu');
       assert.strictEqual(
           removeBedBtn.textContent.includes('Remove Track'), true);
       removeBedBtn.click();
       assert.strictEqual(
           state.trackList.some((t) => t.id === bedItem.id), false,
           'Clicking Remove Track must delete the BED track from state.trackList');

       // Right-clicking a DUPLICATE BAM's companion Coverage track (`cov2`,
       // sharing `path` with `bam1` at index 0) must toggle `cov2.hidden` (not
       // `cov1.hidden`) and remove `bam2 + cov2` (leaving `bam1 + cov1` intact)
       const bam1 = state.trackList.find((t) => t.type === 'bam');
       const cov1 = state.trackList.find(
           (t) => t.type === 'coverage' && t.parentId === bam1.id);
       assert.ok(bam1 && cov1, 'Expected original BAM + companion Coverage');
       const bam2 = context.duplicateTrackById(bam1.id);
       const cov2 = state.trackList.find(
           (t) => t.type === 'coverage' && t.parentId === bam2.id);
       assert.ok(bam2 && cov2, 'Expected duplicated BAM2 + companion Coverage2');

       context.openTrackContextMenu(cov2, 120, 120);
       const toggleCov2Btn =
           ctxMenu.querySelector('[data-action="toggle-cov"]');
       assert.ok(toggleCov2Btn, 'Expected toggle-cov button on cov2 menu');
       toggleCov2Btn.click();
       assert.strictEqual(
           cov2.hidden, true,
           'Toggling coverage on cov2 must hide cov2, not cov1');
       assert.strictEqual(
           cov1.hidden, false, 'Original cov1 must remain visible');

       context.openTrackContextMenu(cov2, 120, 120);
       const removeDupBothBtn =
           ctxMenu.querySelector('[data-action="remove-track"]');
       assert.ok(removeDupBothBtn, 'Expected remove-track button on cov2 menu');
       assert.strictEqual(
           ctxMenu.innerHTML.includes('Remove BAM &amp; Coverage'), true);
       removeDupBothBtn.click();
       assert.strictEqual(
           state.trackList.some(
               (t) => t.id === bam2.id || t.id === cov2.id),
           false,
           'Removing from cov2 menu must delete bam2 and cov2');
       assert.strictEqual(
           state.trackList.some((t) => t.id === bam1.id) &&
               state.trackList.some((t) => t.id === cov1.id),
           true,
           'Original bam1 and cov1 must remain intact when removing cov2');

       // Also verify orphan coverage track (no parent BAM) can still toggle-cov
       const orphanCov = {
         id: 'orphan-cov-1',
         name: 'Orphan Cov',
         type: 'coverage',
         path: 'gs://bucket/orphan.bam',
         hidden: false,
       };
       state.trackList.push(orphanCov);
       context.openTrackContextMenu(orphanCov, 120, 120);
       ctxMenu.querySelector('[data-action="toggle-cov"]').click();
       assert.strictEqual(orphanCov.hidden, true);

       // And removing bam1 via cov1 removes bam1 + cov1
       context.openTrackContextMenu(cov1, 120, 120);
       ctxMenu.querySelector('[data-action="remove-track"]').click();
       assert.strictEqual(
           state.trackList.some(
               (t) => t.id === bam1.id || t.id === cov1.id),
           false,
           'Removing from cov1 menu must remove both bam1 and cov1');
     });

  it('searches loaded in-window read names via #locus-input with explicit local-window scope messaging and activates Read Spotlight',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));

       const state = context.__testExports.state;
       const acEl = context.document.getElementById('locus-autocomplete');
       const spotlightBanner =
           context.document.getElementById('read-spotlight-banner');

       state.contig = 'chr20';
       state.start = 10806700;
       state.end = 10807200;
       state.viewStart0 = 10806699;
       state.viewEnd0 = 10807200;
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'HG002 PacBio Revio',
           type: 'bam',
           path: 'gs://bucket/hg002_revio.bam',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const segPrimary = {
         read_name: 'm84039_230912_045123/145920/ccs',
         flag: 0,
         pos: 10806720,
         end_pos: 10806950,
         row: 3,
         mapq: 60,
         haplotype: 1,
         is_reverse: false,
         is_paired: false,
         is_supplementary: false,
         sa_tag: 'chr20,10806981,-,230S200M,60,0;',
         spans: [{start: 10806720, end: 10806950}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
       };
       const segSupp = {
         read_name: 'm84039_230912_045123/145920/ccs',
         flag: 2064,
         pos: 10806980,
         end_pos: 10807180,
         row: 3,
         mapq: 60,
         haplotype: 1,
         is_reverse: true,
         is_paired: false,
         is_supplementary: true,
         sa_tag: 'chr20,10806721,+,230M200S,60,0;',
         spans: [{start: 10806980, end: 10807180}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
       };
       const bgRead = {
         read_name: 'm84039_230912_045123/999888/ccs',
         flag: 0,
         pos: 10806750,
         end_pos: 10807100,
         row: 0,
         mapq: 60,
         haplotype: 2,
         is_reverse: false,
         is_paired: false,
         is_supplementary: false,
         spans: [{start: 10806750, end: 10807100}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
       };

       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start_0based: 10806000,
         end_0based: 10808000,
         ref_seq: 'A'.repeat(2000),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/hg002_revio.bam',
             file_name: 'hg002_revio.bam',
             sample_name: 'HG002',
             data: {
               reads: [bgRead, segPrimary, segSupp],
               max_row: 4,
               coverage: [],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };
       context.prepareTracksData(null, state.data);

       // 1. Searching by ZMW suffix (`145920`) matches the 2-segment split read
       //    and renders explicit local-window scope badges & disclaimer
       const matches = await context.queryBedFeatureAutocomplete('145920');
       assert.strictEqual(matches.length, 1);
       assert.strictEqual(matches[0].kind, 'read');
       assert.strictEqual(
           matches[0].read_name, 'm84039_230912_045123/145920/ccs');
       assert.strictEqual(matches[0].segmentCount, 2);
       assert.strictEqual(acEl.classList.contains('hidden'), false);
       assert.strictEqual(acEl.innerHTML.includes('Local window only'), true);
       assert.strictEqual(
           acEl.innerHTML.includes('does not scan full BAM'), true);
       assert.strictEqual(acEl.innerHTML.includes('2 segs'), true);

       // 2. Activating Read Spotlight pins the primary read, shows the
       //    `Read Spotlight · Local Window` banner with live segment count,
       //    and renders cleanly on the pileup canvas
       context.spotlightReadMatch(matches[0]);
       assert.strictEqual(
           state.spotlightReadName, 'm84039_230912_045123/145920/ccs');
       assert.ok(state.selectedItem && state.selectedItem.type === 'read');
       assert.strictEqual(spotlightBanner.classList.contains('hidden'), false);
       assert.strictEqual(
           spotlightBanner.innerHTML.includes('Read Spotlight'), true);
       assert.strictEqual(
           spotlightBanner.innerHTML.includes('Local Window'), true);
       assert.strictEqual(
           spotlightBanner.innerHTML.includes('2 segments in current window'),
           true);
       context.renderAllCanvases();

       // 3. Searching a non-existent read name shows an explicit local-window
       //    empty state explaining that only the current window was searched
       await context.queryBedFeatureAutocomplete('nonexistent_zmw_777');
       assert.strictEqual(acEl.classList.contains('hidden'), false);
       assert.strictEqual(
           acEl.innerHTML.includes(
               'Searches current window only, not the full BAM'),
           true);

       // 4. Selecting an instant local read match while `/api/bed_search` is
       //    still in flight must abort the pending request so its late
       //    resolution never pops `#locus-autocomplete` back open
       state.trackList.push({
         id: 'mane-bed-1',
         name: 'MANE Genes',
         type: 'bed',
         path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
         hidden: false,
       });
       context.syncDerivedTrackEntriesFromList();
       const origFetch = context.fetch;
       let resolveBedSearch = null;
       let capturedSignal = null;
       context.fetch = (url, opts) => {
         if (String(url).includes('/api/bed_search')) {
           capturedSignal = opts && opts.signal ? opts.signal : null;
           return new Promise((resolve) => {
             resolveBedSearch = resolve;
           });
         }
         return origFetch(url, opts);
       };
       try {
         const locusInputEl = context.document.getElementById('locus-input');
         locusInputEl.value = '145920';
         const pendingPromise = context.queryBedFeatureAutocomplete('145920');
         // Instant local read match is already rendered before fetch resolves
         assert.strictEqual(acEl.classList.contains('hidden'), false);
         assert.strictEqual(state.locusAcMatches.length, 1);

         // User immediately selects the instant read match
         context.spotlightReadMatch(state.locusAcMatches[0]);
         assert.strictEqual(acEl.classList.contains('hidden'), true);
         assert.ok(capturedSignal && capturedSignal.aborted === true);

         // Late `/api/bed_search` response resolves afterwards and must NOT
         // re-open `#locus-autocomplete`
         resolveBedSearch({
           ok: true,
           async json() {
             return {matches: [], total_indexed_features: 19200};
           },
         });
         await pendingPromise;
         assert.strictEqual(
             acEl.classList.contains('hidden'), true,
             'Late bed_search response must not re-open #locus-autocomplete after read selection');
       } finally {
         context.fetch = origFetch;
       }

       // 5. Clearing Spotlight hides the banner and clears `spotlightReadName`
       const clearBtn =
           spotlightBanner.querySelector('[data-spotlight-action="clear"]');
       assert.ok(clearBtn, 'Expected Clear button in spotlight banner');
       clearBtn.click();
       assert.strictEqual(state.spotlightReadName, '');
       assert.strictEqual(spotlightBanner.classList.contains('hidden'), true);
     });

  it('toggles Reference Sequence strand (+/-) on #overview-canvas, reverse-complements bases and 3-frame codons, and round-trips YAML/URL state',
     async () => {
       const env = createBrowserEnv();
       const {context, createdBlobUrls} = env;
       await new Promise((r) => setTimeout(r, 15));

       const state = context.__testExports.state;
       const ovCanvas = context.document.getElementById('overview-canvas');
       const ovCtx = ovCanvas.getContext('2d');
       const ctxMenu = context.document.getElementById('track-context-menu');

       // 30-bp window (`pxPerBp` > 30) starting at 0-based 99 (`99 % 3 === 0`):
       // `+` strand starts with `CAT` (His `H` on `+`, `ATG` -> Met `M` on `-`)
       // followed by `TCA` (Ser `S` on `+`, `TGA` -> Stop `*` on `-`).
       state.contig = 'chr20';
       state.start = 100;
       state.end = 129;
       state.viewStart0 = 99;
       state.viewEnd0 = 129;
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start_0based: 99,
         end_0based: 129,
         ref_seq: 'CATTCAGCTGACTGACTGACTGACTGACTG',
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };

       assert.strictEqual(state.refStrand, '+');
       ovCtx.ops = [];
       context.renderOverviewCanvas();
       const fwdTexts =
           ovCtx.ops.filter((op) => op[0] === 'fillText').map((op) => op[1]);
       assert.strictEqual(
           fwdTexts.some((t) => t.includes('+ 5\'')), true,
           'Forward gutter pill must display + 5\'->3\'');
       assert.strictEqual(
           fwdTexts.some((t) => t === 'H\u203a' || t === 'H'), true,
           'CAT on + strand must translate to H');

       // Flip to `-` strand via Reference context menu
       context.openReferenceContextMenu(80, 80);
       assert.strictEqual(ctxMenu.classList.contains('hidden'), false);
       const revBtn = ctxMenu.querySelector('[data-ref-strand="-"]');
       assert.ok(revBtn, 'Expected Reverse Complement button in Ref context menu');
       revBtn.click();
       assert.strictEqual(state.refStrand, '-');

       ovCtx.ops = [];
       context.renderOverviewCanvas();
       const revTexts =
           ovCtx.ops.filter((op) => op[0] === 'fillText').map((op) => op[1]);
       assert.strictEqual(
           revTexts.some((t) => t.includes('- 3\'')), true,
           'Reverse gutter pill must display - 3\'<-5\'');
       assert.strictEqual(
           revTexts.some((t) => t === '\u2039M' || t === 'M'), true,
           'CAT on + strand is ATG (Met M) when translated 5\'->3\' on - strand');
       assert.strictEqual(
           revTexts.includes('*'), true,
           'TCA on + strand is TGA (Stop *) when translated 5\'->3\' on - strand');

       // Cursor Inspector shows both + FASTA base and - complement base
       context.updateCursorInspector(99);
       const inspRefEl = context.document.getElementById('insp-ref-base');
       assert.strictEqual(inspRefEl.textContent, 'C (-: G)');

       // YAML export and stateless URL state round-trip `ref_strand: "-"`
       createdBlobUrls.length = 0;
       context.exportCurrentTracksYaml();
       assert.ok(createdBlobUrls.length > 0);
       const exportedYaml =
           await createdBlobUrls[createdBlobUrls.length - 1].text();
       assert.strictEqual(exportedYaml.includes('ref_strand: "-"'), true);

       const shareObj = context.buildStatelessShareState();
       assert.strictEqual(shareObj.vw.rsd, '-');

       context.toggleReferenceStrand();
       assert.strictEqual(state.refStrand, '+');
     });

  it('centers batch snapshot single-base TSV loci on exact 1-based pos (not pos + 1) and waits for all slow/retried progressive tracks and fresh canvas redraws before capturing PNGs',
     async () => {
       const {context, createdBlobUrls} = createBrowserEnv();
       await new Promise((r) => setTimeout(r, 20));

       const batchTsv = [
         'chr12\t25245350\tKRAS\tp.G12V\tmissense',
         'chr17\t7675217\tTP53\tp.K132T\tmissense',
         'chr18\t51047193\tSMAD4\tp.D52Rfs*2\tframeshift',
         'chr15\t73740342\tINSYN1\tp.R153*\tstop_gained',
         'chr17\t31182664\tNF1\tp.K156T\tmissense',
         'chr17\t9834611\tGLP2R\tc.*235G>A\t3_prime_utr',
       ].join('\n');
       const expectedPositions = [
         {contig: 'chr12', pos1: 25245350, gene: 'KRAS'},
         {contig: 'chr17', pos1: 7675217, gene: 'TP53'},
         {contig: 'chr18', pos1: 51047193, gene: 'SMAD4'},
         {contig: 'chr15', pos1: 73740342, gene: 'INSYN1'},
         {contig: 'chr17', pos1: 31182664, gene: 'NF1'},
         {contig: 'chr17', pos1: 9834611, gene: 'GLP2R'},
       ];
       const hg38Contigs = [
         {name: 'chr12', length: 133275309},
         {name: 'chr15', length: 101991189},
         {name: 'chr17', length: 83257441},
         {name: 'chr18', length: 80373285},
         {name: 'chr20', length: 64444167},
       ];

       // 1. Verify mathematical window centering for both even (200 bp) and odd
       // (201 bp) widths, including IEEE-754 tricky canvas width (plotW = 874)
       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       const state = context.__testExports.state;
       const origScrollWidth = pileupScroll.clientWidth;
       pileupScroll.clientWidth = state.leftMargin + state.rightMargin + 874;

       for (const winWidth of [200, 201]) {
         const parsed = context.window.parseAndValidateBatchLoci(
             batchTsv, {defaultWindowWidth: winWidth}, hg38Contigs);
         assert.strictEqual(parsed.errors.length, 0);
         assert.strictEqual(parsed.validLoci.length, 6);
         for (let i = 0; i < expectedPositions.length; i++) {
           const exp = expectedPositions[i];
           const loc = parsed.validLoci[i];
           assert.strictEqual(loc.contig, exp.contig);
           assert.strictEqual(loc.focusPos1, exp.pos1);
           assert.strictEqual(loc.spanBp, winWidth);
           assert.ok(loc.label.startsWith(exp.gene));

           state.contig = loc.contig;
           state.start = loc.start;
           state.end = loc.end;
           context.syncViewFromStartEnd();

           const plotW = 874;
           const centerX = state.leftMargin + plotW / 2;
           const proj = context.buildCoordProjector(state.leftMargin, plotW);
           const centeredPos1 = proj.xToCoord(centerX).base0 + 1;
           assert.strictEqual(
               centeredPos1, exp.pos1,
               `Width ${winWidth}bp for ${exp.gene} must center cursor on ${
                   exp.pos1}, got ${centeredPos1}`);
           const baseColMidX =
               proj.xAfter(exp.pos1 - 1) + 0.5 * proj.pxPerBp;
           assert.ok(
               Math.abs(baseColMidX - centerX) < 0.005,
               `Expected 1-bp column midpoint within 0.005px of centerX`);
         }
       }

       // 2. End-to-end `runBatchSnapshotCapture()` across multi-wave slow/retried
       // tracks and consecutive same-chromosome (`chr17`) jumps (`NF1` -> `GLP2R`)
       pileupScroll.clientWidth = origScrollWidth;
       const batchTextarea =
           context.document.getElementById('batch-loci-textarea');
       const batchWidthInput =
           context.document.getElementById('batch-default-width-input');
       batchTextarea.value = batchTsv;
       batchWidthInput.value = '200';
       context.updateBatchValidationUI();

       const origFetch = context.fetch;
       let glp2rBamTransientFailedOnce = false;
       context.fetch = async (url, init) => {
         const u = String(url);
         if (!u.startsWith('/api/region?')) {
           return origFetch(url, init);
         }
         const params = new URLSearchParams(u.slice('/api/region?'.length));
         const contig = params.get('contig') || 'chr20';
         const qStart = Number(params.get('start')) || 1;
         const qEnd = Number(params.get('end')) || (qStart + 199);
         const hasBam = Boolean(params.get('bam'));
         const hasBed = Boolean(params.get('bed'));
         const matchedLocus = expectedPositions.find(
             (e) => e.contig === contig && e.pos1 >= qStart && e.pos1 <= qEnd);
         const geneTag = matchedLocus ? matchedLocus.gene : 'ORIG';
         const focal0 = matchedLocus ? matchedLocus.pos1 - 1 : qStart - 1;

         if (hasBam) {
           // Simulate transient 503 on first BAM attempt at GLP2R + slower 35ms
           // BAM wave so fastQuery always resolves first
           if (geneTag === 'GLP2R' && !glp2rBamTransientFailedOnce) {
             glp2rBamTransientFailedOnce = true;
             return {
               ok: false,
               status: 503,
               async text() {
                 return 'Service Unavailable';
               },
             };
           }
           await new Promise((r) => setTimeout(r, 35));
         } else {
           await new Promise((r) => setTimeout(r, 5));
         }

         const contigRec =
             hg38Contigs.find((c) => c.name === contig) || {length: 100000000};
         const spanLen = Math.max(1, qEnd - qStart + 1);
         return {
           ok: true,
           status: 200,
           async json() {
             return {
               contig,
               contig_length: contigRec.length,
               start: qStart,
               end: qEnd,
               start_0based: qStart - 1,
               end_0based: qEnd,
               ref_seq: 'ACGT'.repeat(Math.ceil(spanLen / 4)).slice(0, spanLen),
               contigs: hg38Contigs,
               bam_tracks: hasBam ? [
                 {
                   track_index: 0,
                   uri: 'https://example.org/sample.bam',
                   resolved_path: 'https://example.org/sample.bam',
                   file_name: 'sample.bam',
                   sample_name: 'HG002',
                   data: {
                     reads: [
                       {
                         read_name: `read_${geneTag}`,
                         flag: 99,
                         pos: Math.max(0, focal0 - 25),
                         end_pos: focal0 + 35,
                         mapq: 60,
                         is_reverse: false,
                         is_paired: true,
                         is_proper_pair: true,
                         is_duplicate: false,
                         is_supplementary: false,
                         spans: [{start: Math.max(0, focal0 - 25), end: focal0 + 35}],
                         mismatches: [],
                         insertions: [],
                         deletions: [],
                         ref_skips: [],
                         row: 0,
                       },
                     ],
                     coverage: [{pos: focal0, depth: 42, a: 42}],
                     approx_coverage: [],
                     splice_junctions: [],
                     total_reads_in_region: 1,
                     sampled: false,
                     reads_skipped_zoom: false,
                     max_row: 1,
                   },
                 },
               ] : [],
               vcf_tracks: !hasBam ? [
                 {
                   track_index: 0,
                   uri: 'https://example.org/variants.vcf.gz',
                   resolved_path: 'https://example.org/variants.vcf.gz',
                   file_name: 'variants.vcf.gz',
                   variants: [],
                   bins: [],
                 },
               ] : [],
               bed_tracks: hasBed ? [
                 {
                   track_index: 0,
                   uri: 'https://example.org/genes.bed.gz',
                   resolved_path: 'https://example.org/genes.bed.gz',
                   file_name: 'genes.bed.gz',
                   intervals: [
                     {
                       contig,
                       pos: Math.max(0, focal0 - 60),
                       end_pos: focal0 + 60,
                       name: geneTag,
                       strand: '+',
                       blocks: [[Math.max(0, focal0 - 60), focal0 + 60]],
                     },
                   ],
                   bins: [],
                 },
               ] : [],
               bigwig_tracks: !hasBam ? [
                 {
                   track_index: 0,
                   uri: 'https://example.org/phyloP.bw',
                   resolved_path: 'https://example.org/phyloP.bw',
                   file_name: 'phyloP.bw',
                   intervals: [{start: focal0, end: focal0 + 1, value: 3.1}],
                   min_value: 0,
                   max_value: 3.1,
                 },
               ] : [],
               warnings: [],
             };
           },
         };
       };

       const capturedSnapshots = [];
       const pileupCanvas = context.document.getElementById('pileup-canvas');
       context.document.onCanvasToBlob = (outCanvas) => {
         const cssW = pileupScroll.clientWidth;
         const plotW = cssW - state.leftMargin - state.rightMargin;
         const centerX = state.leftMargin + plotW / 2;
         const proj = context.buildCoordProjector(state.leftMargin, plotW);
         const centerPos1 = proj.xToCoord(centerX).base0 + 1;
         const bamTrack = state.data && state.data.bam_tracks &&
             state.data.bam_tracks[0];
         const bedTrack = state.data && state.data.bed_tracks &&
             state.data.bed_tracks[0];
         const pileupTexts = pileupCanvas.getContext('2d')
                                 .ops.filter((op) => op[0] === 'fillText')
                                 .map((op) => op[1]);
         const bannerTexts = outCanvas.getContext('2d')
                                 .ops.filter((op) => op[0] === 'fillText')
                                 .map((op) => op[1]);
         capturedSnapshots.push({
           contig: state.contig,
           centerPos1,
           loading: state.loading,
           allReady:
               context.window.areAllConfiguredTracksReadyForViewport(state.contig),
           bamLoading: Boolean(bamTrack && bamTrack._loading),
           bamRevalidating: Boolean(bamTrack && bamTrack._revalidating),
           loadedReadNames: bamTrack && bamTrack.data && bamTrack.data.reads ?
               bamTrack.data.reads.map((r) => r.read_name) :
               [],
           loadedBedNames: bedTrack && bedTrack.intervals ?
               bedTrack.intervals.map((iv) => iv.name) :
               [],
           pileupTexts,
           bannerTexts,
         });
       };

       createdBlobUrls.length = 0;
       await context.window.runBatchSnapshotCapture();
       context.document.onCanvasToBlob = null;
       context.fetch = origFetch;

       assert.strictEqual(
           glp2rBamTransientFailedOnce, true,
           'Expected transient 503 path on GLP2R BAM sub-query to be exercised');
       assert.strictEqual(capturedSnapshots.length, 6);
       for (let i = 0; i < expectedPositions.length; i++) {
         const exp = expectedPositions[i];
         const snap = capturedSnapshots[i];
         assert.strictEqual(snap.contig, exp.contig);
         assert.strictEqual(
             snap.centerPos1, exp.pos1,
             `Snapshot #${i + 1} (${exp.gene}) cursor centered at ${
                 snap.centerPos1}, expected exact ${exp.pos1}`);
         assert.strictEqual(snap.loading, false);
         assert.strictEqual(snap.allReady, true);
         assert.strictEqual(snap.bamLoading, false);
         assert.strictEqual(snap.bamRevalidating, false);
         assert.deepStrictEqual(
             Array.from(snap.loadedReadNames), [`read_${exp.gene}`]);
         assert.deepStrictEqual(Array.from(snap.loadedBedNames), [exp.gene]);
         assert.strictEqual(
             snap.pileupTexts.some((t) => t.includes(exp.gene)), true,
             `Snapshot #${i + 1} pileup canvas must draw ${
                 exp.gene} (not reuse stale static canvas from prior locus)`);
         assert.strictEqual(
             snap.bannerTexts.some((t) => t.includes('1 reads in view')), true,
             `Snapshot #${i + 1} BAM header must show loaded read count`);
       }
       assert.ok(
           createdBlobUrls.length >= 1,
           'Expected batch capture to package and download a .zip Blob');
     });

  it('exports true vector SVG snapshots via the Snapshot split-button dropdown and supports PNG, SVG, and PNG + SVG batch export',
     async () => {
       const {context, createdBlobUrls} = createBrowserEnv();
       await new Promise((r) => setTimeout(r, 20));

       const state = context.__testExports.state;
       const snapBtn = context.document.getElementById('btn-snapshot-png');
       const fmtTag = context.document.getElementById('snapshot-fmt-tag');
       const toggleBtn =
           context.document.getElementById('btn-snapshot-format-toggle');
       const fmtMenu = context.document.getElementById('snapshot-format-menu');
       const fmtPngBtn =
           context.document.getElementById('btn-snapshot-fmt-png');
       const fmtSvgBtn =
           context.document.getElementById('btn-snapshot-fmt-svg');
       assert.ok(
           snapBtn && fmtTag && toggleBtn && fmtMenu && fmtPngBtn && fmtSvgBtn,
           'Expected Snapshot split-button and PNG/SVG dropdown items in DOM');

       // 1. Default format is PNG; toggling menu and picking SVG updates tag &
       // localStorage
       assert.strictEqual(fmtTag.textContent, 'PNG');
       assert.strictEqual(fmtMenu.classList.contains('hidden'), true);
       toggleBtn.click();
       assert.strictEqual(fmtMenu.classList.contains('hidden'), false);
       assert.strictEqual(toggleBtn.getAttribute('aria-expanded'), 'true');

       fmtSvgBtn.click();
       assert.strictEqual(state.snapshotFormat, 'svg');
       assert.strictEqual(fmtTag.textContent, 'SVG');
       assert.strictEqual(fmtMenu.classList.contains('hidden'), true);
       assert.strictEqual(fmtSvgBtn.classList.contains('is-active'), true);
       assert.strictEqual(fmtPngBtn.classList.contains('is-active'), false);
       assert.strictEqual(
           context.window.localStorage.getItem('spindle.snapshot_format.v1'),
           'svg');

       // 2. Escape closes open format dropdown
       toggleBtn.click();
       assert.strictEqual(fmtMenu.classList.contains('hidden'), false);
       context.window.dispatchEvent({type: 'keydown', key: 'Escape'});
       assert.strictEqual(fmtMenu.classList.contains('hidden'), true);

       // 3. Clicking Snapshot in SVG mode downloads a standalone vector SVG
       // document with balanced <g>...</g> tags and zero <image> raster embeds
       createdBlobUrls.length = 0;
       snapBtn.click();
       assert.strictEqual(createdBlobUrls.length, 1);
       const svgBlob = createdBlobUrls[0];
       assert.ok(
           String(svgBlob.type || '').includes('image/svg+xml'),
           `Expected image/svg+xml Blob, got ${svgBlob.type}`);
       const svgText = await svgBlob.text();
       assert.ok(svgText.startsWith('<?xml version="1.0" encoding="UTF-8"?>'));
       assert.ok(svgText.includes('<svg xmlns="http://www.w3.org/2000/svg"'));
       assert.ok(svgText.includes('<defs><clipPath id="spindle-clip-'));
       assert.ok(svgText.includes('Spindle Genome Browser'));
       assert.ok(svgText.includes('reads in view'));
       assert.ok(svgText.includes('<rect '));
       assert.ok(svgText.includes('<path d="'));
       assert.ok(svgText.includes(' Q '));  // Sashimi Bezier / rounded corners
       assert.strictEqual(
           svgText.includes('<image'), false,
           'SVG export must emit true vector primitives, not raster <image>');
       const openGroups = (svgText.match(/<g\b/g) || []).length;
       const closeGroups = (svgText.match(/<\/g>/g) || []).length;
       assert.strictEqual(
           openGroups, closeGroups,
           `Expected balanced <g> (${openGroups}) and </g> (${closeGroups})`);

       // 4. Batch Snapshot Export Format selector: test SVG-only and PNG + SVG
       const batchTextarea =
           context.document.getElementById('batch-loci-textarea');
       const batchFmtSvgBtn =
           context.document.getElementById('btn-batch-fmt-svg');
       const batchFmtBothBtn =
           context.document.getElementById('btn-batch-fmt-both');
       const batchFmtHint = context.document.getElementById('batch-format-hint');
       assert.ok(batchFmtSvgBtn && batchFmtBothBtn && batchFmtHint);

       batchTextarea.value = 'chr20:10,000,150  SVG_Test_Site';
       batchFmtSvgBtn.click();
       assert.strictEqual(state.batchExportFormat, 'svg');
       assert.strictEqual(batchFmtSvgBtn.classList.contains('is-active'), true);
       assert.ok(batchFmtHint.textContent.includes('SVG'));

       const parseZipEntryNames = (zipUint8) => {
         const names = [];
         const dv = new DataView(
             zipUint8.buffer, zipUint8.byteOffset, zipUint8.byteLength);
         let off = 0;
         const dec = new TextDecoder('utf-8');
         while (off + 30 <= zipUint8.byteLength &&
                dv.getUint32(off, true) === 0x04034b50) {
           const compSize = dv.getUint32(off + 18, true);
           const nameLen = dv.getUint16(off + 26, true);
           const extraLen = dv.getUint16(off + 28, true);
           const name =
               dec.decode(zipUint8.subarray(off + 30, off + 30 + nameLen));
           const bodyStart = off + 30 + nameLen + extraLen;
           const body = zipUint8.subarray(bodyStart, bodyStart + compSize);
           names.push({name, body});
           off = bodyStart + compSize;
         }
         return names;
       };

       createdBlobUrls.length = 0;
       await context.window.runBatchSnapshotCapture();
       assert.strictEqual(createdBlobUrls.length, 1);
       const svgZipBytes =
           new Uint8Array(await createdBlobUrls[0].arrayBuffer());
       const svgZipEntries = parseZipEntryNames(svgZipBytes);
       assert.deepStrictEqual(
           svgZipEntries.map((e) => e.name),
           [
             'index.html',
             '001_chr20_10000050_10000249_SVG_Test_Site.svg',
           ]);
       const archivedSvgText =
           new TextDecoder('utf-8').decode(svgZipEntries[1].body);
       assert.ok(archivedSvgText.includes('<svg xmlns="http://www.w3.org/2000/svg"'));
       assert.ok(archivedSvgText.includes('SVG_Test_Site'));

       // Now test `PNG + SVG` (`both`) batch mode
       batchFmtBothBtn.click();
       assert.strictEqual(state.batchExportFormat, 'both');
       createdBlobUrls.length = 0;
       await context.window.runBatchSnapshotCapture();
       assert.strictEqual(createdBlobUrls.length, 1);
       const bothZipBytes =
           new Uint8Array(await createdBlobUrls[0].arrayBuffer());
       const bothZipEntries = parseZipEntryNames(bothZipBytes);
       assert.deepStrictEqual(
           bothZipEntries.map((e) => e.name),
           [
             'index.html',
             '001_chr20_10000050_10000249_SVG_Test_Site.png',
             '001_chr20_10000050_10000249_SVG_Test_Site.svg',
           ]);
       const galleryHtml =
           new TextDecoder('utf-8').decode(bothZipEntries[0].body);
       assert.ok(
           galleryHtml.includes(
               'download="001_chr20_10000050_10000249_SVG_Test_Site.svg"'),
           'Expected PNG + SVG Contact Sheet gallery to include direct SVG download link');
     });

  it('expands insertions near each batch locus by default and restores the user list afterwards',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       const sameJson = (actual, expected) => assert.strictEqual(
           JSON.stringify(actual), JSON.stringify(expected));

       // The option exists, is on by default, and is read from the form.
       assert.ok(els.batchExpandInsertionsCheckbox);
       assert.strictEqual(els.batchExpandInsertionsCheckbox.checked, true);
       assert.strictEqual(
           context.getBatchModalOptionsFromDOM().expandNearbyInsertions, true);

       // Picking sites: within range, 2 or more reads, longest length wins.
       const focus0 = 10000149;
       const mkRead = (name, insertions) => ({read_name: name, insertions});
       const data = {
         contig: 'chr20',
         bam_tracks: [{
           track_index: 0,
           data: {
             reads: [
               mkRead('a', [{pos: focus0 + 1, length: 3}]),
               mkRead('b', [{pos: focus0 + 1, bases: 'ACGTA'}]),
               mkRead('c', [{pos: focus0 - 4, length: 2}]),
               mkRead('d', [{pos: focus0 + 40, length: 9}]),
               mkRead('e', [{pos: focus0 + 40, length: 9}]),
             ],
           },
         }],
       };
       const sites = context.window.collectBatchNearbyInsertions(
           data, 'chr20', focus0 - 10, focus0 + 10);
       sameJson(
           sites.map((s) => ({...s})),
           [{contig: 'chr20', pos: focus0 + 1, length: 5, readCount: 2}]);

       // Too many sites: the best supported 8 are kept, in position order.
       const many = [];
       for (let i = 0; i < 10; i++) {
         for (let k = 0; k < 2 + i; k++) {
           many.push(mkRead(`m${i}_${k}`, [{pos: 100 + i, length: 1}]));
         }
       }
       const capped = context.window.collectBatchNearbyInsertions(
           {bam_tracks: [{track_index: 0, data: {reads: many}}]}, 'chr20', 0,
           1000);
       sameJson(
           capped.map((s) => s.pos), [102, 103, 104, 105, 106, 107, 108, 109]);

       // End to end: reads served for the batch locus carry an insertion.
       const origFetch = context.fetch;
       context.fetch = async (url, init) => {
         const res = await origFetch(url, init);
         if (!String(url).startsWith('/api/region?')) return res;
         const origJson = res.json.bind(res);
         res.json = async () => {
           const body = await origJson();
           const reads = body && body.bam_tracks && body.bam_tracks[0] &&
                   body.bam_tracks[0].data && body.bam_tracks[0].data.reads ?
               body.bam_tracks[0].data.reads :
               (body && body.bam && body.bam.reads) || [];
           if (reads.length === 1) {
             reads.push({...reads[0], read_name: 'read_ins_twin'});
           }
           reads.slice(0, 3).forEach((r) => {
             r.insertions = [{pos: focus0 + 1, length: 4, bases: 'ACGT'}];
           });
           return body;
         };
         return res;
       };
       const userList = [{contig: 'chr20', pos: 123, length: 2}];
       state.expandedInsertions = userList.map((e) => ({...e}));
       els.batchLociTextarea.value = 'chr20:10,000,150  Ins_Site';
       context.updateBatchValidationUI();
       const seen = [];
       context.document.onCanvasToBlob = () => {
         seen.push(state.expandedInsertions.map((e) => ({...e})));
       };
       await context.window.runBatchSnapshotCapture();
       assert.ok(seen.length >= 1);
       sameJson(seen[0], [
         {contig: 'chr20', pos: 123, length: 2},
         {contig: 'chr20', pos: focus0 + 1, length: 4},
       ]);
       sameJson(
           state.expandedInsertions.map((e) => ({...e})), userList);

       // Switched off: nothing is expanded for the snapshot.
       els.batchExpandInsertionsCheckbox.checked = false;
       seen.length = 0;
       await context.window.runBatchSnapshotCapture();
       assert.ok(seen.length >= 1);
       sameJson(seen[0], userList);
       context.document.onCanvasToBlob = null;
       context.fetch = origFetch;
     });

  it('highlights reads supporting each batch locus variant by default and restores the previous highlight',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       const sameJson = (actual, expected) => assert.strictEqual(
           JSON.stringify(actual), JSON.stringify(expected));

       assert.ok(els.batchHighlightSupportCheckbox);
       assert.strictEqual(els.batchHighlightSupportCheckbox.checked, true);
       assert.strictEqual(
           context.getBatchModalOptionsFromDOM().highlightSupportingReads, true);

       // Which variant a locus is about.
       const pos0 = 10000149;
       const snv = {chrom: 'chr20', pos: pos0, ref_allele: 'A', alt_allele: 'G'};
       const other =
           {chrom: 'chr20', pos: pos0, ref_allele: 'A', alt_allele: 'T'};
       const data = {
         contig: 'chr20',
         vcf_tracks: [{track_index: 0, variants: [snv, other]}],
       };
       const find = context.window.findBatchLocusVariant;
       assert.strictEqual(
           find(data, {kind: 'point', contig: 'chr20', inputStart: pos0 + 1}),
           snv);
       assert.strictEqual(
           find(data, {
             kind: 'vcf',
             contig: 'chr20',
             inputStart: pos0 + 1,
             refAllele: 'A',
             altAllele: 'T',
           }),
           other);
       // A VCF line no track has is used as written.
       sameJson(
           find(data, {
             kind: 'vcf',
             contig: 'chr20',
             inputStart: pos0 + 3,
             refAllele: 'C',
             altAllele: 'CAA',
           }),
           {chrom: 'chr20', pos: pos0 + 2, ref_allele: 'C', alt_allele: 'CAA'});
       // Nothing at the position, or an interval: no variant.
       assert.strictEqual(
           find(data, {kind: 'point', contig: 'chr20', inputStart: pos0 + 3}),
           null);
       assert.strictEqual(
           find(data, {kind: 'region', contig: 'chr20', inputStart: pos0 + 1}),
           null);

       // The VCF branch of the locus parser keeps REF and ALT.
       els.batchLociTextarea.value = 'chr20\t10000150\t.\tA\tG';
       const parsed = context.updateBatchValidationUI().validLoci[0];
       assert.strictEqual(parsed.kind, 'vcf');
       assert.strictEqual(parsed.refAllele, 'A');
       assert.strictEqual(parsed.altAllele, 'G');

       // End to end: the served VCF track has a variant at the batch locus.
       const origFetch = context.fetch;
       context.fetch = async (url, init) => {
         const res = await origFetch(url, init);
         if (!String(url).startsWith('/api/region?')) return res;
         const origJson = res.json.bind(res);
         res.json = async () => {
           const body = await origJson();
           if (body && Array.isArray(body.vcf_tracks) && body.vcf_tracks[0]) {
             body.vcf_tracks[0].variants = [{...snv}];
           }
           return body;
         };
         return res;
       };
       const prevFilter = {
         key: 'user-filter',
         contig: 'chr20',
         variant: {...other},
         alleleInfo: context.resolveVariantTargetAlleleInfo({...other}),
         label: 'user filter',
         autoExpandedPositions: [],
         restoredManualEntries: [],
       };
       state.variantSupportFilter = prevFilter;
       els.batchLociTextarea.value = 'chr20:10,000,150  Site';
       context.updateBatchValidationUI();
       const seen = [];
       context.document.onCanvasToBlob = () => {
         const f = state.variantSupportFilter;
         seen.push({
           key: f ? f.key : null,
           selected: state.selectedItem ? state.selectedItem.type : null,
         });
       };
       await context.window.runBatchSnapshotCapture();
       assert.ok(seen.length >= 1);
       sameJson(seen[0], {key: `20:${pos0}:A:G:1`, selected: 'variant'});
       assert.strictEqual(state.variantSupportFilter, prevFilter);

       // An interval locus has no single variant: drawn without a highlight.
       els.batchLociTextarea.value = 'chr20:10,000,100-10,000,300  Span';
       context.updateBatchValidationUI();
       seen.length = 0;
       await context.window.runBatchSnapshotCapture();
       sameJson(seen[0], {key: null, selected: null});

       // Switched off: the batch leaves the highlight state alone.
       els.batchHighlightSupportCheckbox.checked = false;
       els.batchLociTextarea.value = 'chr20:10,000,150  Site';
       context.updateBatchValidationUI();
       state.variantSupportFilter = null;
       seen.length = 0;
       await context.window.runBatchSnapshotCapture();
       sameJson(seen[0].key, null);
       context.document.onCanvasToBlob = null;
       context.fetch = origFetch;
     });

  it('labels FP / FN benchmark classes on batch gallery cards and adds class filters',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 20));
       const sameJson = (actual, expected) => assert.strictEqual(
           JSON.stringify(actual), JSON.stringify(expected));
       const parse = context.window.parseBenchmarkClassesFromLabel;
       sameJson(parse('FP T>C'), {classes: ['FP'], rest: 'T>C'});
       sameJson(parse('FP+FN A>AT'), {classes: ['FP', 'FN'], rest: 'A>AT'});
       sameJson(parse('FN'), {classes: ['FN'], rest: ''});
       sameJson(parse('FPGA probe'), {classes: [], rest: 'FPGA probe'});
       sameJson(parse('JAG1 FP'), {classes: [], rest: 'JAG1 FP'});
       sameJson(parse(''), {classes: [], rest: ''});

       const mk = (n, label) => ({
         contig: 'chr1',
         start: n,
         end: n + 199,
         spanBp: 200,
         kind: 'point',
         label,
         fileName: `${n}.png`,
       });
       const html = context.window.buildBatchContactSheetHtml(
           [mk(100, 'FP T>C'), mk(500, 'FN G>A'), mk(900, 'FP+FN A>AT')], {});
       // Each card carries a spelled-out badge, a class hook and the alleles.
       assert.ok(html.includes(
           '<article class="sheet-card has-bench bench-fp" data-index="0" data-bench="FP"'));
       assert.ok(html.includes(
           '<article class="sheet-card has-bench bench-fn" data-index="1" data-bench="FN"'));
       assert.ok(html.includes('data-index="2" data-bench="FP FN"'));
       assert.ok(html.includes('>FP &middot; False positive</span>'));
       assert.ok(html.includes('>FN &middot; False negative</span>'));
       assert.ok(html.includes('<div class="sheet-label">T&gt;C</div>'));
       assert.strictEqual(html.includes('<div class="sheet-label">FP '), false);
       // Counts in the top bar double as filters; a mixed site counts in both.
       assert.ok(html.includes('data-bench-filter="">All 3</button>'));
       assert.ok(html.includes(
           '>2 FP &middot; False positive</button>'));
       assert.ok(html.includes(
           '>2 FN &middot; False negative</button>'));
       assert.strictEqual(html.includes('data-bench-filter="TP"'), false);
       assert.ok(html.includes('"bench":["FP","FN"]'));
       assert.ok(html.includes('false positive'));

       // A batch with no benchmark labels looks as it did before.
       const plain = context.window.buildBatchContactSheetHtml(
           [mk(100, 'JAG1_Exon4')], {});
       assert.strictEqual(plain.includes('data-bench-filter'), false);
       assert.strictEqual(plain.includes('sheet-card has-bench'), false);
       assert.ok(plain.includes('<div class="sheet-label">JAG1_Exon4</div>'));
     });

  it('defers the share-URL sync while the view is moving, frees earlier read buffers, and throttles slow hover Inspector rebuilds',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 30));

       // 1. A pan/zoom step updates the locus box at once but not the URL.
       // The share-URL sync needs `URL`, which the bare test context lacks.
       context.URL = URL;
       let replaceCalls = 0;
       const hist = context.window.history;
       const origReplace = hist.replaceState;
       hist.replaceState = (...args) => {
         replaceCalls++;
         return origReplace.apply(hist, args);
       };
       state.start += 10;
       state.end += 10;
       context.window.updateLocusInputWhileMoving();
       context.window.updateLocusInputWhileMoving();
       const locusBox = context.document.getElementById('locus-input');
       assert.ok(locusBox.value.replace(/,/g, '').includes(String(state.start)));
       assert.strictEqual(replaceCalls, 0);
       // It catches up once the view has been still for a moment, once.
       await new Promise((r) => setTimeout(r, 320));
       assert.ok(replaceCalls >= 1);
       assert.ok(decodeURIComponent(context.window.location.search)
                     .includes(`${state.start}-${state.end}`));
       // A direct sync cancels a pending deferred one.
       context.window.updateLocusInputWhileMoving();
       context.syncUrlPermalink();
       await new Promise((r) => setTimeout(r, 20));
       const afterDirect = replaceCalls;
       await new Promise((r) => setTimeout(r, 300));
       assert.strictEqual(replaceCalls, afterDirect);
       hist.replaceState = origReplace;

       // 2. Packed BAM views do not link back to the previous buffer's views.
       const bamTracks = context.getBamTracks(state.data);
       assert.ok(bamTracks.length >= 1);
       let viewCount = 0;
       for (const bt of bamTracks) {
         for (const view of Object.values(bt._viewsByItemId || {})) {
           viewCount++;
           assert.strictEqual('_prevViewsByItemId' in view, false);
         }
       }
       assert.ok(viewCount >= 1);
       await context.fetchRegion({keepView: true});
       for (const bt of context.getBamTracks(state.data)) {
         for (const prev of Object.values(bt._prevViewsByItemId || {})) {
           assert.strictEqual('_prevViewsByItemId' in prev, false);
         }
       }

       // 3. Cheap hover rebuilds run at once; slow ones are throttled.
       const hover = context.window.hoverCardState;
       hover.lastCostMs = 0;
       context.window.renderSelectionCardForHover();
       assert.strictEqual(hover.timer, null);
       assert.ok(hover.lastCostMs >= 0);
       hover.lastCostMs = 100;
       context.window.renderSelectionCardForHover();
       const pending = hover.timer;
       assert.ok(pending);
       context.window.renderSelectionCardForHover();
       assert.strictEqual(hover.timer, pending);
       // The throttled rebuild runs, measures itself, and clears the timer.
       await new Promise((r) => setTimeout(r, 140));
       assert.strictEqual(hover.timer, null);
       assert.ok(hover.lastCostMs < 100);
       // A direct rebuild (a click) cancels a pending throttled one.
       hover.lastCostMs = 100;
       context.window.renderSelectionCardForHover();
       assert.ok(hover.timer);
       context.renderSelectionCard();
       assert.strictEqual(hover.timer, null);
     });

  it('defaults to 10,000 max reads and a 100 kb read visibility range, and labels the ranges as whole Kb',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       assert.strictEqual(state.maxReads, 10000);
       assert.strictEqual(state.readVisibilityBp, 100000);
       assert.strictEqual(context.normalizeMaxReads(undefined), 10000);
       assert.strictEqual(context.normalizeReadVisibilityBp(undefined), 100000);
       const bamItem = state.trackList.find((t) => t.type === 'bam');
       assert.ok(bamItem);
       assert.strictEqual(context.getTrackReadVisibilityBp(bamItem), 100000);

       const fmt = context.window.formatVisibilityRangeBp;
       assert.deepStrictEqual(
           [50000, 100000, 250000, 500000].map(fmt),
           ['50 Kb', '100 Kb', '250 Kb', '500 Kb']);
       // Anything that is not a whole number of kb keeps the general format.
       assert.strictEqual(fmt(12500), '12.5 kb');
       assert.strictEqual(fmt(2000000), '2.00 Mb');

       // The Config pane shows the whole-Kb labels and marks 100 Kb active.
       state.selectedSettingsTrackId = bamItem.id;
       state.activeSidebarTab = 'tracks';
       context.renderTrackSettingsPane();
       const paneHtml = els.sidebarPaneTracks.innerHTML;
       for (const label of ['50 Kb', '100 Kb', '250 Kb', '500 Kb']) {
         assert.ok(
             paneHtml.includes(`<span>${label}</span>`), `missing ${label}`);
       }
       assert.strictEqual(/\d\.0 kb<\/span>\s*<\/button>/.test(paneHtml), false);
       assert.ok(/is-active[^>]*data-val="100000"/.test(paneHtml));
       assert.ok(paneHtml.includes('10,000 reads (Default)'));
     });

  it('adds skip-region strand glyphs to the BAM legend, with a both-strands glyph when mates are paired',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 20));
       const pal = context.getPalette('dark');
       const spliced = {pos: 100, end_pos: 900, ref_skips: [{start: 200, end: 700}]};
       const plain = {pos: 100, end_pos: 300};
       const skipGroup = (sec, reads) => {
         const groups =
             Array.from(context.getBamToolbarColorLegend(sec, reads, pal));
         return groups.find((g) => g.title === 'Skip') || null;
       };

       // No skip regions in view, or skips switched off: no Skip group.
       assert.strictEqual(skipGroup({colorMode: 'none'}, [plain]), null);
       assert.strictEqual(
           skipGroup({colorMode: 'none', showSpliceJunctions: false}, [spliced]),
           null);

       // Skips in view: forward and reverse glyphs.
       let grp = skipGroup({colorMode: 'none'}, [plain, spliced]);
       assert.strictEqual(
           JSON.stringify(Array.from(grp.items, (it) => [it.symbol, it.label])),
           JSON.stringify([['skip-fwd', 'Fwd (+)'], ['skip-rev', 'Rev (-)']]));

       // Mates paired on one row: also the both-strands glyph.
       grp = skipGroup({colorMode: 'none', pairReads: true}, [spliced]);
       assert.strictEqual(
           JSON.stringify(Array.from(grp.items, (it) => [it.symbol, it.label])),
           JSON.stringify([
             ['skip-fwd', 'Fwd (+)'],
             ['skip-rev', 'Rev (-)'],
             ['skip-both', 'Fwd + Rev mates'],
           ]));

       // Glyphs: one chevron pair per direction, mirrored, and both overlaid.
       const glyph = context.window.getSkipLegendGlyphSvg;
       const fwd = glyph('skip-fwd');
       const rev = glyph('skip-rev');
       const both = glyph('skip-both');
       assert.ok(fwd.startsWith('<svg') && fwd.includes('M6.9 2.4L10.8 5L6.9 7.6'));
       assert.ok(rev.includes('M12.1 2.4L8.2 5L12.1 7.6'));
       assert.ok(
           both.includes('M6.9 2.4L10.8 5L6.9 7.6') &&
           both.includes('M12.1 2.4L8.2 5L12.1 7.6'));
       assert.notStrictEqual(fwd, rev);
       assert.strictEqual(glyph('<>'), '');
       assert.strictEqual(glyph(undefined), '');
     });

  it('reorders split panes with moveLocusPane and by dragging a pane badge onto another pane',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const ids = () => state.panes.map((p) => p.id).join(',');

       // One pane: nothing to move.
       assert.strictEqual(
           context.window.moveLocusPane(state.panes[0].id, 0), false);

       context.splitActiveLocusPane();
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 3);
       // Give each pane a distinct locus and width so they can be told apart.
       state.panes.forEach((p, i) => {
         context.withPaneContext(p, () => {
           state.start = 10000000 + i * 100000;
           state.end = state.start + 199;
           context.syncViewFromStartEnd();
         });
         p.widthWeight = 1 + i;
       });
       const [a, b, c] = state.panes;
       context.setActivePane(b.id);
       const slots = state.panes.map((p) => p.dom);

       // Move the first pane to the end: the others shift left.
       assert.strictEqual(context.window.moveLocusPane(a.id, 2), true);
       assert.strictEqual(ids(), [b.id, c.id, a.id].join(','));
       // Each pane kept its own locus and width, and focus stayed on `b`.
       assert.strictEqual(a.start, 10000000);
       assert.strictEqual(b.start, 10100000);
       assert.strictEqual(a.widthWeight, 1);
       assert.strictEqual(state.activePaneId, b.id);
       assert.strictEqual(state.start, 10100000);
       // Panes map onto the fixed DOM slots by position; badges renumber.
       state.panes.forEach((p, i) => {
         assert.strictEqual(p.dom, slots[i]);
         assert.strictEqual(p.dom.badgeEl.textContent, `#${i + 1}`);
         assert.strictEqual(p.dom.paneEl.dataset.paneId, p.id);
       });
       // The leftmost pane has the full track gutter.
       assert.strictEqual(context.getPaneLeftMargin(state.panes[0]), 112);
       assert.strictEqual(context.getPaneLeftMargin(state.panes[2]), 10);

       // No-ops: same position, unknown pane. Out-of-range clamps.
       assert.strictEqual(context.window.moveLocusPane(b.id, 0), false);
       assert.strictEqual(context.window.moveLocusPane('nope', 1), false);
       assert.strictEqual(context.window.moveLocusPane(b.id, 99), true);
       assert.strictEqual(ids(), [c.id, a.id, b.id].join(','));

       // Drag: press pane 1's badge, move over pane 3, release.
       state.panes.forEach((p, i) => {
         p.dom.paneEl.getBoundingClientRect = () => ({
           left: i * 400,
           right: i * 400 + 400,
           top: 0,
           bottom: 600,
           width: 400,
           height: 600,
         });
       });
       const fire = (el, type, clientX) => {
         const evt = {
           type,
           button: 0,
           clientX,
           clientY: 10,
           target: el,
           preventDefault() {},
           stopPropagation() {},
         };
         if (el) {
           el.dispatchEvent(evt);
         } else {
           context.window.dispatchEvent(evt);
         }
       };
       const badge0 = state.panes[0].dom.badgeEl;
       fire(badge0, 'mousedown', 20);
       assert.ok(state.paneReorderDrag && state.paneReorderDrag.active);
       fire(null, 'mousemove', 22);
       assert.strictEqual(state.paneReorderDrag.moved, false);
       fire(null, 'mousemove', 1000);
       assert.strictEqual(state.paneReorderDrag.targetIdx, 2);
       assert.strictEqual(
           state.panes[2].dom.paneEl.classList.contains(
               'is-pane-reorder-target'),
           true);
       assert.strictEqual(
           state.panes[0].dom.paneEl.classList.contains(
               'is-pane-reorder-source'),
           true);
       fire(null, 'mouseup', 1000);
       assert.strictEqual(state.paneReorderDrag, null);
       assert.strictEqual(ids(), [a.id, b.id, c.id].join(','));
       for (const p of state.panes) {
         assert.strictEqual(
             p.dom.paneEl.classList.contains('is-pane-reorder-target'), false);
         assert.strictEqual(
             p.dom.paneEl.classList.contains('is-pane-reorder-source'), false);
       }

       // A press and release without moving is a plain click: order unchanged.
       fire(state.panes[1].dom.badgeEl, 'mousedown', 420);
       fire(null, 'mouseup', 421);
       assert.strictEqual(state.paneReorderDrag, null);
       assert.strictEqual(ids(), [a.id, b.id, c.id].join(','));

       // The order round-trips through the share payload.
       context.window.moveLocusPane(c.id, 0);
       const payload = context.buildStatelessShareState();
       assert.strictEqual(payload.vw.pn.length, 3);
       assert.ok(payload.vw.pn[0].r.includes(`:${c.start}-`));
       assert.ok(payload.vw.pn[1].r.includes(`:${a.start}-`));
     });

  it('colours chromosome and ruler drags differently and shows the selection size beside the pointer',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const fmt = context.window.formatCompactSpanBp;
       assert.deepStrictEqual(
           [1, 500, 999, 1000, 5000, 5234, 12500, 250000, 1400000, 64444167]
               .map(fmt),
           [
             '1 bp', '500 bp', '999 bp', '1 kb', '5 kb', '5.2 kb', '12.5 kb',
             '250 kb', '1.4 Mb', '64.4 Mb',
           ]);

       const overview = context.document.getElementById('overview-canvas');
       const draw = (mode, startX, currentX) => {
         state.regionSelectDrag =
             {active: true, mode, startX, currentX, moved: true};
         const ctx = overview.getContext('2d');
         ctx.ops.length = 0;
         context.renderOverviewCanvas();
         const ops = ctx.ops;
         const texts = ops.filter((op) => op[0] === 'fillText');
         return {
           texts: texts.map((op) => op[1]),
           xOf: (prefix) => {
             const hit = texts.find((op) => String(op[1]).startsWith(prefix));
             return hit ? hit[2] : null;
           },
           yOf: (prefix) => {
             const hit = texts.find((op) => String(op[1]).startsWith(prefix));
             return hit ? hit[3] : null;
           },
           strokeRects: ops.filter((op) => op[0] === 'strokeRect'),
         };
       };
       const left = state.leftMargin;

       // Chromosome strip: a "Jump:" label, with the size in its own badge.
       let res = draw('chr', left + 200, left + 320);
       const jump = res.texts.find((s) => String(s).startsWith('Jump: chr20:'));
       assert.ok(jump, JSON.stringify(res.texts.slice(-6)));
       assert.strictEqual(/\(.*(bp|kb|Mb)\)/.test(jump), false);
       const chrSize = res.texts[res.texts.length - 1];
       assert.ok(/^[\d.]+ (bp|kb|Mb)$/.test(chrSize), chrSize);
       assert.strictEqual(res.texts.some((s) => String(s).startsWith('Zoom:')), false);
       // Dragging right: the badge sits to the right of the pointer.
       assert.ok(res.xOf(chrSize) > left + 320);
       // Both labels sit in the ruler row, below the chromosome strip.
       assert.ok(res.yOf('Jump: ') > 28 && res.yOf(chrSize) > 28);
       // The selection is a frame spanning the drag, like the view frame.
       assert.ok(res.strokeRects.some(
           (op) => op[1] === left + 200 && op[3] === 120 && op[2] === 4.5 &&
               op[4] === 19));

       // Ruler: a "Zoom:" label and a size badge; dragging left puts it left.
       res = draw('ruler', left + 400, left + 250);
       const zoom = res.texts.find((s) => String(s).startsWith('Zoom: '));
       assert.ok(zoom, JSON.stringify(res.texts.slice(-6)));
       assert.strictEqual(res.texts.some((s) => String(s).startsWith('Jump:')), false);
       const rulerSize = res.texts[res.texts.length - 1];
       assert.ok(/^[\d.]+ (bp|kb|Mb)$/.test(rulerSize), rulerSize);
       assert.ok(res.xOf(rulerSize) < left + 250);
       // Both labels sit in the chromosome row, above the ruler.
       assert.ok(res.yOf('Zoom: ') < 28 && res.yOf(rulerSize) < 28);

       state.regionSelectDrag = null;
     });

  it('colors reads by Read Group (RG), populates the RG toolbar legend, and aligns shared buttons across Color / Group / Sort',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       const sameJson = (actual, expected) => assert.strictEqual(
           JSON.stringify(actual), JSON.stringify(expected));

       // 1. Normalization & capability fallback when a track has no RG tags
       assert.strictEqual(
           context.normalizeBamColorMode('read_group'), 'read_group');
       assert.strictEqual(context.normalizeBamColorMode('rg'), 'read_group');
       assert.strictEqual(context.normalizeBamGroupBy('rg'), 'read_group');

       const pal = context.getPalette('light');
       const rLane1 = {read_name: 'r1', pos: 100, end_pos: 200, read_group: 'lane1'};
       const rLane2 = {read_name: 'r2', pos: 100, end_pos: 200, read_group: 'lane2'};
       const rNoRg = {read_name: 'r3', pos: 100, end_pos: 200, read_group: null};
       const c1 = context.getReadColor(rLane1, pal, 'read_group');
       const c2 = context.getReadColor(rLane2, pal, 'read_group');
       const cNone = context.getReadColor(rNoRg, pal, 'read_group');
       assert.notStrictEqual(c1, cNone);
       assert.notStrictEqual(c2, cNone);
       assert.notStrictEqual(c1, c2);
       assert.strictEqual(cNone, pal.unphased);
       // Same color as `tag` mode with `RG`
       assert.strictEqual(c1, context.getReadColor(rLane1, pal, 'tag', 'RG'));

       // 2. BAM sticky legend lists observed RG values by count + `No RG`
       const rgLegend = Array.from(context.getBamToolbarColorLegend(
           {colorMode: 'read_group'}, [rLane2, rLane1, rLane2, rNoRg], pal));
       assert.strictEqual(rgLegend.length, 1);
       assert.strictEqual(rgLegend[0].title, 'Color: RG');
       sameJson(
           Array.from(rgLegend[0].items, (it) => [it.label, it.color]),
           [['lane2', c2], ['lane1', c1], ['No RG', pal.unphased]]);

       // 3. Shared buttons stay in matching grid slots across Color, Group, Sort
       const bamItem = state.trackList.find((t) => t.type === 'bam');
       assert.ok(bamItem);
       context.openTrackSettingsInSidebar(bamItem.id);
       const valsFor = (action) => Array.from(
           els.sidebarPaneTracks.querySelectorAll(
               `[data-ts-action="${action}"]`),
           (btn) => btn.getAttribute('data-val'));
       const colorOrder = valsFor('color');
       const groupOrder = valsFor('group');
       const sortOrder = valsFor('sort');
       sameJson(colorOrder, [
         'none', 'haplotype', 'strand', 'orientation',
         'mapq', 'base_qual', 'read_group', 'tag',
       ]);
       sameJson(groupOrder, [
         'none', 'haplotype', 'strand', 'orientation',
         'base', 'methylation', 'read_group', 'phase_set', 'tag',
       ]);
       sameJson(sortOrder, [
         'start', 'haplotype', 'strand', 'orientation',
         'base', 'methylation', 'mapq', 'length', 'insert_size',
       ]);
       // Slots 1..3 (Haplotype, Strand, Read Orientation) match across all 3;
       // Slots 4..5 (Center Base, Center Base Mod) match across Group & Sort;
       // Slot 6 (Read Group) matches across Color & Group.
       for (const slot of [1, 2, 3]) {
         assert.strictEqual(colorOrder[slot], groupOrder[slot]);
         assert.strictEqual(colorOrder[slot], sortOrder[slot]);
       }
       for (const slot of [4, 5]) {
         assert.strictEqual(groupOrder[slot], sortOrder[slot]);
       }
       assert.strictEqual(colorOrder[6], 'read_group');
       assert.strictEqual(groupOrder[6], 'read_group');

       // 4. Selecting Color -> Read Group updates Share URL and YAML round-trip
       bamItem.colorMode = 'read_group';
       const share = context.buildStatelessShareState();
       const sharedBam = share.tr.find((t) => t.p === bamItem.path);
       assert.strictEqual(sharedBam.cm, 'read_group');
       const yaml = context.exportCurrentTracksYaml();
       assert.ok(yaml.includes('color_mode: "read_group"'));
     });

  it('renders expanded insertion bases as nucleotide blocks instead of overlapping letters in Mini and Small read modes',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       // Zoom tightly around an expanded 2-bp insertion so `pxPerBp >= 5.5`
       const insPos0 = 10002150;
       state.contig = 'chr20';
       state.start = 10002141;
       state.end = 10002165;
       state.viewStart0 = 10002140;
       state.viewEnd0 = 10002165;
       const bt = context.getBamTracks(state.data)[0];
       assert.ok(bt && bt.data);
       for (const r of bt.data._allReads || bt.data.reads || []) {
         r.pos = 10002130;
         r.end_pos = 10002180;
         r.spans = [{start: 10002130, end: 10002180}];
         r.mismatches = [];
         r.insertions = [{pos: insPos0, length: 2, bases: 'GG'}];
       }
       state.expandedInsertions = [{contig: 'chr20', pos: insPos0, length: 2}];
       const bamItem = state.trackList.find((t) => t.type === 'bam');
       assert.ok(bamItem);

       const renderForSize = (readSize) => {
         bamItem.readSize = readSize;
         context.repackAllOpenPanes();
         context.invalidatePileupCache();
         const svg = context.buildCompositeSnapshotSvg('');
         return svg;
       };

       // Normal (`10px` readH): renders `G` base letters inside the expanded column
       const normalSvg = renderForSize('normal');
       assert.ok(normalSvg.includes('>G</text>'));

       // Mini (`super_condensed`, `1px` readH) and Small (`condensed`, `4px` readH):
       // render crisp blocks (`<rect`) in G-orange without smooshed `<text>G</text>`
       const pal = context.getPalette(state.theme);
       const gColor = pal.base.G.toLowerCase();
       for (const compactSize of ['super_condensed', 'condensed']) {
         const compactSvg = renderForSize(compactSize);
         assert.strictEqual(
             compactSvg.includes('>G</text>'), false,
             `${compactSize} must not draw overlapping G text glyphs on reads`);
         assert.ok(
             compactSvg.toLowerCase().includes(`fill="${gColor}"`),
             `${compactSize} must draw G-colored nucleotide blocks`);
       }
     });

  it('displays BCF badge/gutter labels and prompts for .csi index on >48 MiB local .bcf files',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       assert.strictEqual(
           context.inferTrackTypeFromUri('https://example.org/calls.bcf'),
           'vcf');
       assert.strictEqual(
           context.getTrackBadgeLabel('vcf', 'https://example.org/calls.bcf'),
           'BCF');
       assert.strictEqual(
           context.getTrackGutterTypeLabel(
               'vcf', 'https://example.org/calls.bcf?token=1'),
           'BCF');

       state.localFilesMap.set(
           'cohort.bcf', {name: 'cohort.bcf', size: 60 * 1024 * 1024});
       const missingInfo =
           context.getMissingLocalCompanionIndexInfo('local://cohort.bcf');
       assert.ok(missingInfo);
       assert.strictEqual(missingInfo.shortBadge, '.csi');
       assert.strictEqual(missingInfo.expectedIndexLabel, 'cohort.bcf.csi');

       state.localFilesMap.set(
           'cohort.bcf.csi', {name: 'cohort.bcf.csi', size: 1024});
       assert.strictEqual(
           context.getMissingLocalCompanionIndexInfo('local://cohort.bcf'),
           null);
     });

  it('labels BEDPE tracks whose records were cut down to the per-query cap',
     async () => {
       const {context} = createBrowserEnv();
       await new Promise((r) => setTimeout(r, 20));
       const fmt = context.window.formatBedpeCapLabel;
       const recs = new Array(1200).fill({});
       assert.strictEqual(fmt({data: {records: recs, truncated: false}}), '');
       assert.strictEqual(
           fmt({
             data: {
               records: recs,
               truncated: true,
               matched_total: 51584,
               rank_basis: 'span',
             },
           }),
           'top 1,200 of 51,584 by span');
       assert.strictEqual(
           fmt({
             data: {
               records: recs,
               truncated: true,
               matched_total: 4000,
               rank_basis: 'score',
             },
           }),
           'top 1,200 of 4,000 by score');
       // Tabix queries stop reading at the cap, so the total is unknown.
       assert.strictEqual(
           fmt({
             data: {
               records: recs,
               truncated: true,
               matched_total: 0,
               rank_basis: 'file_order',
             },
           }),
           'first 1,200 loaded (capped)');
     });

  it('renders BEDPE cis arcs and trans breakends, supports hit-testing/Inspector, and exports vector SVG',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       assert.strictEqual(
           context.inferTrackTypeFromUri('https://example.org/loops.bedpe.gz'),
           'bedpe');
       assert.strictEqual(
           context.getTrackBadgeLabel(
               'bedpe', 'https://example.org/loops.bedpe.gz'),
           'BEDPE');
       assert.strictEqual(
           context.getTrackGutterTypeLabel(
               'bedpe', 'https://example.org/loops.bedpe'),
           'BEDPE');

       state.contig = 'chr20';
       state.start = 100000;
       state.end = 150000;
       state.viewStart0 = 99999;
       state.viewEnd0 = 150000;
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'GM12878 Loops',
           type: 'bedpe',
           path: 'https://example.org/gm12878.bedpe.gz',
           bedpe_arc_direction: 'up',
           bedpe_color_mode: 'score',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();
       assert.strictEqual(state.bedpeEntries.length, 1);

       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 100000,
         end: 150000,
         start_0based: 99999,
         end_0based: 150000,
         ref_seq: '',
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/gm12878.bedpe.gz',
             resolved_path: 'https://example.org/gm12878.bedpe.gz',
             file_name: 'gm12878.bedpe.gz',
             sample_name: 'GM12878 Loops',
             data: {
               total_in_file: 2,
               in_memory: true,
               min_score: 10,
               max_score: 100,
               records: [
                 {
                   record_id: 1,
                   chrom1: 'chr20',
                   start1: 105000,
                   end1: 106000,
                   chrom2: 'chr20',
                   start2: 140000,
                   end2: 141000,
                   name: 'JAG1|enhancer_1',
                   score: 85.5,
                   strand1: '+',
                   strand2: '-',
                 },
                 {
                   record_id: 2,
                   chrom1: 'chr20',
                   start1: 120000,
                   end1: 120500,
                   chrom2: 'chr17',
                   start2: 7675000,
                   end2: 7675200,
                   name: 'Sniffles.BND.4',
                   score: 42,
                   strand1: '+',
                   strand2: '+',
                   sv_type: 'BND',
                 },
               ],
             },
           },
         ],
       };
       context.prepareTracksData(null, state.data);
       context.renderOverviewCanvas();
       context.renderPileupCanvas();

       const layout = context.computePileupLayout(state.data);
       const bedpeSec = layout.sections.find((s) => s.type === 'bedpe');
       assert.ok(bedpeSec, 'Expected bedpe layout section');
       assert.strictEqual(bedpeSec.height, 88);

       const plotW =
           Math.max(100, 1280 - state.leftMargin - state.rightMargin);
       const proj = context.buildCoordProjector(state.leftMargin, plotW);
       const hitX = proj.xAfter(105500);
       const hitY = bedpeSec.startY + bedpeSec.height - 10;
       const hit = context.hitTestPileupAt(
           state.data, hitX, hitY, state.leftMargin, proj);
       assert.ok(hit.bedpe && hit.bedpe.record, 'Expected BEDPE hit at anchor');
       assert.strictEqual(hit.bedpe.record.name, 'JAG1|enhancer_1');

       state.selectedItem = {type: 'bedpe', data: hit.bedpe};
       context.renderSelectionCard(state.data);
       assert.ok(
           els.selectionDetails.innerHTML.includes('JAG1|enhancer_1'),
           'Expected BEDPE pair name in Inspector');
       assert.ok(
           els.selectionDetails.querySelector('#btn-jump-bedpe-a2'),
           'Expected Jump to Anchor 2 button in Inspector');

       const svgStr = context.buildCompositeSnapshotSvg('BEDPE Loops');
       assert.ok(svgStr.includes(' Q '), 'Expected quadratic Bézier arc in SVG');
       assert.ok(
           svgStr.includes('chr17:7,675,001'),
           'Expected inter-chromosomal breakend label in SVG');
     });

  it('supports segmented copy-number (.seg / .seg.gz) Cohort Heatmap and Step Plot tracks, sorting, hit-testing, Inspector ploidy, and SVG export',
     () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;

       assert.strictEqual(
           context.inferTrackTypeFromUri('gs://bucket/GBM-TP.seg.gz'), 'seg');
       assert.strictEqual(
           context.inferTrackTypeFromUri('local://tumor_cnv.cbs'), 'seg');
       assert.strictEqual(
           context.getTrackBadgeLabel(
               'seg', 'https://example.org/GBM-TP.seg.gz'),
           'SEG');

       state.contig = 'chr7';
       state.start = 55050000;
       state.end = 55300000;
       state.viewStart0 = 55049999;
       state.viewEnd0 = 55300000;
       state.trackList = [
         {
           id: 'seg_1',
           type: 'seg',
           name: 'TCGA GBM CNV',
           path: 'https://example.org/GBM-TP.seg.gz',
           visible: true,
           segDisplayMode: 'auto',
           segSortBy: 'gain_first',
           segScaleMax: 1.5,
         },
         {id: 'blank_1', type: 'bam', name: '', path: '', visible: true},
       ];
       context.syncDerivedTrackEntriesFromList();
       assert.strictEqual(state.segEntries.length, 1);

       state.data = {
         contig: 'chr7',
         contig_length: 159345973,
         start: 55050000,
         end: 55300000,
         start_0based: 55049999,
         end_0based: 55300000,
         ref_seq: '',
         contigs: [{name: 'chr7', length: 159345973}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/GBM-TP.seg.gz',
             resolved_path: 'https://example.org/GBM-TP.seg.gz',
             file_name: 'GBM-TP.seg.gz',
             sample_name: 'TCGA GBM CNV',
             data: {
               in_memory: true,
               total_samples: 3,
               total_segments: 3,
               min_value: -1.2,
               max_value: 2.0,
               samples: ['TCGA-03-NEUT', 'TCGA-02-LOSS', 'TCGA-01-GAIN'],
               records: [
                 {
                   record_id: 1,
                   sample: 'TCGA-03-NEUT',
                   chrom: 'chr7',
                   start: 55050000,
                   end: 55290000,
                   num_mark: 80,
                   seg_mean: 0.05,
                 },
                 {
                   record_id: 2,
                   sample: 'TCGA-02-LOSS',
                   chrom: 'chr7',
                   start: 55060000,
                   end: 55280000,
                   num_mark: 110,
                   seg_mean: -1.0,
                 },
                 {
                   record_id: 3,
                   sample: 'TCGA-01-GAIN',
                   chrom: 'chr7',
                   start: 55086724,
                   end: 55275031,
                   num_mark: 142,
                   seg_mean: 1.0,
                 },
               ],
             },
           },
         ],
       };
       context.prepareTracksData(null, state.data);
       context.renderOverviewCanvas();
       context.renderPileupCanvas();

       // 1. Multi-sample auto mode resolves to Cohort Heatmap sorted by gain_first
       let layout = context.computePileupLayout(state.data);
       let segSec = layout.sections.find((s) => s.type === 'seg');
       assert.ok(segSec, 'Expected seg layout section');
       assert.strictEqual(segSec.effSegMode, 'heatmap');
       assert.strictEqual(segSec.orderedSamples[0], 'TCGA-01-GAIN');

       // 2. Sorting by loss_first places TCGA-02-LOSS in row 0
       state.trackList[0].segSortBy = 'loss_first';
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       segSec = layout.sections.find((s) => s.type === 'seg');
       assert.strictEqual(segSec.orderedSamples[0], 'TCGA-02-LOSS');

       const plotW =
           Math.max(100, 1280 - state.leftMargin - state.rightMargin);
       const proj = context.buildCoordProjector(state.leftMargin, plotW);
       const hitX = proj.xAfter(55150000);
       const row0Y = segSec.rowsStartY + 3;
       const hitHeatmap = context.hitTestPileupAt(
           state.data, hitX, row0Y, state.leftMargin, proj);
       assert.ok(
           hitHeatmap.seg && hitHeatmap.seg.record,
           'Expected .seg hit on Cohort Heatmap row 0');
       assert.strictEqual(hitHeatmap.seg.record.sample, 'TCGA-02-LOSS');

       // 3. Pinning TCGA-01-GAIN (seg_mean = +1.0 -> 2 * 2^1.0 = ~4.00 copies)
       const rowGainIdx = segSec.orderedSamples.indexOf('TCGA-01-GAIN');
       const hitGain = context.hitTestPileupAt(
           state.data, hitX, segSec.rowsStartY + rowGainIdx * segSec.rowPitch + 3,
           state.leftMargin, proj);
       assert.ok(hitGain.seg && hitGain.seg.record);
       assert.strictEqual(hitGain.seg.record.sample, 'TCGA-01-GAIN');
       state.selectedItem = {type: 'seg', data: hitGain.seg};
       context.renderSelectionCard(state.data);
       assert.ok(
           els.selectionDetails.innerHTML.includes('~4.00 copies'),
           'Expected diploid-scaled inferred ploidy (~4.00 copies) in Inspector');
       assert.ok(
           els.selectionDetails.querySelector('#btn-zoom-selected-seg'),
           'Expected Zoom to Segment button in Inspector');

       // 4. Step Plot mode renders quantitative log2 bars and exports cleanly to SVG
       state.trackList[0].segDisplayMode = 'step';
       context.invalidatePileupCache();
       context.renderPileupCanvas();
       layout = context.computePileupLayout(state.data);
       segSec = layout.sections.find((s) => s.type === 'seg');
       assert.strictEqual(segSec.effSegMode, 'step');
       const hitStep = context.hitTestPileupAt(
           state.data, hitX, segSec.startY + 34, state.leftMargin, proj);
       assert.ok(hitStep.seg && hitStep.seg.record, 'Expected .seg hit in step mode');

       const svgStr = context.buildCompositeSnapshotSvg('EGFR Amplification');
       assert.ok(
           svgStr.includes('TCGA GBM CNV'),
           'Expected SEG track title in exported SVG');
     });

  it('clears all tracks via #btn-clear-tracks while keeping Reference FASTA and disabling button when empty',
     () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;

       state.fastaUri = 'gs://bucket/GRCh38.fa';
       els.fastaUriInput.value = 'gs://bucket/GRCh38.fa';
       state.contig = 'chr20';
       state.start = 100000;
       state.end = 100200;
       state.spotlightReadName = 'read_to_clear';
       state.selectedItem = {type: 'read', data: {read_name: 'read_to_clear'}};
       state.trackList = [
         {
           id: 'bam_1',
           type: 'bam',
           name: 'HG002',
           path: 'gs://bucket/hg002.bam',
           visible: true,
         },
         {
           id: 'cov_1',
           type: 'coverage',
           name: 'HG002 Coverage',
           path: 'gs://bucket/hg002.bam',
           parentId: 'bam_1',
           visible: true,
         },
         {
           id: 'bed_1',
           type: 'bed',
           name: 'MANE',
           path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
           visible: true,
         },
         {id: 'blank_1', type: 'bam', name: '', path: '', visible: true},
       ];
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 100000,
         end: 100200,
         start_0based: 99999,
         end_0based: 100200,
         ref_seq: 'ACGT'.repeat(50),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/hg002.bam',
             data: {reads: [{read_name: 'read_to_clear', pos: 100010, end_pos: 100100}]},
           },
         ],
         bed_tracks: [{track_index: 0, uri: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb', data: {intervals: []}}],
       };
       context.syncDerivedTrackEntriesFromList();
       context.renderUnifiedTrackRows();

       assert.ok(els.btnClearTracks, 'Expected #btn-clear-tracks button in Tracks panel');
       assert.strictEqual(els.btnClearTracks.disabled, false);

       els.btnClearTracks.click();

       assert.strictEqual(state.fastaUri, 'gs://bucket/GRCh38.fa');
       assert.strictEqual(els.fastaUriInput.value, 'gs://bucket/GRCh38.fa');
       assert.strictEqual(state.trackList.length, 1, 'Expected only trailing blank row to remain');
       assert.strictEqual(state.trackList[0].path, '');
       assert.strictEqual(state.bamEntries.length, 0);
       assert.strictEqual(state.bedEntries.length, 0);
       assert.strictEqual(state.selectedItem, null);
       assert.strictEqual(state.spotlightReadName, '');
       assert.strictEqual(state.data.bam_tracks.length, 0);
       assert.strictEqual(state.data.bed_tracks.length, 0);
       assert.strictEqual(els.btnClearTracks.disabled, true);

       // Adding a track from Track Library re-enables #btn-clear-tracks
       context.toggleLibraryTrack('hg38_mane_select', {skipFetch: true});
       assert.strictEqual(els.btnClearTracks.disabled, false);
     });

  it('renames Region to Search and supports live motif: prefix and dropdown IUPAC motif matching (+ / - strands, stepping, gene priority, and SVG export)',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 15));

       // 1. Unified Search label & placeholder
       assert.ok(
           indexHtmlSource.includes(
               '<label class="control-label" for="locus-input">Search</label>'),
           'Expected unified Search label on #locus-input');
       assert.ok(indexHtmlSource.includes('motif:NGG'));

       // 2. Setup a 120 bp window with known + (`TGG` at offset 10),
       //    - (`CCA` -> RC `TGG` at offset 40), palindromic `GAATTC` at offset 70,
       //    and `NNN` gap at offset 95 (must NOT false-match `NGG`!).
       state.trackList = [];
       context.syncDerivedTrackEntriesFromList();
       state.fastaUri = 'gs://bucket/GRCh38.fa';
       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1120;
       state.viewStart0 = 1000;
       state.viewEnd0 = 1120;
       const bases = new Array(120).fill('A');
       // offset 10..13: TGG (+ strand match for NGG)
       bases[10] = 'T';
       bases[11] = 'G';
       bases[12] = 'G';
       // offset 40..43: CCA (- strand match for NGG, since RC(NGG) = CCN)
       bases[40] = 'C';
       bases[41] = 'C';
       bases[42] = 'A';
       // offset 70..76: GAATTC (EcoRI +/- palindrome)
       'GAATTC'.split('').forEach((ch, idx) => {
         bases[70 + idx] = ch;
       });
       // offset 95..100: NNNNN (masked gap — must never match NGG or NNN)
       for (let k = 95; k < 100; k++) bases[k] = 'N';

       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 1001,
         end: 1120,
         start_0based: 1000,
         end_0based: 1120,
         ref_seq: bases.join(''),
         contigs: [
           {name: 'chr20', length: 64444167},
           {name: 'chrY', length: 57227415},
         ],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };

       // 3. `chrY` (all-IUPAC chromosome name) is still treated as a coordinate,
       //    whereas `motif:CHRY` is treated as an explicit IUPAC motif!
       await context.queryBedFeatureAutocomplete('chrY');
       assert.strictEqual(state.previewMotif, '');
       assert.strictEqual(state.activeMotif, '');
       assert.strictEqual(els.locusAutocomplete.classList.contains('hidden'), true);

       // 4. Explicit `motif:` prefix highlights live once >= 3 chars are typed,
       //    and clears live if backspaced below 3 chars.
       await context.queryBedFeatureAutocomplete('motif:NG');
       assert.strictEqual(state.activeMotif, '');
       assert.strictEqual(els.motifSpotlightBanner.classList.contains('hidden'), true);
       assert.strictEqual(els.locusAutocomplete.classList.contains('hidden'), false);
       assert.ok(els.locusAutocomplete.innerHTML.includes('Type 3 or more IUPAC bases'));

       await context.queryBedFeatureAutocomplete('motif:NGG');
       assert.strictEqual(state.activeMotif, 'NGG');
       assert.strictEqual(els.motifSpotlightBanner.classList.contains('hidden'), false);
       assert.ok(els.motifSpotlightBanner.innerHTML.includes('RC: CCN'));
       assert.ok(els.motifSpotlightBanner.innerHTML.includes('2 hits in window (1 +'));

       const scanNgg = context.scanReferenceMotifHits('NGG', state.data);
       assert.strictEqual(scanNgg.hits.length, 2, 'NNN gap must not match NGG');
       assert.strictEqual(scanNgg.hits[0].start0, 1010);
       assert.strictEqual(scanNgg.hits[0].strand, '+');
       assert.strictEqual(scanNgg.hits[1].start0, 1040);
       assert.strictEqual(scanNgg.hits[1].strand, '-');

       // Backspacing to 2 chars clears live motif highlight
       await context.queryBedFeatureAutocomplete('motif:NG');
       assert.strictEqual(state.activeMotif, '');
       assert.strictEqual(els.motifSpotlightBanner.classList.contains('hidden'), true);

       // 5. Bare IUPAC palindrome (`GAATTC`) live-previews and defaults index 0
       //    to `Match IUPAC motif` when 0 genes match
       const palMatches = await context.queryBedFeatureAutocomplete('GAATTC');
       assert.strictEqual(state.previewMotif, 'GAATTC');
       assert.strictEqual(palMatches.length, 1);
       assert.strictEqual(palMatches[0].kind, 'motif');
       assert.ok(els.motifSpotlightBanner.innerHTML.includes('Palindrome (+/-)'));

       // 6. Gene symbol that is ALSO a valid IUPAC string (`MYC`) keeps the
       //    gene match at index 0 ahead of `Match IUPAC motif`
       state.trackList.splice(0, 0, {
         id: 'bed_mane',
         type: 'bed',
         name: 'MANE',
         path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
         visible: true,
       });
       context.syncDerivedTrackEntriesFromList();
       const origFetch = context.fetch;
       context.fetch = async (url) => {
         if (String(url).includes('/api/bed_search')) {
           return {
             ok: true,
             async json() {
               return {
                 total_indexed_features: 19200,
                 matches: [{
                   name: 'MYC',
                   chrom: 'chr8',
                   start: 127735434,
                   end: 127742951,
                   length_bp: 7518,
                   strand: '+',
                   interval_count: 1,
                   track_name: 'MANE',
                 }],
               };
             },
           };
         }
         return {ok: false, async json() { return {}; }};
       };
       try {
         els.locusInput.value = 'MYC';
         const mycMatches = await context.queryBedFeatureAutocomplete('MYC');
         assert.strictEqual(mycMatches.length, 2);
         assert.strictEqual(mycMatches[0].kind, 'bed');
         assert.strictEqual(mycMatches[0].name, 'MYC');
         assert.strictEqual(mycMatches[1].kind, 'motif');
         assert.strictEqual(mycMatches[1].motif, 'MYC');
       } finally {
         context.fetch = origFetch;
       }

       // 7. Committing `NGG`, stepping Next, stateless URL round-trip, and SVG export
       context.commitMotifSearch('NGG', {panIfOffscreen: false});
       assert.strictEqual(state.activeMotif, 'NGG');
       assert.strictEqual(state.previewMotif, '');
       context.stepMotifMatch(1);
       assert.strictEqual(state.activeMotifHitIdx >= 0, true);

       const shareState = context.buildStatelessShareState();
       assert.strictEqual(shareState.vw.mf, 'NGG');

       const svgStr = context.buildCompositeSnapshotSvg('NGG PAM Highlights');
       assert.ok(svgStr.includes('#fbbf24') || svgStr.includes('#d97706'));
       assert.ok(svgStr.includes('#22d3ee') || svgStr.includes('#0284c7'));

       context.clearMotifSearch();
       assert.strictEqual(state.activeMotif, '');
       assert.strictEqual(els.motifSpotlightBanner.classList.contains('hidden'), true);
     });

  it('replaces Apply Tracks with Close Tracks, removes row config summary pills while keeping reference badges aligned, and auto-loads edited URLs with load checkmarks',
     async () => {
       const htmlIds = extractHtmlIds(indexHtmlSource);
       assert.strictEqual(
           htmlIds.has('btn-apply-paths'), false,
           '#btn-apply-paths must be removed from static/index.html');
       assert.strictEqual(
           htmlIds.has('btn-close-tracks-drawer'), true,
           '#btn-close-tracks-drawer must exist in static/index.html');
       assert.strictEqual(
           htmlIds.has('fasta-load-status'), true,
           '#fasta-load-status must exist in static/index.html');

       const env = createBrowserEnv();
       const {context, exports, document} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 30));

       // 1. Verify row alignment & removal of `.track-summary-pill` while keeping `.track-ref-badge`
       state.fastaUri = 'gs://bucket/GRCh38.fa';
       state.trackList = [
         {
           id: 'bam_1',
           type: 'bam',
           name: 'HG002 HiFi',
           path: 'gs://bucket/HG002.GRCh38.bam',
           hidden: false,
         },
         {
           id: 'cov_1',
           type: 'coverage',
           name: 'HG002 HiFi Coverage',
           path: 'gs://bucket/HG002.GRCh38.bam',
           parentId: 'bam_1',
           parentName: 'HG002 HiFi',
           hidden: false,
         },
         {
           id: 'bed_1',
           type: 'bed',
           name: 'GENCODE v47',
           path: 'gs://bucket/gencode.GRCh38.bed.gz',
           hidden: false,
         },
       ];
       context.syncDerivedTrackEntriesFromList();
       state.data = {
         _loadedFastaUri: 'gs://bucket/GRCh38.fa',
         contig: 'chr20',
         contig_length: 64444167,
         start: 10001,
         end: 10500,
         start_0based: 10000,
         end_0based: 10500,
         ref_seq: 'A'.repeat(500),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [{
           track_index: 0,
           uri: 'gs://bucket/HG002.GRCh38.bam',
           resolved_path: 'gs://bucket/HG002.GRCh38.bam',
           data: {reads: [], coverage: []},
         }],
         vcf_tracks: [],
         bed_tracks: [{
           track_index: 0,
           uri: 'gs://bucket/gencode.GRCh38.bed.gz',
           resolved_path: 'gs://bucket/gencode.GRCh38.bed.gz',
           intervals: [],
         }],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       context.syncTracksDrawerInputs();

       const rows = els.unifiedTracksRows.querySelectorAll('.track-row-item');
       assert.strictEqual(rows.length, 4, 'Should render BAM, Coverage, BED, and trailing blank row');
       for (const r of rows) {
         assert.strictEqual(
             r.querySelector('.track-summary-pill'), null,
             'Track rows must not render .track-summary-pill configuration summaries');
         assert.ok(
             r.querySelector('.track-load-status'),
             'Every track row must include .track-load-status slot for vertical grid alignment');
       }
       const bamRefBadge = rows[0].querySelector('.track-ref-badge');
       assert.ok(bamRefBadge && !bamRefBadge.classList.contains('hidden'));
       assert.strictEqual(bamRefBadge.textContent, 'GRCh38');

       const bamStatus = rows[0].querySelector('.track-load-status');
       const covStatus = rows[1].querySelector('.track-load-status');
       const bedStatus = rows[2].querySelector('.track-load-status');
       assert.strictEqual(bamStatus.classList.contains('is-loaded'), true);
       assert.strictEqual(covStatus.classList.contains('is-empty'), true);
       assert.strictEqual(bedStatus.classList.contains('is-loaded'), true);
       assert.strictEqual(els.fastaLoadStatus.classList.contains('is-loaded'), true);

       // 2. Typing a URL in the trailing blank row transitions `.track-load-status`
       //    to `.is-loading`, preserves focus during debounce, auto-loads via
       //    `/api/region`, and transitions to `.is-loaded` checkmark!
       let regionFetchCalls = 0;
       const origFetch = context.fetch;
       context.fetch = async (url) => {
         const urlStr = String(url);
         if (urlStr.includes('/api/region')) {
           regionFetchCalls += 1;
           const parsed = new URL(urlStr, 'http://localhost');
           const fastaParam = parsed.searchParams.get('fasta') || '';
           const vcfParam = parsed.searchParams.get('vcf') || '';
           const bamParam = parsed.searchParams.get('bam') || '';
           const fastaFailed = fastaParam.includes('missing.fa');
           return {
             ok: true,
             async json() {
               return {
                 contig: 'chr20',
                 contig_length: 64444167,
                 start: 10001,
                 end: 10500,
                 start_0based: 10000,
                 end_0based: 10500,
                 ref_seq: fastaFailed ? '' : 'A'.repeat(500),
                 contigs: [{name: 'chr20', length: 64444167}],
                 bam_tracks: bamParam ? [{
                   track_index: 0,
                   uri: bamParam,
                   resolved_path: bamParam,
                   data: {reads: [], coverage: []},
                 }] : [],
                 vcf_tracks: vcfParam ? [{
                   track_index: 0,
                   uri: vcfParam,
                   resolved_path: vcfParam,
                   variants: [],
                 }] : [],
                 bed_tracks: parsed.searchParams.get('bed') ? [{
                   track_index: 0,
                   uri: parsed.searchParams.get('bed'),
                   resolved_path: parsed.searchParams.get('bed'),
                   intervals: [],
                 }] : [],
                 bigwig_tracks: [],
                 bedpe_tracks: [],
                 seg_tracks: [],
                 pangenome_tracks: [],
                 warnings: fastaFailed ?
                     [`FASTA warning: Failed to load FASTA ${fastaParam}: 404`] :
                     [],
               };
             },
           };
         }
         return {ok: false, async json() { return {}; }};
       };

       try {
         // Simulate progressive typing across blank -> unknown -> .vcf -> .vcf. -> .vcf.gz
         // (where each type transition rebuilds `#unified-tracks-rows` and detaches/blurs
         // the previous `<input>` node). None of these intermediate keystrokes may
         // prematurely flush, show `.is-error`, or fire `/api/region`.
         const targetRowId = rows[3].dataset.trackId;
         const blankInput = rows[3].querySelector('.track-path-input');
         blankInput.focus();

         for (const partial of [
                  'g',
                  'gs://bucket/calls.GRCh38.vcf',
                  'gs://bucket/calls.GRCh38.vcf.',
                  'gs://bucket/calls.GRCh38.vcf.gz',
              ]) {
           const curRow = els.unifiedTracksRows.querySelector(
               `[data-track-id="${targetRowId}"]`);
           const curInput = curRow.querySelector('.track-path-input');
           curInput.value = partial;
           curInput.dispatchEvent({type: 'input', target: curInput});
           const rebuiltRow = els.unifiedTracksRows.querySelector(
               `[data-track-id="${targetRowId}"]`);
           const rebuiltInput = rebuiltRow.querySelector('.track-path-input');
           const rebuiltStatus = rebuiltRow.querySelector('.track-load-status');
           assert.strictEqual(
               rebuiltStatus.classList.contains('is-loading'), true,
               `Progressive typing (${partial}) must stay in .is-loading without premature blur flush`);
           assert.strictEqual(
               document.activeElement, rebuiltInput,
               `Progressive typing (${partial}) must keep focus on .track-path-input`);
           assert.strictEqual(
               regionFetchCalls, 0,
               `Progressive typing (${partial}) must not fire /api/region before user pauses`);
         }

         const vcfRow = els.unifiedTracksRows.querySelector(
             `[data-track-id="${targetRowId}"]`);
         const vcfInput = vcfRow.querySelector('.track-path-input');
         const vcfStatus = vcfRow.querySelector('.track-load-status');

         // Wait for 550ms auto-load debounce + async fetch resolution
         await new Promise((r) => setTimeout(r, 650));
         assert.ok(regionFetchCalls >= 1, 'Finished URL edit must auto-load without clicking Apply');
         assert.strictEqual(
             document.activeElement, vcfInput,
             'Auto-load must preserve focus on the active .track-path-input');
         assert.strictEqual(
             vcfStatus.classList.contains('is-loaded'), true,
             'Auto-loaded VCF track must display .is-loaded checkmark');

         // 3. Unrecognized extension transitions to `.is-error` after edit settle
         //    AND preserves the unrecognized-extension `#warning-banner` even when
         //    `state.data` is already loaded!
         const nextBlankRow =
             els.unifiedTracksRows.querySelector('.track-row-item.is-blank-row');
         const badTrackId = nextBlankRow.dataset.trackId;
         const badInput0 = nextBlankRow.querySelector('.track-path-input');
         badInput0.focus();
         badInput0.value = 'gs://bucket/not_a_genomic_file.xyz';
         badInput0.dispatchEvent({type: 'input', target: badInput0});
         const badRowEditing = els.unifiedTracksRows.querySelector(
             `[data-track-id="${badTrackId}"]`);
         badRowEditing.querySelector('.track-path-input').blur();
         await new Promise((r) => setTimeout(r, 40));
         const badRow = els.unifiedTracksRows.querySelector(
             `[data-track-id="${badTrackId}"]`);
         const badStatus = badRow.querySelector('.track-load-status');
         assert.strictEqual(
             badStatus.classList.contains('is-error'), true,
             'Unrecognized track URL must display .is-error status after blur');
         assert.strictEqual(
             els.warningBanner.classList.contains('hidden'), false,
             '#warning-banner must stay visible (not wiped by updateMetadataUI) on unrecognized track extension');
         const bannerTextEl =
             els.warningBanner.querySelector('.warning-banner-text');
         const bannerText = bannerTextEl ? bannerTextEl.textContent : '';
         assert.ok(
             bannerText.includes('Unrecognized file extension'),
             `Expected unrecognized extension warning in banner, got: ${bannerText}`);

         // 4. Non-existent Reference FASTA (`FASTA warning: ...`) displays `.is-error`
         //    on `#fasta-load-status` even when BAM tracks still populate `state.data.contigs`!
         els.fastaUriInput.focus();
         els.fastaUriInput.value = 'gs://bucket/missing.fa';
         els.fastaUriInput.dispatchEvent({type: 'input', target: els.fastaUriInput});
         assert.strictEqual(
             els.fastaLoadStatus.classList.contains('is-loading'), true);
         els.fastaUriInput.blur();
         await new Promise((r) => setTimeout(r, 60));
         assert.strictEqual(
             els.fastaLoadStatus.classList.contains('is-error'), true,
             '#fasta-load-status must show .is-error when backend returns a FASTA warning even if BAM contigs exist');

         // 5. Clicking `#btn-close-tracks-drawer` closes the Tracks panel
         context.setTracksDrawerOpen(true);
         assert.strictEqual(state.tracksDrawerOpen, true);
         els.btnCloseTracksDrawer.click();
         assert.strictEqual(
             state.tracksDrawerOpen, false,
             '#btn-close-tracks-drawer must close the Tracks drawer');
       } finally {
         context.fetch = origFetch;
       }
     });

  it('renders VCF deletions as BAM-style bridges, insertions as [+ | bases] boxes, and groups multiallelic records with a contiguous left [ bracket',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 30));

       // 1. Verify anchor-base trimming (suffix-first, prefix-second) for
       //    deletion, insertion, right-padded homopolymer indels, and `*` skipping
       const delVar = {
         chrom: 'chr20',
         pos: 10000,
         end_pos: 10004,
         vcf_pos: 10001,
         id: '.',
         ref_allele: 'ATCG',
         alt_allele: 'A',
         qual: '60',
         filter: 'PASS',
         variant_type: 'Deletion',
         genotype: '0/1',
         ad: '20,18',
         vaf: 18 / 38,
       };
       const delDec = context.decomposeVcfVariantAlleles(delVar);
       assert.strictEqual(delDec.length, 1);
       assert.strictEqual(delDec[0].kind, 'deletion');
       assert.strictEqual(
           delDec[0].delStart0, 10001,
           'VCF deletion must trim the unchanged left anchor base (10000) to match BAM CIGAR [10001, 10004)');
       assert.strictEqual(delDec[0].delEnd0, 10004);
       assert.strictEqual(delDec[0].delBases, 'TCG');
       assert.strictEqual(delDec[0].delLen, 3);

       const insVar = {
         chrom: 'chr20',
         pos: 10009,
         end_pos: 10010,
         vcf_pos: 10010,
         id: '.',
         ref_allele: 'G',
         alt_allele: 'GTTAA',
         qual: '60',
         filter: 'PASS',
         variant_type: 'Insertion',
         genotype: '0/1',
       };
       const insDec = context.decomposeVcfVariantAlleles(insVar);
       assert.strictEqual(insDec.length, 1);
       assert.strictEqual(insDec[0].kind, 'insertion');
       assert.strictEqual(
           insDec[0].insPos0, 10010,
           'VCF insertion must anchor at the inter-base junction after the anchor base (10010)');
       assert.strictEqual(insDec[0].insBases, 'TTAA');
       assert.strictEqual(insDec[0].insLen, 4);

       // Right-padded homopolymer deletion (`ATTTT -> ATTT` at 10020) must stay
       // left-aligned at `delStart0 = 10021` (matching BAM left-aligned CIGAR)!
       const hpDelVar = {
         chrom: 'chr20',
         pos: 10020,
         end_pos: 10025,
         vcf_pos: 10021,
         id: '.',
         ref_allele: 'ATTTT',
         alt_allele: 'ATTT',
         qual: '50',
         filter: 'PASS',
         variant_type: 'Deletion',
       };
       const hpDelDec = context.decomposeVcfVariantAlleles(hpDelVar);
       assert.strictEqual(hpDelDec[0].kind, 'deletion');
       assert.strictEqual(hpDelDec[0].delStart0, 10021);
       assert.strictEqual(hpDelDec[0].delEnd0, 10022);

       // 2. Multi-allelic site (`REF=AT, ALT=A,ATG,*,TT` with `GT=1/2`):
       //    - Skips `*` spanning-deletion placeholder
       //    - Packs all 3 non-`*` alleles onto a CONTIGUOUS vertical block of rows
       //      with a shared `_multiGroup` and left `[` bracket
       //    - `Called GT Only` (`vcfMultiallelicMode: 'called_gt'`) restricts to
       //      the 2 sample-called alleles (`1/2`: Deletion + Insertion)
       const upstreamOverlap = {
         chrom: 'chr20',
         pos: 10028,
         end_pos: 10035,
         vcf_pos: 10029,
         id: '.',
         ref_allele: 'GCATGCG',
         alt_allele: 'G',
         qual: '50',
         filter: 'PASS',
         variant_type: 'Deletion',
       };
       const multiVar = {
         chrom: 'chr20',
         pos: 10029,
         end_pos: 10031,
         vcf_pos: 10030,
         id: 'rsMulti1',
         ref_allele: 'AT',
         alt_allele: 'A,ATG,*,TT',
         qual: '99',
         filter: 'PASS',
         variant_type: 'Deletion',
         genotype: '1/2',
         ad: '0,16,15,0,0',
       };

       state.fastaUri = 'gs://bucket/GRCh38.fa';
       state.contig = 'chr20';
       state.start = 10001;
       state.end = 10060;
       state.viewStart0 = 10000;
       state.viewEnd0 = 10060;
       const vcfTrackItem = {
         id: 'vcf_main',
         type: 'vcf',
         name: 'Calls',
         path: 'gs://bucket/calls.vcf.gz',
         hidden: false,
         vcfColorMode: 'variant_type',
         vcfMultiallelicMode: 'all',
         vcfFilterAction: 'hide',
       };
       state.trackList = [vcfTrackItem];
       context.syncDerivedTrackEntriesFromList();
       state.data = {
         _loadedFastaUri: 'gs://bucket/GRCh38.fa',
         contig: 'chr20',
         contig_length: 64444167,
         start: 10001,
         end: 10060,
         start_0based: 10000,
         end_0based: 10060,
         ref_seq: 'ATCGAAAAAA' + 'G'.repeat(50),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [{
           track_index: 0,
           uri: 'gs://bucket/calls.vcf.gz',
           resolved_path: 'gs://bucket/calls.vcf.gz',
           file_name: 'calls.vcf.gz',
           sample_name: 'HG002',
           variants: [delVar, insVar, upstreamOverlap, multiVar],
         }],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       context.invalidatePileupCache();

       const packedAll = context.packVcfVariantsIntoRows(
           state.data.vcf_tracks[0].variants, 10000, 10060, vcfTrackItem);
       const multiPacked =
           packedAll.visVariants.filter((x) => x.id === 'rsMulti1');
       assert.strictEqual(
           multiPacked.length, 3,
           'Multi-allelic record must skip * and emit 3 allele items in All ALTs mode');
       assert.strictEqual(multiPacked[0]._alleleInfo.kind, 'deletion');
       assert.strictEqual(multiPacked[1]._alleleInfo.kind, 'insertion');
       assert.strictEqual(multiPacked[1]._alleleInfo.insBases, 'G');
       assert.strictEqual(multiPacked[2]._alleleInfo.kind, 'snv');
       assert.strictEqual(
           multiPacked[1]._row, multiPacked[0]._row + 1,
           'Multi-allelic alleles 1 and 2 must occupy contiguous rows');
       assert.strictEqual(
           multiPacked[2]._row, multiPacked[1]._row + 1,
           'Multi-allelic alleles 2 and 3 must occupy contiguous rows');
       assert.ok(
           multiPacked[0]._multiGroup &&
               multiPacked[0]._multiGroup === multiPacked[1]._multiGroup &&
               multiPacked[1]._multiGroup === multiPacked[2]._multiGroup,
           'All alleles of a multi-allelic call must share the same _multiGroup');
       assert.ok(
           multiPacked[0]._multiGroup.bracketX <
               multiPacked[0]._multiGroup.minGlyphLeftPx,
           'Left [ bracket must sit to the left of the multi-allelic glyph block');

       // Verify canvas + vector SVG rendering of deletion bridge (`3`),
       // `[ + | TTAA ]` insertion box, and multi-allelic `[` bracket
       context.renderAllCanvases();
       const svgOut = context.buildCompositeSnapshotSvg('VCF Glyphs');
       assert.ok(
           svgOut.includes('>TTAA</text>'),
           'Vector SVG export must render inserted bases TTAA inside the [+ | TTAA] box');
       assert.ok(
           svgOut.includes('>3</text>'),
           'Vector SVG export must render inline deletion length 3 on the BAM-style bridge');

       // Hit-test across the `[ + | TTAA ]` insertion box (extending right of junction)
       const layout = context.computePileupLayout(state.data);
       const vcfSec = layout.sections.find((s) => s.type === 'vcf');
       const packedIns =
           vcfSec.packedVariants.find((x) => x.pos === 10009);
       const proj = context.buildCoordProjector(
           state.leftMargin,
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin);
       const insRowCenterY =
           vcfSec.startY + vcfSec.vcfTopPad + (packedIns._row || 0) * vcfSec.vcfRowPitch + 7;
       const hitOnPlusBox = context.hitTestPileupAt(
           state.data, packedIns._glyphLayout.x1 + 22, insRowCenterY,
           state.leftMargin, proj);
       assert.ok(
           hitOnPlusBox && hitOnPlusBox.variant &&
               hitOnPlusBox.variant.pos === 10009,
           'Hovering over the right bases compartment of [+ | TTAA] must hit the insertion');

       // Expanding insertion at 10010 stretches the VCF insertion box across 4 base columns
       context.toggleExpandedInsertion(10010, 4);
       const expProj = context.buildCoordProjector(
           state.leftMargin,
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin);
       const expLay = context.computeVcfAlleleGlyphLayout(
           insVar, insDec[0], expProj, state.leftMargin,
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin,
           (s) => s.length * 6.2);
       assert.strictEqual(expLay.isExpandedIns, true);
       assert.strictEqual(expLay.expCols, 4);
       context.toggleExpandedInsertion(10010, 4);

       // Verify Inspector renders Multi-Allelic ALTs breakdown + Copy Inserted button
       state.selectedItem = {type: 'variant', data: multiPacked[1]};
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes('Multi-Allelic ALTs') &&
               els.selectionDetails.innerHTML.includes('ALT #2 of 3') &&
               els.selectionDetails.innerHTML.includes('Copy Inserted (1 bp)'),
           'Inspector must render Multi-Allelic ALTs breakdown and Copy Inserted button');

       // Verify `Called GT Only` (`vcfMultiallelicMode = 'called_gt'`) + URL/YAML round-trip
       vcfTrackItem.vcfMultiallelicMode = 'called_gt';
       context.invalidatePileupCache();
       const packedGtOnly = context.packVcfVariantsIntoRows(
           state.data.vcf_tracks[0].variants, 10000, 10060, vcfTrackItem);
       const multiGtPacked =
           packedGtOnly.visVariants.filter((x) => x.id === 'rsMulti1');
       assert.strictEqual(
           multiGtPacked.length, 2,
           'Called GT Only mode must keep only the 2 GT=1/2 alleles');
       assert.strictEqual(multiGtPacked[1]._row, multiGtPacked[0]._row + 1);
       const sharePayload = context.buildStatelessShareState();
       assert.strictEqual(sharePayload.tr[0].vmm, 'called_gt');

       // Verifier regression 1: buffered variants outside [viewStart0, viewEnd0]
       // (within the +-10bp scan window) must NOT clamp onto plot edges, and
       // right-edge insertions must flip to `[ bases | + ]` (`plusOnRight`)
       // with `x2 === junctionX` so `jx` never bisects bases text.
       vcfTrackItem.vcfMultiallelicMode = 'all';
       const edgeCheckVars = [
         {
           chrom: 'chr1',
           pos: 9995,
           end_pos: 9996,
           vcf_pos: 9996,
           id: 'offLeftIns',
           ref_allele: 'A',
           alt_allele: 'AGGG',
           variant_type: 'Insertion',
           filter: 'PASS',
         },
         {
           chrom: 'chr1',
           pos: 9996,
           end_pos: 9999,
           vcf_pos: 9997,
           id: 'offLeftDel',
           ref_allele: 'ACGT',
           alt_allele: 'A',
           variant_type: 'Deletion',
           filter: 'PASS',
         },
         {
           chrom: 'chr1',
           pos: 10063,
           end_pos: 10064,
           vcf_pos: 10064,
           id: 'offRightSnv',
           ref_allele: 'C',
           alt_allele: 'T',
           variant_type: 'SNV',
           filter: 'PASS',
         },
         {
           chrom: 'chr1',
           pos: 10058,
           end_pos: 10059,
           vcf_pos: 10059,
           id: 'nearRightIns',
           ref_allele: 'G',
           alt_allele: 'GTTAACCTT',
           variant_type: 'Insertion',
           filter: 'PASS',
         },
       ];
       const edgePacked =
           context.packVcfVariantsIntoRows(edgeCheckVars, 10000, 10060, vcfTrackItem);
       assert.deepStrictEqual(
           Array.from(edgePacked.visVariants, (x) => x.id), ['nearRightIns'],
           'Buffered off-screen variants must be excluded rather than clamped onto plot edges');
       assert.strictEqual(edgePacked.inWindowCount, 1);
       const rightInsLay = edgePacked.visVariants[0]._glyphLayout;
       const plotRight =
           els.pileupCanvas.clientWidth - state.rightMargin;
       assert.strictEqual(
           rightInsLay.plusOnRight, true,
           'Right-edge insertion must flip [+] cap onto the right side at junctionX');
       assert.strictEqual(rightInsLay.x2, rightInsLay.junctionX);
       assert.ok(
           rightInsLay.x1 >= state.leftMargin && rightInsLay.x2 <= plotRight,
           'Flipped right-edge insertion box must remain strictly inside [left, left + plotW]');

       // Verifier regression 2: multiallelic INFO/AF and FORMAT/AF must not
       // short-circuit on scalar first-allele `v.vaf` when FORMAT/VAF is absent.
       const infoAfMulti = {
         chrom: 'chr1',
         pos: 10040,
         end_pos: 10041,
         vcf_pos: 10041,
         id: 'gnomadMultiAf',
         ref_allele: 'A',
         alt_allele: 'C,G',
         variant_type: 'SNV',
         filter: 'PASS',
         genotype: '.',
         ad: null,
         vaf: 0.04,
         info_fields: {AF: '0.04,0.38'},
         format_fields: {},
       };
       const fmtAfMulti = {
         chrom: 'chr1',
         pos: 10042,
         end_pos: 10043,
         vcf_pos: 10043,
         id: 'somaticFmtAf',
         ref_allele: 'C',
         alt_allele: 'T,CTT',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '1/2',
         ad: null,
         vaf: 0.06,
         info_fields: {},
         format_fields: {GT: '1/2', AF: '0.06,0.44'},
       };
       const infoAfDec = context.getDecomposedVcfAllelesRaw(infoAfMulti);
       assert.strictEqual(infoAfDec[0].alleleVaf, 0.04);
       assert.strictEqual(infoAfDec[1].alleleVaf, 0.38);
       const fmtAfDec = context.getDecomposedVcfAllelesRaw(fmtAfMulti);
       assert.strictEqual(fmtAfDec[0].alleleVaf, 0.06);
       assert.strictEqual(fmtAfDec[1].alleleVaf, 0.44);

       vcfTrackItem.vcfMinAf = 0.25;
       const afFilteredPack = context.packVcfVariantsIntoRows(
           [infoAfMulti, fmtAfMulti], 10000, 10060, vcfTrackItem);
       assert.strictEqual(
           afFilteredPack.visVariants.length, 2,
           'vcfMinAf=0.25 must keep ALT#2 (0.38 and 0.44) while hiding ALT#1 (0.04 and 0.06)');
       assert.strictEqual(afFilteredPack.visVariants[0]._altIndex, 2);
       assert.strictEqual(afFilteredPack.visVariants[1]._altIndex, 2);
       state.selectedItem = {type: 'variant', data: afFilteredPack.visVariants[0]};
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes('VAF:38.0%'),
           'Inspector Depth / AD / VAF must display ALT#2 alleleVaf (38.0%) rather than scalar ALT#1 v.vaf');
       vcfTrackItem.vcfMinAf = null;
     });

  it('refines multiallelic bracket spacing, scales insertion glyphs across zoom levels, hovers expanded insertions in gold, and dims/copies non-supporting reads on variant double-click',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 30));

       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;
       state.contig = 'chr1';
       state.start = 10001;
       state.end = 10015;
       state.viewStart0 = 10000;
       state.viewEnd0 = 10015;
       state.expandedInsertions = [];
       state.variantSupportFilter = null;

       const bamUri = 'https://example.org/reads_sup.bam';
       const vcfUri = 'https://example.org/vars_sup.vcf.gz';
       state.trackList = [
         {
           id: 'bam_sup_1',
           type: 'bam',
           path: bamUri,
           name: 'Tumor BAM',
           visible: true,
         },
         {
           id: 'vcf_sup_1',
           type: 'vcf',
           path: vcfUri,
           name: 'Calls VCF',
           visible: true,
           vcfMultiallelicMode: 'all',
         },
       ];

       const multiInsVar = {
         chrom: 'chr1',
         pos: 10005,
         end_pos: 10006,
         vcf_pos: 10006,
         id: 'multiIns',
         ref_allele: 'A',
         alt_allele: 'ATT,ATTT',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '1/2',
         qual: '60',
       };
       const eightBpInsVar = {
         chrom: 'chr1',
         pos: 10010,
         end_pos: 10011,
         vcf_pos: 10011,
         id: 'ins8bp',
         ref_allele: 'G',
         alt_allele: 'GTTAACCTT',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '0/1',
         qual: '55',
       };

       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start_0based: 9950,
         end_0based: 12500,
         ref_seq: 'ACGT'.repeat(700),
         contigs: [
           {name: 'chr1', length: 248956422},
           {name: 'chr2', length: 242193529},
         ],
         bam_tracks: [
           {
             track_index: 0,
             uri: bamUri,
             resolved_path: bamUri,
             file_name: 'reads_sup.bam',
             sample_name: 'HG002',
             data: {
               reads: [
                 {
                   read_name: 'read_supports_TT_1',
                   pos: 10000,
                   end_pos: 10014,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 10000, end: 10014}],
                   mismatches: [],
                   insertions: [{pos: 10006, length: 2, bases: 'TT', mean_qual: 35}],
                   deletions: [],
                   ref_skips: [],
                   row: 0,
                 },
                 {
                   read_name: 'read_supports_TT_2',
                   pos: 10001,
                   end_pos: 10014,
                   mapq: 60,
                   is_reverse: true,
                   spans: [{start: 10001, end: 10014}],
                   mismatches: [],
                   insertions: [{pos: 10007, length: 2, bases: 'TT', mean_qual: 33}],
                   deletions: [],
                   ref_skips: [],
                   row: 1,
                 },
                 {
                   read_name: 'read_supports_TTT_1',
                   pos: 10000,
                   end_pos: 10014,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 10000, end: 10014}],
                   mismatches: [],
                   insertions: [{pos: 10006, length: 3, bases: 'TTT', mean_qual: 36}],
                   deletions: [],
                   ref_skips: [],
                   row: 2,
                 },
                 {
                   read_name: 'read_ref_only',
                   pos: 10000,
                   end_pos: 10014,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 10000, end: 10014}],
                   mismatches: [],
                   insertions: [{pos: 10003, length: 1, bases: 'A', mean_qual: 30}],
                   deletions: [],
                   ref_skips: [],
                   row: 3,
                 },
                 {
                   read_name: 'read_non_overlapping',
                   pos: 10011,
                   end_pos: 10015,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 10011, end: 10015}],
                   mismatches: [],
                   insertions: [],
                   deletions: [],
                   ref_skips: [],
                   row: 4,
                 },
               ],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: 5,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 5,
             },
           },
         ],
         vcf_tracks: [
           {
             track_index: 0,
             uri: vcfUri,
             resolved_path: vcfUri,
             file_name: 'vars_sup.vcf.gz',
             sample_name: 'HG002',
             has_qual: true,
             filter_ids: ['PASS'],
             info_schema: [],
             format_schema: [],
             variants: [multiInsVar, eightBpInsVar],
             bins: [],
           },
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/graph.gbz.db',
             walks: [
               {
                 walk_id: 'hap_alt',
                 insertions: [{pos: 10004, length: 2, bases: 'TT'}],
               },
             ],
           },
         ],
         warnings: [],
       };

       // 1 & 2. Zoomed way in (15 bp across ~832px => ~55 px/bp):
       // - Unexpanded insertion `[ + | TT ]` minimum width equals 1 base (`pxPerBp`)
       // - Multiallelic `[` bracket leaves a clean gap before `minGlyphLeftPx` (`jx - 2.5`)
       const plotW =
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin;
       const zoomedInProj = context.buildCoordProjector(state.leftMargin, plotW);
       assert.ok(zoomedInProj.pxPerBp > 45);
       const packedZoomIn = context.packVcfVariantsIntoRows(
           state.data.vcf_tracks[0].variants, 10000, 10015,
           state.trackList[1], zoomedInProj);
       const multiRows =
           packedZoomIn.visVariants.filter((x) => x.id === 'multiIns');
       assert.strictEqual(multiRows.length, 2);
       const ttLay = multiRows[0]._glyphLayout;
       assert.ok(
           Math.abs((ttLay.x2 - ttLay.x1) - zoomedInProj.pxPerBp) < 0.05,
           'Zoomed-in unexpanded insertion marker must be at least 1 base (pxPerBp) wide');
       const mg = multiRows[0]._multiGroup;
       assert.ok(
           mg.minGlyphLeftPx <= ttLay.junctionX - 2.49,
           'minGlyphLeftPx must account for the insertion I-beam serif (jx - 2.5)');
       assert.ok(
           mg.minGlyphLeftPx - (mg.bracketX + 3.2) >= 3.0,
           'Multiallelic [ bracket arm must leave clean whitespace before the variant');

       // 3. Expanded insertion cursor hover: glides across expanded columns & turns gold
       context.toggleExpandedInsertion(10006, 3);
       const expProj = context.buildCoordProjector(state.leftMargin, plotW);
       const expCol1X = expProj.xBefore(10006) + 1.5 * expProj.pxPerBp;
       context.handleCanvasMouseMove(
           {clientX: expCol1X, clientY: 75}, false);
       assert.ok(
           state.hoverExpandedIns && state.hoverExpandedIns.pos === 10006,
           'Hovering over an expanded insertion on overview canvas must populate state.hoverExpandedIns');
       assert.strictEqual(
           state.hoverExpandedInsIdx, 1,
           'Hovering column 2 of expanded insertion must set hoverExpandedInsIdx = 1');
       assert.ok(
           els.inspCoord.textContent.includes('+2/3'),
           'Inspector coordinate readout must display expanded insertion base offset (+2/3)');
       const hoverRecCtx = {
         fillStyle: '',
         strokeStyle: '',
         lineWidth: 1,
         fills: [],
         strokes: [],
         save() {},
         restore() {},
         setLineDash() {},
         beginPath() {},
         moveTo() {},
         lineTo() {},
         closePath() {},
         fillRect() {
           this.fills.push(String(this.fillStyle));
         },
         fill() {
           this.fills.push(String(this.fillStyle));
         },
         stroke() {
           this.strokes.push(String(this.strokeStyle));
         },
       };
       context.drawProminentCursorAndCenterGuide(
           hoverRecCtx, {}, expProj,
           state.leftMargin, plotW, 28, 108, true);
       const allHoverColors =
           hoverRecCtx.fills.concat(hoverRecCtx.strokes).join(' ');
       assert.ok(
           allHoverColors.includes('250, 204, 21') ||
               allHoverColors.includes('234, 179, 8') ||
               allHoverColors.includes('#facc15') ||
               allHoverColors.includes('#ca8a04'),
           `Expanded insertion cursor column guide must render in VCF-matching gold, got: ${allHoverColors}`);
       context.toggleExpandedInsertion(10006, 3);

       // 4. Zoomed way out (2,000 bp window => ~0.41 px/bp < 2.5):
       // Truncates insertion to compact `[+]` box + `+8bp` trailing label
       state.viewStart0 = 10000;
       state.viewEnd0 = 12000;
       state.start = 10001;
       state.end = 12000;
       const zoomedOutProj = context.buildCoordProjector(state.leftMargin, plotW);
       assert.ok(zoomedOutProj.pxPerBp < 1.0);
       const ins8Dec = context.getDecomposedVcfAllelesRaw(eightBpInsVar);
       const ins8ZoomOutLay = context.computeVcfAlleleGlyphLayout(
           eightBpInsVar, ins8Dec[0], zoomedOutProj, state.leftMargin, plotW,
           (s) => s.length * 6.2);
       assert.strictEqual(ins8ZoomOutLay.isCompactPlusOnly, true);
       assert.strictEqual(ins8ZoomOutLay.boxBasesText, '');
       assert.ok(
           ins8ZoomOutLay.trailLabel.startsWith('+8bp'),
           `Expected zoomed-out insertion trailLabel to start with +8bp, got: ${ins8ZoomOutLay.trailLabel}`);

       // 5. Double-clicking a VCF variant dims non-supporting reads, displays
       // Inspector toggle + Copy Supporting Read IDs button, and copies exact IDs
       state.viewStart0 = 10000;
       state.viewEnd0 = 10015;
       state.start = 10001;
       state.end = 10015;
       context.invalidatePileupCache();
       const layoutForDbl = context.computePileupLayout(state.data);
       const vcfSec = layoutForDbl.sections.find((s) => s.type === 'vcf');
       const packedAlt1 = vcfSec.packedVariants.find(
           (x) => x.id === 'multiIns' && x._altIndex === 1);
       assert.ok(packedAlt1, 'ALT#1 (+TT) must be packed in VCF section');

       const supportStats =
           context.computeVariantReadSupport(packedAlt1, state.data);
       assert.strictEqual(
           supportStats.supportingCount, 2,
           'Only the 2 reads carrying +TT (not +TTT, REF, or non-overlapping) support ALT#1');
       assert.strictEqual(
           supportStats.overlappingCount, 4,
           '4 reads span the 10006 insertion junction');
       assert.deepStrictEqual(
           Array.from(supportStats.supportingReadIds),
           ['read_supports_TT_1', 'read_supports_TT_2']);

       let copiedClipboardText = '';
       context.navigator.clipboard = {
         writeText: async (txt) => {
           copiedClipboardText = txt;
         },
       };

       const alt1CenterX =
           (packedAlt1._glyphLayout.x1 + packedAlt1._glyphLayout.x2) / 2;
       const alt1CenterY = vcfSec.startY + vcfSec.vcfTopPad +
           (packedAlt1._row || 0) * vcfSec.vcfRowPitch + 6;
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: alt1CenterX,
         clientY: alt1CenterY,
         preventDefault() {},
       });

       assert.ok(
           state.variantSupportFilter &&
               state.variantSupportFilter.alleleInfo.altIndex === 1,
           'Double-clicking VCF variant must activate state.variantSupportFilter for that allele');
       assert.strictEqual(
           els.variantSupportBanner.classList.contains('hidden'), false,
           '#variant-support-banner must be visible while showing supporting reads');
       assert.ok(
           els.variantSupportBanner.innerHTML.includes(
               'Showing Supporting Reads'),
           '#variant-support-banner must display Showing Supporting Reads pill');
       assert.ok(
           els.selectionDetails.innerHTML.includes(
               'Showing Supporting Reads (Reset)') &&
               els.selectionDetails.innerHTML.includes(
                   'Copy Supporting Read IDs (2)'),
           'Inspector must render active Showing Supporting Reads (Reset) toggle and Copy Supporting Read IDs (2) button');

       // Verify matching insertions (10004 pangenome walk + 10006 canonical +
       // 10007 repeat-shifted BAM +TT, NOT unrelated 10003 +A) are auto-expanded
       // and pinned to insLen = 2
       assert.deepStrictEqual(
           Array.from(state.expandedInsertions.map((e) => e.pos)),
           [10004, 10006, 10007],
           'Double-clicking +TT insertion must auto-expand matching BAM and pangenome insertion coordinates only');
       assert.ok(
           state.expandedInsertions.every((e) => e.pinnedLen === 2),
           'Auto-expanded insertion entries must pin column count to ALT insLen (2)');
       // Manually expanding an unrelated insertion at 10011 (`ins8bp`) while
       // `ALT#1` (+TT at 10006) filter is active must still expand `ins8bp`
       // and any 10011 read insertions normally, and stay preserved on reset.
       context.toggleExpandedInsertion(10011, 8);
       assert.strictEqual(
           context.doesReadInsertionMatchActiveFilter(
               {pos: 10011, length: 8, bases: 'TTAACCTT'}),
           true,
           'Unrelated expanded insertion at 10011 must not be suppressed by active filter at 10006');
       const activeExpProj =
           context.buildCoordProjector(state.leftMargin, plotW);
       assert.strictEqual(
           activeExpProj.expansionMap.get(10006).length, 2,
           'Pinned expansion length must stay 2 columns even with a +TTT read at 10006');
       assert.strictEqual(
           activeExpProj.expansionMap.get(10011).length, 8,
           'Manual expansion at 10011 must keep its full 8-column width');
       const layoutWhileActive = context.computePileupLayout(state.data);
       const vcfSecActive =
           layoutWhileActive.sections.find((s) => s.type === 'vcf');
       const activeAlt1 = vcfSecActive.packedVariants.find(
           (x) => x.id === 'multiIns' && x._altIndex === 1);
       const activeAlt2 = vcfSecActive.packedVariants.find(
           (x) => x.id === 'multiIns' && x._altIndex === 2);
       const activeIns8 = vcfSecActive.packedVariants.find(
           (x) => x.id === 'ins8bp');
       assert.strictEqual(
           activeAlt1._glyphLayout.isExpandedIns, true,
           'Focused ALT#1 (+TT) must render expanded across the 2-column gap');
       assert.strictEqual(
           activeAlt2._glyphLayout.isExpandedIns, false,
           'Non-focused ALT#2 (+TTT) must stay unexpanded while ALT#1 support filter is active');
       assert.strictEqual(
           activeIns8._glyphLayout.isExpandedIns, true,
           'Unrelated manually expanded VCF insertion at 10011 must render expanded');

       // Verify SVG pileup output dims non-supporting reads (`fill-opacity="0.1..."`)
       const dimmedSvg = context.buildCompositeSnapshotSvg('Dimmed Support');
       assert.ok(
           dimmedSvg.includes('fill-opacity="0.1'),
           'Non-supporting reads must render dimmed when variantSupportFilter is active');

       // Click `Copy Supporting Read IDs (2)` in the Inspector
       const copyBtn = els.selectionDetails.querySelector(
           '[data-copy-supporting-reads]');
       assert.ok(copyBtn, 'Copy Supporting Read IDs button must exist');
       copyBtn.click();
       await new Promise((r) => setTimeout(r, 10));
       assert.strictEqual(
           copiedClipboardText, 'read_supports_TT_1\nread_supports_TT_2',
           'Copy Supporting Read IDs must copy newline-separated supporting read names');

       // Double-clicking OFF the variant on `#pileup-canvas` resets filter and
       // collapses auto-expanded insertions while preserving manual 10011 expansion
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: state.leftMargin + 40,
         clientY: vcfSecActive.startY + vcfSecActive.vcfTopPad + 6,
         preventDefault() {},
       });
       assert.strictEqual(
           state.variantSupportFilter, null,
           'Double-clicking off the variant on pileup canvas must reset variantSupportFilter');
       assert.strictEqual(
           state.selectedItem, null,
           'Double-clicking off the variant must unpin the selected variant');
       assert.deepStrictEqual(
           Array.from(state.expandedInsertions.map((e) => e.pos)), [10011],
           'Resetting via off-variant double-click must collapse auto-expanded insertions while preserving manual 10011');
       context.toggleExpandedInsertion(10011, 8);
       assert.strictEqual(state.expandedInsertions.length, 0);
       assert.strictEqual(
           els.variantSupportBanner.classList.contains('hidden'), true);

       // Complex indel (`REF=ACGT, ALT=AGG`) must activate read-support filter
       // WITHOUT opening an empty insertion column gap
       const complexVar = {
         chrom: 'chr1',
         pos: 10002,
         end_pos: 10006,
         vcf_pos: 10003,
         id: 'complexIndel',
         ref_allele: 'ACGT',
         alt_allele: 'AGG',
         variant_type: 'Indel',
         filter: 'PASS',
         genotype: '0/1',
       };
       assert.strictEqual(
           context.toggleVariantReadSupportFilter(complexVar), true);
       assert.strictEqual(
           state.expandedInsertions.length, 0,
           'Complex indels must not auto-expand an empty insertion gap');
       context.clearVariantReadSupportFilter();

       // Re-pin variant in Inspector, check inactive button label is 'Show Supporting Reads'
       state.selectedItem = {type: 'variant', data: packedAlt1};
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes('>Show Supporting Reads<'),
           'Inactive Inspector button must be labeled Show Supporting Reads');

       // Re-enable via Inspector button, then verify double-clicking overview canvas resets
       const toggleBtn = els.selectionDetails.querySelector(
           '[data-variant-support-toggle]');
       assert.ok(toggleBtn);
       toggleBtn.click();
       assert.ok(state.variantSupportFilter !== null);
       assert.strictEqual(state.expandedInsertions.length, 3);
       els.overviewCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: state.leftMargin + 200,
         clientY: 60,
         preventDefault() {},
       });
       assert.strictEqual(
           state.variantSupportFilter, null,
           'Double-clicking overview canvas must also reset variantSupportFilter');
       assert.strictEqual(state.expandedInsertions.length, 0);

       // Re-enable once more, then verify chromosome change auto-clears and collapses
       state.selectedItem = {type: 'variant', data: packedAlt1};
       context.renderSelectionCard();
       els.selectionDetails.querySelector('[data-variant-support-toggle]').click();
       assert.ok(state.variantSupportFilter !== null);
       assert.strictEqual(state.expandedInsertions.length, 3);
       state.contig = 'chr2';
       state.data.contig = 'chr2';
       context.updateVariantSupportBannerUI();
       assert.strictEqual(
           state.variantSupportFilter, null,
           'Switching contigs must auto-clear variantSupportFilter so chr2 reads are not dimmed');
       assert.strictEqual(
           state.expandedInsertions.length, 0,
           'Switching contigs must collapse auto-expanded insertions from chr1');
     });

  it('orders right-click track context menu options to match Config sidebar and places Configure at top and Duplicate/Remove at bottom',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 10));

       const state = context.__testExports.state;
       const els = context.__testExports.els;
       const ctxMenu = context.document.getElementById('track-context-menu');

       state.trackList = [
         {
           id: 'cov_ord_1',
           type: 'coverage',
           parentId: 'bam_ord_1',
           parentName: 'Sample BAM',
           name: 'Sample BAM Coverage',
           path: 'gs://mock/sample.bam',
           hidden: false,
         },
         {
           id: 'bam_ord_1',
           type: 'bam',
           name: 'Sample BAM',
           path: 'gs://mock/sample.bam',
           baseMods: 'all',
         },
         {
           id: 'vcf_ord_1',
           type: 'vcf',
           name: 'Sample VCF',
           path: 'gs://mock/sample.vcf.gz',
         },
         {
           id: 'bed_ord_1',
           type: 'bed',
           name: 'Sample BED',
           path: 'gs://mock/sample.bed.gz',
         },
         {
           id: 'bw_ord_1',
           type: 'bigwig',
           name: 'Sample BW',
           path: 'gs://mock/sample.bw',
         },
         {
           id: 'bedpe_ord_1',
           type: 'bedpe',
           name: 'Sample BEDPE',
           path: 'gs://mock/sample.bedpe.gz',
         },
         {
           id: 'seg_ord_1',
           type: 'seg',
           name: 'Sample SEG',
           path: 'gs://mock/sample.seg',
         },
         {
           id: 'pg_ord_1',
           type: 'pangenome',
           name: 'Sample Pangenome',
           path: 'gs://mock/sample.gbz.db',
         },
       ];

       // 1. Every track type keeps `Configure Track Settings...` first and
       //    `Duplicate Track` -> `Remove Track` as the final two actions.
       for (const item of state.trackList) {
         context.openTrackContextMenu(item, 100, 100);
         const btns = Array.from(
             ctxMenu.querySelectorAll('.track-ctx-item, .track-ctx-seg-btn'));
         assert.ok(
             btns.length >= 3,
             `Expected >= 3 buttons for ${item.type}, got ${btns.length}`);
         assert.strictEqual(
             btns[0].dataset.action, 'open-track-settings',
             `${item.type}: Configure Track Settings must be the first item`);
         assert.strictEqual(
             btns[btns.length - 2].dataset.action, 'duplicate-track',
             `${item.type}: Duplicate Track must be second-to-last at bottom`);
         assert.strictEqual(
             btns[btns.length - 1].dataset.action, 'remove-track',
             `${item.type}: Remove Track must be last at bottom`);
       }

       const assertActionSequence = (item, expectedPairs) => {
         context.openTrackContextMenu(item, 100, 100);
         const btns = Array.from(
             ctxMenu.querySelectorAll('.track-ctx-item, .track-ctx-seg-btn'));
         const middle = btns.slice(1, -2).map(
             (b) => `${b.dataset.action}${
                 b.dataset.val !== undefined ? `:${b.dataset.val}` : ''}`);
         assert.deepStrictEqual(
             middle, expectedPairs,
             `Middle options for ${item.type} must match Config sidebar order`);
       };

       // 2. BAM section & option order matches Config sidebar (`Display & Layout`
       //    -> `Filtering & Denoising` -> `Base Modifications (MM/ML)` ->
       //    `Color Reads By` -> `Group Reads By` -> `Sort Reads By`).
       const bamItem = state.trackList.find((t) => t.id === 'bam_ord_1');
       context.openTrackSettingsInSidebar(bamItem.id);
       const cfgHtml = els.sidebarPaneTracks.innerHTML;
       context.openTrackContextMenu(bamItem, 100, 100);
       const ctxHtml = ctxMenu.innerHTML;
       const bamSectionTitles = [
         'Display &amp; Layout',
         'Filtering &amp; Denoising',
         'Base Modifications (MM/ML)',
         'Color Reads By',
         'Group Reads By',
         'Sort Reads By',
       ];
       let prevCfgIdx = -1;
       let prevCtxIdx = -1;
       for (const title of bamSectionTitles) {
         const cfgIdx = cfgHtml.indexOf(title);
         const ctxIdx = ctxHtml.indexOf(title);
         assert.ok(cfgIdx > prevCfgIdx, `Config missing/misordered ${title}`);
         assert.ok(ctxIdx > prevCtxIdx, `Context menu missing/misordered ${title}`);
         prevCfgIdx = cfgIdx;
         prevCtxIdx = ctxIdx;
       }

       const expectedBamMiddle = [
         'size:normal',
         'size:condensed',
         'size:super_condensed',
         'read-visibility-bp:50000',
         'read-visibility-bp:100000',
         'read-visibility-bp:250000',
         'read-visibility-bp:500000',
         'toggle-pair',
         'toggle-link-supp',
         'toggle-all-bases',
         'toggle-soft-clips',
         'toggle-cov',
         'toggle-splice-junctions',
         'toggle-quick-consensus',
         'dup-mode:show',
         'dup-mode:dim',
         'dup-mode:hide',
         'normal-reads-mode:show',
         'normal-reads-mode:dim',
         'normal-reads-mode:hide',
         'base-mods:off',
         'base-mods:all',
         'base-mods:5mc',
         'base-mods:6ma',
         'toggle-base-mods-unmod',
         'color:none',
         'color:haplotype',
         'color:strand',
         'color:orientation',
         'color:mapq',
         'color:base_qual',
         'color:read_group',
         'color:tag',
         'group:none',
         'group:haplotype',
         'group:strand',
         'group:orientation',
         'group:base',
         'group:methylation',
         'group:read_group',
         'group:phase_set',
         'group:tag',
         'sort:start',
         'sort:haplotype',
         'sort:strand',
         'sort:orientation',
         'sort:base',
         'sort:methylation',
         'sort:mapq',
         'sort:length',
         'sort:insert_size',
       ];
       assertActionSequence(bamItem, expectedBamMiddle);

       // 3. Verify all other track types match Config sidebar order
       assertActionSequence(
           state.trackList.find((t) => t.id === 'vcf_ord_1'), [
             'vcf-display-mode:auto',
             'vcf-display-mode:variants',
             'vcf-display-mode:histogram',
             'vcf-hist-threshold:250',
             'vcf-hist-threshold:500',
             'vcf-hist-threshold:1000',
             'vcf-hist-threshold:2500',
             'vcf-sort-by:vcf_order',
             'vcf-sort-by:length',
             'vcf-filter-status:all',
             'vcf-filter-status:pass',
             'vcf-filter-status:non_pass',
           ]);
       assertActionSequence(
           state.trackList.find((t) => t.id === 'bed_ord_1'), [
             'bed-display-mode:auto',
             'bed-display-mode:collapsed',
             'bed-display-mode:expanded',
             'bed-display-mode:histogram',
             'bed-hist-threshold:500',
             'bed-hist-threshold:1000',
             'bed-hist-threshold:2500',
             'bed-value-mode:auto',
             'bed-value-mode:intervals',
             'bed-value-mode:heatmap',
             'bed-value-mode:signal',
             'signal-rolling-window:0',
             'signal-rolling-window:5',
             'signal-rolling-window:10',
             'signal-rolling-window:25',
             'signal-rolling-window:50',
           ]);
       assertActionSequence(
           state.trackList.find((t) => t.id === 'bw_ord_1'), [
             'signal-rolling-window:0',
             'signal-rolling-window:5',
             'signal-rolling-window:10',
             'signal-rolling-window:25',
             'signal-rolling-window:50',
           ]);
       assertActionSequence(
           state.trackList.find((t) => t.id === 'bedpe_ord_1'), [
             'bedpe-arc-direction:up',
             'bedpe-arc-direction:down',
             'bedpe-color-mode:auto',
             'bedpe-color-mode:orientation',
             'bedpe-color-mode:score',
           ]);
       assertActionSequence(
           state.trackList.find((t) => t.id === 'seg_ord_1'), [
             'seg-display-mode:auto',
             'seg-display-mode:heatmap',
             'seg-display-mode:step',
             'seg-sort-by:gain_first',
             'seg-sort-by:loss_first',
             'seg-sort-by:abs_max',
             'seg-sort-by:file',
           ]);
       assertActionSequence(
           state.trackList.find((t) => t.id === 'pg_ord_1'), [
             'pangenome-display-mode:collapsed',
             'pangenome-display-mode:expanded',
             'size:normal',
             'size:condensed',
             'size:super_condensed',
             'read-visibility-bp:50000',
             'read-visibility-bp:100000',
             'read-visibility-bp:250000',
             'read-visibility-bp:500000',
             'toggle-pangenome-snarl-ribbon',
           ]);
     });

  it('supports Show All Bases across BAM Config, context menu, Share URL, YAML, and vector SVG',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 10));
       const state = context.__testExports.state;
       const els = context.__testExports.els;
       const document = context.document;

       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1012;
       state.viewStart0 = 1000;
       state.viewEnd0 = 1012;
       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'Tumor BAM',
           type: 'bam',
           path: 'gs://bucket/tumor.bam',
         },
         {
           name: 'Normal BAM',
           type: 'bam',
           path: 'gs://bucket/normal.bam',
         },
       ]);

       const refSeq = 'ACGTACGTACGT';
       const makeBamData = (uri, label, mm) => ({
         uri,
         sample_name: label,
         file_name: `${label}.bam`,
         track_index: 0,
         data: {
           reads: [
             {
               read_name: `${label}_r1`,
               flag: 0,
               pos: 1000,
               end_pos: 1012,
               mapq: 60,
               is_reverse: false,
               is_paired: false,
               is_proper_pair: false,
               is_duplicate: false,
               is_supplementary: false,
               insert_size: 0,
               read_len: 12,
               left_soft_clip: 0,
               right_soft_clip: 0,
               spans: [{start: 1000, end: 1012, read_start: 0}],
               mismatches: mm,
               insertions: [],
               deletions: [],
               ref_skips: [],
               aligned_quals: [35, 35, 35, 35, 35, 35, 35, 35, 35, 35, 35, 35],
               mean_base_qual: 35,
               row: 0,
             },
           ],
           coverage: [],
           approx_coverage: [],
           splice_junctions: [],
           total_reads_in_region: 1,
           sampled: false,
           reads_skipped_zoom: false,
           max_row: 0,
         },
       });

       state.data = {
         contig: 'chr20',
         start_0based: 1000,
         end_0based: 1012,
         contig_length: 64444167,
         ref_seq: refSeq,
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           makeBamData('gs://bucket/tumor.bam', 'Tumor', [
             {pos: 1002, read_base: 'A', ref_base: 'G', qual: 35},
           ]),
           makeBamData('gs://bucket/normal.bam', 'Normal', []),
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       context.prepareTracksData(null, state.data);

       const tumorBam =
           state.trackList.find((t) => t.type === 'bam' && t.name === 'Tumor BAM');
       const normalBam =
           state.trackList.find((t) => t.type === 'bam' && t.name === 'Normal BAM');
       assert.strictEqual(Boolean(tumorBam.showAllBases), false);

       // Default (`showAllBases === false`): Normal BAM has 0 mismatches, so only
       // the Reference Sequence row (12 bases) + Tumor BAM's 1 mismatch render
       // single-base `<text>` letters.
       const svgDefault = context.buildCompositeSnapshotSvg('Default Mismatches');
       const countSingleBaseTexts = (svg) =>
           (svg.match(/<text\b[^>]*>[ACGTN]<\/text>/g) || []).length;
       const baseTextsOff = countSingleBaseTexts(svgDefault);

       // Toggle `Show All Bases` on Tumor BAM via right-click context menu.
       context.openTrackContextMenu(tumorBam, 120, 120);
       const ctxToggle = document.getElementById('track-context-menu')
                             .querySelector('[data-action="toggle-all-bases"]');
       assert.ok(ctxToggle, 'Expected Show All Bases item in BAM context menu');
       ctxToggle.click();
       assert.strictEqual(tumorBam.showAllBases, true);

       const svgTumorAll = context.buildCompositeSnapshotSvg('Tumor All Bases');
       const baseTextsTumorOn = countSingleBaseTexts(svgTumorAll);
       assert.strictEqual(
           baseTextsTumorOn, baseTextsOff + 11,
           'Enabling Show All Bases on Tumor BAM should add 11 reference-matching base letters alongside its 1 mismatch');

       // Open Config sidebar, verify `#sidebar-bam-show-all-bases` is checked,
       // and propagate via `Apply Settings to All BAM Tracks`.
       context.openTrackSettingsInSidebar(tumorBam.id);
       const sidebarCheckbox =
           els.sidebarPaneTracks.querySelector('#sidebar-bam-show-all-bases');
       assert.ok(sidebarCheckbox && sidebarCheckbox.checked);
       const applyAllBtn = els.sidebarPaneTracks.querySelector(
           '[data-ts-action="apply-all-bams"]');
       assert.ok(applyAllBtn);
       applyAllBtn.click();
       assert.strictEqual(normalBam.showAllBases, true);

       const svgBothAll = context.buildCompositeSnapshotSvg('Both All Bases');
       const baseTextsBothOn = countSingleBaseTexts(svgBothAll);
       assert.strictEqual(
           baseTextsBothOn, baseTextsTumorOn + 12,
           'Applying Show All Bases to Normal BAM should render all 12 read bases');

       // Stateless Share URL (`ab: true`) round-trip.
       const sharePayload = context.buildStatelessShareState();
       const sharedBam = sharePayload.tr.find((t) => t.p === 'gs://bucket/tumor.bam');
       assert.strictEqual(sharedBam.ab, true);
       tumorBam.showAllBases = false;
       context.applyStatelessStatePayload(sharePayload);
       const restoredBam = state.trackList.find(
           (t) => t.type === 'bam' && t.path === 'gs://bucket/tumor.bam');
       assert.strictEqual(restoredBam.showAllBases, true);

       // When zoomed out (`pxPerBp < 2.5`), per-base read nucleotides are
       // skipped cleanly without clutter.
       state.viewStart0 = 1000;
       state.viewEnd0 = 2000;
       context.invalidatePileupCache();
       const svgZoomedOut = context.buildCompositeSnapshotSvg('Zoomed Out');
       assert.strictEqual(countSingleBaseTexts(svgZoomedOut), 0);
     });

  it('supports Split-Screen / Multi-Locus View (1-4 panes, gutter deduplication, unified track heights, contextual splits, bridges, YAML/URL, and stitched PNG/SVG)',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const els = context.__testExports.els;

       // 1. Single-pane baseline: zero extra header chrome, 112px primary gutter
       assert.strictEqual(state.panes.length, 1);
       assert.strictEqual(state.leftMargin, 112);
       assert.strictEqual(
           els.splitPaneCountBadge.classList.contains('hidden'), true);
       assert.strictEqual(
           els.locusPaneHeader0.classList.contains('hidden'), true);

       // 2. Toolbar `#btn-split-view` splits up to MAX_LOCUS_PANES = 4
       els.btnSplitView.click();
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(
           els.splitPaneCountBadge.classList.contains('hidden'), false);
       assert.strictEqual(els.splitPaneCountBadge.textContent, '2');
       assert.strictEqual(
           els.locusPaneHeader0.classList.contains('hidden'), false);
       assert.strictEqual(els.btnSplitView.disabled, false);

       context.splitActiveLocusPane();
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 4);
       assert.strictEqual(els.splitPaneCountBadge.textContent, '4');
       assert.strictEqual(els.btnSplitView.disabled, true);
       // Attempting a 5th split stays capped at 4
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 4);

       // Verify Pane 0 gets 112px gutter while Panes 1..3 get compact 10px strip
       assert.strictEqual(context.getPaneLeftMargin(state.panes[0]), 112);
       assert.strictEqual(context.getPaneLeftMargin(state.panes[1]), 10);
       assert.strictEqual(context.getPaneLeftMargin(state.panes[2]), 10);
       assert.strictEqual(context.getPaneLeftMargin(state.panes[3]), 10);

       // Close Panes 3 and 2, then close Pane 0 -> Pane 1 promotes to Slot 0
       // (`#locus-pane-0`) with primary 112px gutter!
       const pane1OrigId = state.panes[1].id;
       context.closeLocusPane(state.panes[3].id);
       context.closeLocusPane(state.panes[2].id);
       assert.strictEqual(state.panes.length, 2);
       context.closeLocusPane(state.panes[0].id);
       assert.strictEqual(state.panes.length, 1);
       assert.strictEqual(state.panes[0].id, pane1OrigId);
       assert.strictEqual(state.panes[0].dom.paneEl.id, 'locus-pane-0');
       assert.strictEqual(context.getPaneLeftMargin(state.panes[0]), 112);
       assert.strictEqual(
           els.locusPaneHeader0.classList.contains('hidden'), true);
       await new Promise((r) => setTimeout(r, 15));

       // 3. Configure 2 side-by-side panes (`chr20` & `chr7`) with shared BAM
       // and BEDPE tracks, where `chr20` has 8 packed read rows and `chr7` has
       // 1 read row (counterpart chimeric SA:Z: read + inter-chr BEDPE anchor).
       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'PacBio HiFi',
           type: 'bam',
           path: 'gs://bucket/hifi.bam',
         },
         {
           name: 'SV Loops',
           type: 'bedpe',
           path: 'gs://bucket/sv.bedpe.gz',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const makeRead = (name, pos, endPos, row, flag, saTag, mateContig, matePos) => ({
         read_name: name,
         flag,
         pos,
         end_pos: endPos,
         mapq: 60,
         is_reverse: false,
         is_paired: (flag & 0x1) !== 0,
         is_proper_pair: false,
         is_duplicate: false,
         is_supplementary: (flag & 0x800) !== 0,
         insert_size: 0,
         read_len: endPos - pos,
         left_soft_clip: 0,
         right_soft_clip: 0,
         spans: [{start: pos, end: endPos, read_start: 0}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         sa_tag: saTag || null,
         mate_contig: mateContig || null,
         mate_pos: matePos ?? null,
         mean_base_qual: 35,
         row,
       });

       const bedpeRec = {
         record_id: 1,
         chrom1: 'chr20',
         start1: 1010,
         end1: 1040,
         chrom2: 'chr7',
         start2: 55020,
         end2: 55060,
         name: 'FUSION_EVT_1',
         score: 85,
         strand1: '+',
         strand2: '-',
         sv_type: 'BND',
       };

       const chr20Reads = [];
       for (let rIdx = 0; rIdx < 8; rIdx++) {
         chr20Reads.push(makeRead(
             rIdx === 0 ? 'chimeric_mol_42' : `bg_read_${rIdx}`,
             1005,
             1090,
             rIdx,
             rIdx === 0 ? 0x1 : 0,
             rIdx === 0 ? 'chr7,55015,+,85M,60,0;' : null,
             rIdx === 0 ? 'chr7' : null,
             rIdx === 0 ? 55080 : null));
       }
       const dataChr20 = {
         contig: 'chr20',
         start_0based: 900,
         end_0based: 1300,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(400),
         contigs: [
           {name: 'chr20', length: 64444167},
           {name: 'chr7', length: 159345973},
           {name: 'chr19', length: 58617616},
         ],
         bam_tracks: [
           {
             uri: 'gs://bucket/hifi.bam',
             sample_name: 'HG002',
             file_name: 'hifi.bam',
             track_index: 0,
             data: {
               reads: chr20Reads,
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: chr20Reads.length,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 7,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [
           {
             uri: 'gs://bucket/sv.bedpe.gz',
             file_name: 'sv.bedpe.gz',
             sample_name: 'SV',
             records: [bedpeRec],
           },
         ],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       const dataChr7 = {
         contig: 'chr7',
         start_0based: 54900,
         end_0based: 55300,
         contig_length: 159345973,
         ref_seq: 'C'.repeat(400),
         contigs: [
           {name: 'chr20', length: 64444167},
           {name: 'chr7', length: 159345973},
           {name: 'chr19', length: 58617616},
         ],
         bam_tracks: [
           {
             uri: 'gs://bucket/hifi.bam',
             sample_name: 'HG002',
             file_name: 'hifi.bam',
             track_index: 0,
             data: {
               reads: [
                 makeRead(
                     'chimeric_mol_42', 55014, 55099, 0, 0x801,
                     'chr20,1006,+,85M,60,0;', 'chr20', 1005),
               ],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: 1,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 0,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [
           {
             uri: 'gs://bucket/sv.bedpe.gz',
             file_name: 'sv.bedpe.gz',
             sample_name: 'SV',
             records: [bedpeRec],
           },
         ],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       // Route `/api/region` responses by requested `contig` so concurrent
       // multi-pane `fetchRegion({pane})` calls return the matching chromosome!
       const baseMockFetch = context.window.fetch;
       const multiContigFetch = async (url) => {
         const u = String(url);
         if (u.startsWith('/api/region')) {
           const qIdx = u.indexOf('?');
           const params =
               new URLSearchParams(qIdx >= 0 ? u.slice(qIdx + 1) : '');
           const qContig = params.get('contig') || 'chr20';
           const payload = qContig === 'chr7' ?
               structuredClone(dataChr7) :
               qContig === 'chr20' ?
               structuredClone(dataChr20) :
               {
                 ...structuredClone(dataChr20),
                 contig: qContig,
                 contig_length: 58617616,
               };
           return {
             ok: true,
             status: 200,
             async json() {
               return payload;
             },
           };
         }
         return baseMockFetch(url);
       };
       context.window.fetch = multiContigFetch;
       context.fetch = multiContigFetch;

       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1120;
       state.viewStart0 = 1000;
       state.viewEnd0 = 1120;
       state.data = dataChr20;
       context.prepareTracksData(null, dataChr20);
       context.reconcileLocusPanesDOM(true);

       // 4. Contextual Split Entry Point A: Read Inspector `SA:Z:` `.btn-split-action`
       const primaryChimeric = chr20Reads[0];
       primaryChimeric._contig = 'chr20';
       state.selectedItem = {type: 'read', data: primaryChimeric};
       context.renderSelectionCard();
       const saSplitBtn =
           els.selectionDetails.querySelector('[data-sa-split-locus]');
       assert.ok(
           saSplitBtn, 'Expected Split button on SA:Z: segment in Inspector');
       saSplitBtn.click();
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[1].contig, 'chr7');

       // Attach mock data to Pane 1 (`chr7`) via `withPaneContext` and verify
       // two-pass unified track band heights across Pane 0 (8 BAM rows) and
       // Pane 1 (1 BAM row)!
       context.withPaneContext(state.panes[1], () => {
         state.start = 55001;
         state.end = 55120;
         state.viewStart0 = 55000;
         state.viewEnd0 = 55120;
         state.data = dataChr7;
         context.prepareTracksData(null, dataChr7);
       });
       context.invalidatePileupCache();

       const layoutPane0 = context.withPaneContext(
           state.panes[0], () => context.computePileupLayout(dataChr20));
       const layoutPane1 = context.withPaneContext(
           state.panes[1], () => context.computePileupLayout(dataChr7));
       assert.strictEqual(
           layoutPane0.sections.length, layoutPane1.sections.length);
       for (let sIdx = 0; sIdx < layoutPane0.sections.length; sIdx++) {
         assert.strictEqual(
             layoutPane0.sections[sIdx].startY,
             layoutPane1.sections[sIdx].startY,
             `Section ${sIdx} startY must align horizontally across split panes`);
         assert.strictEqual(
             layoutPane0.sections[sIdx].endY,
             layoutPane1.sections[sIdx].endY,
             `Section ${sIdx} endY must align horizontally across split panes`);
       }

       // 5. Synchronized vertical scroll across panes
       state.panes[0].dom.pileupScroll.scrollTop = 64;
       state.panes[0].dom.pileupScroll.dispatchEvent({type: 'scroll'});
       assert.strictEqual(state.panes[1].dom.pileupScroll.scrollTop, 64);

       // 6. Cross-pane bridge connector SVG (`#cross-pane-bridges-svg`) renders
       // Bézier arc for pinned counterpart read across Pane 0 and Pane 1
       state.panes[0].dom.paneEl.getBoundingClientRect = () => ({
         left: 0,
         top: 0,
         width: 480,
         height: 600,
         right: 480,
         bottom: 600,
       });
       state.panes[1].dom.paneEl.getBoundingClientRect = () => ({
         left: 486,
         top: 0,
         width: 480,
         height: 600,
         right: 966,
         bottom: 600,
       });
       els.tracksColumn.getBoundingClientRect = () => ({
         left: 0,
         top: 0,
         width: 966,
         height: 600,
         right: 966,
         bottom: 600,
       });
       context.renderAllCanvases();
       assert.strictEqual(
           els.crossPaneBridgesSvg.classList.contains('hidden'), false);
       assert.ok(
           els.crossPaneBridgesSvg.innerHTML.includes(
               'class="cross-pane-bridge-arc"'),
           'Expected cross-pane bridge path connecting counterpart chimeric segments');

       // 7. Contextual Split Entry Point B: Paired-End Mate `[data-mate-split-pos]`
       const mateSplitBtn =
           els.selectionDetails.querySelector('[data-mate-split-pos]');
       assert.ok(
           mateSplitBtn, 'Expected Split Mate button on paired-end read');
       mateSplitBtn.click();
       // Reuses/focuses the existing `chr7` pane rather than opening a duplicate
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.activePaneId, state.panes[1].id);
       assert.ok(els.locusInput.value.startsWith('chr7:'));

       // 8. Contextual Split Entry Point C: BEDPE `#btn-split-bedpe-anchors`
       context.setActivePane(state.panes[0].id);
       assert.ok(els.locusInput.value.startsWith('chr20:'));
       const bpItem = state.trackList.find((t) => t.type === 'bedpe');
       state.selectedItem = {
         type: 'bedpe',
         data: {record: bedpeRec, itemId: bpItem.id},
       };
       context.renderSelectionCard();
       const splitBedpeBtn =
           els.selectionDetails.querySelector('#btn-split-bedpe-anchors');
       assert.ok(splitBedpeBtn, 'Expected Split Anchor 1 | Anchor 2 button');
       splitBedpeBtn.click();
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[0].contig, 'chr20');
       assert.strictEqual(state.panes[1].contig, 'chr7');

       // 9. Contextual Split Entry Point D: Bookmark `.btn-bm-split`
       state.bookmarks = [
         {id: 'bm_split_1', name: 'Chr19 Stop', locus: 'chr19:2000-2200'},
       ];
       context.renderBookmarksList();
       const bmSplitBtn = els.bookmarksList.querySelector('.btn-bm-split');
       assert.ok(bmSplitBtn, 'Expected Split button on bookmark card');
       bmSplitBtn.click();
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 3);
       assert.strictEqual(state.panes[2].contig, 'chr19');
       assert.strictEqual(state.panes[2].start, 2000);
       assert.strictEqual(state.panes[2].end, 2200);
       context.closeLocusPane(state.panes[2].id);
       assert.strictEqual(state.panes.length, 2);

       // Re-attach mock data after navigation for snapshot & serialization checks
       context.withPaneContext(state.panes[0], () => {
         state.start = 1001;
         state.end = 1120;
         state.viewStart0 = 1000;
         state.viewEnd0 = 1120;
         state.data = dataChr20;
       });
       context.withPaneContext(state.panes[1], () => {
         state.start = 55001;
         state.end = 55120;
         state.viewStart0 = 55000;
         state.viewEnd0 = 55120;
         state.data = dataChr7;
       });
       state.panes[0].widthWeight = 1.4;
       state.panes[1].widthWeight = 0.6;
       context.setActivePane(state.panes[1].id);

       // 10. Stateless Share URL (`vw.pn`, `vw.ap`) round-trip
       const sharePayload = context.buildStatelessShareState();
       assert.ok(Array.isArray(sharePayload.vw.pn));
       assert.strictEqual(sharePayload.vw.pn.length, 2);
       assert.strictEqual(sharePayload.vw.ap, 1);
       assert.ok(sharePayload.vw.pn[0].r.startsWith('chr20:'));
       assert.ok(sharePayload.vw.pn[1].r.startsWith('chr7:'));

       context.resetToSingleLocusPane();
       assert.strictEqual(state.panes.length, 1);
       context.applyStatelessStatePayload(sharePayload);
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[0].contig, 'chr20');
       assert.strictEqual(state.panes[1].contig, 'chr7');
       assert.strictEqual(state.activePaneId, state.panes[1].id);
       assert.ok(Math.abs(state.panes[0].widthWeight - 1.4) < 0.05);

       // 11. YAML `view.panes` & `view.active_pane` round-trip & export
       context.applyTracksYamlConfig({
         presets: [
           {
             id: 'multi_pane_demo',
             label: 'Multi-Pane Demo',
             contig: 'chr20',
             start: 1001,
             end: 1120,
             fasta: 'gs://bucket/ref.fa',
             tracks: [
               {name: 'PacBio HiFi', type: 'bam', path: 'gs://bucket/hifi.bam'},
             ],
             view: {
               active_pane: 1,
               panes: [
                 {
                   region: 'chr20:1001-1120',
                   width_weight: 1.25,
                   expanded_insertions: ['chr20:1050:4'],
                 },
                 {
                   region: 'chr7:55001-55120',
                   width_weight: 0.75,
                 },
               ],
             },
           },
         ],
       });
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[0].contig, 'chr20');
       assert.strictEqual(state.panes[0].expandedInsertions.length, 1);
       assert.strictEqual(state.panes[1].contig, 'chr7');
       assert.strictEqual(state.activePaneId, state.panes[1].id);

       const blobsBeforeYaml = env.createdBlobUrls.length;
       context.exportCurrentTracksYaml();
       assert.strictEqual(env.createdBlobUrls.length, blobsBeforeYaml + 1);
       const exportedYamlText =
           await env.createdBlobUrls[env.createdBlobUrls.length - 1].text();
       assert.ok(exportedYamlText.includes('  active_pane: 1'));
       assert.ok(exportedYamlText.includes('  panes:'));
       assert.ok(exportedYamlText.includes('- region: "chr20:1001-1120"'));
       assert.ok(exportedYamlText.includes('- region: "chr7:55001-55120"'));

       // 12. Stitched Multi-Pane PNG (`buildCompositeSnapshotCanvas`) & Vector
       // SVG (`buildCompositeSnapshotSvg`) export
       context.withPaneContext(state.panes[0], () => {
         state.data = dataChr20;
       });
       context.withPaneContext(state.panes[1], () => {
         state.data = dataChr7;
       });
       context.renderAllCanvases();
       const stitchedCanvas =
           context.buildCompositeSnapshotCanvas('Fusion Split');
       assert.ok(stitchedCanvas);
       assert.ok(
           stitchedCanvas.width >= 600,
           `Expected stitched multi-pane canvas width >= 600, got ${
               stitchedCanvas.width}`);
       const stitchedSvg = context.buildCompositeSnapshotSvg('Fusion Split');
       assert.ok(
           stitchedSvg &&
           stitchedSvg.includes('<svg xmlns="http://www.w3.org/2000/svg"'));
       assert.ok(
           stitchedSvg.includes('Spindle Split View (2 panes)'),
           'Expected stitched SVG header to state Spindle Split View (2 panes)');
       assert.ok(stitchedSvg.includes('#1  chr20:1,001-1,120'));
       assert.ok(stitchedSvg.includes('#2  chr7:55,001-55,120'));
     });

  it('supports Split-Screen SV View, discordant read filtering, exact duplicate split packing, floating group pills, compact read-count badges, exact arc Y alignment, and multi-locus SV tour bookmarks',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const els = context.__testExports.els;
       const document = context.document;

       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'HG002 PacBio Revio 5mC',
           type: 'bam',
           path: 'gs://bucket/revio.bam',
           group_by: 'haplotype',
           sort_by: 'start',
           max_height: 180,
         },
       ]);
       context.syncDerivedTrackEntriesFromList();
       const bamItem = state.trackList.find((t) => t.type === 'bam');

       const makeRead = (opts) => ({
         read_name: opts.name,
         flag: opts.flag ?? 0,
         pos: opts.pos,
         end_pos: opts.endPos,
         mapq: opts.mapq ?? 60,
         haplotype: opts.hp ?? 1,
         is_reverse: Boolean(opts.isReverse),
         is_paired: Boolean(opts.isPaired),
         is_proper_pair: Boolean(opts.isProperPair),
         is_duplicate: false,
         is_supplementary: Boolean((opts.flag ?? 0) & 0x800),
         insert_size: opts.tlen ?? 0,
         read_len: opts.readLen ?? Math.max(50, opts.endPos - opts.pos),
         left_soft_clip: opts.leftClip ?? 0,
         right_soft_clip: opts.rightClip ?? 0,
         spans: opts.spans ||
             [{start: opts.pos, end: opts.endPos, read_start: 0}],
         mismatches: [],
         insertions: opts.insertions || [],
         deletions: opts.deletions || [],
         ref_skips: [],
         sa_tag: opts.saTag || null,
         mate_contig: opts.mateContig || null,
         mate_pos: opts.matePos ?? null,
         mean_base_qual: 35,
         row: opts.row ?? 0,
       });

       // 1. Exact duplicate packing when splitting at the same locus (even if
       // Pane 0 previously had panned row offsets in `prevLocalRowMap` and a
       // non-zero per-track `scrollTop`), plus floating group pills drawn ON
       // TOP OF reads in secondary panes!
       const sameLocusReads = [
         makeRead({name: 'r_hp1_a', pos: 1005, endPos: 1090, hp: 1, row: 0}),
         makeRead({name: 'r_hp1_b', pos: 1010, endPos: 1110, hp: 1, row: 2}),
         makeRead({name: 'r_hp2_a', pos: 1008, endPos: 1105, hp: 2, row: 3}),
       ];
       const makePayload = (contig, s0, e0, reads) => ({
         contig,
         start_0based: s0,
         end_0based: e0,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(Math.max(10, e0 - s0)),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             uri: 'gs://bucket/revio.bam',
             sample_name: 'HG002',
             file_name: 'revio.bam',
             track_index: 0,
             data: {
               reads: structuredClone(reads),
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: reads.length,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: reads.length,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });

       const dataSame0 = makePayload('chr20', 950, 1200, sameLocusReads);
       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1150;
       state.viewStart0 = 1000;
       state.viewEnd0 = 1150;
       bamItem.scrollTop = 18;
       state.data = dataSame0;
       context.prepareTracksData(null, dataSame0);
       // Simulate leftover 1-row gap from an earlier drag pan on Pane 0, then
       // repack settled Pane 0 vs newly split Pane 1 at the exact same locus:
       const packedView0Before = context.getPackedBamTrackForItem(
           dataSame0.bam_tracks[0], bamItem, null, dataSame0);
       packedView0Before.data.reads[1]._localRow = 2;
       packedView0Before.data.reads[1].row = 2;
       dataSame0.bam_tracks[0]._prevViewsByItemId = {
         [bamItem.id]: packedView0Before,
       };
       delete dataSame0.bam_tracks[0]._viewsByItemId;

       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(
           state.panes[1].scrollTopByTrackId[bamItem.id], 18,
           'Splitting a pane should preserve per-track scrollTop');
       const dataSame1 = makePayload('chr20', 950, 1200, sameLocusReads);
       context.withPaneContext(state.panes[1], () => {
         state.data = dataSame1;
         context.prepareTracksData(null, dataSame1);
       });
       const view0 = context.withPaneContext(
           state.panes[0],
           () => context.getPackedBamTrackForItem(
               dataSame0.bam_tracks[0], bamItem, null, dataSame0));
       const view1 = context.withPaneContext(
           state.panes[1],
           () => context.getPackedBamTrackForItem(
               dataSame1.bam_tracks[0], bamItem, null, dataSame1));
       assert.deepStrictEqual(
           view0.data.reads.map((r) => `${r.read_name}:${r.row}`),
           view1.data.reads.map((r) => `${r.read_name}:${r.row}`),
           'Settled split panes at the same locus must pack into identical rows');

       // Verify floating group pill (`HP:1`) in secondary Pane 1 (`left = 10`)
       // renders AFTER read polygons so pills float over reads cleanly.
       const pane1Svg = context.withPaneContext(state.panes[1], () => {
         const svgCtx = new context.__testExports.SvgRecordingContext2D(420, 260);
         context.renderPileupCanvas(svgCtx);
         return svgCtx.toSvgString();
       });
       const lastFilledReadPathIdx = pane1Svg.lastIndexOf('Z" fill="');
       const hp1PillIdx = pane1Svg.indexOf('>HP:1</text>');
       assert.ok(
           hp1PillIdx > lastFilledReadPathIdx && lastFilledReadPathIdx > 0,
           'Secondary pane group label pills must paint AFTER read polygon paths');

       // 2. Responsive `.bam-sticky-downsample-pill` label compression:
       //    full (`reads in view`) -> condensed (`reads`) -> compact (`51`)
       const fiftyOneReads = Array.from(
           {length: 51},
           (_, k) => makeRead(
               {name: `cnt_${k}`, pos: 1005 + (k % 20), endPos: 1080, hp: (k % 2) + 1}));
       const dataCount = makePayload('chr20', 950, 1200, fiftyOneReads);
       context.withPaneContext(state.panes[1], () => {
         state.data = dataCount;
         context.prepareTracksData(null, dataCount);
         const lay = context.computePileupLayout(dataCount);
         const pal = context.__testExports.getPalette();
         context.syncBamStickyHeadersDOM(lay, pal, 700, 260, 1000, 1150);
         const pillWide =
             els.bamStickyHeadersLayer.querySelector('.bam-sticky-downsample-pill');
         assert.strictEqual(pillWide.textContent, '51 reads in view');

         context.syncBamStickyHeadersDOM(lay, pal, 400, 260, 1000, 1150);
         const pillMed =
             els.bamStickyHeadersLayer.querySelector('.bam-sticky-downsample-pill');
         assert.strictEqual(pillMed.textContent, '51 reads');
         assert.ok((pillMed.getAttribute('title') || pillMed.title || '')
                       .includes('51 reads in view'));

         context.syncBamStickyHeadersDOM(lay, pal, 190, 260, 1000, 1150);
         const pillNarrow =
             els.bamStickyHeadersLayer.querySelector('.bam-sticky-downsample-pill');
         assert.strictEqual(pillNarrow.textContent, '51');
         assert.ok((pillNarrow.getAttribute('title') || pillNarrow.title || '')
                       .includes('51 reads in view'));
       });

       // 3. Exact Cross-Pane Bridge Arc vertical alignment from live
       //    `pileupCanvas.getBoundingClientRect().top` (even if
       //    `sharedPileupScrollTop` was stale)
       const svLeftStart0 = 16098153;
       const svLeftEnd0 = 16098654;
       const svRightStart0 = 16104473;
       const svRightEnd0 = 16104974;

       // Build realistic SV breakpoint windows (`chr20:16,098,404-16,104,724`):
       // - 2 normal concordant reads in each pane (`norm_1`, `norm_2`)
       // - `mol_span_del`: 1 long read spanning BOTH panes with a `6320D`
       //   deletion (`spans`: `[16098160, 16098404]` and `[16104724, 16104960]`)
       // - `mol_split_1`, `mol_split_2`: `SA:Z:` split reads across the 2 panes
       //   (deliberately placed at swapped coordinates in Pane 1 to prove
       //   `SV View` reorders Pane 1 to match Pane 0!)
       // - `mol_pair_1`: discordant `Large TLEN` paired-end read pair
       const pane0SvReads = [
         makeRead({
           name: 'norm_L1',
           flag: 0x63,
           pos: 16098180,
           endPos: 16098330,
           hp: 2,
           isPaired: true,
           isProperPair: true,
           tlen: 420,
           matePos: 16098480,
         }),
         makeRead({
           name: 'norm_pb_L1',
           flag: 0,
           pos: 16098190,
           endPos: 16098620,
           hp: 2,
         }),
         makeRead({
           name: 'mol_split_1',
           pos: 16098170,
           endPos: 16098404,
           hp: 1,
           rightClip: 210,
           saTag: 'chr20,16104725,+,210S230M,60,0;',
         }),
         makeRead({
           name: 'mol_span_del',
           pos: 16098160,
           endPos: 16104960,
           hp: 1,
           spans: [
             {start: 16098160, end: 16098404, read_start: 0},
             {start: 16104724, end: 16104960, read_start: 244},
           ],
           deletions: [{start: 16098404, end: 16104724, length: 6320}],
         }),
         makeRead({
           name: 'mol_split_2',
           pos: 16098220,
           endPos: 16098404,
           hp: 1,
           rightClip: 195,
           saTag: 'chr20,16104725,+,184S240M,60,0;',
         }),
         makeRead({
           name: 'mol_pair_1',
           flag: 0x41,
           pos: 16098250,
           endPos: 16098400,
           hp: 1,
           isPaired: true,
           isProperPair: false,
           tlen: 6680,
           mateContig: 'chr20',
           matePos: 16104780,
         }),
       ];
       const pane1SvReads = [
         makeRead({
           name: 'norm_R1',
           flag: 0x93,
           pos: 16104770,
           endPos: 16104920,
           hp: 2,
           isReverse: true,
           isPaired: true,
           isProperPair: true,
           tlen: -410,
           matePos: 16104510,
         }),
         // Unlinked repeat/L1 read in Panel 2 carrying an `SA:Z:` tag to an
         // unrelated third chromosome (`chr12:28,068,000`, NOT Panel 1): in
         // `SV View`, this non-focal background read must also be dimmed/hidden
         // on Panel 2 alongside `norm_R1`!
         makeRead({
           name: 'unlinked_l1_chr12',
           flag: 0x800,
           pos: 16104750,
           endPos: 16104940,
           hp: 2,
           leftClip: 450,
           saTag: 'chr12,28068000,+,450M1200S,60,0;',
         }),
         // Note reversed start positions (`mol_pair_1` before `mol_split_2`
         // before `mol_split_1`) so natural `start` packing in Pane 1 differs
         // from Pane 0 until `SV View` locks rows!
         makeRead({
           name: 'mol_pair_1',
           flag: 0x91,
           pos: 16104730,
           endPos: 16104880,
           hp: 1,
           isReverse: true,
           isPaired: true,
           isProperPair: false,
           tlen: -6680,
           mateContig: 'chr20',
           matePos: 16098251,
         }),
         makeRead({
           name: 'mol_split_2',
           flag: 0x800,
           pos: 16104740,
           endPos: 16104960,
           hp: 1,
           leftClip: 184,
           saTag: 'chr20,16098221,+,184M195S,60,0;',
         }),
         makeRead({
           name: 'mol_split_1',
           flag: 0x800,
           pos: 16104760,
           endPos: 16104970,
           hp: 1,
           leftClip: 210,
           saTag: 'chr20,16098171,+,234M210S,60,0;',
         }),
         makeRead({
           name: 'mol_span_del',
           pos: 16098160,
           endPos: 16104960,
           hp: 1,
           spans: [
             {start: 16098160, end: 16098404, read_start: 0},
             {start: 16104724, end: 16104960, read_start: 244},
           ],
           deletions: [{start: 16098404, end: 16104724, length: 6320}],
         }),
       ];

       const dataSv0 = makePayload('chr20', 16098000, 16098800, pane0SvReads);
       const dataSv1 = makePayload('chr20', 16104300, 16105100, pane1SvReads);
       bamItem.maxHeight = 0;
       bamItem.scrollTop = 0;
       state.panes[0].scrollTopByTrackId = {};
       state.panes[1].scrollTopByTrackId = {};

       context.withPaneContext(state.panes[0], () => {
         state.contig = 'chr20';
         state.start = svLeftStart0 + 1;
         state.end = svLeftEnd0;
         state.viewStart0 = svLeftStart0;
         state.viewEnd0 = svLeftEnd0;
         state.data = dataSv0;
         context.prepareTracksData(null, dataSv0);
       });
       context.withPaneContext(state.panes[1], () => {
         state.contig = 'chr20';
         state.start = svRightStart0 + 1;
         state.end = svRightEnd0;
         state.viewStart0 = svRightStart0;
         state.viewEnd0 = svRightEnd0;
         state.data = dataSv1;
         context.prepareTracksData(null, dataSv1);
       });
       context.invalidatePileupCache();

       // Mock live `getBoundingClientRect` on `tracksColumn`, `paneEl`,
       // `pileupScroll` (`top: 133`), and `pileupCanvas` (`top: 113`, i.e. 20px
       // actual scroll even while `state.sharedPileupScrollTop` is stale at 95).
       els.tracksColumn.getBoundingClientRect = () => ({
         left: 0,
         top: 40,
         width: 965,
         height: 600,
         right: 965,
         bottom: 640,
       });
       state.panes[0].dom.paneEl.getBoundingClientRect = () => ({
         left: 0,
         top: 40,
         width: 480,
         height: 600,
         right: 480,
         bottom: 640,
       });
       state.panes[1].dom.paneEl.getBoundingClientRect = () => ({
         left: 485,
         top: 40,
         width: 480,
         height: 600,
         right: 965,
         bottom: 640,
       });
       for (const p of state.panes) {
         p.dom.pileupScroll.getBoundingClientRect = () => ({
           left: 0,
           top: 173,  // 133px below tracksColumn.top (40)
           width: 480,
           height: 467,
           right: 480,
           bottom: 640,
         });
         p.dom.pileupCanvas.getBoundingClientRect = () => ({
           left: 0,
           top: 161,  // 121px below tracksColumn.top (actual scroll = 12px)
           width: 480,
           height: 500,
           right: 480,
           bottom: 661,
         });
       }
       state.sharedPileupScrollTop = 95;  // Stale value that used to shift arc up!

       const packedBeforeSv0 = context.withPaneContext(
           state.panes[0],
           () => context.getPackedBamTrackForItem(
               dataSv0.bam_tracks[0], bamItem, null, dataSv0));
       const pinnedSplit1 =
           packedBeforeSv0.data.reads.find((r) => r.read_name === 'mol_split_1');
       state.selectedItem = {type: 'read', data: pinnedSplit1};
       const lay0Before = context.withPaneContext(
           state.panes[0], () => context.computePileupLayout(dataSv0));
       const bamSec0 = lay0Before.sections.find((s) => s.type === 'bam');
       const expectedArcCy = (161 - 40) + bamSec0.rowsStartY +
           pinnedSplit1.row * bamSec0.metrics.rowPitch +
           bamSec0.metrics.readH / 2;

       context.renderCrossPaneBridgesOverlay();
       const arcSvg = els.crossPaneBridgesSvg.innerHTML;
       assert.ok(arcSvg.includes('class="cross-pane-bridge-arc"'));
       const firstCircleCy =
           Number((arcSvg.match(/<circle cx="[^"]+" cy="([^"]+)"/) || [])[1]);
       assert.ok(
           Math.abs(firstCircleCy - expectedArcCy) < 0.2,
           `Expected bridge arc endpoint cy=${expectedArcCy.toFixed(1)}, got ${
               firstCircleCy}`);

       // 4. Enable `SV View` via `#btn-sv-view`:
       //    - Toolbar `#sv-view-toolbar-group` is visible in multi-pane mode
       //    - Shared cross-pane molecules (`mol_span_del`, `mol_split_1`,
       //      `mol_split_2`, `mol_pair_1`) lock onto identical rows `0..3`
       //      across Pane 0 AND Pane 1 in Pane 0's order!
       //    - `#cross-pane-bridges-svg` switches to `<line class="cross-pane-sv-line"`
       //      straight breakend-to-breakend connectors (anchoring `mol_span_del`
       //      at its true `16,098,404` -> `16,104,724` `r.spans` breakends!)
       assert.strictEqual(
           els.svViewToolbarGroup.classList.contains('hidden'), false);
       assert.ok(
           els.btnSvView.classList.contains('btn-icon-text') &&
               els.btnSvNormalMode.classList.contains('btn-icon-text'),
           'Both #btn-sv-view and #btn-sv-normal-mode must include .btn-icon-text for vertical flex alignment');
       const svSplitCssMatch =
           stylesCssSource.match(/\.btn-split-view\s*\{([^}]*)\}/);
       const svBtnCssMatch =
           stylesCssSource.match(/\.btn-sv-view\s*\{([^}]*)\}/);
       const svNormCssMatch =
           stylesCssSource.match(/\.btn-sv-normal-mode\s*\{([^}]*)\}/);
       const svGrpCssMatch =
           stylesCssSource.match(/\.sv-view-toolbar-group\s*\{([^}]*)\}/);
       assert.ok(
           svSplitCssMatch && svSplitCssMatch[1].includes('height: 27px') &&
               svBtnCssMatch && svBtnCssMatch[1].includes('height: 27px') &&
               svNormCssMatch && svNormCssMatch[1].includes('height: 27px') &&
               svNormCssMatch[1].includes('margin-left: -1px') &&
               svGrpCssMatch && svGrpCssMatch[1].includes('align-items: stretch'),
           'Split, SV View, and Dim/Hide Normal toolbar buttons must share matching 27px height and stretch split-group join');
       els.btnSvView.click();
       assert.strictEqual(state.svViewEnabled, true);
       assert.strictEqual(
           els.btnSvNormalMode.classList.contains('hidden'), false);
       assert.strictEqual(els.btnSvNormalMode.textContent, 'Dim Normal');

       const packedSv0 = context.withPaneContext(
           state.panes[0],
           () => context.getPackedBamTrackForItem(
               dataSv0.bam_tracks[0], bamItem, null, dataSv0));
       const packedSv1 = context.withPaneContext(
           state.panes[1],
           () => context.getPackedBamTrackForItem(
               dataSv1.bam_tracks[0], bamItem, null, dataSv1));

       const sharedNames =
           ['mol_span_del', 'mol_split_1', 'mol_split_2', 'mol_pair_1'];
       for (const molName of sharedNames) {
         const r0 = packedSv0.data.reads.find((r) => r.read_name === molName);
         const r1 = packedSv1.data.reads.find((r) => r.read_name === molName);
         assert.ok(r0 && r1, `Expected ${molName} in both panes`);
         assert.strictEqual(
             r0.row, r1.row,
             `SV View must lock ${molName} onto the exact same row across panes (${
                 r0.row} vs ${r1.row})`);
         assert.ok(r0.row < 4, `Expected shared SV row in 0..3, got ${r0.row}`);
       }
       // Normal concordant reads remain packed below shared SV reads in `Dim`
       // mode (`row >= 4`), then disappear completely when toggled to `Hide`!
       const normInDim0 =
           packedSv0.data.reads.find((r) => r.read_name === 'norm_L1');
       assert.ok(normInDim0 && normInDim0.row >= 4);
       const unlinkedInDim1 = packedSv1.data.reads.find(
           (r) => r.read_name === 'unlinked_l1_chr12');
       assert.ok(
           unlinkedInDim1 && unlinkedInDim1._isNormalBackground === true,
           'Unlinked third-chromosome SA read on Panel 2 must be marked as non-focal background in SV View');

       context.renderAllCanvases();
       const svLinesSvg = els.crossPaneBridgesSvg.innerHTML;
       const svLineMatches =
           svLinesSvg.match(/<line class="cross-pane-sv-line/g) || [];
       assert.strictEqual(
           svLineMatches.length, 4,
           `Expected 4 straight cross-pane SV connector lines, got ${
               svLineMatches.length}`);
       assert.ok(
           svLinesSvg.includes('cross-pane-sv-line is-highlighted'),
           'Pinned read should highlight its straight SV connector line');

       // Toggle companion `#btn-sv-normal-mode` -> `Hide Normal`: normal
       // concordant reads (`norm_L1`, `norm_R1`) AND Panel 2's unrelated
       // `unlinked_l1_chr12` background read are hidden across BOTH panels,
       // while `mol_span_del` (`6320D >= 50 bp` inline CIGAR SV) is preserved!
       els.btnSvNormalMode.click();
       assert.strictEqual(state.svViewNormalMode, 'hide');
       assert.strictEqual(els.btnSvNormalMode.textContent, 'Hide Normal');
       const packedSvHide0 = context.withPaneContext(
           state.panes[0],
           () => context.getPackedBamTrackForItem(
               dataSv0.bam_tracks[0], bamItem, null, dataSv0));
       const packedSvHide1 = context.withPaneContext(
           state.panes[1],
           () => context.getPackedBamTrackForItem(
               dataSv1.bam_tracks[0], bamItem, null, dataSv1));
       assert.strictEqual(
           packedSvHide0.data.reads.some((r) => r.read_name === 'norm_L1'),
           false, 'Hide Normal must filter out concordant normal reads');
       assert.strictEqual(
           packedSvHide1.data.reads.some((r) => r.read_name === 'norm_R1'),
           false, 'Hide Normal must filter out concordant normal reads on Panel 2');
       assert.strictEqual(
           packedSvHide1.data.reads.some(
               (r) => r.read_name === 'unlinked_l1_chr12'),
           false,
           'Hide Normal in SV View must also filter out unlinked third-chr background reads on Panel 2');
       assert.strictEqual(
           packedSvHide1.data.reads.length, 4,
           'Panel 2 in SV View Hide Normal mode must retain only the 4 shared SV Linked reads');
       assert.strictEqual(
           packedSvHide0.data.reads.some((r) => r.read_name === 'mol_span_del'),
           true, 'Hide Normal must preserve >= 50 bp inline CIGAR SV reads');

       // Verify 2-way sync: changing `Normal / Proper Reads` via right-click
       // menu updates `svViewNormalMode` + `#btn-sv-normal-mode` label across
       // both panels AND never locks out subsequent `#btn-sv-normal-mode` clicks!
       context.openTrackContextMenu(bamItem, 400, 120);
       const dimCtxBtn = Array.from(
           document.getElementById('track-context-menu')
               .querySelectorAll('.track-ctx-seg-btn'))
           .find(
               (b) => b.dataset.action === 'normal-reads-mode' &&
                   b.dataset.val === 'dim');
       assert.ok(dimCtxBtn);
       dimCtxBtn.click();
       assert.strictEqual(state.svViewNormalMode, 'dim');
       assert.strictEqual(els.btnSvNormalMode.textContent, 'Dim Normal');
       els.btnSvNormalMode.click();
       assert.strictEqual(state.svViewNormalMode, 'hide');
       assert.strictEqual(els.btnSvNormalMode.textContent, 'Hide Normal');
       assert.strictEqual(bamItem._explicitNormalReadsMode, false);

       // Stitched SVG snapshot includes the straight SV connector lines
       const stitchedSvSvg = context.buildCompositeSnapshotSvg('SV Split');
       assert.ok(stitchedSvSvg && stitchedSvSvg.includes('<svg '));

       // Share URL (`vw.sv`, `vw.svn`) round-trip
       const svShare = context.buildStatelessShareState();
       assert.strictEqual(svShare.vw.sv, true);
       assert.strictEqual(svShare.vw.svn, 'hide');

       // 5. Standalone `Normal / Proper Reads` (`normal-reads-mode`) in
       //    right-click context menu & Config sidebar (even in 1-pane mode!)
       context.resetToSingleLocusPane();
       assert.strictEqual(state.svViewEnabled, false);
       assert.strictEqual(
           els.svViewToolbarGroup.classList.contains('hidden'), true);
       state.contig = 'chr20';
       state.start = svLeftStart0 + 1;
       state.end = svLeftEnd0;
       state.viewStart0 = svLeftStart0;
       state.viewEnd0 = svLeftEnd0;
       state.data = dataSv0;
       context.prepareTracksData(null, dataSv0);

       context.openTrackContextMenu(bamItem, 100, 100);
       const hideNormalCtxBtn = Array.from(
           document.getElementById('track-context-menu')
               .querySelectorAll('.track-ctx-seg-btn'))
           .find(
               (b) => b.dataset.action === 'normal-reads-mode' &&
                   b.dataset.val === 'hide');
       assert.ok(hideNormalCtxBtn);
       hideNormalCtxBtn.click();
       assert.strictEqual(bamItem.normalReadsMode, 'hide');
       const packed1PaneHide = context.getPackedBamTrackForItem(
           dataSv0.bam_tracks[0], bamItem, null, dataSv0);
       assert.strictEqual(
           packed1PaneHide.data.reads.some((r) => r.read_name === 'norm_L1'),
           false);
       bamItem.normalReadsMode = 'show';
       bamItem._explicitNormalReadsMode = false;

       // 6. Multi-pane Interactive Tour Bookmark (`sv_view: true`, `panes`)
       //    opens 2-pane `SV View` on step/click and collapses back to 1 pane
       //    when stepping to a single-locus Tour Stop!
       context.loadSavedBookmarks([
         {
           name: 'Stop 1: Single Locus',
           region: 'chr20:10,002,130-10,002,360',
         },
         {
           name: 'Stop 2: Inter-Chromosomal SV View (chr20 | chr11)',
           region: 'chr20:16,098,154-16,098,654',
           sv_view: true,
           panes: [
             {region: 'chr20:16,098,154-16,098,654'},
             {region: 'chr11:108,711,200-108,711,900'},
           ],
         },
       ]);
       assert.strictEqual(state.bookmarks.length, 2);
       assert.strictEqual(state.bookmarks[1].svView, true);
       assert.strictEqual(state.bookmarks[1].panes.length, 2);
       assert.ok(
           els.bookmarksList.innerHTML.includes('SV Split'),
           'Expected SV Split badge on multi-pane SV bookmark card');

       context.activateBookmark(state.bookmarks[1]);
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.svViewEnabled, true);
       assert.strictEqual(state.panes[0].contig, 'chr20');
       assert.strictEqual(state.panes[0].start, 16098154);
       assert.strictEqual(state.panes[1].contig, 'chr11');
       assert.strictEqual(state.panes[1].start, 108711200);

       // Stepping `]` to the next single-locus Tour Stop collapses back to 1
       // pane and turns off `svViewEnabled` cleanly!
       context.stepBookmark(1);
       await new Promise((r) => setTimeout(r, 15));
       assert.strictEqual(state.panes.length, 1);
       assert.strictEqual(state.svViewEnabled, false);
       assert.strictEqual(state.start, 10002130);
     });

  it('optimizes split-pane scroll sync & layout caching, supports Sashimi arc double-click read dimming, expands header subtitle without 580px cap, and places Normal/Proper Pair orientation groups first',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const els = context.__testExports.els;

       // 1. Header subtitle CSS (`static/styles.css`) expands infinitely
       //    without a hardcoded `max-width: 580px` cap.
       const subMatch =
           stylesCssSource.match(/\.brand-subtitle\s*\{([^}]+)\}/);
       assert.ok(subMatch, 'Expected .brand-subtitle rule in styles.css');
       assert.strictEqual(
           subMatch[1].includes('580px'), false,
           '.brand-subtitle must not cap width at 580px');
       assert.ok(
           subMatch[1].includes('max-width: none'),
           '.brand-subtitle should allow infinite horizontal expansion up to telemetry-bar');

       // 2. Grouping by `orientation` places `Proper Pair` (paired BAM) and
       //    `Normal` (unpaired long-read BAM) at row 0 (top of BAM track).
       const mkRead = (name, pos, endPos, opts = {}) => ({
         read_name: name,
         flag: opts.flag ?? 0,
         pos,
         end_pos: endPos,
         mapq: 60,
         is_reverse: Boolean(opts.isReverse),
         is_paired: Boolean(opts.isPaired),
         is_proper_pair: Boolean(opts.isProperPair),
         is_duplicate: false,
         is_supplementary: Boolean((opts.flag ?? 0) & 0x800),
         insert_size: opts.insertSize ?? 0,
         read_len: endPos - pos,
         left_soft_clip: opts.leftSc ?? 0,
         right_soft_clip: opts.rightSc ?? 0,
         spans: opts.spans || [{start: pos, end: endPos, read_start: 0}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: opts.refSkips || [],
         sa_tag: opts.saTag || null,
         mate_contig: opts.mateContig || null,
         mate_pos: opts.matePos ?? null,
         aux_tags: opts.auxTags || {},
         mean_base_qual: 35,
         row: 0,
       });

       const unpairedTrack = {
         sample_name: 'HiFi',
         file_name: 'hifi.bam',
         track_index: 0,
         data: {
           reads: [
             mkRead('split_1', 1010, 1080, {saTag: 'chr2,5000,+,70M,60,0;'}),
             mkRead('norm_1', 1010, 1080),
           ],
         },
       };
       context.packReadsForBamTrack(unpairedTrack, null, {
         groupBy: 'orientation',
         sortBy: 'start',
         contig: 'chr20',
       });
       assert.deepStrictEqual(
           Array.from(unpairedTrack.data.hap_groups, (g) => g.label),
           ['Normal', 'Inter-Chr']);
       assert.strictEqual(
           unpairedTrack.data.reads.find((r) => r.read_name === 'norm_1').row,
           0);

       // 3. Double-clicking a Sashimi splice junction arc dims non-supporting
       //    reads, shows `#variant-support-banner`, and double-clicking off
       //    resets cleanly.
       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'HG005 mRNA-seq',
           type: 'bam',
           path: 'gs://bucket/rnaseq.bam',
           show_splice_junctions: true,
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const sjTarget = {
         start: 1030,
         end: 1090,
         count: 2,
         fwd_count: 2,
         rev_count: 0,
         strand: '+',
       };
       const sjAlt = {
         start: 1030,
         end: 1110,
         count: 1,
         fwd_count: 1,
         rev_count: 0,
         strand: '+',
       };
       const rSupp1 = mkRead('rna_supp_1', 1005, 1115, {
         spans: [
           {start: 1005, end: 1030, read_start: 0},
           {start: 1090, end: 1115, read_start: 25},
         ],
         refSkips: [{start: 1030, end: 1090, length: 60}],
         auxTags: {XS: '+'},
       });
       const rSupp2 = mkRead('rna_supp_2', 1008, 1118, {
         spans: [
           {start: 1008, end: 1030, read_start: 0},
           {start: 1090, end: 1118, read_start: 22},
         ],
         refSkips: [{start: 1030, end: 1090, length: 60}],
         auxTags: {XS: '+'},
       });
       const rAltIso = mkRead('rna_alt_iso', 1005, 1125, {
         spans: [
           {start: 1005, end: 1030, read_start: 0},
           {start: 1110, end: 1125, read_start: 25},
         ],
         refSkips: [{start: 1030, end: 1110, length: 80}],
         auxTags: {XS: '+'},
       });
       const rUnspliced = mkRead('rna_intron_ret', 1015, 1105);

       const rnaData = {
         contig: 'chr20',
         start_0based: 980,
         end_0based: 1160,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(180),
         contigs: [
           {name: 'chr20', length: 64444167},
           {name: 'chr7', length: 159345973},
         ],
         bam_tracks: [
           {
             uri: 'gs://bucket/rnaseq.bam',
             sample_name: 'HG005',
             file_name: 'rnaseq.bam',
             track_index: 0,
             data: {
               reads: [rSupp1, rSupp2, rAltIso, rUnspliced],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [sjTarget, sjAlt],
               total_reads_in_region: 4,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 3,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1130;
       state.viewStart0 = 1000;
       state.viewEnd0 = 1130;
       state.data = rnaData;
       context.prepareTracksData(null, rnaData);
       context.invalidatePileupCache();
       context.renderAllCanvases();

       const rnaLayout = context.computePileupLayout(rnaData);
       const covSec = rnaLayout.sections.find((s) => s.type === 'coverage');
       assert.ok(covSec && Array.isArray(covSec._renderedSpliceArcs));
       const targetArc = covSec._renderedSpliceArcs.find(
           (a) => a.sj && a.sj.start === 1030 && a.sj.end === 1090);
       assert.ok(targetArc, 'Expected rendered Sashimi arc for 1030-1090');

       const pRect = els.pileupCanvas.getBoundingClientRect();
       const clickX = pRect.left +
           (targetArc.showPill ? targetArc.pillX + targetArc.pw / 2 :
                                 targetArc.midX);
       const clickY = pRect.top +
           (targetArc.showPill ? targetArc.pillY + targetArc.ph / 2 :
                                 targetArc.apexY);

       // Double-click directly on the Sashimi arc -> activates dimming!
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: clickX,
         clientY: clickY,
         preventDefault() {},
       });
       assert.ok(state.variantSupportFilter);
       assert.strictEqual(state.variantSupportFilter.kind, 'splice_junction');
       assert.strictEqual(
           state.variantSupportFilter.spliceJunction.start, 1030);
       assert.strictEqual(state.variantSupportFilter.spliceJunction.end, 1090);
       assert.strictEqual(
           context.doesReadSupportActiveVariantFilter(rSupp1, rnaData), true);
       assert.strictEqual(
           context.doesReadSupportActiveVariantFilter(rSupp2, rnaData), true);
       assert.strictEqual(
           context.doesReadSupportActiveVariantFilter(rAltIso, rnaData), false);
       assert.strictEqual(
           context.doesReadSupportActiveVariantFilter(rUnspliced, rnaData),
           false);
       assert.strictEqual(
           els.variantSupportBanner.classList.contains('hidden'), false);
       assert.ok(
           els.variantSupportBanner.innerHTML.includes('2 / 4 overlapping reads'),
           `Unexpected banner HTML: ${els.variantSupportBanner.innerHTML}`);
       assert.ok(
           els.selectionDetails.innerHTML.includes('Sashimi Splice Junction'),
           'Expected Sashimi Splice Junction Inspector card when pinned');

       // Double-clicking off the Sashimi arc (e.g. down in the BAM rows) resets
       const bamSec = rnaLayout.sections.find((s) => s.type === 'bam');
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: pRect.left + state.leftMargin + 40,
         clientY: pRect.top + bamSec.rowsStartY + 8,
         preventDefault() {},
       });
       assert.strictEqual(state.variantSupportFilter, null);
       assert.strictEqual(
           els.variantSupportBanner.classList.contains('hidden'), true);

       // 4. Split-pane performance: cached unified layouts, echo-free zero-redraw
       //    vertical scroll sync, and targeted single-pane `scheduleRender({pane})`
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 2);
       context.withPaneContext(state.panes[1], () => {
         state.data = structuredClone(rnaData);
         context.prepareTracksData(null, state.data);
       });
       context.invalidatePileupCache();

       const uLayoutA = context.withPaneContext(
           state.panes[0], () => context.computePileupLayout(state.data));
       const uLayoutB = context.withPaneContext(
           state.panes[0], () => context.computePileupLayout(state.data));
       assert.strictEqual(
           uLayoutA, uLayoutB,
           'Repeated multi-pane computePileupLayout calls must hit cachedUnifiedLayoutResult');

       // Mutating a track setting must invalidate and recompute unified layout
       state.trackList.find((t) => t.type === 'bam').readSize = 'condensed';
       const uLayoutC = context.withPaneContext(
           state.panes[0], () => context.computePileupLayout(state.data));
       assert.notStrictEqual(uLayoutC, uLayoutA);

       // Vertical scroll syncs follower pane immediately, ignores programmatic
       // scroll echo without yanking leader back, and does NOT queue a full
       // `rafAllDirty` canvas redraw!
       state.rafAllDirty = false;
       state.panes[0].dom.pileupScroll.scrollTop = 92;
       state.panes[0].dom.pileupScroll.dispatchEvent({type: 'scroll'});
       assert.strictEqual(state.panes[1].dom.pileupScroll.scrollTop, 92);
       assert.strictEqual(
           state.rafAllDirty, false,
           'Vertical scroll must not trigger full multi-pane canvas redraws');

       // Simulate fast momentum scroll advancing Pane 0 to 135 BEFORE Pane 1's
       // queued programmatic scroll event at 92 fires -> Pane 0 must stay at 135!
       state.panes[0].dom.pileupScroll.scrollTop = 135;
       state.panes[1].dom.pileupScroll.dispatchEvent({type: 'scroll'});
       assert.strictEqual(
           state.panes[0].dom.pileupScroll.scrollTop, 135,
           'Programmatic scroll echo on follower pane must never yank leader pane backwards');
     });

  it('renders compact 3px BED horizontal micro-bars at whole-chromosome zoom (<= 1,000 features) for LOH and chr22 MANE Select tracks while falling back to bins when overcrowded',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const els = context.__testExports.els;

       // 1. Whole-chromosome `chr9` (`138.4 Mb`) LOH BED (`H1437.normal_loh.bed` style)
       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'H1437 Normal LOH',
           type: 'bed',
           path: 'gs://bucket/cnv/H1437.normal_loh.bed',
         },
         {
           name: 'MANE Select Genes (v1.0)',
           type: 'bed',
           path: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       // Generate 235 realistic non-overlapping MANE Select genes across chr22 (`16 Mb..50.5 Mb`)
       const chr22Genes = [];
       for (let i = 0; i < 235; i++) {
         const gStart = 16000000 + i * 145000;
         const gEnd = gStart + 18000; // ~18 kb gene (< 0.4 px wide at 50.8 Mb zoom!)
         chr22Genes.push({
           chrom: 'chr22',
           pos: gStart,
           end_pos: gEnd,
           name: `GENE_${i + 1}`,
           strand: i % 2 === 0 ? '+' : '-',
           blocks: [[gStart, gStart + 1200], [gEnd - 1500, gEnd]],
           thick_start: gStart + 200,
           thick_end: gEnd - 200,
         });
       }
       const chr22Bins = [];
       for (let b = 0; b < 160; b++) {
         const bs = Math.floor((b * 50818468) / 160);
         const be = Math.floor(((b + 1) * 50818468) / 160);
         chr22Bins.push({start: bs, end: be, count: 2, covered_bp: 36000, is_approx: false});
       }

       const chr22Data = {
         contig: 'chr22',
         start_0based: 0,
         end_0based: 50818468,
         contig_length: 50818468,
         ref_seq: '',
         contigs: [
           {name: 'chr9', length: 138394717},
           {name: 'chr22', length: 50818468},
         ],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/cnv/H1437.normal_loh.bed',
             file_name: 'H1437.normal_loh.bed',
             sample_name: 'H1437 Normal LOH',
             in_memory: true,
             feature_count: 3,
             intervals: [
               {chrom: 'chr22', pos: 22250000, end_pos: 23000000, name: '', blocks: []},
             ],
             bins: [],
           },
           {
             track_index: 1,
             uri: 'https://hgdownload.soe.ucsc.edu/gbdb/hg38/mane/mane.1.0.bb',
             file_name: 'mane.1.0.bb',
             sample_name: 'MANE Select Genes (v1.0)',
             in_memory: false,
             feature_count: 0,
             intervals: chr22Genes,
             bins: chr22Bins,
           },
         ],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr22';
       state.start = 1;
       state.end = 50818468;
       state.viewStart0 = 0;
       state.viewEnd0 = 50818468;
       state.data = chr22Data;
       context.prepareTracksData(null, chr22Data);
       context.invalidatePileupCache();
       assert.doesNotThrow(() => context.renderAllCanvases());

       const layout = context.computePileupLayout(chr22Data);
       const bedSecs = layout.sections.filter((s) => s.type === 'bed');
       assert.strictEqual(bedSecs.length, 2);

       // Track 0 (`H1437.normal_loh.bed`): 1 row, 3px bar, 36px total track height
       const lohSec = bedSecs[0];
       assert.strictEqual(lohSec.hasBedBins, false);
       assert.strictEqual(lohSec.isCompactMicroBed, true);
       assert.strictEqual(lohSec.bedBarH, 3);
       assert.strictEqual(lohSec.bedRowPitch, 5);
       assert.strictEqual(lohSec.numRows, 1);
       assert.strictEqual(lohSec.height, 36);
       assert.strictEqual(lohSec.packedIntervals.length, 1);

       // Track 1 (`MANE Select` on whole `chr22` with 235 genes): compact micro-bars (NOT bins!)
       const maneSec = bedSecs[1];
       assert.strictEqual(maneSec.hasBedBins, false);
       assert.strictEqual(maneSec.isCompactMicroBed, true);
       assert.strictEqual(maneSec.bedBarH, 3);
       assert.strictEqual(maneSec.packedIntervals.length, 235);
       assert.ok(maneSec.numRows <= 8, `Expected tight micro-packing <= 8 rows, got ${maneSec.numRows}`);

       // Verify sub-pixel (`18 kb` on `50.8 Mb` = `0.3px`, drawn as `2px` tick) gene hit-testing
       const targetGene = maneSec.packedIntervals[100];
       const proj = context.buildCoordProjector(
           state.leftMargin,
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin);
       const gx = proj.xAfter(targetGene.pos) + 1.0; // inside 2px tick even past 0.3px genomic span!
       const gy = maneSec.startY + maneSec.bedTopPad + (targetGene._row || 0) * maneSec.bedRowPitch + 1.5;
       const hit = context.hitTestPileupAt(chr22Data, gx, gy, state.leftMargin, proj);
       assert.ok(hit && hit.bed, 'Expected pixel-proximity hit on 2px-wide whole-chr gene micro-bar');
       assert.strictEqual(hit.bed.name, targetGene.name);

       // Verify vector SVG snapshot export renders micro-bars cleanly
       const svgMarkup = context.buildCompositeSnapshotSvg();
       assert.ok(
           svgMarkup.includes('<svg') &&
           svgMarkup.includes('MANE Select Genes (v1.0)') &&
           svgMarkup.includes('Compact (235)'));

       // 2. Crowding guard A: > 1,000 features (e.g. 1,100 distinct features) switches to bins
       const overLimitIvs = [];
       for (let i = 0; i < 1100; i++) {
         const p = i * 40000;
         overLimitIvs.push({chrom: 'chr22', pos: p, end_pos: p + 5000, name: `F_${i}`, blocks: []});
       }
       chr22Data.bed_tracks[1].intervals = overLimitIvs;
       context.invalidatePileupCache();
       const overLimitLayout = context.computePileupLayout(chr22Data);
       const overLimitSec = overLimitLayout.sections.filter((s) => s.type === 'bed')[1];
       assert.strictEqual(overLimitSec.hasBedBins, true);
       assert.strictEqual(overLimitSec.height, 64);

       // 3. Crowding guard B: <= 1,000 features (`50`) that all pile up at the exact same locus
       //    (> 14 stacked rows with high overflow) also falls back to bins in Auto mode
       const piledIvs = [];
       for (let i = 0; i < 50; i++) {
         piledIvs.push({
           chrom: 'chr22',
           pos: 20000000,
           end_pos: 30000000,
           name: `DUP_${i}`,
           blocks: [],
         });
       }
       chr22Data.bed_tracks[1].intervals = piledIvs;
       context.invalidatePileupCache();
       const piledLayout = context.computePileupLayout(chr22Data);
       const piledSec = piledLayout.sections.filter((s) => s.type === 'bed')[1];
       assert.strictEqual(piledSec.hasBedBins, true);
       assert.strictEqual(piledSec.height, 64);
     });

  it('reliably activates splice-junction read dimming across full mousemove/mousedown/mouseup/dblclick sequences on overlapping RBCK1 pills, steep Sashimi curves, and BAM CIGAR N skip lines while floating supporting reads to top',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;
       const els = context.__testExports.els;

       // Helper simulating real browser double-click sequence:
       // mousemove -> render -> mousedown -> mouseup -> mousedown -> mouseup -> dblclick
       const dispatchFullDoubleClick = (clientX, clientY) => {
         els.pileupCanvas.dispatchEvent(
             {type: 'mousemove', clientX, clientY, button: 0, preventDefault() {}});
         context.renderAllCanvases();
         els.pileupCanvas.dispatchEvent(
             {type: 'mousedown', clientX, clientY, button: 0, preventDefault() {}});
         context.window.dispatchEvent(
             {type: 'mouseup', clientX, clientY, button: 0, preventDefault() {}});
         context.renderAllCanvases();
         els.pileupCanvas.dispatchEvent(
             {type: 'mousedown', clientX, clientY, button: 0, preventDefault() {}});
         context.window.dispatchEvent(
             {type: 'mouseup', clientX, clientY, button: 0, preventDefault() {}});
         els.pileupCanvas.dispatchEvent(
             {type: 'dblclick', clientX, clientY, button: 0, preventDefault() {}});
         context.renderAllCanvases();
       };

       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'HG005 Illumina mRNA-seq',
           type: 'bam',
           path: 'gs://bucket/hg005_mrna.bam',
           read_size: 'condensed',
           pair_reads: true,
           show_splice_junctions: true,
           max_height: 130,
         },
         {
           name: 'HG005 Illumina mRNA-seq Coverage',
           type: 'coverage',
           parent: 'HG005 Illumina mRNA-seq',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       // Exact 4 overlapping RBCK1 splice junctions (`chr20:408,400-411,000`)
       const sj789 = {start: 408665, end: 409500, count: 789, fwd_count: 0, rev_count: 789, strand: '-', length: 835};
       const sj146 = {start: 408665, end: 409545, count: 146, fwd_count: 0, rev_count: 146, strand: '-', length: 880};
       const sj985 = {start: 409630, end: 410200, count: 985, fwd_count: 0, rev_count: 985, strand: '-', length: 570};
       const sj79 = {start: 408665, end: 410200, count: 79, fwd_count: 0, rev_count: 79, strand: '-', length: 1535};

       const mkMrnaRead = (name, pos, endPos, spans, refSkips, flag = 99, leftSc = 0) => ({
         read_name: name,
         flag,
         pos,
         end_pos: endPos,
         mapq: 60,
         is_reverse: Boolean(flag & 0x10),
         is_paired: true,
         is_proper_pair: true,
         is_duplicate: false,
         is_supplementary: false,
         insert_size: 300,
         read_len: 150,
         left_soft_clip: leftSc,
         right_soft_clip: 0,
         spans,
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: refSkips,
         sa_tag: null,
         mate_contig: null,
         mate_pos: null,
         aux_tags: {XS: '-'},
         mean_base_qual: 36,
         row: 0,
       });

       // Put 20 canonical `sj789` reads starting earlier (`408550`) so without floating,
       // rows 0..19 would bury `sj146` and `sj79` below the 130px height cap!
       const reads = [];
       for (let i = 0; i < 20; i++) {
         reads.push(mkMrnaRead(
             `canon_${i}`, 408550 + i, 409600 + i,
             [{start: 408550 + i, end: 408665, read_start: 0}, {start: 409500, end: 409600 + i, read_start: 115}],
             [{start: 408665, end: 409500, length: 835}]));
       }
       // Paired fragment supporting `sj146` (`alt146_frag`: R1 spliced + R2 unspliced mate in exon!)
       const rAlt1 = mkMrnaRead(
           'alt146_frag', 408600, 409610,
           [{start: 408600, end: 408665, read_start: 0}, {start: 409545, end: 409610, read_start: 65}],
           [{start: 408665, end: 409545, length: 880}], 99, 6);
       const rAlt2 = mkMrnaRead(
           'alt146_frag', 409615, 409700,
           [{start: 409615, end: 409700, read_start: 0}],
           [], 147, 0);
       // Exon-skipping read supporting `sj79`
       const rSkip79 = mkMrnaRead(
           'skip79_read', 408610, 410280,
           [{start: 408610, end: 408665, read_start: 0}, {start: 410200, end: 410280, read_start: 55}],
           [{start: 408665, end: 410200, length: 1535}], 99, 4);
       reads.push(rAlt1, rAlt2, rSkip79);

       const rbck1Data = {
         contig: 'chr20',
         start_0based: 408399,
         end_0based: 411000,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(2601),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [{
           uri: 'gs://bucket/hg005_mrna.bam',
           sample_name: 'HG005 Illumina mRNA-seq',
           file_name: 'hg005_mrna.bam',
           track_index: 0,
           data: {
             reads,
             coverage: [],
             approx_coverage: [],
             splice_junctions: [sj789, sj146, sj985, sj79],
             total_reads_in_region: reads.length,
             sampled: false,
             reads_skipped_zoom: false,
             max_row: 22,
           },
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 408400;
       state.end = 411000;
       state.viewStart0 = 408399;
       state.viewEnd0 = 411000;
       state.data = rbck1Data;
       context.prepareTracksData(null, rbck1Data);
       context.invalidatePileupCache();
       context.renderAllCanvases();

       let layout = context.computePileupLayout(rbck1Data);
       const covSec = layout.sections.find((s) => s.type === 'coverage');
       assert.ok(covSec && Array.isArray(covSec._renderedSpliceArcs));
       const arc146 = covSec._renderedSpliceArcs.find((a) => a.sj.count === 146);
       assert.ok(arc146 && arc146.showPill);
       const origPillX146 = arc146.pillX;

       const pRect = els.pileupCanvas.getBoundingClientRect();

       // 1. Full real-browser double-click on staggered `[146 (-)]` pill must NOT shift
       //    the pill on hover and MUST activate `state.variantSupportFilter` + float `alt146_frag` to row 0!
       dispatchFullDoubleClick(
           pRect.left + arc146.pillX + arc146.pw / 2,
           pRect.top + arc146.pillY + arc146.ph / 2);
       layout = context.computePileupLayout(rbck1Data);
       const postHoverArc146 = layout.sections.find((s) => s.type === 'coverage')
                                   ._renderedSpliceArcs.find((a) => a.sj.count === 146);
       assert.strictEqual(
           Math.round(postHoverArc146.pillX), Math.round(origPillX146),
           'Hovering/activating Sashimi arc must never jump count pill X position');
       assert.ok(state.variantSupportFilter, 'Expected splice-junction filter active after pill dblclick');
       assert.strictEqual(state.variantSupportFilter.spliceJunction.end, 409545);

       const bamSecAfter146 = layout.sections.find((s) => s.type === 'bam');
       const packed146R1 = bamSecAfter146.track.data.reads.find((r) => r.read_name === 'alt146_frag' && r.ref_skips.length > 0);
       const packed146R2 = bamSecAfter146.track.data.reads.find((r) => r.read_name === 'alt146_frag' && r.ref_skips.length === 0);
       assert.strictEqual(packed146R1.row, 0, 'Supporting spliced read must float to row 0 at top of height-capped BAM track');
       assert.strictEqual(
           context.doesReadSupportActiveVariantFilter(packed146R2, rbck1Data), true,
           'Paired mate sharing row/fragment with supporting spliced read must stay undimmed');

       // 2. Double-clicking the steep rising curve (`t = 0.10`, 2px horizontally off centerline,
       //    far away from any pill) of `sj985` switches filter cleanly to `sj985`!
       const arc985 = layout.sections.find((s) => s.type === 'coverage')
                          ._renderedSpliceArcs.find((a) => a.sj.count === 985);
       const tSteep = 0.10;
       const mt = 1 - tSteep;
       const curveX = mt * mt * arc985.jx1 + 2 * mt * tSteep * arc985.midX + tSteep * tSteep * arc985.jx2;
       const curveY = mt * mt * arc985.barBottom + 2 * mt * tSteep * arc985.ctrlY + tSteep * tSteep * arc985.barBottom;
       dispatchFullDoubleClick(pRect.left + curveX - 2.0, pRect.top + curveY);
       assert.ok(state.variantSupportFilter, 'Expected steep Sashimi curve dblclick to hit arc985');
       assert.strictEqual(state.variantSupportFilter.spliceJunction.start, 409630);

       // 3. Clear by double-clicking off the arc, then double-click directly on a BAM read's
       //    cyan CIGAR `N` skip line (`skip79_read`, even near its left soft-clip!) -> activates `sj79`!
       dispatchFullDoubleClick(pRect.left + state.leftMargin + 15, pRect.top + covSec.startY + 10);
       assert.strictEqual(state.variantSupportFilter, null);

       layout = context.computePileupLayout(rbck1Data);
       const bamSecRestored = layout.sections.find((s) => s.type === 'bam');
       // Ensure skip79_read is within visible scroll window and double-click its cyan intron line
       bamSecRestored.item.maxHeight = 0;
       context.invalidatePileupCache();
       context.renderAllCanvases();
       layout = context.computePileupLayout(rbck1Data);
       const bamSecFull = layout.sections.find((s) => s.type === 'bam');
       const skipReadPacked = bamSecFull.track.data.reads.find((r) => r.read_name === 'skip79_read');
       const proj = context.buildCoordProjector(
           state.leftMargin,
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin);
       const skipClickX = proj.xAfter(408665) + 4; // 4px inside intron right next to left soft-clip!
       const skipClickY = bamSecFull.rowsStartY + skipReadPacked.row * bamSecFull.metrics.rowPitch +
           bamSecFull.metrics.readH / 2 + 2.5; // slightly off row center!
       dispatchFullDoubleClick(pRect.left + skipClickX, pRect.top + skipClickY);
       assert.ok(state.variantSupportFilter, 'Expected BAM cyan CIGAR N skip line dblclick to activate sj79');
       assert.strictEqual(state.variantSupportFilter.spliceJunction.end, 410200);
     });

  it('renders zoomed-out VCF histogram swatch legend for exact SNV/Insertion/Deletion bins, approx TBI bins, and narrow split panes',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'GIAB T2T-Q100 Truth VCF',
           type: 'vcf',
           path: 'gs://bucket/truth.vcf.gz',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const makeBinnedVcfRegion = (bins) => ({
         contig: 'chr20',
         start_0based: 0,
         end_0based: 1000000,
         contig_length: 64444167,
         ref_seq: '',
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [{
           uri: 'gs://bucket/truth.vcf.gz',
           sample_name: 'HG002',
           file_name: 'truth.vcf.gz',
           track_index: 0,
           variants: [],
           bins,
         }],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });

       // 1. Exact stacked SNV / Insertion / Deletion bins on wide single-pane view
       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 1;
       state.end = 1000000;
       state.viewStart0 = 0;
       state.viewEnd0 = 1000000;
       state.data = makeBinnedVcfRegion([
         {
           start: 100000,
           end: 150000,
           count: 14,
           snv_count: 9,
           ins_count: 2,
           del_count: 3,
         },
       ]);
       context.invalidatePileupCache();
       context.renderAllCanvases();

       const exactSvg = context.buildCompositeSnapshotSvg();
       assert.ok(exactSvg.includes('>Calls:<'), 'Expected Calls: title in full VCF histogram legend');
       assert.ok(exactSvg.includes('>SNV<'), 'Expected SNV swatch label in VCF histogram legend');
       assert.ok(exactSvg.includes('>Insertion<'), 'Expected Insertion swatch label in VCF histogram legend');
       assert.ok(exactSvg.includes('>Deletion<'), 'Expected Deletion swatch label in VCF histogram legend');

       // 2. Approx TBI index density bins (`is_approx: true`) render Approx. Calls (~TBI) legend
       state.data = makeBinnedVcfRegion([
         {start: 100000, end: 150000, count: 120, is_approx: true},
       ]);
       context.invalidatePileupCache();
       context.renderAllCanvases();
       const approxSvg = context.buildCompositeSnapshotSvg();
       assert.ok(
           approxSvg.includes('>Approx. Calls (~TBI)<'),
           'Expected Approx. Calls (~TBI) legend in approximate TBI histogram mode');
       assert.strictEqual(
           approxSvg.includes('>Insertion<'), false,
           'Approx TBI histogram must not show Insertion breakdown label');

       // 3. Narrow 4-pane split view condenses legend labels to SNV / Ins / Del without overflowing pane width
       state.data = makeBinnedVcfRegion([
         {
           start: 100000,
           end: 150000,
           count: 14,
           snv_count: 9,
           ins_count: 2,
           del_count: 3,
         },
       ]);
       for (let i = 0; i < 3; i++) {
         context.splitActiveLocusPane();
         state.panes[state.panes.length - 1].data = state.data;
       }
       assert.strictEqual(state.panes.length, 4);
       context.invalidatePileupCache();
       context.renderAllCanvases();
       const narrowSvg = context.buildCompositeSnapshotSvg();
       assert.ok(narrowSvg.includes('>SNV<'), 'Expected SNV label in narrow split-pane legend');
       assert.ok(
           narrowSvg.includes('>Ins<') || narrowSvg.includes('>Insertion<'),
           'Expected Ins/Insertion label in narrow split-pane legend');
       assert.ok(
           narrowSvg.includes('>Del<') || narrowSvg.includes('>Deletion<'),
           'Expected Del/Deletion label in narrow split-pane legend');
     });

  it('formats Inspector Coverage Depth in a compact per-track scroll box matching Insertions and resets cleanly when clearing tracks',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'HG002 PacBio Revio 5mC',
           type: 'bam',
           path: 'gs://bucket/revio.bam',
         },
         {
           name: 'HG002 Illumina NovaSeq PE',
           type: 'bam',
           path: 'gs://bucket/novaseq.bam',
         },
         {
           name: 'HG005 Illumina mRNA-seq',
           type: 'bam',
           path: 'gs://bucket/mrna.bam',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const multiBamData = {
         contig: 'chr20',
         start_0based: 10000100,
         end_0based: 10000200,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(100),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             uri: 'gs://bucket/revio.bam',
             sample_name: 'HG002_revio',
             file_name: 'revio.bam',
             track_index: 0,
             data: {
               reads: [],
               coverage: [{pos: 10000110, depth: 49, a: 49, c: 0, g: 0, t: 0}],
               approx_coverage: [],
             },
           },
           {
             uri: 'gs://bucket/novaseq.bam',
             sample_name: 'HG002_novaseq',
             file_name: 'novaseq.bam',
             track_index: 1,
             data: {
               reads: [],
               coverage: [{pos: 10000110, depth: 45, a: 45, c: 0, g: 0, t: 0}],
               approx_coverage: [],
             },
           },
           {
             uri: 'gs://bucket/mrna.bam',
             sample_name: 'HG005_mrna',
             file_name: 'mrna.bam',
             track_index: 2,
             data: {
               reads: [],
               coverage: [{pos: 10000110, depth: 0, a: 0, c: 0, g: 0, t: 0}],
               approx_coverage: [],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 10000101;
       state.end = 10000200;
       state.viewStart0 = 10000100;
       state.viewEnd0 = 10000200;
       state.data = multiBamData;
       state.hoverCoverage = {track: multiBamData.bam_tracks[1]};

       context.updateCursorInspector(10000110);
       assert.strictEqual(els.inspDepth.textContent, '3 tracks');
       assert.strictEqual(els.inspDepthBox.classList.contains('hidden'), false);
       assert.strictEqual(els.inspDepthBox.classList.contains('indel-scroll-box'), true);

       const rows = Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       const trackSpans =
           Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-track'));
       const valSpans =
           Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-val'));
       assert.strictEqual(rows.length, 3);
       assert.strictEqual(trackSpans.length, 3);
       assert.strictEqual(valSpans.length, 3);
       assert.strictEqual(trackSpans[0].textContent, 'HG002 PacBio Revio 5mC');
       assert.strictEqual(valSpans[0].textContent, '49x');
       assert.strictEqual(
           trackSpans[1].textContent, 'HG002 Illumina NovaSeq PE');
       assert.strictEqual(valSpans[1].textContent, '45x');
       assert.strictEqual(
           rows[1].classList.contains('is-active-track'), true,
           'Hovered track row must receive .is-active-track highlight');
       assert.strictEqual(trackSpans[2].textContent, 'HG005 Illumina mRNA-seq');
       assert.strictEqual(valSpans[2].textContent, '0x');
       assert.strictEqual(valSpans[2].classList.contains('is-zero'), true);

       // Clearing all tracks hides `#insp-depth-box` and resets `#insp-depth` even when `hoverBase0 === null`
       state.hoverBase0 = null;
       context.clearAllTracks();
       assert.strictEqual(els.inspDepthBox.classList.contains('hidden'), true);
       assert.strictEqual(els.inspDepthBox.innerHTML, '');
       assert.strictEqual(els.inspDepth.textContent, '0x');
     });

  it('shows SAM Aux Tag and VCF INFO/FORMAT field hover descriptions from file headers and specification dictionaries',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const win = context.window;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const testData = {
         contig: 'chr20',
         start_0based: 10000100,
         end_0based: 10000200,
         contig_length: 64444167,
         ref_seq: 'A'.repeat(100),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             uri: 'gs://bucket/revio.bam',
             resolved_path: 'gs://bucket/revio.bam',
             sample_name: 'HG002',
             file_name: 'revio.bam',
             track_index: 0,
             rg_headers: {
               rg_hifi_1: 'SM=HG002 · PL=PACBIO · PM=REVIO',
             },
             pg_headers: {
               pbmm2: 'PN=pbmm2 · VN=1.13.1',
             },
             data: {
               reads: [
                 {
                   read_name: 'm84011_read_1',
                   pos: 10000105,
                   end_pos: 10000185,
                   read_len: 80,
                   mapq: 60,
                   flag: 0,
                   is_reverse: false,
                   haplotype: 1,
                   spans: [[10000105, 10000185]],
                   mismatches: [],
                   insertions: [],
                   deletions: [],
                   ref_skips: [],
                   aux_tags: {
                     HP: '1',
                     NM: '2',
                     de: '0.0012',
                     RG: 'rg_hifi_1',
                     PG: 'pbmm2',
                     sm: '98.4',
                     SM: '60',
                     Z9: 'custom_val',
                   },
                 },
               ],
               coverage: [],
               approx_coverage: [],
             },
           },
         ],
         vcf_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/calls.vcf.gz',
             resolved_path: 'gs://bucket/calls.vcf.gz',
             file_name: 'calls.vcf.gz',
             sample_name: 'HG002',
             has_qual: true,
             filter_ids: ['PASS'],
             info_schema: [
               {
                 id: 'CUSTOM_SCORE',
                 number: '1',
                 field_type: 'Float',
                 description: 'Custom model somatic confidence from VCF header',
                 observed_values: [],
               },
               {
                 id: 'DP',
                 number: '1',
                 field_type: 'Integer',
                 description: '',
                 observed_values: [],
               },
             ],
             format_schema: [
               {
                 id: 'GQ',
                 number: '1',
                 field_type: 'Integer',
                 description: 'Header-defined Phred genotype quality',
                 observed_values: [],
               },
             ],
             variants: [
               {
                 chrom: 'chr20',
                 pos: 10000120,
                 end_pos: 10000121,
                 vcf_pos: 10000121,
                 id: 'rs999',
                 ref_allele: 'A',
                 alt_allele: 'G',
                 qual: '55.0',
                 filter: 'PASS',
                 variant_type: 'SNV',
                 genotype: '0/1',
                 info_fields: {
                   CUSTOM_SCORE: '0.991',
                   DP: '48',
                   MQRankSum: '-0.42',
                   SOMATIC: 'true',
                 },
                 format_fields: {
                   GQ: '52',
                   AD: '24,24',
                 },
               },
             ],
             bins: [],
           },
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       state.contig = 'chr20';
       state.data = testData;

       // 1. Read Inspector SAM Aux Tags: spec descriptions, case-sensitive `sm` vs `SM`, `@RG`/`@PG` header summaries, and unknown custom tags
       state.selectedItem = {
         type: 'read',
         data: testData.bam_tracks[0].data.reads[0],
       };
       context.renderSelectionCard(testData);
       const samPills =
           Array.from(els.selectionDetails.querySelectorAll('.aux-tag-pill'));
       assert.strictEqual(samPills.length, 8);

       const pillByTextPrefix = (prefix) =>
           samPills.find((p) => p.textContent.startsWith(prefix));

       const hpPill = pillByTextPrefix('HP:');
       assert.ok(hpPill, 'Expected HP SAM Aux Tag pill');
       assert.strictEqual(hpPill.classList.contains('has-field-desc'), true);
       assert.ok(hpPill.getAttribute('data-tip-desc').includes('Haplotype'));

       const rgPill = pillByTextPrefix('RG:');
       assert.ok(rgPill, 'Expected RG SAM Aux Tag pill');
       assert.strictEqual(rgPill.getAttribute('data-tip-badge'), 'SAM Spec + Header');
       assert.ok(rgPill.getAttribute('data-tip-hdr').includes('SM=HG002'));
       assert.ok(rgPill.getAttribute('data-tip-hdr').includes('PM=REVIO'));

       const pgPill = pillByTextPrefix('PG:');
       assert.ok(pgPill, 'Expected PG SAM Aux Tag pill');
       assert.ok(pgPill.getAttribute('data-tip-hdr').includes('PN=pbmm2'));

       // Case-sensitive distinction: lowercase `sm` (ONT signal midpoint) vs uppercase `SM` (Template-independent MAPQ)
       const lowerSmPill = pillByTextPrefix('sm:');
       const upperSmPill = pillByTextPrefix('SM:');
       assert.notStrictEqual(
           lowerSmPill.getAttribute('data-tip-desc'),
           upperSmPill.getAttribute('data-tip-desc'));
       assert.ok(lowerSmPill.getAttribute('data-tip-desc').includes('Nanopore'));
       assert.ok(
           upperSmPill.getAttribute('data-tip-desc').includes('mapping quality'));

       // Unknown custom `Z9` tag does not invent a fake spec description
       const z9Pill = pillByTextPrefix('Z9:');
       assert.strictEqual(z9Pill.classList.contains('has-field-desc'), false);
       assert.strictEqual(z9Pill.getAttribute('data-tip-desc'), '');

       // Hovering a pill opens `#field-meta-tooltip`; mouseout hides it
       assert.strictEqual(els.fieldMetaTooltip.classList.contains('hidden'), true);
       win.dispatchEvent({type: 'mouseover', target: rgPill});
       assert.strictEqual(els.fieldMetaTooltip.classList.contains('hidden'), false);
       assert.ok(els.fieldMetaTooltip.innerHTML.includes('SAM Tag RG'));
       assert.ok(els.fieldMetaTooltip.innerHTML.includes('SM=HG002'));
       win.dispatchEvent({type: 'mouseout', target: rgPill, relatedTarget: null});
       assert.strictEqual(els.fieldMetaTooltip.classList.contains('hidden'), true);

       // 2. Variant Inspector FORMAT & INFO Fields: VCF header schema takes priority over VCF spec fallback
       state.selectedItem = {
         type: 'variant',
         data: testData.vcf_tracks[0].variants[0],
       };
       context.renderSelectionCard(testData);
       const vcfPills =
           Array.from(els.selectionDetails.querySelectorAll('.aux-tag-pill'));
       const findVcfPill = (key) => vcfPills.find(
           (p) => p.textContent === key || p.textContent.startsWith(`${key}=`));

       const customInfoPill = findVcfPill('CUSTOM_SCORE');
       assert.ok(customInfoPill, 'Expected CUSTOM_SCORE INFO pill');
       assert.strictEqual(
           customInfoPill.getAttribute('data-tip-desc'),
           'Custom model somatic confidence from VCF header');
       assert.ok(
           customInfoPill.getAttribute('data-tip-badge').includes('VCF Header'));

       // `DP` had an empty description in `info_schema`, so it falls back to `WELL_KNOWN_VCF_INFO_META.DP` (`VCF Spec`)
       const dpInfoPill = findVcfPill('DP');
       assert.ok(dpInfoPill.getAttribute('data-tip-desc').includes('Combined read depth'));
       assert.ok(dpInfoPill.getAttribute('data-tip-badge').includes('VCF Spec'));

       // `MQRankSum` was not in `info_schema` at all, so it resolves from the expanded VCF dictionary
       const mqRankSumPill = findVcfPill('MQRankSum');
       assert.ok(mqRankSumPill.getAttribute('data-tip-desc').includes('Wilcoxon'));

       // `GQ` in FORMAT uses custom VCF header description; `AD` in FORMAT falls back to VCF spec
       const gqFmtPill = findVcfPill('GQ');
       assert.strictEqual(
           gqFmtPill.getAttribute('data-tip-desc'),
           'Header-defined Phred genotype quality');
       assert.ok(gqFmtPill.getAttribute('data-tip-badge').includes('VCF Header'));

       const adFmtPill = findVcfPill('AD');
       assert.ok(adFmtPill.getAttribute('data-tip-desc').includes('Allelic depths'));
       assert.ok(adFmtPill.getAttribute('data-tip-badge').includes('VCF Spec'));
     });
});

describe('Chromosome Cytoband Ideogram Staining & Reference Resolution', () => {
  it('renders Giemsa bands, centromere triangles, active gutter band, hover callouts, vector SVG export, and custom cytoband YAML overrides',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const win = context.window;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       // 1. No bundled third-party cytoband tables; all 5 assemblies have remote URLs
       assert.strictEqual(appJsSource.includes('BUNDLED_CYTOBAND_TABLES'), false);
       for (const asm of ['GRCh38', 'GRCh37', 'CHM13v2.0', 'GRCm39', 'GRCm38']) {
         assert.ok(
             win.REMOTE_CYTOBAND_URLS[asm] &&
                 win.REMOTE_CYTOBAND_URLS[asm].startsWith('https://'),
             `Missing remote cytoband URL for ${asm}`);
       }

       // Synthetic UCSC/T2T cytoband fixtures (gzipped for GRCh38, plain text for CHM13v2.0/GRCm39)
       const grch38Fixture = [
         'chr20	0	5200000	p13	gneg',
         'chr20	5200000	9300000	p12.3	gpos50',
         'chr20	9300000	12200000	p12.2	gneg',
         'chr20	12200000	17900000	p12.1	gpos75',
         'chr20	17900000	26400000	p11.21	gneg',
         'chr20	26400000	28100000	p11.1	acen',
         'chr20	28100000	30000000	q11.1	acen',
         'chr20	30000000	64444167	q13.33	gpos25',
         'chrUn_gl000220	0	1000		gneg',
       ].join('\n');
       const chm13Fixture = [
         'chr20	0	20000000	p13	gneg',
         'chr20	20000000	30000000	p11.1	acen',
         'chr20	30000000	66210255	q13.33	gpos50',
       ].join('\n');
       const grcm39Fixture = [
         'chr1	0	50000000	qA1	gpos50',
         'chr1	50000000	195154279	qH6	gneg',
       ].join('\n');
       const grch38Gz = zlib.gzipSync(Buffer.from(grch38Fixture, 'utf8'));
       const fetchedUrls = [];
       context.fetch = context.window.fetch = async (url) => {
         const u = String(url);
         fetchedUrls.push(u);
         if (u === win.REMOTE_CYTOBAND_URLS.GRCh38) {
           return {
             ok: true,
             status: 200,
             arrayBuffer: async () => grch38Gz.buffer.slice(
                 grch38Gz.byteOffset, grch38Gz.byteOffset + grch38Gz.byteLength),
           };
         }
         if (u === win.REMOTE_CYTOBAND_URLS['CHM13v2.0']) {
           return {
             ok: true,
             status: 200,
             arrayBuffer: async () => new TextEncoder().encode(chm13Fixture).buffer,
           };
         }
         if (u === win.REMOTE_CYTOBAND_URLS.GRCm39) {
           return {
             ok: true,
             status: 200,
             text: async () => grcm39Fixture,
           };
         }
         return {ok: false, status: 404, text: async () => ''};
       };

       assert.strictEqual(await win.ensureCytobandsLoaded('GRCh38', true), true);
       assert.strictEqual(await win.ensureCytobandsLoaded('CHM13v2.0', true), true);
       assert.strictEqual(await win.ensureCytobandsLoaded('GRCm39', true), true);
       assert.ok(
           context.localStorage.getItem('spindle.cytobands.v1.GRCh38'),
           'Expected GRCh38 cytobands cached in localStorage');

       // A second session seeded with localStorage resolves GRCh38 synchronously with 0 fetches
       const env2 = createBrowserEnv();
       env2.context.localStorage.setItem(
           'spindle.cytobands.v1.GRCh38',
           context.localStorage.getItem('spindle.cytobands.v1.GRCh38'));
       let env2Fetches = 0;
       env2.context.fetch = env2.context.window.fetch = async () => {
         env2Fetches++;
         return {ok: false, status: 500, text: async () => ''};
       };
       const cachedInfo = env2.context.window.resolveActiveCytobands({
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
       });
       assert.strictEqual(cachedInfo.bands.length, 8);
       assert.strictEqual(env2Fetches, 0);

       // Post-fetch redraw + online-event recovery: a transient failure sets a
       // cooldown, an `online` event clears it, and resolving the fetch invokes
       // `scheduleRender()` so the overview canvas paints the fetched bands.
       const env3 = createBrowserEnv();
       await new Promise((r) => setTimeout(r, 20));
       let failOnce = true;
       env3.context.fetch = env3.context.window.fetch = async (url) => {
         if (String(url) !== env3.context.window.REMOTE_CYTOBAND_URLS.GRCh38) {
           return {ok: false, status: 404, text: async () => ''};
         }
         if (failOnce) {
           failOnce = false;
           return {ok: false, status: 503, text: async () => ''};
         }
         return {
           ok: true,
           status: 200,
           arrayBuffer: async () => grch38Gz.buffer.slice(
               grch38Gz.byteOffset, grch38Gz.byteOffset + grch38Gz.byteLength),
         };
       };
       env3.exports.state.contig = 'chr20';
       env3.exports.state.start = 10002130;
       env3.exports.state.end = 10002360;
       env3.exports.state.viewStart0 = 10002129;
       env3.exports.state.viewEnd0 = 10002360;
       env3.exports.state.showCytobands = true;
       env3.exports.state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
         start: 10002130,
         end: 10002360,
         start_0based: 10002129,
         end_0based: 10002360,
         ref_seq: 'A'.repeat(231),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       assert.strictEqual(
           await env3.context.window.ensureCytobandsLoaded('GRCh38', true),
           false);
       // Cooldown prevents immediate retry while offline
       assert.strictEqual(
           await env3.context.window.ensureCytobandsLoaded('GRCh38'),
           false);
       // Browser `online` event clears the cooldown and triggers redraw + fetch
       const ovCtx3 = env3.exports.els.overviewCanvas.getContext('2d');
       ovCtx3.ops = [];
       env3.context.window.dispatchEvent({type: 'online'});
       await new Promise((r) => setTimeout(r, 40));
       const drawnTexts3 =
           ovCtx3.ops.filter((op) => op[0] === 'fillText').map((op) => op[1]);
       assert.ok(
           drawnTexts3.some((txt) => txt.includes('20p12.2')),
           `Expected post-fetch redraw to paint 20p12.2, got: ${
               drawnTexts3.join(' | ')}`);

       // 2. Chromosome naming aliases (`chr20`, `20`, RefSeq/GenBank accessions) all resolve identically
       for (const alias of ['chr20', '20', 'NC_000020.11']) {
         const info = win.resolveActiveCytobands({
           contig: alias,
           contig_length: 64444167,
           ref_assembly: 'GRCh38',
         });
         assert.strictEqual(info.bands.length, 8, `Expected chr20 bands for ${alias}`);
         assert.ok(info.bands.some((b) => b.stain === 'acen'));
       }
       assert.strictEqual(
           win.resolveActiveCytobands({
                contig: 'CP068258.2',
                contig_length: 66210255,
                ref_assembly: 'CHM13v2.0',
              })
               .bands.length,
           3);
       assert.strictEqual(
           win.resolveActiveCytobands({
                contig: 'NC_000067.7',
                contig_length: 195154279,
                ref_assembly: 'GRCm39',
              })
               .bands.length,
           2);

       // Unbanded assemblies (`WBcel235`, `sacCer3`, `dm6`) and `chrM` cleanly return `[]`
       for (const [asm, contig] of [
                ['WBcel235', 'chrI'],
                ['sacCer3', 'chrI'],
                ['dm6', 'chr2L'],
                ['GRCh38', 'chrM'],
       ]) {
         const unbanded = win.resolveActiveCytobands({
           contig,
           contig_length: 15000000,
           ref_assembly: asm,
         });
         assert.strictEqual(unbanded.bands.length, 0);
       }

       // 3. Overview canvas renders Giemsa bands, opposing red `acen` centromere triangles, and active band `20p12.2` in the gutter
       const chr20Data = {
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
         start: 10002130,
         end: 10002360,
         start_0based: 10002129,
         end_0based: 10002360,
         ref_seq: 'A'.repeat(231),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       state.contig = 'chr20';
       state.start = 10002130;
       state.end = 10002360;
       state.viewStart0 = 10002129;
       state.viewEnd0 = 10002360;
       state.data = chr20Data;

       const ovCtx = els.overviewCanvas.getContext('2d');
       ovCtx.recordPaths = true;
       ovCtx.ops = [];
       ovCtx.filledPaths = [];
       context.renderOverviewCanvas();

       const gutterTexts =
           ovCtx.ops.filter((op) => op[0] === 'fillText').map((op) => op[1]);
       assert.ok(
           gutterTexts.includes('20p12.2'),
           `Expected active cytogenetic band '20p12.2' in gutter, got: ${
               gutterTexts.join(', ')}`);

       const acenPaths = (ovCtx.filledPaths || []).filter(
           (p) => p.fillStyle === '#dc2626' || p.fillStyle === '#ef4444');
       assert.strictEqual(
           acenPaths.length, 2,
           'Expected 2 opposing red acen centromere triangle paths on chr20');

       // Hovering over the chromosome ideogram bar (`y = 14`) populates `state.hoverCytoband` and draws callout pill
       const left = state.leftMargin;
       const rect = els.overviewCanvas.getBoundingClientRect();
       const plotW = Math.max(100, rect.width - left - state.rightMargin);
       const hoverX = left + (15000000 / 64444167) * plotW;
       context.handleCanvasMouseMove(
           {clientX: rect.left + hoverX, clientY: rect.top + 14}, false);
       assert.ok(state.hoverCytoband && state.hoverCytoband.band);
       assert.strictEqual(state.hoverCytoband.band.name, 'p12.1');

       ovCtx.ops = [];
       context.renderOverviewCanvas();
       const hoverTexts =
           ovCtx.ops.filter((op) => op[0] === 'fillText').map((op) => op[1]);
       assert.ok(
           hoverTexts.some((t) => t.includes('20p12.1') && t.includes('gpos75')),
           `Expected hover callout for 20p12.1 · gpos75, got: ${
               hoverTexts.join(' | ')}`);

       // Vector SVG snapshot export includes vector ideogram paths without baking in transient hover callouts
       const svgMarkup = context.buildCompositeSnapshotSvg();
       assert.ok(svgMarkup.includes('#dc2626') || svgMarkup.includes('#ef4444'));
       assert.ok(svgMarkup.includes('20p12.2'));
       assert.strictEqual(svgMarkup.includes('20p12.1 · gpos75'), false);

       // 4. Custom `cytoband:` YAML / response override takes precedence and round-trips through YAML & Share URLs
       context.applyTracksYamlConfig({
         fasta_uri: 'https://example.org/custom.fa',
         cytoband_uri: 'https://example.org/custom_cytoBand.txt.gz',
         tracks: [],
       });
       assert.strictEqual(
           state.cytobandUri, 'https://example.org/custom_cytoBand.txt.gz');
       const shareObj = context.buildStatelessShareState();
       assert.strictEqual(
           shareObj.cb, 'https://example.org/custom_cytoBand.txt.gz');

       const customOverrideInfo = win.resolveActiveCytobands({
         contig: 'scaffold_1',
         contig_length: 10000000,
         ref_assembly: null,
         cytobands: [
           {
             chrom: 'scaffold_1',
             start: 0,
             end: 5000000,
             name: 'p1',
             stain: 'gpos50',
           },
           {
             chrom: 'scaffold_1',
             start: 5000000,
             end: 10000000,
             name: 'q1',
             stain: 'acen',
           },
         ],
       });
       assert.strictEqual(customOverrideInfo.bands.length, 2);
       assert.strictEqual(customOverrideInfo.bands[0].name, 'p1');
       assert.strictEqual(customOverrideInfo.bands[1].stain, 'acen');
     });

  it('draws the ruler cytoband strip and contig length, and toggles cytoband staining via the gutter pill, context menu, YAML, and Share URLs',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, createdBlobUrls} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       context.localStorage.setItem(
           'spindle.cytobands.v1.GRCh38',
           JSON.stringify({
             '20': '5200000:p13:0;4100000:p12.3:3;2900000:p12.2:0;' +
                 '5700000:p12.1:5;8500000:p11.21:0;1700000:p11.1:a;' +
                 '1900000:q11.1:a;34444167:q13.33:1',
           }));

       state.contig = 'chr20';
       state.start = 10002130;
       state.end = 10002360;
       state.viewStart0 = 10002129;
       state.viewEnd0 = 10002360;
       state.showCytobands = true;
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
         start: 10002130,
         end: 10002360,
         start_0based: 10002129,
         end_0based: 10002360,
         ref_seq: 'A'.repeat(231),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       const ovCtx = els.overviewCanvas.getContext('2d');
       ovCtx.recordPaths = true;
       const renderOverview = () => {
         ovCtx.ops = [];
         ovCtx.filledPaths = [];
         context.renderOverviewCanvas();
         return {
           texts: ovCtx.ops.filter((op) => op[0] === 'fillText')
                      .map((op) => op[1]),
           stripRects: ovCtx.ops.filter(
               (op) => op[0] === 'fillRect' && op[2] === 29 && op[4] === 4),
           pillBands: ovCtx.ops.filter(
               (op) => op[0] === 'fillRect' && op[1] === 8 && op[2] === 7 &&
                   op[4] === 4),
           acenPaths: (ovCtx.filledPaths || [])
                          .filter(
                              (p) => p.fillStyle === '#dc2626' ||
                                  p.fillStyle === '#ef4444'),
         };
       };

       // Staining on: ruler strip, active band, and full contig length.
       const shown = renderOverview();
       assert.ok(
           shown.stripRects.length >= 1,
           'Expected a cytoband color strip at the top of the ruler');
       assert.ok(shown.texts.includes('20p12.2'));
       // Next to a band label the length uses its compact form to fit.
       assert.ok(
           shown.texts.includes('64.4M') || shown.texts.includes('64.44 Mb'),
           `Expected full contig length in gutter, got: ${
               shown.texts.join(', ')}`);
       assert.strictEqual(shown.acenPaths.length, 2);
       // The pill previews the mode a click switches to: hollow bar now.
       assert.strictEqual(shown.pillBands.length, 0);

       // Hovering the gutter pill arms the toggle.
       const rect = els.overviewCanvas.getBoundingClientRect();
       context.handleCanvasMouseMove(
           {clientX: rect.left + 14, clientY: rect.top + 8}, false);
       assert.strictEqual(state.hoverCytobandToggle, true);

       // Staining off: plain bar, no strip or band label, length stays.
       assert.strictEqual(context.toggleShowCytobands(), false);
       const hidden = renderOverview();
       assert.strictEqual(hidden.stripRects.length, 0);
       assert.strictEqual(hidden.texts.includes('20p12.2'), false);
       assert.ok(
           hidden.texts.includes('64.44 Mb'),
           `Expected full contig length in gutter, got: ${
               hidden.texts.join(', ')}`);
       assert.strictEqual(hidden.acenPaths.length, 0);
       assert.strictEqual(
           hidden.pillBands.length, 1,
           'Expected the banded chromosome icon while staining is off');

       const left = state.leftMargin;
       const plotW = Math.max(100, rect.width - left - state.rightMargin);
       context.handleCanvasMouseMove(
           {
             clientX: rect.left + left + (15000000 / 64444167) * plotW,
             clientY: rect.top + 14,
           },
           false);
       assert.strictEqual(state.hoverCytoband, null);

       // Hidden state round-trips through Share URLs and YAML export.
       assert.strictEqual(context.buildStatelessShareState().vw.cyb, 0);
       createdBlobUrls.length = 0;
       context.exportCurrentTracksYaml();
       const exportedYaml =
           await createdBlobUrls[createdBlobUrls.length - 1].text();
       assert.ok(exportedYaml.includes('show_cytobands: false'));

       // The ideogram context menu offers the same toggle.
       context.openIdeogramContextMenu(10, 10);
       assert.ok(
           els.trackContextMenu.innerHTML.includes('Show cytoband staining'));

       context.applyViewConfigSection({show_cytobands: true});
       assert.strictEqual(state.showCytobands, true);
       assert.strictEqual(
           context.buildStatelessShareState().vw.cyb, undefined);
       assert.ok(renderOverview().stripRects.length >= 1);
     });

  it('renders individual reference bases as soon as one base spans at least one pixel',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const rect = els.overviewCanvas.getBoundingClientRect();
       const plotW =
           Math.max(100, rect.width - state.leftMargin - state.rightMargin);
       const bufStart0 = 10000000;
       const bufLen = Math.ceil(plotW * 2);
       const ovCtx = els.overviewCanvas.getContext('2d');

       const renderAtSpan = (spanBp) => {
         state.contig = 'chr20';
         state.start = bufStart0 + 1;
         state.end = bufStart0 + spanBp;
         state.viewStart0 = bufStart0;
         state.viewEnd0 = bufStart0 + spanBp;
         state.data = {
           contig: 'chr20',
           contig_length: 64444167,
           ref_assembly: 'GRCh38',
           start: bufStart0 + 1,
           end: bufStart0 + bufLen,
           start_0based: bufStart0,
           end_0based: bufStart0 + bufLen,
           ref_seq: 'ACGT'.repeat(Math.ceil(bufLen / 4)).slice(0, bufLen),
           contigs: [{name: 'chr20', length: 64444167}],
           bam_tracks: [],
           vcf_tracks: [],
           bed_tracks: [],
           bigwig_tracks: [],
           bedpe_tracks: [],
           seg_tracks: [],
           pangenome_tracks: [],
           warnings: [],
         };
         ovCtx.ops = [];
         context.renderOverviewCanvas();
         return {
           // Zoomed-out base bars are drawn at `refY + 5 = 63` with `h = 12`.
           baseBars: ovCtx.ops.filter(
               (op) => op[0] === 'fillRect' && op[2] === 63 && op[4] === 12),
           hints: ovCtx.ops.filter(
               (op) => op[0] === 'fillText' &&
                   String(op[1]).startsWith('Zoom in (<')),
         };
       };

       // ~1.25 px per base (previously hidden below 2.5 px per base).
       const spanShown = Math.floor(plotW / 1.25);
       const shown = renderAtSpan(spanShown);
       assert.ok(
           shown.baseBars.length >= spanShown,
           `Expected >= ${spanShown} reference base bars at ~1.25 px/bp, got ${
               shown.baseBars.length}`);
       assert.strictEqual(shown.hints.length, 0);

       // Below 1 px per base the bases are replaced by the zoom hint.
       const hidden = renderAtSpan(Math.ceil(plotW * 1.25));
       assert.strictEqual(hidden.baseBars.length, 0);
       assert.strictEqual(hidden.hints.length, 1);
     });

  it('keeps BAM read rows fixed when a pan drag starts and ends after a buffer refresh',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       // Deterministic paired 150 bp reads at ~35x with mixed haplotypes.
       let seed = 12345;
       const rnd = () => {
         seed = (seed * 1103515245 + 12345) & 0x7fffffff;
         return seed / 0x7fffffff;
       };
       const lo = 9990000;
       const hi = 10010000;
       const allReads = [];
       const nTemplates = Math.floor(((hi - lo) * 35) / 300);
       for (let i = 0; i < nTemplates; i++) {
         const p1 = lo + Math.floor(rnd() * (hi - lo - 600));
         const tlen = 300 + Math.floor(rnd() * 250);
         const p2 = p1 + tlen - 150;
         const hp = [1, 2, null][Math.floor(rnd() * 3)];
         const mk = (pos, flag, matePos, isRev) => ({
           read_name: `tpl${p1}_${i}`,
           pos,
           end_pos: pos + 150,
           flag,
           mapq: 60,
           is_reverse: isRev,
           is_paired: true,
           is_proper_pair: true,
           mate_pos: matePos,
           mate_contig: '',
           insert_size: isRev ? -tlen : tlen,
           haplotype: hp,
           cigar: '150M',
           spans: [{start: pos, end: pos + 150, read_start: 0}],
           mismatches: [],
           insertions: [],
           deletions: [],
           ref_skips: [],
           aux_tags: {},
           row: 0,
         });
         allReads.push(mk(p1, 99, p2, false), mk(p2, 147, p1, true));
       }
       allReads.sort((a, b) => a.pos - b.pos);

       const uri = 'https://example.org/pan_rows.bam';
       const mkData = (bufStart0, bufEnd0) => ({
         contig: 'chr20',
         contig_length: 64444167,
         start: bufStart0 + 1,
         end: bufEnd0,
         start_0based: bufStart0,
         end_0based: bufEnd0,
         ref_seq: '',
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [{
           track_index: 0,
           uri,
           file_name: 'pan_rows.bam',
           sample_name: 'S',
           _bufStart0: bufStart0,
           _bufEnd0: bufEnd0,
           _fetchedVisSpan: 172,
           _configuredMaxReads: 50000,
           data: {
             reads: allReads
                        .filter((r) => r.end_pos > bufStart0 && r.pos < bufEnd0)
                        .map((r) => ({...r})),
             sampled: false,
           },
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });

       state.trackList = [{
         id: 'bam-pan',
         name: 'S',
         type: 'bam',
         path: uri,
         hidden: false,
         colorMode: 'haplotype',
         groupBy: 'haplotype',
         sortBy: 'start',
         readSize: 'normal',
         pairReads: true,
         maxReads: 50000,
         maxHeight: 500,
       }];
       const item = state.trackList[0];
       state.contig = 'chr20';
       const setView = (s0) => {
         state.viewStart0 = s0;
         state.viewEnd0 = s0 + 172;
         state.start = s0 + 1;
         state.end = s0 + 172;
       };
       const visibleRows = (data) => {
         const view = context.window.getPackedBamTrackForItem(
             data.bam_tracks[0], item, null, data);
         const rows = new Map();
         for (const r of view.data.reads) {
           if (r.end_pos <= state.viewStart0 || r.pos >= state.viewEnd0) {
             continue;
           }
           rows.set(`${r.read_name}|${r.pos}|${r.flag}`, r.row);
         }
         return rows;
       };
       const countMoved = (a, b) => {
         let moved = 0;
         for (const [k, row] of a) {
           if (b.has(k) && b.get(k) !== row) moved++;
         }
         return moved;
       };
       const assertStableAcrossDrag = (label, data) => {
         state.dragState = null;
         const atRest = visibleRows(data);
         assert.ok(atRest.size >= 20, `${label}: expected on-screen reads`);
         state.dragState = {active: true, moved: true};
         const dragging = visibleRows(data);
         state.dragState = null;
         const released = visibleRows(data);
         assert.strictEqual(
             countMoved(atRest, dragging), 0,
             `${label}: reads changed row when the drag started`);
         assert.strictEqual(
             countMoved(dragging, released), 0,
             `${label}: reads changed row when the drag ended`);
       };

       // Fresh load.
       setView(10000000);
       const d1 = mkData(10000000 - 430, 10000172 + 430);
       context.prepareTracksData(null, d1);
       state.data = d1;
       assertStableAcrossDrag('fresh load', d1);

       // Buffer refresh arriving in the middle of a pan drag.
       state.dragState = {active: true, moved: true};
       setView(10000300);
       const d2 = mkData(10000300 - 430, 10000472 + 430);
       context.prepareTracksData(d1, d2);
       state.data = d2;
       state.dragState = null;
       assertStableAcrossDrag('after a refresh during a pan', d2);

       // Buffer refresh arriving at rest.
       setView(10000600);
       const d3 = mkData(10000600 - 430, 10000772 + 430);
       context.prepareTracksData(d2, d3);
       state.data = d3;
       assertStableAcrossDrag('after a refresh at rest', d3);
     });

  it('shows Base @ Cursor as three labelled cells and replaces Allele Counts with a zoom hint when reference bases are hidden',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const bufStart0 = 10000000;
       const bufLen = 4000;
       const read = {
         read_name: 'readA',
         pos: bufStart0 + 100,
         end_pos: bufStart0 + 250,
         flag: 0,
         mapq: 60,
         is_reverse: false,
         cigar: '150M',
         cigar_summary: '150M',
         read_len: 150,
         mean_base_qual: 36,
         aligned_quals: new Array(150).fill(31),
         spans: [{start: bufStart0 + 100, end: bufStart0 + 250, read_start: 0}],
         mismatches: [],
         insertions: [],
         deletions: [],
         ref_skips: [],
         aux_tags: {},
         _trackIndex: 0,
       };
       const coverage = [];
       for (let i = 0; i < bufLen; i++) {
         coverage.push({pos: bufStart0 + i, depth: 30, a: 30, mean_qual: 35});
       }
       state.contig = 'chr20';
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: bufStart0 + 1,
         end: bufStart0 + bufLen,
         start_0based: bufStart0,
         end_0based: bufStart0 + bufLen,
         ref_seq: 'A'.repeat(bufLen),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [{
           track_index: 0,
           uri: 'https://example.org/sample.bam',
           file_name: 'sample.bam',
           sample_name: 'S',
           data: {reads: [read], coverage},
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       const setSpan = (spanBp) => {
         state.viewStart0 = bufStart0 + 100;
         state.viewEnd0 = bufStart0 + 100 + spanBp;
         state.start = state.viewStart0 + 1;
         state.end = state.viewEnd0;
       };
       const cellTexts = () => {
         const html = els.inspBaseQual.innerHTML;
         const vals = [...html.matchAll(
                           /class="insp-base-cell-val">([^<]*)</g)].map(
             (m) => m[1]);
         const labels = [...html.matchAll(
                             /class="insp-base-cell-label">([^<]*)</g)].map(
             (m) => m[1]);
         return {vals, labels};
       };
       state.hoverRead = read;

       // Zoomed in (100 bp): per-base quality, column mean, and allele counts.
       setSpan(100);
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), true);
       context.updateCursorInspector(bufStart0 + 120);
       let cells = cellTexts();
       assert.deepStrictEqual(cells.vals, ['A (Match)', 'Q31', 'Q35']);
       assert.deepStrictEqual(
           cells.labels, ['Read Base', 'Base Q', 'Column Mean Q']);
       assert.ok(els.inspAlleles.innerHTML.includes('>30<'));
       assert.strictEqual(
           els.inspAlleles.innerHTML.includes('Zoom in to see allele counts'),
           false);

       // Past 250 bp but with reference bases still visible, Base Q is still
       // the per-base quality.
       setSpan(400);
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), true);
       assert.ok(context.window.getMaxPerBaseQualSpanBp() >= 400);
       context.updateCursorInspector(bufStart0 + 120);
       cells = cellTexts();
       assert.deepStrictEqual(cells.vals, ['A (Match)', 'Q31', 'Q35']);
       assert.deepStrictEqual(
           cells.labels, ['Read Base', 'Base Q', 'Column Mean Q']);
       assert.strictEqual(
           context.document.getElementById('insp-hp-breakdown'), null);

       // Pinned read card: one Base @ Cursor only (in Cursor & Locus), Span
       // and Length on separate rows, Strand / MAPQ / Read Mean Q boxes, and
       // SAM FLAG pills wired to the shared field tooltip.
       state.selectedItem = {type: 'read', data: read};
       context.renderSelectionCard();
       const cardHtml = els.selectionDetails.innerHTML;
       assert.strictEqual(cardHtml.includes('Base @ Cursor'), false);
       assert.strictEqual(cardHtml.includes('sel-read-cursor-base'), false);
       const rowVal = (key) => {
         const m = cardHtml.match(new RegExp(
             `>${key}</span><span class="kv-val mono">([^<]*)</span>`));
         return m ? m[1].trim() : null;
       };
       assert.strictEqual(rowVal('Span'), '10,000,101-10,000,250');
       assert.strictEqual(rowVal('Length'), '150 bp');
       const cardLabels = [...cardHtml.matchAll(
                               /class="insp-base-cell-label">([^<]*)</g)].map(
           (m) => m[1]);
       assert.deepStrictEqual(cardLabels, ['Strand', 'MAPQ', 'Read Mean Q']);
       const cardVals = [...cardHtml.matchAll(
                             /class="insp-base-cell-val">([^<]*)</g)].map(
           (m) => m[1]);
       assert.deepStrictEqual(cardVals, ['Forward (+)', '60', 'Q36']);
       assert.ok(
           /class="sam-flag-pill[^"]*" data-field-tip="1" data-tip-key="FLAG /
               .test(cardHtml));
       state.selectedItem = null;

       // Zoomed out past 1 px per base: allele counts give way to a hint,
       // both while hovering a column and with the cursor off the plot.
       const rect = els.overviewCanvas.getBoundingClientRect();
       const plotW =
           Math.max(100, rect.width - state.leftMargin - state.rightMargin);
       setSpan(Math.ceil(plotW * 1.5));
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), false);
       context.updateCursorInspector(bufStart0 + 120);
       assert.ok(
           els.inspAlleles.innerHTML.includes('Zoom in to see allele counts'));
       assert.strictEqual(els.inspAlleles.innerHTML.includes('>30<'), false);
       // Zoomed out, Base Q shows a dash: it never falls back to the read
       // mean (Q36).
       cells = cellTexts();
       assert.deepStrictEqual(cells.vals, ['A (Match)', '\u2014', 'Q35']);
       assert.deepStrictEqual(
           cells.labels, ['Read Base', 'Base Q', 'Column Mean Q']);
       context.updateCursorInspector(null);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.ok(
           els.inspAlleles.innerHTML.includes('Zoom in to see allele counts'));
       // When no region data is loaded, Base @ Cursor resets to dashes.
       const savedData = state.data;
       state.data = null;
       context.updateCursorInspector(null);
       assert.deepStrictEqual(
           cellTexts().vals, ['\u2014', '\u2014', '\u2014']);
       state.data = savedData;
     });

  it('steps through Aardvark FP / FN benchmark sites across truth and query VCF tracks',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       // Stepping navigates with `zoomToVariantLocus`; keep it from
       // replacing `state.data` with the mock server payload mid-test.
       context.fetchRegion = () => Promise.resolve();

       const truthUri = 'https://example.org/s.aardvark.truth.vcf.gz';
       const queryUri = 'https://example.org/s.aardvark.query.vcf.gz';
       const mkVar = (pos1, ref, alt, bd) => ({
         chrom: 'chr1',
         pos: pos1 - 1,
         end_pos: pos1 - 1 + ref.length,
         vcf_pos: pos1,
         id: '.',
         ref_allele: ref,
         alt_allele: alt,
         qual: '.',
         filter: '.',
         variant_type: ref.length === alt.length ? 'SNV' : 'Deletion',
         genotype: '0/1',
         info_summary: '',
         format_fields: {GT: '0/1', BD: bd, EA: '1', OA: '1'},
       });
       const truthVars = [
         mkVar(1000, 'A', 'G', 'TP'),
         mkVar(2000, 'C', 'T', 'FN'),
         mkVar(6000, 'GTT', 'G', 'FN'),
       ];
       const queryVars = [
         mkVar(1000, 'A', 'G', 'TP'),
         mkVar(4000, 'T', 'C', 'FP'),
         mkVar(9000, 'G', 'A', 'FP'),
       ];
       const bdSchema = [{id: 'BD', number: '1', field_type: 'String'}];
       state.trackList = [
         {id: 'vcf-t', name: 'Truth', type: 'vcf', path: truthUri,
          hidden: false, vcfColorMode: 'variant_type'},
         {id: 'vcf-q', name: 'Query', type: 'vcf', path: queryUri,
          hidden: false, vcfColorMode: 'variant_type'},
       ];
       state.contig = 'chr1';
       state.start = 1;
       state.end = 200;
       state.viewStart0 = 0;
       state.viewEnd0 = 200;
       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start: 1,
         end: 1200,
         start_0based: 0,
         end_0based: 1200,
         ref_seq: '',
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: [],
         // Only the first record of each file is inside the loaded window.
         vcf_tracks: [
           {track_index: 0, uri: truthUri, file_name: 's.aardvark.truth.vcf.gz',
            sample_name: 'S', variants: [truthVars[0]], format_schema: bdSchema},
           {track_index: 1, uri: queryUri, file_name: 's.aardvark.query.vcf.gz',
            sample_name: 'S', variants: [queryVars[0]], format_schema: bdSchema},
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };
       // Stand in for the server's whole-chromosome benchmark scan: only
       // records of the requested classes come back, with counts for all.
       const scanCalls = [];
       context.fetchBenchmarkVcfContigSites =
           (uri, contig, contigLength, classesKey) => {
             scanCalls.push(
                 `${uri === truthUri ? 'truth' : 'query'}:${contig}:${
                     classesKey}`);
             const all = uri === truthUri ? truthVars : queryVars;
             const want = classesKey.split(',');
             const count = (c) =>
                 all.filter((v) => v.format_fields.BD === c).length;
             return Promise.resolve({
               ok: true,
               variants: all.filter((v) => want.includes(v.format_fields.BD)),
               counts: {TP: count('TP'), FP: count('FP'), FN: count('FN')},
               truncated: false,
             });
           };
       const tick = () => new Promise((r) => setTimeout(r, 5));

       assert.strictEqual(
           context.window.isBenchmarkVcfTrack(state.data.vcf_tracks[0]), true);
       assert.strictEqual(
           context.window.isBenchmarkVcfTrack({variants: [], format_schema: []}),
           false);

       // Applying data shows the bar, colors the tracks by decision, and
       // starts one FP + FN scan per benchmark track.
       context.updateMetadataUI(state.data);
       assert.strictEqual(
           els.benchReviewBar.classList.contains('hidden'), false);
       assert.ok(els.benchReviewBar.innerHTML.includes('Loading sites'));
       await tick();
       assert.deepStrictEqual(
           [...scanCalls], ['truth:chr1:FP,FN', 'query:chr1:FP,FN']);

       // The TP present in both files is counted once (from the truth side).
       // TP sites are not scanned, so only the one in the window is listed.
       const info = context.window.collectBenchmarkSites(state.data);
       assert.deepStrictEqual({...info.counts}, {TP: 1, FP: 2, FN: 2});
       assert.strictEqual(info.complete, true);
       assert.strictEqual(info.truncated, false);
       assert.deepStrictEqual(
           [...info.sites].map((x) => `${x.cls}@${x.pos + 1}`),
           ['TP@1000', 'FN@2000', 'FP@4000', 'FN@6000', 'FP@9000']);
       assert.ok(els.benchReviewBar.innerHTML.includes('FP 2'));
       assert.ok(els.benchReviewBar.innerHTML.includes('FN 2'));
       assert.ok(els.benchReviewBar.innerHTML.includes('TP 1'));
       assert.strictEqual(state.trackList[0].vcfColorMode, 'benchmark');
       assert.strictEqual(state.trackList[1].vcfColorMode, 'benchmark');

       // `n` walks FP and FN sites in position order across both files,
       // centering each and pinning its variant.
       const step = (d) => {
         const site = context.window.stepBenchmarkSite(d);
         return site ? `${site.cls}@${site.pos + 1}` : null;
       };
       const currentBadge = () => {
         const m = els.benchReviewBar.innerHTML.match(
             /id="bench-review-current">.*?class="bench-class-badge bench-class-(\w+)"/);
         return m ? m[1] : null;
       };
       assert.strictEqual(currentBadge(), null);
       assert.strictEqual(step(1), 'FN@2000');
       assert.strictEqual(state.selectedItem.type, 'variant');
       assert.strictEqual(state.selectedItem.data.vcf_pos, 2000);
       assert.strictEqual(state.selectedItem.data._trackIndex, 0);
       assert.ok(state.start <= 2000 && state.end >= 2000);
       assert.ok(els.benchReviewBar.innerHTML.includes('1 of 4'));
       // The bar and the Inspector card both name the current variant's class.
       assert.strictEqual(currentBadge(), 'fn');
       assert.ok(
           /id="sel-variant-benchmark".*bench-class-fn.*False negative/.test(
               els.selectionDetails.innerHTML));
       assert.strictEqual(step(1), 'FP@4000');
       assert.strictEqual(state.selectedItem.data._trackIndex, 1);
       assert.strictEqual(currentBadge(), 'fp');
       assert.ok(
           /id="sel-variant-benchmark".*bench-class-fp.*False positive/.test(
               els.selectionDetails.innerHTML));

       // A call pinned from the caller's own VCF (no BD) is looked up by
       // exact position and alleles; one with no matching site says so.
       const steppedVariant = state.selectedItem.data;
       const callerVar = {
         ...mkVar(4000, 'T', 'C', ''),
         format_fields: {GT: '0/1'},
         filter: 'PASS',
         _trackIndex: 2,
         _sampleName: 'Caller',
       };
       assert.strictEqual(
           context.window.resolveVariantBenchmarkInfo(callerVar).cls, 'FP');
       assert.strictEqual(
           context.window.resolveVariantBenchmarkInfo(callerVar).matched, true);
       state.selectedItem = {type: 'variant', data: callerVar};
       context.renderSelectionCard();
       assert.strictEqual(currentBadge(), 'fp');
       assert.ok(els.selectionDetails.innerHTML.includes('matched in S'));
       const unmatched = {...callerVar, pos: 4999, vcf_pos: 5000};
       assert.strictEqual(
           context.window.resolveVariantBenchmarkInfo(unmatched), null);
       state.selectedItem = {type: 'variant', data: unmatched};
       context.renderSelectionCard();
       assert.strictEqual(currentBadge(), 'none');
       assert.strictEqual(
           els.selectionDetails.innerHTML.includes('sel-variant-benchmark'),
           false);

       // The badge, locus and step index always describe the same variant.
       const barSite = () => {
         const m = els.benchReviewBar.innerHTML.match(
             /class="bench-review-site mono">([^<]*)</);
         return m ? m[1] : null;
       };
       const barPos = () => {
         const m = els.benchReviewBar.innerHTML.match(
             /class="bench-review-pos mono">([^<]*)</);
         return m ? m[1] : null;
       };
       // Pinned, unbenchmarked call: its own locus, no "i of N" index.
       assert.ok(barSite().startsWith('chr1:5,000 '));
       assert.strictEqual(barPos(), '4 FP + FN sites');
       // Pinning a TP (not an enabled class) after stepping to an FP shows
       // the TP's locus with the TP badge, not the FP's.
       const tpSite = context.window.collectBenchmarkSites(state.data)
                          .sites.find((x) => x.cls === 'TP');
       state.selectedItem = {type: 'variant', data: tpSite.variant};
       context.renderSelectionCard();
       assert.strictEqual(currentBadge(), 'tp');
       assert.ok(barSite().startsWith('chr1:1,000 '));
       assert.strictEqual(barPos(), '4 FP + FN sites');
       // Unpinning clears the badge, the locus and the index together.
       state.selectedItem = null;
       context.renderSelectionCard();
       assert.strictEqual(currentBadge(), null);
       assert.strictEqual(barSite(), '');
       assert.strictEqual(barPos(), '4 FP + FN sites');
       state.selectedItem = {type: 'variant', data: steppedVariant};
       context.renderSelectionCard();
       assert.strictEqual(currentBadge(), 'fp');
       assert.ok(barSite().startsWith('chr1:4,000 '));
       assert.strictEqual(barPos(), '2 of 4');
       assert.strictEqual(step(1), 'FN@6000');
       assert.strictEqual(step(1), 'FP@9000');
       // Past the last site nothing moves and the bar says so.
       assert.strictEqual(step(1), null);
       assert.ok(els.benchReviewBar.innerHTML.includes('No later site on chr1'));
       assert.strictEqual(step(-1), 'FN@6000');

       // Turning FN off and TP on rescans for the new classes and changes
       // what stepping visits.
       context.window.toggleBenchmarkClass('FN');
       context.window.toggleBenchmarkClass('TP');
       await tick();
       assert.ok(scanCalls.includes('truth:chr1:TP,FP'));
       assert.ok(scanCalls.includes('query:chr1:TP,FP'));
       assert.strictEqual(step(-1), 'FP@4000');
       assert.strictEqual(step(-1), 'TP@1000');
       assert.strictEqual(step(-1), null);

       // When a scan fails, only the loaded window is covered and the bar
       // says so.
       state.benchReview.byKey.set(`${truthUri}|chr1|TP,FP`, {
         status: 'ready',
         ok: false,
         variants: [],
         counts: null,
         truncated: false,
       });
       const partial = context.window.collectBenchmarkSites(state.data);
       assert.strictEqual(partial.complete, false);
       assert.strictEqual(partial.counts.FN, 0);
       state.benchReview.note = '';
       context.window.renderBenchmarkReviewBar();
       assert.ok(
           els.benchReviewBar.innerHTML.includes('loaded window only'));

       // A scan that hit the record cap is reported too.
       state.benchReview.byKey.set(`${truthUri}|chr1|TP,FP`, {
         status: 'ready',
         ok: true,
         variants: [],
         counts: {TP: 1, FP: 0, FN: 2},
         truncated: true,
       });
       context.window.renderBenchmarkReviewBar();
       assert.ok(
           els.benchReviewBar.innerHTML.includes(
               'More than 20,000 matching sites on chr1'));

       // Gallery: random sampling without replacement, in position order.
       const sample = context.window.sampleBenchmarkSites;
       const pool = Array.from({length: 40}, (_, i) => i);
       assert.deepStrictEqual([...sample(pool, 40)], pool);
       assert.deepStrictEqual([...sample(pool, 99)], pool);
       let seedA = 7;
       const rngA = () => {
         seedA = (seedA * 1103515245 + 12345) & 0x7fffffff;
         return seedA / 0x80000000;
       };
       const pickA = [...sample(pool, 10, rngA)];
       assert.strictEqual(pickA.length, 10);
       assert.strictEqual(new Set(pickA).size, 10);
       assert.ok(pickA.every((x) => pool.includes(x)));
       assert.deepStrictEqual(pickA, [...pickA].sort((a, b) => a - b));
       const pickB = [...sample(pool, 10, () => 0.999999)];
       assert.strictEqual(new Set(pickB).size, 10);
       assert.notDeepStrictEqual(pickA, pickB);
       // Every element can be picked: over many draws all 40 appear.
       const seenPicks = new Set();
       for (let i = 0; i < 200; i++) {
         for (const x of sample(pool, 5, rngA)) seenPicks.add(x);
       }
       assert.strictEqual(seenPicks.size, 40);

       // Create Batch fills the batch form with a sample of the enabled
       // sites, labelled by class, and opens it without starting the run.
       state.benchReview.byKey.delete(`${truthUri}|chr1|TP,FP`);
       context.window.toggleBenchmarkClass('TP');
       context.window.toggleBenchmarkClass('FN');
       await tick();
       let batchRuns = 0;
       context.runBatchSnapshotCapture = () => {
         batchRuns++;
       };
       assert.ok(
           els.benchReviewBar.innerHTML.includes('id="bench-gallery-count"'));
       assert.ok(
           els.benchReviewBar.innerHTML.includes('>Create Batch</button>'));
       assert.strictEqual(
           els.benchReviewBar.innerHTML.includes('>Gallery</button>'), false);
       els.batchSnapshotModal.classList.add('hidden');
       const galleryBoxBefore = els.batchIncludeGalleryCheckbox.checked;
       state.benchReview.galleryCount = '2';
       let gal = context.window.createBenchmarkBatch(rngA);
       assert.deepStrictEqual({...gal}, {total: 4, picked: 2});
       let galLines = els.batchLociTextarea.value.split('\n');
       assert.strictEqual(galLines.length, 2);
       assert.ok(galLines.every((l) => /^chr1:\d+  (FP|FN) /.test(l)));
       assert.ok(
           els.benchReviewBar.innerHTML.includes(
               'Batch form filled: 2 of 4 sites, picked at random'));
       // The form is open for the user; nothing was started or re-configured.
       assert.strictEqual(
           els.batchSnapshotModal.classList.contains('hidden'), false);
       assert.strictEqual(batchRuns, 0);
       assert.strictEqual(
           els.batchIncludeGalleryCheckbox.checked, galleryBoxBefore);
       // Asking for more than exist takes them all, in order, unsampled.
       state.benchReview.galleryCount = '50';
       gal = context.window.createBenchmarkBatch(rngA);
       assert.deepStrictEqual({...gal}, {total: 4, picked: 4});
       galLines = els.batchLociTextarea.value.split('\n');
       assert.deepStrictEqual(
           galLines.map((l) => l.split('  ')[0]),
           ['chr1:2000', 'chr1:4000', 'chr1:6000', 'chr1:9000']);
       assert.ok(galLines[0].startsWith('chr1:2000  FN C>T'));
       assert.ok(
           els.benchReviewBar.innerHTML.includes(
               'Batch form filled: all 4 sites'));
       assert.strictEqual(batchRuns, 0);
       // The button can be used again and again, each time with a new draw,
       // and is never left disabled once a batch has finished.
       const createBtnDisabled = () =>
           /data-bench-gallery="1"\s+disabled/.test(
               els.benchReviewBar.innerHTML);
       assert.strictEqual(createBtnDisabled(), false);
       state.benchReview.galleryCount = '2';
       const draws = new Set();
       for (let i = 0; i < 12; i++) {
         assert.deepStrictEqual(
             {...context.window.createBenchmarkBatch(rngA)},
             {total: 4, picked: 2});
         draws.add(els.batchLociTextarea.value);
         assert.strictEqual(createBtnDisabled(), false);
       }
       assert.ok(draws.size > 1, 'Expected repeated clicks to resample');
       // While a batch is running the list is left alone and the bar says
       // so; the button itself stays enabled for when the batch ends.
       const listBeforeRun = els.batchLociTextarea.value;
       context.window.batchSnapshotState.running = true;
       assert.strictEqual(context.window.createBenchmarkBatch(rngA), null);
       assert.strictEqual(els.batchLociTextarea.value, listBeforeRun);
       assert.ok(
           els.benchReviewBar.innerHTML.includes('A batch is still running'));
       assert.strictEqual(createBtnDisabled(), false);
       context.window.batchSnapshotState.running = false;
       assert.deepStrictEqual(
           {...context.window.createBenchmarkBatch(rngA)},
           {total: 4, picked: 2});
       state.benchReview.galleryCount = '50';

       // The form's locus cap is raised when it would cut the list short.
       els.batchMaxLociInput.value = '1';
       context.window.createBenchmarkBatch(rngA);
       assert.strictEqual(els.batchMaxLociInput.value, '4');
       // A blank or invalid count falls back to 25; huge counts clamp to 500.
       state.benchReview.galleryCount = '';
       context.window.renderBenchmarkReviewBar();
       assert.ok(/id="bench-gallery-count"[^>]*value="25"/.test(
           els.benchReviewBar.innerHTML));
       state.benchReview.galleryCount = '99999';
       context.window.renderBenchmarkReviewBar();
       assert.ok(/id="bench-gallery-count"[^>]*value="500"/.test(
           els.benchReviewBar.innerHTML));

       // While the bar shows, `n` / `b` step and `Shift+B` bookmarks.
       const hotkey = context.window.resolveReviewHotkeyAction;
       assert.strictEqual(hotkey('n', false), 'bench-next');
       assert.strictEqual(hotkey('b', false), 'bench-prev');
       assert.strictEqual(hotkey('B', true), 'bookmark');
       assert.strictEqual(hotkey('p', false), '');
       assert.ok(els.benchReviewBar.innerHTML.includes('Previous site (b)'));

       // No benchmark VCF: the bar hides.
       state.data.vcf_tracks = [];
       context.window.renderBenchmarkReviewBar();
       assert.strictEqual(
           els.benchReviewBar.classList.contains('hidden'), true);
       // With the bar hidden, plain `b` bookmarks as before and `n` is free.
       assert.strictEqual(hotkey('b', false), 'bookmark');
       assert.strictEqual(hotkey('B', true), 'bookmark');
       assert.strictEqual(hotkey('n', false), '');
     });

  it('reads hap.py TRUTH and QUERY benchmark decisions from one VCF track',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       context.fetchRegion = () => Promise.resolve();

       const uri = 'https://example.org/s.happy.vcf.gz';
       // `truthBd` / `queryBd` are the two sample columns' BD values.
       const mkVar = (pos1, truthBd, queryBd) => ({
         chrom: 'chr1',
         pos: pos1 - 1,
         end_pos: pos1,
         vcf_pos: pos1,
         id: '.',
         ref_allele: 'A',
         alt_allele: 'G',
         qual: '.',
         filter: '.',
         variant_type: 'SNV',
         genotype: '0/1',
         info_summary: '',
         format_fields: truthBd ? {GT: '0/1', BD: truthBd} : {},
         extra_sample_fields: [queryBd ? {GT: '0/1', BD: queryBd} : {}],
       });
       const allVars = [
         mkVar(1000, 'TP', 'TP'),
         mkVar(2000, 'FN', ''),
         mkVar(3000, 'UNK', 'UNK'),
         mkVar(4000, '', 'FP'),
         mkVar(5000, 'FN', 'FP'),  // genotype mismatch: both classes
         mkVar(6000, 'TP', 'FP'),
       ];
       const classesOf = (v) => [...context.window.getVariantBenchmarkClasses(v)];
       assert.deepStrictEqual(classesOf(allVars[0]), ['TP']);
       assert.deepStrictEqual(classesOf(allVars[1]), ['FN']);
       assert.deepStrictEqual(classesOf(allVars[2]), []);
       assert.deepStrictEqual(classesOf(allVars[3]), ['FP']);
       assert.deepStrictEqual(classesOf(allVars[4]), ['FP', 'FN']);
       assert.deepStrictEqual(classesOf(allVars[5]), ['FP', 'TP']);

       context.fetchBenchmarkVcfContigSites =
           (u, contig, contigLength, classesKey) => {
             const want = classesKey.split(',');
             const has = (v, c) => classesOf(v).includes(c);
             return Promise.resolve({
               ok: true,
               variants: allVars.filter((v) => want.some((c) => has(v, c))),
               counts: {
                 TP: allVars.filter((v) => has(v, 'TP')).length,
                 FP: allVars.filter((v) => has(v, 'FP')).length,
                 FN: allVars.filter((v) => has(v, 'FN')).length,
               },
               truncated: false,
             });
           };

       state.trackList = [{
         id: 'vcf-h',
         name: 'hap.py',
         type: 'vcf',
         path: uri,
         hidden: false,
         vcfColorMode: 'variant_type',
       }];
       state.contig = 'chr1';
       state.start = 1;
       state.end = 200;
       state.viewStart0 = 0;
       state.viewEnd0 = 200;
       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start: 1,
         end: 1200,
         start_0based: 0,
         end_0based: 1200,
         ref_seq: '',
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: [],
         vcf_tracks: [{
           track_index: 0,
           uri,
           file_name: 's.happy.vcf.gz',
           sample_name: 'TRUTH, QUERY',
           variants: [allVars[0]],
           format_schema: [{id: 'BD', number: '1', field_type: 'String'}],
         }],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       // The bar appears as soon as the track is detected, without setup.
       context.updateMetadataUI(state.data);
       await new Promise((r) => setTimeout(r, 5));
       assert.strictEqual(
           els.benchReviewBar.classList.contains('hidden'), false);
       assert.strictEqual(state.trackList[0].vcfColorMode, 'benchmark');

       // One file supplies both FP and FN. The mismatch record counts in both.
       const info = context.window.collectBenchmarkSites(state.data);
       assert.deepStrictEqual({...info.counts}, {TP: 2, FP: 3, FN: 2});
       assert.ok(els.benchReviewBar.innerHTML.includes('FP 3'));
       assert.ok(els.benchReviewBar.innerHTML.includes('FN 2'));

       // Stepping visits each FP / FN record once, including the mismatch.
       const step = (d) => {
         const site = context.window.stepBenchmarkSite(d);
         return site ? `${[...site.classes].join('+')}@${site.pos + 1}` : null;
       };
       assert.strictEqual(step(1), 'FN@2000');
       assert.strictEqual(step(1), 'FP@4000');
       assert.strictEqual(step(1), 'FP+FN@5000');
       // Both classes show on the bar and in the Inspector card.
       const barBadges = [...els.benchReviewBar.innerHTML.matchAll(
                              /bench-class-badge bench-class-(\w+)"/g)].map(
           (m) => m[1]);
       assert.deepStrictEqual(barBadges, ['fp', 'fn']);
       assert.ok(
           els.selectionDetails.innerHTML.includes(
               'False positive + False negative'));
       assert.strictEqual(step(1), 'FP+TP@6000');
       assert.strictEqual(step(1), null);

       // With only FN enabled, the mismatch record is still visited.
       context.window.toggleBenchmarkClass('FP');
       await new Promise((r) => setTimeout(r, 5));
       assert.strictEqual(step(-1), 'FP+FN@5000');
       assert.strictEqual(step(-1), 'FN@2000');
       assert.strictEqual(step(-1), null);
     });

  it('keeps hovered BAM track highlighted in Coverage Depth and synced with Allele Counts across empty BAM space, sticky headers, and 0x BAM tracks',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       state.trackList = [
         {
           id: 'bam-0',
           type: 'bam',
           name: 'HG002 PacBio Revio 5mC',
           path: 'https://example.org/pacbio.bam',
         },
         {
           id: 'bam-1',
           type: 'bam',
           name: 'HG002 Illumina NovaSeq PE',
           path: 'https://example.org/novaseq.bam',
         },
         {
           id: 'bam-2',
           type: 'bam',
           name: 'HG005 Illumina mRNA-seq',
           path: 'https://example.org/rnaseq.bam',
         },
       ];
       context.syncDerivedTrackEntriesFromList();

       const multiBamData = {
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
         start: 10000101,
         end: 10000200,
         start_0based: 10000100,
         end_0based: 10000200,
         ref_seq: 'A'.repeat(100),
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/pacbio.bam',
             resolved_path: 'https://example.org/pacbio.bam',
             file_name: 'pacbio.bam',
             sample_name: 'HG002 PacBio Revio 5mC',
             data: {
               reads: [
                 {
                   read_name: 'pb_read_1',
                   pos: 10000105,
                   end_pos: 10000120,
                   row: 0,
                   mapq: 60,
                   flag: 0,
                   is_reverse: false,
                   _trackIndex: 0,
                   spans: [{start: 10000105, end: 10000120, read_start: 0}],
                   mismatches: [],
                   insertions: [],
                   deletions: [],
                   ref_skips: [],
                 },
               ],
               max_row: 0,
               coverage: Array.from({length: 100}, (_, i) => ({
                 pos: 10000100 + i,
                 depth: 48,
                 a: 48,
                 c: 0,
                 g: 0,
                 t: 0,
               })),
               approx_coverage: [],
               splice_junctions: [],
             },
           },
           {
             track_index: 1,
             uri: 'https://example.org/novaseq.bam',
             resolved_path: 'https://example.org/novaseq.bam',
             file_name: 'novaseq.bam',
             sample_name: 'HG002 Illumina NovaSeq PE',
             data: {
               // Read only spans 10000105..10000115 so 10000160 is empty whitespace inside BAM #1
               reads: [
                 {
                   read_name: 'ilmn_read_1',
                   pos: 10000105,
                   end_pos: 10000115,
                   row: 0,
                   mapq: 60,
                   flag: 0,
                   is_reverse: false,
                   _trackIndex: 1,
                   spans: [{start: 10000105, end: 10000115, read_start: 0}],
                   mismatches: [],
                   insertions: [],
                   deletions: [],
                   ref_skips: [],
                 },
               ],
               max_row: 4,
               coverage: Array.from({length: 100}, (_, i) => ({
                 pos: 10000100 + i,
                 depth: 34,
                 a: 0,
                 c: 0,
                 g: 34,
                 t: 0,
               })),
               approx_coverage: [],
               splice_junctions: [],
             },
           },
           {
             track_index: 2,
             uri: 'https://example.org/rnaseq.bam',
             resolved_path: 'https://example.org/rnaseq.bam',
             file_name: 'rnaseq.bam',
             sample_name: 'HG005 Illumina mRNA-seq',
             data: {
               reads: [],
               max_row: 0,
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       state.contig = 'chr20';
       state.start = 10000101;
       state.end = 10000200;
       state.viewStart0 = 10000100;
       state.viewEnd0 = 10000200;
       context.prepareTracksData(null, multiBamData);
       state.data = multiBamData;
       context.renderAllCanvases();

       // Even with a read from BAM #0 pinned, hovering empty space inside BAM #1 highlights BAM #1 and shows BAM #1's 34x G counts
       state.selectedItem = {
         type: 'read',
         data: multiBamData.bam_tracks[0].data.reads[0],
       };

       const layout = context.computePileupLayout(multiBamData);
       const bamSec1 = layout.sections.find((s) => s.item && s.item.id === 'bam-1');
       const bamSec2 = layout.sections.find((s) => s.item && s.item.id === 'bam-2');
       assert.ok(bamSec1 && bamSec2, 'Expected BAM sections for bam-1 and bam-2');

       const pRect = els.pileupCanvas.getBoundingClientRect();
       const left = state.leftMargin;
       const plotW = Math.max(100, pRect.width - left - state.rightMargin);
       const emptyX = left + plotW * 0.65; // ~10000165, no read at this X in bam-1
       const emptyY1 = bamSec1.rowsStartY + 28; // below row 0 inside bam-1

       context.handleCanvasMouseMove(
           {clientX: pRect.left + emptyX, clientY: pRect.top + emptyY1}, true);
       assert.strictEqual(state.hoverRead, null);
       assert.ok(state.hoverBamTrack && state.hoverBamTrack.itemId === 'bam-1');

       let rows = Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(rows.length, 3);
       assert.strictEqual(rows[0].classList.contains('is-active-track'), false);
       assert.strictEqual(rows[1].classList.contains('is-active-track'), true);
       assert.strictEqual(rows[2].classList.contains('is-active-track'), false);
       assert.ok(
           els.inspAlleles.innerHTML.includes('>34<'),
           `Expected BAM #1 G=34 count in Allele Counts, got: ${
               els.inspAlleles.innerHTML}`);

       // Moving vertically straight down (`same X`) into empty 0x BAM #2 highlights BAM #2 and shows 0 counts (never stealing BAM #0's 48)
       const emptyY2 = bamSec2.rowsStartY + 12;
       context.handleCanvasMouseMove(
           {clientX: pRect.left + emptyX, clientY: pRect.top + emptyY2}, true);
       assert.strictEqual(state.hoverRead, null);
       assert.ok(state.hoverBamTrack && state.hoverBamTrack.itemId === 'bam-2');

       rows = Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(rows[0].classList.contains('is-active-track'), false);
       assert.strictEqual(rows[1].classList.contains('is-active-track'), false);
       assert.strictEqual(rows[2].classList.contains('is-active-track'), true);
       // Multi-BAM Allele Counts matrix shows all 3 BAMs and highlights BAM #2 (0x) as active.
       const activeRowMatch = els.inspAlleles.innerHTML.match(
           /<tr class="insp-allele-matrix-row is-active-track">[\s\S]*?<\/tr>/);
       assert.ok(activeRowMatch, 'Expected highlighted active row in multi-BAM allele matrix');
       assert.ok(activeRowMatch[0].includes('0x'));
       assert.strictEqual(activeRowMatch[0].includes('>48<'), false);
       assert.strictEqual(activeRowMatch[0].includes('>34<'), false);

       // Handoff from `#pileup-canvas` (`mouseleave` with `relatedTarget` inside `.bam-sticky-info-bar`)
       // onto a nested child inside BAM #1's `.bam-sticky-info-bar` preserves and updates BAM #1 highlight & Allele Counts
       const stickyBar1 = Array.from(
                              els.bamStickyHeadersLayer.querySelectorAll(
                                  '.bam-sticky-info-bar'))
                              .find((el) => el.dataset.trackId === 'bam-1');
       assert.ok(stickyBar1, 'Expected sticky info bar for bam-1');
       const stickyTitle1 = stickyBar1.querySelector('.bam-sticky-title');
       assert.ok(
           stickyTitle1 &&
               stickyTitle1.closest('.bam-sticky-info-bar') === stickyBar1,
           'Expected nested .bam-sticky-title to resolve .bam-sticky-info-bar via closest()');

       // First move into BAM #1 canvas area, then trigger `mouseleave` onto `stickyTitle1`
       context.handleCanvasMouseMove(
           {clientX: pRect.left + emptyX, clientY: pRect.top + emptyY1}, true);
       els.pileupCanvas.dispatchEvent(
           {type: 'mouseleave', relatedTarget: stickyTitle1});
       assert.ok(
           state.hoverBamTrack && state.hoverBamTrack.itemId === 'bam-1',
           'Canvas mouseleave into .bam-sticky-info-bar must not clear hoverBamTrack');
       assert.notStrictEqual(state.hoverBase0, null);

       // Now move horizontally along BAM #1's sticky bar (nested `stickyTitle1` target)
       const nextStickyX = left + plotW * 0.40;
       els.bamStickyHeadersLayer.dispatchEvent({
         type: 'mousemove',
         target: stickyTitle1,
         clientX: pRect.left + nextStickyX,
         clientY: pRect.top + bamSec1.headerY + 10,
       });
       assert.ok(state.hoverBamTrack && state.hoverBamTrack.itemId === 'bam-1');
       rows = Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(rows[1].classList.contains('is-active-track'), true);
       assert.ok(els.inspAlleles.innerHTML.includes('>34<'));

       // Leaving `#bam-sticky-headers-layer` outside `#pileup-canvas` clears hover state cleanly
       els.bamStickyHeadersLayer.dispatchEvent(
           {type: 'mouseleave', relatedTarget: null});
       assert.strictEqual(state.hoverBamTrack, null);
       assert.strictEqual(state.hoverBase0, null);

       // Unpinning and hovering `#overview-canvas` ruler falls back to BAM #0 (`48`) and highlights Row 0 to match Allele Counts
       state.selectedItem = null;
       const ovRect = els.overviewCanvas.getBoundingClientRect();
       context.handleCanvasMouseMove(
           {clientX: ovRect.left + emptyX, clientY: ovRect.top + 40}, false);
       assert.strictEqual(state.hoverBamTrack, null);
       rows = Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(rows[0].classList.contains('is-active-track'), true);
       assert.strictEqual(rows[1].classList.contains('is-active-track'), false);
       assert.ok(els.inspAlleles.innerHTML.includes('>48<'));
     });

  it('supports IGV-style Genome-Wide View (All chromosomes) across tracks, chromosome click/brush zoom, inter-chromosomal BEDPE arcs, local Inspector coordinates, Split-Screen, and vector SVG export',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 10));

       const chr1Len = 248956422;
       const chr2Len = 242193529;
       const chrXLen = 156040895;
       const totalBp = chr1Len + chr2Len + chrXLen;
       const genomeChroms = [
         {name: 'chr1', short_name: '1', length: chr1Len, offset: 0},
         {name: 'chr2', short_name: '2', length: chr2Len, offset: chr1Len},
         {
           name: 'chrX',
           short_name: 'X',
           length: chrXLen,
           offset: chr1Len + chr2Len,
         },
       ];
       const contigs = [
         {name: 'chr1', length: chr1Len},
         {name: 'chr2', length: chr2Len},
         {name: 'chrX', length: chrXLen},
         {name: 'chrM', length: 16569},
         {name: 'chr1_KI270706v1_random', length: 175055},
       ];

       // 1. Single-contig dataset does NOT show All option; multi-contig dataset prepends All (Whole Genome)
       context.updateMetadataUI({
         contig: 'chr20',
         contig_length: 64444167,
         contigs: [{name: 'chr20', length: 64444167}],
         telemetry: {},
       });
       assert.strictEqual(
           Array.from(els.contigSelect.options).some((o) => o.value === 'all'),
           false,
           'Single-contig assembly should not prepend All option');

       context.updateMetadataUI({
         contig: 'chr1',
         contig_length: chr1Len,
         contigs,
         telemetry: {},
       });
       assert.strictEqual(els.contigSelect.options[0].value, 'all');
       assert.ok(
           els.contigSelect.options[0].textContent.includes('All'),
           'Multi-contig assembly must prepend All (Whole Genome) at index 0');

       // 2. parseLocusString supports 'all', 'All', 'whole_genome', and 'All:start-end'
       const wholeGenomeData = {
         contig: 'all',
         contig_length: totalBp,
         ref_assembly: 'GRCh38',
         start: 1,
         end: totalBp,
         start_0based: 0,
         end_0based: totalBp,
         ref_seq: '',
         contigs,
         genome_chroms: genomeChroms,
         bam_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/wgs.bam',
             resolved_path: 'https://example.org/wgs.bam',
             file_name: 'wgs.bam',
             sample_name: 'HG002 WGS',
             data: {
               reads: [],
               reads_skipped_zoom: true,
               max_row: 0,
               coverage: [],
               approx_coverage: [
                 {start: 0, end: chr1Len, depth: 36.5},
                 {start: chr1Len, end: chr1Len + chr2Len, depth: 34.2},
                 {start: chr1Len + chr2Len, end: totalBp, depth: 18.1},
               ],
               splice_junctions: [],
             },
           },
         ],
         vcf_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/calls.vcf.gz',
             file_name: 'calls.vcf.gz',
             sample_name: 'Calls VCF',
             variants: [],
             bins: [
               {
                 start: chr1Len + 10000000,
                 end: chr1Len + 20000000,
                 count: 420,
                 snv_count: 350,
                 ins_count: 35,
                 del_count: 35,
               },
             ],
           },
         ],
         bed_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/genes.bb',
             file_name: 'genes.bb',
             sample_name: 'Genes',
             intervals: [
               {
                 chrom: 'chr2',
                 pos: chr1Len + 55000000,
                 end_pos: chr1Len + 55200000,
                 name: 'ALK_LIKE',
                 strand: '+',
                 thick_start: chr1Len + 55010000,
                 thick_end: chr1Len + 55190000,
                 blocks: [
                   [chr1Len + 55000000, chr1Len + 55050000],
                   [chr1Len + 55150000, chr1Len + 55200000],
                 ],
               },
             ],
             bins: [],
           },
         ],
         bigwig_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/cnv.bw',
             file_name: 'cnv.bw',
             sample_name: 'CNV Signal',
             format_kind: 'BigWig',
             min_value: -1.0,
             max_value: 2.0,
             intervals: [
               {pos: 0, end_pos: chr1Len, value: 0.05},
               {pos: chr1Len, end_pos: chr1Len + chr2Len, value: 1.25},
             ],
           },
         ],
         bedpe_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/sv.bedpe',
             file_name: 'sv.bedpe',
             sample_name: 'Somatic SVs',
             min_score: 0,
             max_score: 100,
             records: [
               {
                 record_id: 1,
                 chrom1: 'chr1',
                 start1: 100000000,
                 end1: 100005000,
                 chrom2: 'chr2',
                 start2: 80000000,
                 end2: 80005000,
                 name: 'CTX_CHR1_CHR2',
                 score: 95,
                 strand1: '+',
                 strand2: '-',
                 sv_type: 'BND',
               },
             ],
           },
         ],
         seg_tracks: [
           {
             track_index: 0,
             uri: 'https://example.org/cohort.seg',
             file_name: 'cohort.seg',
             sample_name: 'Cohort CNV',
             samples: ['Tumor_A', 'Tumor_B'],
             total_samples: 2,
             total_segments: 2,
             min_value: -1.5,
             max_value: 1.5,
             records: [
               {
                 record_id: 1,
                 sample: 'Tumor_A',
                 chrom: 'chr2',
                 start: chr1Len + 10000000,
                 end: chr1Len + 90000000,
                 num_mark: 450,
                 seg_mean: 0.92,
               },
               {
                 record_id: 2,
                 sample: 'Tumor_B',
                 chrom: 'chrX',
                 start: chr1Len + chr2Len + 5000000,
                 end: chr1Len + chr2Len + 60000000,
                 num_mark: 310,
                 seg_mean: -0.85,
               },
             ],
           },
         ],
         pangenome_tracks: [],
         warnings: [],
       };
       state.data = wholeGenomeData;

       state.trackList = [
         {
           id: 'cov-1',
           type: 'coverage',
           path: 'https://example.org/wgs.bam',
           name: 'HG002 Coverage',
         },
         {
           id: 'bam-1',
           type: 'bam',
           path: 'https://example.org/wgs.bam',
           name: 'HG002 WGS',
         },
         {
           id: 'vcf-1',
           type: 'vcf',
           path: 'https://example.org/calls.vcf.gz',
           name: 'Calls VCF',
         },
         {
           id: 'bed-1',
           type: 'bed',
           path: 'https://example.org/genes.bb',
           name: 'Genes',
         },
         {
           id: 'bw-1',
           type: 'bigwig',
           path: 'https://example.org/cnv.bw',
           name: 'CNV Signal',
         },
         {
           id: 'bp-1',
           type: 'bedpe',
           path: 'https://example.org/sv.bedpe',
           name: 'Somatic SVs',
         },
         {
           id: 'seg-1',
           type: 'seg',
           path: 'https://example.org/cohort.seg',
           name: 'Cohort CNV',
         },
       ];
       context.syncDerivedTrackEntriesFromList();

       const parsedAll = context.parseLocusString('All');
       assert.ok(parsedAll && parsedAll.contig === 'all');
       assert.strictEqual(parsedAll.start, 1);
       assert.strictEqual(parsedAll.end, totalBp);

       const parsedSub = context.parseLocusString('All:1,000,000-50,000,000');
       assert.ok(parsedSub && parsedSub.contig === 'all');
       assert.strictEqual(parsedSub.start, 1000000);
       assert.strictEqual(parsedSub.end, 50000000);

       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalBp;
       context.prepareTracksData(null, state.data);
       context.updateLocusInput({skipUrlSync: true});
       context.updateMetadataUI(state.data);
       assert.strictEqual(els.locusInput.value, 'All');
       assert.strictEqual(els.contigSelect.value, 'all');

       // 3. Render All Canvases + verify pure vector SVG snapshot in Genome-Wide View
       context.renderAllCanvases();
       const svgMarkup = context.buildCompositeSnapshotSvg('Whole Genome');
       assert.ok(
           svgMarkup.includes('<svg ') && svgMarkup.includes(' Q ') &&
           !svgMarkup.includes('<image'));
       assert.ok(
           svgMarkup.includes('>All Chr<') && svgMarkup.includes('>1<') &&
               svgMarkup.includes('>2<') && svgMarkup.includes('>X<'),
           'Vector SVG in Genome-Wide View must render All Chr gutter and chromosome labels');

       // 4. Inter-chromosomal BEDPE record (chr1 <-> chr2) renders as a full end-to-end Bézier arc (isTrans: false)
       //    while keeping local anchor coordinates intact
       const layout = context.computePileupLayout(state.data);
       const bpSec = layout.sections.find((s) => s.type === 'bedpe');
       assert.ok(bpSec, 'Expected BEDPE layout section');
       const ovRect = els.overviewCanvas.getBoundingClientRect();
       const left = state.leftMargin;
       const plotW = Math.max(100, ovRect.width - left - state.rightMargin);
       const proj = context.buildCoordProjector(left, plotW);
       const arcs = context.buildBedpeVisibleArcs(
           bpSec, proj, left, plotW, 0, totalBp, 'all');
       assert.strictEqual(arcs.length, 1);
       assert.strictEqual(
           arcs[0].isTrans, false,
           'Inter-chromosomal BEDPE pair must render as a full end-to-end arc in Genome-Wide View');
       assert.strictEqual(arcs[0].rec.chrom1, 'chr1');
       assert.strictEqual(arcs[0].rec.start1, 100000000);
       assert.strictEqual(arcs[0].rec.chrom2, 'chr2');
       assert.strictEqual(arcs[0].rec.start2, 80000000);

       // 5. Cursor Inspector & Selection Cards show true local chromosome coordinates (chr2:..., never cumulative)
       const chr2ProbeBp0 = chr1Len + 55100000;
       context.updateCursorInspector(chr2ProbeBp0);
       assert.strictEqual(els.inspCoord.textContent, 'chr2:55,100,001');

       state.selectedItem = {
         type: 'bed',
         data: state.data.bed_tracks[0].intervals[0],
       };
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes('chr2:55,000,001-55,200,000'),
           `Expected local chr2 span in BED Inspector card, got: ${
               els.selectionDetails.innerHTML}`);

       state.selectedItem = {
         type: 'seg',
         data: {
           record: state.data.seg_tracks[0].records[0],
           trackLabel: 'Cohort CNV',
         },
       };
       context.renderSelectionCard();
       assert.ok(
           els.selectionDetails.innerHTML.includes('chr2:10,000,001-90,000,000'),
           `Expected local chr2 span in SEG Inspector card, got: ${
               els.selectionDetails.innerHTML}`);

       // 6. Hovering chr2 capsule on #overview-canvas sets hoverGenomeChrom + pointer cursor,
       //    and clicking chr2 jumps directly to chr2:1-chr2Len!
       const chr2MidFrac = (chr1Len + chr2Len * 0.5) / totalBp;
       const chr2CanvasX = left + chr2MidFrac * plotW;
       context.handleCanvasMouseMove(
           {clientX: ovRect.left + chr2CanvasX, clientY: ovRect.top + 14},
           false);
       assert.ok(
           state.hoverGenomeChrom &&
               state.hoverGenomeChrom.chrom.name === 'chr2',
           'Hovering chr2 capsule in overview bar must set state.hoverGenomeChrom to chr2');
       assert.strictEqual(els.overviewCanvas.style.cursor, 'pointer');

       // Simulate click (mousedown + mouseup without move) on chr2 in overview bar
       els.overviewCanvas.dispatchEvent({
         type: 'mousedown',
         button: 0,
         clientX: ovRect.left + chr2CanvasX,
         clientY: ovRect.top + 14,
         preventDefault() {},
       });
       context.window.dispatchEvent({
         type: 'mouseup',
         button: 0,
         clientX: ovRect.left + chr2CanvasX,
         clientY: ovRect.top + 14,
       });
       assert.strictEqual(state.contig, 'chr2');
       assert.strictEqual(state.start, 1);
       assert.strictEqual(state.end, chr2Len);

       // 7. Restore All view and verify single-chromosome brush-drag on chr2 zooms directly into chr2 local range
       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalBp;
       const brushX1 = left + ((chr1Len + 20000000) / totalBp) * plotW;
       const brushX2 = left + ((chr1Len + 70000000) / totalBp) * plotW;
       els.overviewCanvas.dispatchEvent({
         type: 'mousedown',
         button: 0,
         clientX: ovRect.left + brushX1,
         clientY: ovRect.top + 40,
         preventDefault() {},
       });
       context.handleCanvasMouseMove(
           {clientX: ovRect.left + brushX2, clientY: ovRect.top + 40}, false);
       context.window.dispatchEvent({
         type: 'mouseup',
         button: 0,
         clientX: ovRect.left + brushX2,
         clientY: ovRect.top + 40,
       });
       assert.strictEqual(
           state.contig, 'chr2',
           'Single-chromosome ruler brush in All view must jump directly into chr2');
       assert.ok(
           state.start >= 19000000 && state.start <= 21000000 &&
               state.end >= 69000000 && state.end <= 71000000,
           `Expected local chr2 coordinates ~20M-70M, got ${state.start}-${
               state.end}`);

       // 8. Restore All view and verify zoomToBedElement jumps to chr2 local coordinates
       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalBp;
       context.zoomToBedElement(state.data.bed_tracks[0].intervals[0], null);
       assert.strictEqual(state.contig, 'chr2');
       assert.strictEqual(state.start, 55000001);
       assert.strictEqual(state.end, 55200000);
       assert.strictEqual(state.selectedItem.data.pos, 55000000);
       assert.strictEqual(state.selectedItem.data.end_pos, 55200000);

       // 9. Verify Split-Screen with Pane 0 = All and Pane 1 = chr2:80,000,000-80,010,000
       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalBp;
       context.openOrFocusSplitPane(
           {contig: 'chr2', start: 80000000, end: 80010000});
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[0].contig, 'all');
       assert.strictEqual(state.panes[1].contig, 'chr2');
       assert.strictEqual(state.panes[0].dom.locusInputEl.value, 'All');

       // 10. Verify splitBedpeAnchorsSideBySide from All view splits into true local chr1 | chr2 anchors
       context.resetToSingleLocusPane();
       state.data = wholeGenomeData;
       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalBp;
       context.splitBedpeAnchorsSideBySide({
         record: wholeGenomeData.bedpe_tracks[0].records[0],
         itemId: 'bp-1',
       });
       assert.strictEqual(state.panes.length, 2);
       assert.strictEqual(state.panes[0].contig, 'chr1');
       assert.strictEqual(state.panes[1].contig, 'chr2');
       assert.ok(
           state.panes[0].start <= 100000001 &&
               state.panes[0].end >= 100005000,
           `Expected Pane 0 local chr1 anchor around 100M, got ${
               state.panes[0].start}-${state.panes[0].end}`);
       assert.ok(
           state.panes[1].start <= 80000001 &&
               state.panes[1].end >= 80005000,
           `Expected Pane 1 local chr2 anchor around 80M, got ${
               state.panes[1].start}-${state.panes[1].end}`);
     });

  it('supports count-driven VCF histogram switching, post-filter re-evaluation, compact zoomed-out ticks, filtered client bins, Whole-Genome variant zoom, BED Histogram mode, and per-track BAM/Pangenome visibility ranges across UI, URL, and YAML',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       const document = context.document;
       await new Promise((r) => setTimeout(r, 10));

       // 1. Sparse VCF (15 variants) stays in compact Variants mode across 500 kb,
       //    20 Mb, and Whole-Genome All view (never prematurely switching to histogram).
       const chr1Len = 248956422;
       const chr2Len = 242193529;
       const totalGenomeBp = chr1Len + chr2Len;
       const contigs = [
         {name: 'chr1', length: chr1Len},
         {name: 'chr2', length: chr2Len},
       ];
       const genomeChroms = [
         {name: 'chr1', short_name: '1', length: chr1Len, offset: 0},
         {name: 'chr2', short_name: '2', length: chr2Len, offset: chr1Len},
       ];

       state.fastaUri = 'gs://bucket/GRCh38.fa';
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'Somatic VCF',
           type: 'vcf',
           path: 'gs://bucket/somatic.vcf.gz',
         },
         {
           name: 'Genes BED',
           type: 'bed',
           path: 'gs://bucket/genes.bed.gz',
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       const vcfItem = state.trackList.find((t) => t.type === 'vcf');
       const bedItem = state.trackList.find((t) => t.type === 'bed');
       assert.strictEqual(vcfItem.vcfDisplayMode, 'auto');
       assert.strictEqual(vcfItem.vcfHistogramThreshold, 1000);
       assert.strictEqual(bedItem.bedDisplayMode, 'auto');
       assert.strictEqual(bedItem.bedHistogramThreshold, 1000);

       const sparseVars = Array.from({length: 15}, (_, i) => ({
         chrom: 'chr1',
         pos: 1000000 + i * 25000,
         end_pos: 1000001 + i * 25000,
         vcf_pos: 1000001 + i * 25000,
         id: `somatic_${i}`,
         ref_allele: 'C',
         alt_allele: 'T',
         variant_type: 'SNV',
         filter: 'PASS',
         qual: '45.0',
         genotype: '0/1',
         info_fields: {},
         format_fields: {GT: '0/1'},
       }));

       const makeRegionData = (contig, start0, end0, vcfTrackObj, bedTrackObj) => ({
         contig,
         contig_length: contig === 'all' ? totalGenomeBp : chr1Len,
         ref_assembly: 'GRCh38',
         start: start0 + 1,
         end: end0,
         start_0based: start0,
         end_0based: end0,
         ref_seq: '',
         contigs,
         genome_chroms: contig === 'all' ? genomeChroms : undefined,
         bam_tracks: [],
         vcf_tracks: [vcfTrackObj],
         bed_tracks: bedTrackObj ? [bedTrackObj] : [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });

       // Test at 500 kb window
       state.contig = 'chr1';
       state.start = 950001;
       state.end = 1450000;
       state.viewStart0 = 950000;
       state.viewEnd0 = 1450000;
       state.data = makeRegionData('chr1', 950000, 1450000, {
         uri: 'gs://bucket/somatic.vcf.gz',
         file_name: 'somatic.vcf.gz',
         sample_name: 'Somatic VCF',
         variants: sparseVars,
         bins: [
           {
             start: 950000,
             end: 1450000,
             count: 15,
             snv_count: 15,
             ins_count: 0,
             del_count: 0,
           },
         ],
       });
       context.prepareTracksData(null, state.data);
       context.invalidatePileupCache();
       let layout = context.computePileupLayout(state.data);
       let vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(
           vcfSec.hasVcfBins, false,
           'Sparse VCF (15 variants) at 500 kb must NOT switch to histogram');
       assert.strictEqual(
           vcfSec.isCompactVcf, true,
           'Zoomed-out >50 kb VCF must render compact 4px variant ticks');
       assert.strictEqual(vcfSec.vcfBarH, 4);
       assert.strictEqual(vcfSec.packedVariants.length, 15);

       // Verify hitTestPileupAt hits a compact VCF tick accurately
       const pRect = els.pileupCanvas.getBoundingClientRect();
       const left = state.leftMargin;
       const plotW = Math.max(100, pRect.width - left - state.rightMargin);
       const firstPacked = vcfSec.packedVariants[0];
       const tickX = left +
           ((firstPacked.pos - state.viewStart0) /
            (state.viewEnd0 - state.viewStart0)) *
               plotW;
       const tickY =
           vcfSec.startY + vcfSec.vcfTopPad + (firstPacked._row || 0) * vcfSec.vcfRowPitch + 2;
       const proj500k = context.buildCoordProjector(left, plotW);
       const hit =
           context.hitTestPileupAt(state.data, tickX, tickY, left, proj500k);
       assert.ok(
           hit && hit.variant && hit.variant.id === 'somatic_0',
           'hitTestPileupAt must match compact 4px VCF tick');

       // Test at 20 Mb window: still compact ticks, not histogram!
       state.start = 1;
       state.end = 20000000;
       state.viewStart0 = 0;
       state.viewEnd0 = 20000000;
       state.data = makeRegionData('chr1', 0, 20000000, {
         uri: 'gs://bucket/somatic.vcf.gz',
         file_name: 'somatic.vcf.gz',
         sample_name: 'Somatic VCF',
         variants: sparseVars,
         bins: [],
       });
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(vcfSec.hasVcfBins, false);
       assert.strictEqual(vcfSec.isCompactVcf, true);

       // Test in Whole-Genome All view + verify double-click & Zoom to Variant
       // jump directly to local chr2 coordinates!
       const shiftedChr2Var = {
         chrom: 'chr2',
         pos: chr1Len + 50000100,
         end_pos: chr1Len + 50000101,
         vcf_pos: 50000101,
         id: 'chr2_driver_snv',
         ref_allele: 'G',
         alt_allele: 'A',
         variant_type: 'SNV',
         filter: 'PASS',
         qual: '99.0',
         genotype: '0/1',
         info_fields: {},
         format_fields: {GT: '0/1'},
       };
       state.contig = 'all';
       state.start = 1;
       state.end = totalGenomeBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalGenomeBp;
       state.data = makeRegionData('all', 0, totalGenomeBp, {
         uri: 'gs://bucket/somatic.vcf.gz',
         file_name: 'somatic.vcf.gz',
         sample_name: 'Somatic VCF',
         variants: [shiftedChr2Var],
         bins: [],
       });
       context.prepareTracksData(null, state.data);
       context.invalidatePileupCache();
       context.renderAllCanvases();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(
           vcfSec.hasVcfBins, false,
           'Sparse VCF in Whole-Genome All view must render clickable variant ticks');
       assert.strictEqual(vcfSec.isCompactVcf, true);
       const svgAllVcf = context.buildCompositeSnapshotSvg('All Sparse VCF');
       assert.strictEqual(
           svgAllVcf.includes('Filters not applied'), false,
           'Sparse VCF ticks must not show unfiltered histogram banner');

       // Double-clicking the shifted chr2 variant in All view zooms to chr2 around 50,000,101
       const packedChr2 = vcfSec.packedVariants[0];
       const chr2TickX = left + (packedChr2.pos / totalGenomeBp) * plotW;
       const chr2TickY = vcfSec.startY + vcfSec.vcfTopPad + 2;
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: pRect.left + chr2TickX,
         clientY: pRect.top + chr2TickY,
         preventDefault() {},
       });
       assert.strictEqual(
           state.contig, 'chr2',
           'Double-clicking variant in All view must jump to local chr2');
       assert.strictEqual(state.end - state.start + 1, 200);
       assert.ok(
           state.start <= 50000101 && state.end >= 50000101,
           `Expected 200 bp window centered on chr2:50,000,101, got ${
               state.start}-${state.end}`);

       // Also verify Inspector [data-zoom-to-variant] button from All view
       state.contig = 'all';
       state.start = 1;
       state.end = totalGenomeBp;
       state.viewStart0 = 0;
       state.viewEnd0 = totalGenomeBp;
       state.selectedItem = {type: 'variant', data: shiftedChr2Var};
       context.renderSelectionCard();
       const zoomVarBtn =
           els.selectionDetails.querySelector('[data-zoom-to-variant]');
       assert.ok(zoomVarBtn, 'Expected Zoom to Variant button in Variant Inspector');
       zoomVarBtn.click();
       assert.strictEqual(state.contig, 'chr2');
       assert.ok(state.start <= 50000101 && state.end >= 50000101);

       // 2. Dense VCF (1,200 variants: 25 PASS + 1,175 RefCall):
       //    - Auto mode (threshold 1,000) -> Histogram (1,200 > 1,000)
       //    - Filtering to PASS Only -> drops visible count to 25 <= 1,000 -> switches back to Variants!
       //    - Lowering threshold to 250 with 300 PASS variants -> filtered client-side Histogram (totalBinCalls === 300)!
       const denseVars = Array.from({length: 1200}, (_, i) => ({
         chrom: 'chr1',
         pos: 2000000 + i * 200,
         end_pos: 2000001 + i * 200,
         vcf_pos: 2000001 + i * 200,
         id: `call_${i}`,
         ref_allele: 'A',
         alt_allele: 'G',
         variant_type: 'SNV',
         filter: i < 25 ? 'PASS' : 'RefCall',
         qual: i < 25 ? '60.0' : '4.0',
         genotype: '0/1',
         info_fields: {},
         format_fields: {GT: '0/1'},
       }));
       state.contig = 'chr1';
       state.start = 2000001;
       state.end = 2300000;
       state.viewStart0 = 2000000;
       state.viewEnd0 = 2300000;
       state.data = makeRegionData('chr1', 2000000, 2300000, {
         uri: 'gs://bucket/somatic.vcf.gz',
         file_name: 'somatic.vcf.gz',
         sample_name: 'Somatic VCF',
         filter_ids: ['PASS', 'RefCall'],
         variants: denseVars,
         bins: [],
       });
       context.prepareTracksData(null, state.data);
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(
           vcfSec.hasVcfBins, true,
           '1,200 visible variants (> 1,000 threshold) must switch to Histogram in Auto mode');
       assert.strictEqual(vcfSec.binsAreFiltered, true);
       assert.strictEqual(vcfSec.totalBinCalls, 1200);

       // Apply PASS Only via right-click context menu -> 25 passing <= 1,000 -> back to Variants!
       context.openTrackContextMenu(vcfItem, 100, 100);
       const passBtn =
           document.getElementById('track-context-menu')
               .querySelector('[data-action="vcf-filter-status"][data-val="pass"]');
       assert.ok(passBtn, 'Expected PASS Only button in VCF context menu');
       passBtn.click();
       assert.strictEqual(vcfItem.vcfFilterStatus, 'pass');
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(
           vcfSec.hasVcfBins, false,
           'Filtering 1,200 calls down to 25 PASS calls (<= 1,000) must switch back from Histogram to Variants');
       assert.strictEqual(vcfSec.passingWindowCount, 25);

       // Mark 300 calls as PASS and set vcfHistogramThreshold = 250 via context menu:
       // 300 > 250 -> Histogram, and client-side bins contain ONLY the 300 PASS calls (no unfiltered warning)!
       for (let i = 0; i < 300; i++) {
         denseVars[i].filter = 'PASS';
       }
       context.openTrackContextMenu(vcfItem, 100, 100);
       const th250Btn =
           document.getElementById('track-context-menu')
               .querySelector('[data-action="vcf-hist-threshold"][data-val="250"]');
       assert.ok(th250Btn, 'Expected 250 threshold button in VCF context menu');
       th250Btn.click();
       assert.strictEqual(vcfItem.vcfHistogramThreshold, 250);
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(vcfSec.hasVcfBins, true);
       assert.strictEqual(vcfSec.binsAreFiltered, true);
       assert.strictEqual(
           vcfSec.totalBinCalls, 300,
           'Client-synthesized VCF histogram must count only the 300 post-filter PASS variants');
       const svgFilteredHist = context.buildCompositeSnapshotSvg('Filtered VCF Hist');
       assert.strictEqual(
           svgFilteredHist.includes('Filters not applied on dense callsets'),
           false,
           'Filtered client-side VCF histogram must NOT display unfiltered dense callset warning');

       // Explicit vcfDisplayMode = 'variants' keeps 1,200 calls as ticks;
       // explicit vcfDisplayMode = 'histogram' shows histogram even with 5 calls at 1 kb!
       vcfItem.vcfFilterStatus = 'all';
       vcfItem.vcfDisplayMode = 'variants';
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(vcfSec.hasVcfBins, false);
       assert.strictEqual(vcfSec.packedVariants.length, 1200);

       vcfItem.vcfDisplayMode = 'histogram';
       state.viewStart0 = 2000000;
       state.viewEnd0 = 2001000; // 1 kb window with only 5 variants
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(vcfSec.hasVcfBins, true);
       assert.strictEqual(vcfSec.totalBinCalls, 5);

       // Backend-truncated dense callset (`variants: []`, `bins: [...]`) with active filter
       // marks `binsAreFiltered === false` and displays the dense-callset notice.
       vcfItem.vcfDisplayMode = 'auto';
       vcfItem.vcfFilterStatus = 'pass';
       state.viewStart0 = 0;
       state.viewEnd0 = 50000000;
       state.data = makeRegionData('chr1', 0, 50000000, {
         uri: 'gs://bucket/somatic.vcf.gz',
         file_name: 'somatic.vcf.gz',
         sample_name: 'Somatic VCF',
         variants: [],
         bins: [
           {
             start: 0,
             end: 50000000,
             count: 9500,
             snv_count: 9000,
             ins_count: 250,
             del_count: 250,
           },
         ],
       });
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       vcfSec = layout.sections.find((s) => s.type === 'vcf');
       assert.strictEqual(vcfSec.hasVcfBins, true);
       assert.strictEqual(vcfSec.binsAreFiltered, false);
       const svgTruncHist = context.buildCompositeSnapshotSvg('Truncated VCF Hist');
       assert.strictEqual(
           svgTruncHist.includes('Filters not applied on dense callsets'), true);

       // 3. BED explicit `Histogram` mode & configurable `bedHistogramThreshold` (500 / 1,000 / 2,500)
       const bedIntervals600 = Array.from({length: 600}, (_, i) => ({
         chrom: 'chr1',
         pos: 10000 + i * 8000,
         end_pos: 12000 + i * 8000,
         name: `FEAT_${i}`,
         strand: '+',
         blocks: [],
       }));
       state.viewStart0 = 0;
       state.viewEnd0 = 5000000;
       state.data = makeRegionData(
           'chr1', 0, 5000000,
           {
             uri: 'gs://bucket/somatic.vcf.gz',
             file_name: 'somatic.vcf.gz',
             sample_name: 'Somatic VCF',
             variants: [],
             bins: [],
           },
           {
             uri: 'gs://bucket/genes.bed.gz',
             file_name: 'genes.bed.gz',
             sample_name: 'Genes BED',
             intervals: bedIntervals600,
             bins: [],
           });
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       let bedSec = layout.sections.find((s) => s.type === 'bed');
       assert.strictEqual(
           bedSec.hasBedBins, false,
           '600 BED features at 5 Mb must stay in compact micro-bars under default 1,000 threshold');
       assert.strictEqual(bedSec.isCompactMicroBed, true);

       // Lower BED Histogram Threshold to 500 via right-click menu -> switches to Histogram!
       context.openTrackContextMenu(bedItem, 100, 100);
       const bedTh500Btn =
           document.getElementById('track-context-menu')
               .querySelector('[data-action="bed-hist-threshold"][data-val="500"]');
       assert.ok(bedTh500Btn, 'Expected 500 threshold button in BED context menu');
       bedTh500Btn.click();
       assert.strictEqual(bedItem.bedHistogramThreshold, 500);
       layout = context.computePileupLayout(state.data);
       bedSec = layout.sections.find((s) => s.type === 'bed');
       assert.strictEqual(bedSec.hasBedBins, true);
       assert.ok(bedSec.totalBinIntervals >= 600);
       assert.ok(Math.abs(bedSec.meanCoverageFrac - 0.24) < 0.01);

       // Explicit BED `Histogram` mode even when zoomed in to 25 kb (only 3 intervals)
       bedItem.bedHistogramThreshold = 1000;
       bedItem.bedDisplayMode = 'histogram';
       state.viewStart0 = 10000;
       state.viewEnd0 = 35000;
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       bedSec = layout.sections.find((s) => s.type === 'bed');
       assert.strictEqual(bedSec.hasBedBins, true);
       assert.ok(bedSec.totalBinIntervals >= 3);

       // 4. Per-track BAM & Pangenome `readVisibilityBp` at 90 kb viewport + fetchRegion sub-query flags + URL & YAML round-trip
       state.trackList = context.buildNormalizedTrackList([
         {
           name: 'BAM 50kb Default',
           type: 'bam',
           path: 'gs://bucket/bam_50k.bam',
           readVisibilityBp: 50000,
         },
         {
           name: 'BAM 250kb Wide',
           type: 'bam',
           path: 'gs://bucket/bam_250k.bam',
           readVisibilityBp: 250000,
         },
         {
           name: 'HPRC Graph 100kb',
           type: 'pangenome',
           path: 'gs://bucket/hprc.gbz.db',
           readVisibilityBp: 100000,
         },
         {
           name: 'Tuned VCF',
           type: 'vcf',
           path: 'gs://bucket/tuned.vcf.gz',
           vcfDisplayMode: 'variants',
           vcfHistogramThreshold: 2500,
         },
         {
           name: 'Tuned BED',
           type: 'bed',
           path: 'gs://bucket/tuned.bed.gz',
           bedDisplayMode: 'histogram',
           bedHistogramThreshold: 500,
         },
       ]);
       context.syncDerivedTrackEntriesFromList();

       // Intercept `/api/region` calls to verify per-BAM `skip_reads` & `pangenome_skip_reads` at 90 kb viewport
       const seenRegionUrls = [];
       const origFetch = context.fetch;
       context.fetch = context.window.fetch = async (url) => {
         const u = String(url);
         if (u.startsWith('/api/region')) {
           seenRegionUrls.push(u);
           return {
             ok: true,
             json: async () => ({
               contig: 'chr1',
               contig_length: chr1Len,
               start: 10000001,
               end: 10090000,
               start_0based: 10000000,
               end_0based: 10090000,
               ref_seq: '',
               contigs,
               bam_tracks: [],
               vcf_tracks: [],
               bed_tracks: [],
               bigwig_tracks: [],
               bedpe_tracks: [],
               seg_tracks: [],
               pangenome_tracks: [],
               warnings: [],
             }),
           };
         }
         return origFetch(url);
       };
       state.contig = 'chr1';
       state.start = 10000001;
       state.end = 10090000; // 90 kb viewport (> 50 kb, <= 100 kb & <= 250 kb)
       state.viewStart0 = 10000000;
       state.viewEnd0 = 10090000;
       await context.fetchRegion({keepView: true});
       context.fetch = context.window.fetch = origFetch;
       const decodedReqs = seenRegionUrls.map((u) => decodeURIComponent(u));
       const bam50kReq = decodedReqs.find((u) => u.includes('bam_50k.bam'));
       const bam250kReq = decodedReqs.find((u) => u.includes('bam_250k.bam'));
       const pgReq = decodedReqs.find((u) => u.includes('hprc.gbz.db'));
       assert.ok(
           bam50kReq && bam50kReq.includes('skip_reads=true'),
           `Expected skip_reads=true on 50kb BAM at 90kb viewport, got: ${bam50kReq}`);
       assert.ok(
           bam250kReq && !bam250kReq.includes('skip_reads=true'),
           `Expected reads NOT skipped on 250kb BAM at 90kb viewport, got: ${bam250kReq}`);
       assert.ok(
           pgReq && pgReq.includes('pangenome_skip_reads=[false]'),
           `Expected pangenome_skip_reads=[false] on 100kb Pangenome at 90kb viewport, got: ${pgReq}`);

       state.data = {
         contig: 'chr1',
         contig_length: chr1Len,
         start: 10000001,
         end: 10090000,
         start_0based: 10000000,
         end_0based: 10090000,
         ref_seq: '',
         contigs,
         bam_tracks: [
           {
             uri: 'gs://bucket/bam_50k.bam',
             file_name: 'bam_50k.bam',
             sample_name: 'BAM 50k',
             track_index: 0,
             data: {
               reads: [],
               coverage: [],
               approx_coverage: [{start: 10000000, end: 10090000, depth: 32}],
               splice_junctions: [],
               total_reads_in_region: 0,
               sampled: false,
               reads_skipped_zoom: true,
               max_row: 0,
             },
           },
           {
             uri: 'gs://bucket/bam_250k.bam',
             file_name: 'bam_250k.bam',
             sample_name: 'BAM 250k',
             track_index: 1,
             data: {
               reads: [
                 {
                   read_name: 'wide_hifi_read_1',
                   flag: 0,
                   pos: 10010000,
                   end_pos: 10030000,
                   mapq: 60,
                   is_reverse: false,
                   is_paired: false,
                   is_proper_pair: false,
                   is_duplicate: false,
                   is_supplementary: false,
                   insert_size: 0,
                   read_len: 20000,
                   left_soft_clip: 0,
                   right_soft_clip: 0,
                   spans: [{start: 10010000, end: 10030000, read_start: 0}],
                   mismatches: [],
                   insertions: [],
                   deletions: [],
                   ref_skips: [],
                   mean_base_qual: 35,
                   row: 0,
                 },
               ],
               coverage: [{pos: 10010000, depth: 1, a: 1, c: 0, g: 0, t: 0}],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: 1,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 0,
             },
           },
         ],
         vcf_tracks: [
           {
             uri: 'gs://bucket/tuned.vcf.gz',
             file_name: 'tuned.vcf.gz',
             sample_name: 'Tuned VCF',
             variants: [],
             bins: [],
           },
         ],
         bed_tracks: [
           {
             uri: 'gs://bucket/tuned.bed.gz',
             file_name: 'tuned.bed.gz',
             sample_name: 'Tuned BED',
             intervals: [],
             bins: [],
           },
         ],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [
           {
             uri: 'gs://bucket/hprc.gbz.db',
             file_name: 'hprc.gbz.db',
             sample_name: 'HPRC',
             skipped_zoom: false,
             total_haplotypes: 2,
             distinct_walks: 1,
             node_count: 3,
             edge_count: 2,
             reference_path: 'GRCh38#0#chr1',
             ref_nodes: [],
             snarls: [],
             walks: [
               {
                 walk_id: 'GRCh38#0#chr1',
                 sample_name: 'GRCh38',
                 haplotype: 0,
                 is_reference: true,
                 pos: 10005000,
                 end_pos: 10085000,
                 spans: [{start: 10005000, end: 10085000, read_start: 0}],
                 mismatches: [],
                 insertions: [],
                 deletions: [],
               },
             ],
           },
         ],
         warnings: [],
       };
       context.prepareTracksData(null, state.data);
       context.invalidatePileupCache();
       layout = context.computePileupLayout(state.data);
       const bamSecs = layout.sections.filter((s) => s.type === 'bam');
       const pgSec = layout.sections.find((s) => s.type === 'pangenome');
       assert.strictEqual(bamSecs.length, 2);
       assert.strictEqual(
           bamSecs[0].readsSkipped, true,
           '50 kb BAM track must skip reads at 90 kb viewport');
       assert.strictEqual(
           bamSecs[1].readsSkipped, false,
           '250 kb BAM track must render reads at 90 kb viewport');
       assert.strictEqual(
           pgSec.skippedZoom, false,
           '100 kb Pangenome track must render walks at 90 kb viewport');

       // Stateless Share URL round-trip (`rvb`, `vdm`, `vht`, `bdm`, `bht`)
       const sharePayload = context.buildStatelessShareState();
       const sharedBamWide =
           sharePayload.tr.find((t) => t.p === 'gs://bucket/bam_250k.bam');
       const sharedPg =
           sharePayload.tr.find((t) => t.p === 'gs://bucket/hprc.gbz.db');
       const sharedVcf =
           sharePayload.tr.find((t) => t.p === 'gs://bucket/tuned.vcf.gz');
       const sharedBed =
           sharePayload.tr.find((t) => t.p === 'gs://bucket/tuned.bed.gz');
       assert.strictEqual(sharedBamWide.rvb, 250000);
       // 100 kb is the default, so it is left out of the share payload.
       assert.strictEqual(sharedPg.rvb, undefined);
       assert.strictEqual(
           sharePayload.tr.find((t) => t.p === 'gs://bucket/bam_50k.bam').rvb,
           50000);
       assert.strictEqual(sharedVcf.vdm, 'variants');
       assert.strictEqual(sharedVcf.vht, 2500);
       assert.strictEqual(sharedBed.bdm, 'histogram');
       assert.strictEqual(sharedBed.bht, 500);

       // Mutate in-memory tracks, then restore from Share payload
       state.trackList = [];
       context.applyStatelessStatePayload(sharePayload);
       const restBamWide = state.trackList.find(
           (t) => t.type === 'bam' && t.path === 'gs://bucket/bam_250k.bam');
       const restPg = state.trackList.find(
           (t) => t.type === 'pangenome' && t.path === 'gs://bucket/hprc.gbz.db');
       const restVcf = state.trackList.find(
           (t) => t.type === 'vcf' && t.path === 'gs://bucket/tuned.vcf.gz');
       const restBed = state.trackList.find(
           (t) => t.type === 'bed' && t.path === 'gs://bucket/tuned.bed.gz');
       assert.strictEqual(restBamWide.readVisibilityBp, 250000);
       assert.strictEqual(restPg.readVisibilityBp, 100000);
       assert.strictEqual(restVcf.vcfDisplayMode, 'variants');
       assert.strictEqual(restVcf.vcfHistogramThreshold, 2500);
       assert.strictEqual(restBed.bedDisplayMode, 'histogram');
       assert.strictEqual(restBed.bedHistogramThreshold, 500);

       // YAML export includes all new per-track keys cleanly
       const yamlText = context.exportCurrentTracksYaml();
       assert.ok(yamlText.includes('read_visibility_bp: 250000'));
       // 50 kb is no longer the default, so it is written out; 100 kb is not.
       assert.ok(yamlText.includes('read_visibility_bp: 50000'));
       assert.strictEqual(yamlText.includes('read_visibility_bp: 100000'), false);
       assert.ok(yamlText.includes('vcf_display_mode: "variants"'));
       assert.ok(yamlText.includes('vcf_histogram_threshold: 2500'));
       assert.ok(yamlText.includes('bed_display_mode: "histogram"'));
       assert.ok(yamlText.includes('bed_histogram_threshold: 500'));
     });

  it('clicking a chromosome in Genome-Wide View selects the chromosome in #contig-select and completes async progressive fetchRegion without abortController clobber',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 15));

       const chr1Len = 248956422;
       const chr2Len = 242193529;
       const chrXLen = 156040895;
       const totalBp = chr1Len + chr2Len + chrXLen;
       const contigs = [
         {name: 'chr1', length: chr1Len},
         {name: 'chr2', length: chr2Len},
         {name: 'chrX', length: chrXLen},
       ];
       const genomeChroms = [
         {name: 'chr1', short_name: '1', length: chr1Len, offset: 0},
         {name: 'chr2', short_name: '2', length: chr2Len, offset: chr1Len},
         {
           name: 'chrX',
           short_name: 'X',
           length: chrXLen,
           offset: chr1Len + chr2Len,
         },
       ];

       const makeWholeGenomePayload = () => ({
         contig: 'all',
         contig_length: totalBp,
         ref_assembly: 'GRCh38',
         start: 1,
         end: totalBp,
         start_0based: 0,
         end_0based: totalBp,
         ref_seq: '',
         contigs,
         genome_chroms: genomeChroms,
         bam_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/sample.bam',
             resolved_path: 'gs://bucket/sample.bam',
             file_name: 'sample.bam',
             sample_name: 'HG002',
             data: {
               reads: [],
               reads_skipped_zoom: true,
               max_row: 0,
               coverage: [],
               approx_coverage: [
                 {start: 0, end: chr1Len, depth: 36.0},
                 {start: chr1Len, end: chr1Len + chr2Len, depth: 34.0},
                 {start: chr1Len + chr2Len, end: totalBp, depth: 18.0},
               ],
               splice_junctions: [],
             },
           },
         ],
         vcf_tracks: [
           {
             track_index: 0,
             uri: 'gs://bucket/calls.vcf.gz',
             file_name: 'calls.vcf.gz',
             sample_name: 'Calls',
             variants: [],
             bins: [],
           },
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
         telemetry: {elapsed_ms: 5, index_cache_hit: true},
       });

       const requestedContigs = [];
       context.fetch = context.window.fetch = async (url) => {
         const u = String(url);
         const qIdx = u.indexOf('?');
         const params = new URLSearchParams(qIdx >= 0 ? u.slice(qIdx + 1) : '');
         const reqContig = params.get('contig') || 'all';
         requestedContigs.push(reqContig);
         await new Promise((r) => setTimeout(r, 5));
         if (reqContig === 'all') {
           return {
             ok: true,
             status: 200,
             async json() {
               return makeWholeGenomePayload();
             },
           };
         }
         const matchCtg = contigs.find((c) => c.name === reqContig) || contigs[0];
         const hasBam = Boolean(params.get('bam'));
         return {
           ok: true,
           status: 200,
           async json() {
             return {
               contig: matchCtg.name,
               contig_length: matchCtg.length,
               ref_assembly: 'GRCh38',
               start: 1,
               end: matchCtg.length,
               start_0based: 0,
               end_0based: matchCtg.length,
               ref_seq: '',
               contigs,
               genome_chroms: [],
               bam_tracks: hasBam ?
                   [
                     {
                       track_index: 0,
                       uri: 'gs://bucket/sample.bam',
                       resolved_path: 'gs://bucket/sample.bam',
                       file_name: 'sample.bam',
                       sample_name: 'HG002',
                       data: {
                         reads: [],
                         reads_skipped_zoom: true,
                         max_row: 0,
                         coverage: [],
                         approx_coverage: [
                           {start: 0, end: matchCtg.length, depth: 34.5},
                         ],
                         splice_junctions: [],
                       },
                     },
                   ] :
                   [],
               vcf_tracks: !hasBam ?
                   [
                     {
                       track_index: 0,
                       uri: 'gs://bucket/calls.vcf.gz',
                       file_name: 'calls.vcf.gz',
                       sample_name: 'Calls',
                       variants: [],
                       bins: [],
                     },
                   ] :
                   [],
               bed_tracks: [],
               bigwig_tracks: [],
               bedpe_tracks: [],
               seg_tracks: [],
               pangenome_tracks: [],
               warnings: [],
               telemetry: {elapsed_ms: 4, index_cache_hit: true},
             };
           },
         };
       };

       // Configure multi-wave tracks (FASTA + BAM + VCF => useProgressiveSplit === true)
       state.fastaUri = 'gs://bucket/GRCh38.fa';
       state.trackList = context.buildNormalizedTrackList([
         {id: 'cov-1', type: 'coverage', path: 'gs://bucket/sample.bam', name: 'Cov'},
         {id: 'bam-1', type: 'bam', path: 'gs://bucket/sample.bam', name: 'HG002'},
         {id: 'vcf-1', type: 'vcf', path: 'gs://bucket/calls.vcf.gz', name: 'Calls'},
       ]);
       context.syncDerivedTrackEntriesFromList();

       // Load All (Whole Genome)
       state.contig = 'all';
       state.start = 1;
       state.end = totalBp;
       state.pendingWholeContig = false;
       context.syncViewFromStartEnd();
       await context.fetchRegion();
       assert.strictEqual(state.data.contig, 'all');
       assert.strictEqual(els.contigSelect.value, 'all');
       assert.strictEqual(els.locusInput.value, 'All');

       const ovRect = els.overviewCanvas.getBoundingClientRect();
       const left = state.leftMargin;
       const plotW = Math.max(100, ovRect.width - left - state.rightMargin);
       const chr2X = left + ((chr1Len + chr2Len * 0.5) / totalBp) * plotW;
       const chrXX = left + ((chr1Len + chr2Len + chrXLen * 0.5) / totalBp) * plotW;

       // 1. Click chr2 on #overview-canvas ideogram bar WITH 4.5px trackpad jitter:
       //    must immediately select 'chr2' in #contig-select AND complete async fetchRegion
       //    so state.data.contig transitions from 'all' -> 'chr2'!
       requestedContigs.length = 0;
       els.overviewCanvas.dispatchEvent({
         type: 'mousedown',
         button: 0,
         clientX: ovRect.left + chr2X,
         clientY: ovRect.top + 14,
         preventDefault() {},
       });
       context.window.dispatchEvent({
         type: 'mousemove',
         clientX: ovRect.left + chr2X + 4.5,
         clientY: ovRect.top + 14,
       });
       context.window.dispatchEvent({
         type: 'mouseup',
         button: 0,
         clientX: ovRect.left + chr2X + 4.5,
         clientY: ovRect.top + 14,
       });

       // Immediate synchronous UI selection before network settles:
       assert.strictEqual(
           els.contigSelect.value, 'chr2',
           '#contig-select must immediately switch from all to chr2 upon click');
       assert.strictEqual(state.contig, 'chr2');
       assert.strictEqual(state.start, 1);
       assert.strictEqual(state.end, chr2Len);

       // Wait for async progressive fetchRegion waves to settle:
       await new Promise((r) => setTimeout(r, 35));
       assert.ok(
           requestedContigs.includes('chr2'),
           'Expected /api/region?contig=chr2 sub-queries to be issued');
       assert.strictEqual(
           state.data.contig, 'chr2',
           'Progressive fetchRegion responses must NOT be dropped by abortController clobber');
       assert.strictEqual(state.data.contig_length, chr2Len);
       assert.strictEqual(els.contigSelect.value, 'chr2');
       assert.strictEqual(state.loading, false);

       // 2. Return to All view, hover ruler (y=40) and ref band (y=75), and click chrX at y=75:
       els.contigSelect.value = 'all';
       els.contigSelect.dispatchEvent({type: 'change'});
       await new Promise((r) => setTimeout(r, 35));
       assert.strictEqual(state.data.contig, 'all');
       assert.strictEqual(els.contigSelect.value, 'all');

       context.handleCanvasMouseMove(
           {clientX: ovRect.left + chrXX, clientY: ovRect.top + 40}, false);
       assert.ok(
           state.hoverGenomeChrom && state.hoverGenomeChrom.chrom.name === 'chrX',
           'Hovering chromosome ruler column (y=40) must set hoverGenomeChrom to chrX');
       assert.strictEqual(els.overviewCanvas.style.cursor, 'pointer');

       els.overviewCanvas.dispatchEvent({
         type: 'mousedown',
         button: 0,
         clientX: ovRect.left + chrXX,
         clientY: ovRect.top + 75,
         preventDefault() {},
       });
       context.window.dispatchEvent({
         type: 'mouseup',
         button: 0,
         clientX: ovRect.left + chrXX,
         clientY: ovRect.top + 75,
       });
       assert.strictEqual(els.contigSelect.value, 'chrX');
       await new Promise((r) => setTimeout(r, 35));
       assert.strictEqual(state.data.contig, 'chrX');
       assert.strictEqual(state.end, chrXLen);

       // 3. Return to All view and double-click empty chromosome column on #pileup-canvas:
       els.contigSelect.value = 'all';
       els.contigSelect.dispatchEvent({type: 'change'});
       await new Promise((r) => setTimeout(r, 35));
       assert.strictEqual(state.data.contig, 'all');

       const pRect = els.pileupCanvas.getBoundingClientRect();
       els.pileupCanvas.dispatchEvent({
         type: 'dblclick',
         clientX: pRect.left + chr2X,
         clientY: pRect.top + 20,
         preventDefault() {},
       });
       assert.strictEqual(els.contigSelect.value, 'chr2');
       await new Promise((r) => setTimeout(r, 35));
       assert.strictEqual(state.data.contig, 'chr2');
       assert.strictEqual(state.end, chr2Len);
     });

  it('appends remaining insertion bases after the expanded insertion gap when a VCF insertion is longer than exp.length',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;
       state.contig = 'chr1';
       state.start = 10001;
       state.end = 10020;
       state.viewStart0 = 10000;
       state.viewEnd0 = 10020;
       state.expandedInsertions = [];
       state.variantSupportFilter = null;

       const bamUri = 'https://example.org/ins_1bp.bam';
       const vcfUri = 'https://example.org/ins_2bp.vcf.gz';
       state.trackList = [
         {
           id: 'bam_ins_1',
           type: 'bam',
           path: bamUri,
           name: 'BAM',
           visible: true,
         },
         {
           id: 'vcf_ins_1',
           type: 'vcf',
           path: vcfUri,
           name: 'VCF',
           visible: true,
           vcfMultiallelicMode: 'all',
         },
       ];

       const ins2bpVar = {
         chrom: 'chr1',
         pos: 10005,
         end_pos: 10006,
         vcf_pos: 10006,
         id: 'ins2bp',
         ref_allele: 'A',
         alt_allele: 'ATT',
         variant_type: 'Insertion',
         filter: '.',
         genotype: '0/1',
         qual: '50',
       };
       const ins24bpVar = {
         chrom: 'chr1',
         pos: 10012,
         end_pos: 10013,
         vcf_pos: 10013,
         id: 'ins24bp',
         ref_allele: 'C',
         alt_allele: 'CTACGTACGTACGTACGTACGTACG',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '0/1',
         qual: '60',
       };
       const symInsVar = {
         chrom: 'chr1',
         pos: 10015,
         end_pos: 10016,
         vcf_pos: 10016,
         id: 'symIns',
         ref_allele: 'G',
         alt_allele: '<INS>',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '0/1',
         info_fields: {SVLEN: '50'},
       };
       const adjacentSnv = {
         chrom: 'chr1',
         pos: 10006,
         end_pos: 10007,
         vcf_pos: 10007,
         id: 'adjSnv',
         ref_allele: 'G',
         alt_allele: 'C',
         variant_type: 'SNV',
         filter: 'PASS',
         genotype: '0/1',
         qual: '60',
       };

       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start_0based: 9980,
         end_0based: 10050,
         ref_seq: 'ACGT'.repeat(20),
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: [
           {
             track_index: 0,
             uri: bamUri,
             resolved_path: bamUri,
             file_name: 'ins_1bp.bam',
             sample_name: 'HG002',
             data: {
               reads: [
                 {
                   read_name: 'r_1bp_ins',
                   pos: 10000,
                   end_pos: 10019,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 10000, end: 10019}],
                   mismatches: [],
                   insertions: [
                     {pos: 10006, length: 1, bases: 'T', mean_qual: 35},
                     {pos: 10013, length: 2, bases: 'TA', mean_qual: 35},
                     {pos: 10016, length: 1, bases: 'A', mean_qual: 35},
                   ],
                   deletions: [],
                   ref_skips: [],
                   row: 0,
                 },
               ],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: 1,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 1,
             },
           },
         ],
         vcf_tracks: [
           {
             track_index: 0,
             uri: vcfUri,
             resolved_path: vcfUri,
             file_name: 'ins_2bp.vcf.gz',
             sample_name: 'HG002',
             has_qual: true,
             filter_ids: ['PASS'],
             info_schema: [],
             format_schema: [],
             variants: [ins2bpVar, adjacentSnv, ins24bpVar, symInsVar],
             bins: [],
           },
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       // Expand 10006 as a 1-bp insertion, 10013 as a 2-bp insertion, and 10016 as 1-bp
       context.toggleExpandedInsertion(10006, 1);
       context.toggleExpandedInsertion(10013, 2);
       context.toggleExpandedInsertion(10016, 1);
       context.invalidatePileupCache();

       const plotW =
           els.pileupCanvas.clientWidth - state.leftMargin - state.rightMargin;
       const proj = context.buildCoordProjector(state.leftMargin, plotW);
       assert.strictEqual(proj.expansionMap.get(10006).length, 1);
       assert.strictEqual(proj.expansionMap.get(10013).length, 2);

       const pileupLayout = context.computePileupLayout(state.data);
       const vcfSec = pileupLayout.sections.find((s) => s.type === 'vcf');
       assert.ok(vcfSec, 'Expected VCF section');

       const packedIns2 =
           vcfSec.packedVariants.find((v) => v.id === 'ins2bp');
       const packedAdjSnv =
           vcfSec.packedVariants.find((v) => v.id === 'adjSnv');
       const packedIns24 =
           vcfSec.packedVariants.find((v) => v.id === 'ins24bp');
       const packedSymIns =
           vcfSec.packedVariants.find((v) => v.id === 'symIns');
       assert.ok(packedIns2 && packedAdjSnv && packedIns24 && packedSymIns);

       // 1. +TT in a 1-bp expanded gap: 1st 'T' fills [gx1, gx2], 2nd 'T' appended after gx2
       const lay2 = packedIns2._glyphLayout;
       assert.strictEqual(lay2.isExpandedIns, true);
       assert.strictEqual(lay2.expCols, 1);
       assert.strictEqual(lay2.overflowLen, 1);
       assert.strictEqual(lay2.overflowBasesText, 'T');
       assert.strictEqual(lay2.overflowMetaText, '');
       assert.ok(
           Math.abs(lay2.gapEndX - proj.xAfter(10006)) < 0.05,
           'In-gap portion must end directly on proj.xAfter(10006)');
       assert.ok(
           lay2.x2 >= lay2.gapEndX + 14,
           'Glyph x2 must extend past gapEndX to enclose the appended tail base');
       assert.notStrictEqual(
           packedIns2._row, packedAdjSnv._row,
           'Adjacent SNV at 10006 must stack onto a different row instead of colliding with the appended tail');

       // 2. 24-bp insertion in a 2-bp expanded gap: first 2 bases ('TA') fill gap, remaining 22 bases summarize with … (24bp)
       const lay24 = packedIns24._glyphLayout;
       assert.strictEqual(lay24.isExpandedIns, true);
       assert.strictEqual(lay24.expCols, 2);
       assert.strictEqual(lay24.overflowLen, 22);
       assert.strictEqual(lay24.overflowBasesText, 'CGTACGTACGTA');
       assert.strictEqual(lay24.overflowMetaText, '… (24bp)');

       // 3. Symbolic <INS> must stay unexpanded rather than spelling '<', 'I', 'N'
       assert.strictEqual(packedSymIns._glyphLayout.isExpandedIns, false);

       // 4. Canvas rendering & hit-testing over the appended tail
       const pCtx = els.pileupCanvas.getContext('2d');
       pCtx.ops = [];
       context.renderPileupCanvas(pCtx);
       const vcfFillTexts = pCtx.ops
           .filter(
               (op) => op[0] === 'fillText' && op[3] >= vcfSec.startY &&
                   op[3] <= vcfSec.endY)
           .map((op) => ({text: op[1], x: op[2], y: op[3]}));
       const row0Y =
           vcfSec.startY + vcfSec.vcfTopPad + (packedIns2._row || 0) * vcfSec.vcfRowPitch;
       const ins2RowTexts = vcfFillTexts.filter(
           (t) => Math.abs(t.y - (row0Y + 10.6)) < 1.5 && t.text === 'T');
       assert.ok(
           ins2RowTexts.some((t) => t.x > lay2.junctionX && t.x < lay2.gapEndX),
           'First T must render inside the expanded insertion gap [junctionX, gapEndX]');
       assert.ok(
           ins2RowTexts.some((t) => t.x >= lay2.gapEndX && t.x < lay2.x2),
           'Appended second T must render after gapEndX inside [gapEndX, x2]');
       assert.ok(
           vcfFillTexts.some((t) => t.text === '… (24bp)'),
           'Long insertion overflow must render … (24bp) summary in the appended tail');

       const tailMidX = (lay2.gapEndX + lay2.x2) / 2;
       const tailMidY = row0Y + 7;
       const hitTail = context.hitTestPileupAt(
           state.data, tailMidX, tailMidY, state.leftMargin, proj);
       assert.ok(
           hitTail && hitTail.variant && hitTail.variant.id === 'ins2bp',
           'Hovering/clicking the appended overflow tail must hit the VCF insertion');

       const svgOut = context.buildCompositeSnapshotSvg('Expanded Ins Tail');
       assert.ok(
           svgOut.includes('… (24bp)') && svgOut.includes('>C</text>') &&
               svgOut.includes('>G</text>') && svgOut.includes('>T</text>'),
           'Vector SVG export must include the nucleotide-colored appended insertion tail and length summary');
     });

  it('connects BED regions and BED12 exon/intron spans across expanded insertions with dotted outlines',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;

       state.contig = 'chr1';
       state.start = 10001;
       state.end = 10020;
       state.viewStart0 = 10000;
       state.viewEnd0 = 10020;
       state.expandedInsertions = [];

       const bedUri = 'https://example.org/regions.bed.gz';
       state.trackList = [
         {
           id: 'bed_ins_bridge_1',
           type: 'bed',
           path: bedUri,
           name: 'Regions BED',
           visible: true,
         },
       ];

       const plainRegion = {
         contig: 'chr1',
         pos: 10002,
         end_pos: 10010,
         name: 'CallableRegion',
         strand: '.',
         blocks: [],
       };
       const geneRegion = {
         contig: 'chr1',
         pos: 10001,
         end_pos: 10019,
         name: 'GENE1',
         strand: '+',
         thick_start: 10004,
         thick_end: 10018,
         blocks: [
           [10001, 10009],
           [10014, 10019],
         ],
       };

       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start_0based: 9980,
         end_0based: 10050,
         ref_seq: 'ACGT'.repeat(20),
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [
           {
             track_index: 0,
             uri: bedUri,
             resolved_path: bedUri,
             file_name: 'regions.bed.gz',
             intervals: [plainRegion, geneRegion],
             bins: [],
           },
         ],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       // Expand insertion at 10006 (inside both plainRegion and GENE1 CDS exon 1)
       // and at 10011 (inside GENE1 intron, NOT inside plainRegion [10002, 10010))
       context.toggleExpandedInsertion(10006, 2);
       context.toggleExpandedInsertion(10011, 2);
       context.invalidatePileupCache();

       const plotW = 960 - state.leftMargin - state.rightMargin;
       const proj = context.buildCoordProjector(state.leftMargin, plotW);
       const gx1At10006 = proj.xBefore(10006);
       const gx2At10006 = proj.xAfter(10006);
       const gx1At10011 = proj.xBefore(10011);
       const gx2At10011 = proj.xAfter(10011);

       const pileupLayout = context.computePileupLayout(state.data);
       const bedSec = pileupLayout.sections.find((s) => s.type === 'bed');
       assert.ok(bedSec, 'Expected BED section');

       // Record dashed stroke segments drawn inside the BED section
       let curDash = [];
       let curPath = [];
       const dashedSegments = [];
       const recCtx = {
         canvas: els.pileupCanvas,
         fillStyle: '',
         strokeStyle: '',
         lineWidth: 1,
         lineCap: 'butt',
         lineJoin: 'miter',
         globalAlpha: 1,
         font: '',
         textAlign: 'left',
         textBaseline: 'alphabetic',
         save() {
           this._savedDash = (this._savedDash || []).concat([curDash.slice()]);
         },
         restore() {
           if (this._savedDash && this._savedDash.length > 0) {
             curDash = this._savedDash.pop();
           }
         },
         beginPath() {
           curPath = [];
         },
         closePath() {},
         clip() {},
         rect() {},
         arc() {},
         fill() {},
         fillRect() {},
         strokeRect() {},
         fillText() {},
         measureText(s) {
           return {width: String(s || '').length * 6.2};
         },
         setLineDash(d) {
           curDash = Array.isArray(d) ? d.slice() : [];
         },
         moveTo(x, y) {
           curPath.push({op: 'M', x, y});
         },
         lineTo(x, y) {
           const prev = curPath[curPath.length - 1];
           curPath.push({op: 'L', x, y});
           if (prev && curDash.length === 2 && Math.abs(curDash[0] - 2.0) < 0.05 &&
               y >= bedSec.startY && y <= bedSec.endY) {
             dashedSegments.push({x1: prev.x, y1: prev.y, x2: x, y2: y});
           }
         },
         stroke() {},
       };
       context.renderPileupCanvas(recCtx);

       const packedPlain =
           bedSec.packedIntervals.find((iv) => iv.name === 'CallableRegion');
       const packedGene =
           bedSec.packedIntervals.find((iv) => iv.name === 'GENE1');
       assert.ok(packedPlain && packedGene);

       const plainY =
           bedSec.startY + bedSec.bedTopPad + (packedPlain._row || 0) * bedSec.bedRowPitch;
       const geneY =
           bedSec.startY + bedSec.bedTopPad + (packedGene._row || 0) * bedSec.bedRowPitch;
       const barH = bedSec.bedBarH || 13;

       // 1. Blockless BED interval gets top and bottom dotted outline lines across 10006
       const plainTopBridge = dashedSegments.find(
           (s) => Math.abs(s.y1 - plainY) < 0.5 &&
               Math.abs(s.x1 - gx1At10006) < 0.5 &&
               Math.abs(s.x2 - gx2At10006) < 0.5);
       const plainBotBridge = dashedSegments.find(
           (s) => Math.abs(s.y1 - (plainY + barH)) < 0.5 &&
               Math.abs(s.x1 - gx1At10006) < 0.5 &&
               Math.abs(s.x2 - gx2At10006) < 0.5);
       assert.ok(
           plainTopBridge && plainBotBridge,
           'Plain BED region must draw top and bottom dotted outline across the 10006 expanded insertion');

       // PlainRegion [10002, 10010) must NOT bridge across 10011 outside its interval
       const plainSpurious10011 = dashedSegments.find(
           (s) => (Math.abs(s.y1 - plainY) < 0.5 ||
                   Math.abs(s.y1 - (plainY + barH)) < 0.5) &&
               Math.abs(s.x1 - gx1At10011) < 0.5);
       assert.strictEqual(
           plainSpurious10011, undefined,
           'BED region must not draw a dotted outline across insertions outside [pos, end_pos)');

       // 2. BED12 gene draws top/bottom exon dotted outline across 10006 AND single midY intron dotted bridge across 10011
       const geneTopBridge = dashedSegments.find(
           (s) => Math.abs(s.y1 - geneY) < 0.5 &&
               Math.abs(s.x1 - gx1At10006) < 0.5 &&
               Math.abs(s.x2 - gx2At10006) < 0.5);
       const geneBotBridge = dashedSegments.find(
           (s) => Math.abs(s.y1 - (geneY + barH)) < 0.5 &&
               Math.abs(s.x1 - gx1At10006) < 0.5 &&
               Math.abs(s.x2 - gx2At10006) < 0.5);
       const geneIntronBridge = dashedSegments.find(
           (s) => Math.abs(s.y1 - (geneY + barH / 2)) < 0.5 &&
               Math.abs(s.x1 - gx1At10011) < 0.5 &&
               Math.abs(s.x2 - gx2At10011) < 0.5);
       assert.ok(
           geneTopBridge && geneBotBridge && geneIntronBridge,
           'BED12 gene must bridge spanning exons with top/bottom dotted lines and spanning introns with a midY dotted line');

       // 3. Vector SVG export contains the `stroke-dasharray="2,2.2"` bridge paths
       const svgOut = context.buildCompositeSnapshotSvg('BED Dotted Insertion');
       assert.ok(
           svgOut.includes('stroke-dasharray="2,2.2"'),
           'Vector SVG export must include dotted BED insertion bridge strokes');
     });

  it('auto-expands insertions at the stepped benchmark site across immediate and async BAM waves while preserving manual expansions',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const bamUri = 'https://example.org/bench_step.bam';
       const truthUri = 'https://example.org/bench_truth.vcf.gz';
       const queryUri = 'https://example.org/bench_query.vcf.gz';

       state.contig = 'chr1';
       state.start = 1000;
       state.end = 1200;
       state.viewStart0 = 999;
       state.viewEnd0 = 1200;
       state.expandedInsertions = [
         {contig: 'chr1', pos: 500, length: 2},
       ];
       state.trackList = context.buildNormalizedTrackList([
         {name: 'Tumor BAM', type: 'bam', path: bamUri},
         {name: 'Aardvark Truth', type: 'vcf', path: truthUri},
         {name: 'Aardvark Query', type: 'vcf', path: queryUri},
       ]);
       context.syncDerivedTrackEntriesFromList();

       const fnInsSite = {
         chrom: 'chr1',
         pos: 2000,
         end_pos: 2001,
         vcf_pos: 2001,
         id: 'fnIns',
         ref_allele: 'A',
         alt_allele: 'ATTT',
         variant_type: 'Insertion',
         filter: 'PASS',
         genotype: '0/1',
         info_fields: {},
         format_fields: {GT: '0/1', BD: 'FN'},
       };
       const fpSnvWithNearbyReadIns = {
         chrom: 'chr1',
         pos: 4000,
         end_pos: 4001,
         vcf_pos: 4001,
         id: 'fpSnv',
         ref_allele: 'C',
         alt_allele: 'G',
         variant_type: 'SNV',
         filter: 'PASS',
         genotype: '0/1',
         info_fields: {},
         format_fields: {GT: '0/1', BD: 'FP'},
       };

       const makeRegionPayload = (qStart, qEnd, includeBam) => ({
         contig: 'chr1',
         contig_length: 248956422,
         start: qStart,
         end: qEnd,
         start_0based: qStart - 1,
         end_0based: qEnd,
         ref_seq: 'ACGT'.repeat(Math.ceil((qEnd - qStart + 1) / 4))
             .slice(0, qEnd - qStart + 1),
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: includeBam ? [
           {
             track_index: 0,
             uri: bamUri,
             resolved_path: bamUri,
             file_name: 'bench_step.bam',
             sample_name: 'TUMOR',
             data: {
               reads: [
                 {
                   read_name: 'r_shift_1',
                   pos: 1990,
                   end_pos: 2020,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 1990, end: 2020}],
                   mismatches: [],
                   insertions: [{pos: 2002, length: 3, bases: 'TTT'}],
                   deletions: [],
                   ref_skips: [],
                   row: 0,
                 },
                 {
                   read_name: 'r_homopoly_1',
                   pos: 3990,
                   end_pos: 4020,
                   mapq: 60,
                   is_reverse: false,
                   spans: [{start: 3990, end: 4020}],
                   mismatches: [],
                   insertions: [{pos: 4003, length: 2, bases: 'AA'}],
                   deletions: [],
                   ref_skips: [],
                   row: 0,
                 },
                 {
                   read_name: 'r_homopoly_2',
                   pos: 3992,
                   end_pos: 4018,
                   mapq: 60,
                   is_reverse: true,
                   spans: [{start: 3992, end: 4018}],
                   mismatches: [],
                   insertions: [{pos: 4003, length: 2, bases: 'AA'}],
                   deletions: [],
                   ref_skips: [],
                   row: 1,
                 },
               ],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               total_reads_in_region: 3,
               sampled: false,
               reads_skipped_zoom: false,
               max_row: 2,
             },
           },
         ] : [],
         vcf_tracks: !includeBam ? [
           {
             track_index: 0,
             uri: truthUri,
             resolved_path: truthUri,
             file_name: 'bench_truth.vcf.gz',
             format_schema: [{id: 'BD', number: '1', field_type: 'String'}],
             variants: [fnInsSite],
             bins: [],
           },
           {
             track_index: 1,
             uri: queryUri,
             resolved_path: queryUri,
             file_name: 'bench_query.vcf.gz',
             format_schema: [{id: 'BD', number: '1', field_type: 'String'}],
             variants: [fpSnvWithNearbyReadIns],
             bins: [],
           },
         ] : [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });

       state.data = makeRegionPayload(1000, 1200, false);

       const origFetch = context.fetch;
       context.fetch = context.window.fetch = async (url, init) => {
         const u = String(url);
         if (!u.startsWith('/api/region?')) return origFetch(url, init);
         const params = new URLSearchParams(u.slice('/api/region?'.length));
         const qStart = Number(params.get('start')) || 1000;
         const qEnd = Number(params.get('end')) || 1200;
         const hasBam = Boolean(params.get('bam'));
         if (hasBam) {
           await new Promise((r) => setTimeout(r, 15));
         }
         return {
           ok: true,
           status: 200,
           async json() {
             return makeRegionPayload(qStart, qEnd, hasBam);
           },
         };
       };

       const assertBaseCenteredAtCursor = (expectedBase0, label) => {
         const cssW = context.getViewportCanvasCssWidth();
         const left = state.leftMargin;
         const plotW = Math.max(100, cssW - left - state.rightMargin);
         const centerX = left + plotW / 2;
         const proj = context.buildCoordProjector(left, plotW);
         const baseMidX = proj.xAfter(expectedBase0) + 0.5 * proj.pxPerBp;
         assert.ok(
             Math.abs(baseMidX - centerX) < 0.05,
             `${label}: expected base ${expectedBase0} centered at ${
                 centerX.toFixed(2)}px, got ${baseMidX.toFixed(2)}px (err=${
                 (baseMidX - centerX).toFixed(3)}px)`);
       };

       try {
         // Step 1: jump to FN +TTT insertion at 2001 (`insPos0 = 2001`).
         // Immediate VCF allele expansion happens synchronously, and repeat-shifted
         // BAM insertion at 2002 expands once the async BAM wave resolves.
         const stepped1 = context.stepBenchmarkSite(1);
         assert.ok(stepped1 && stepped1.variant.id === 'fnIns');
         assert.ok(
             state.expandedInsertions.some(
                 (e) => e.pos === 2001 && e.length === 3 && e._benchAutoExpanded),
             'Stepping onto an FN insertion must immediately expand its VCF insertion allele');
         assertBaseCenteredAtCursor(
             stepped1.pos, 'Step 1 sync after VCF insertion expansion');
         await new Promise((r) => setTimeout(r, 40));
         assert.ok(
             state.expandedInsertions.some(
                 (e) => e.pos === 2002 && e.length === 3 && e._benchAutoExpanded),
             'Repeat-shifted matching BAM insertion at 2002 must auto-expand when BAM wave arrives');
         assertBaseCenteredAtCursor(
             stepped1.pos, 'Step 1 async after BAM insertion expansion');
         assert.ok(
             state.expandedInsertions.some(
                 (e) => e.pos === 500 && !e._benchAutoExpanded),
             'Manual user expansion at 500 must remain untouched');

         // Step 2: step forward to FP SNV at 4001, which has a nearby 2-read +AA
         // insertion at 4003; previous stepped expansions (2001, 2002) collapse
         // while manual 500 stays and 4003 auto-expands once BAM resolves.
         const stepped2 = context.stepBenchmarkSite(1);
         assert.ok(stepped2 && stepped2.variant.id === 'fpSnv');
         assert.strictEqual(
             state.expandedInsertions.some((e) => e.pos === 2001 || e.pos === 2002),
             false,
             'Stepping to the next benchmark site must collapse prior benchmark auto-expanded insertions');
         assertBaseCenteredAtCursor(
             stepped2.pos, 'Step 2 sync after collapsing prior expansions');
         await new Promise((r) => setTimeout(r, 40));
         assert.deepStrictEqual(
             Array.from(state.expandedInsertions, (e) => ({pos: e.pos, len: e.length})),
             [{pos: 500, len: 2}, {pos: 4003, len: 2}],
             'Nearby BAM insertion at 4003 must auto-expand while manual 500 stays intact');
         assertBaseCenteredAtCursor(
             stepped2.pos, 'Step 2 async after nearby BAM insertion expansion');
       } finally {
         context.fetch = context.window.fetch = origFetch;
       }
     });

  it('prevents overlapping VCF sites on dense PoN loci, caps >100 rows with a vertical scrollbar, and sorts variants by VCF appearance or length (Ins, SNV, Del)',
     async () => {
       const env = createBrowserEnv();
       const {context, exports, createdBlobUrls} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;

       state.contig = 'chr1';
       state.start = 35198808;
       state.end = 35198827;
       state.viewStart0 = 35198807;
       state.viewEnd0 = 35198827;
       state.expandedInsertions = [];

       const ponUri = 'https://example.org/pon_dense.vcf.gz';
       state.trackList = context.buildNormalizedTrackList([
         {name: 'PoN Sites', type: 'vcf', path: ponUri},
       ]);
       context.syncDerivedTrackEntriesFromList();
       const vcfItem = state.trackList[0];
       assert.strictEqual(vcfItem.vcfSortBy, 'vcf_order');

       // Build 125 interleaved overlapping variants at chr1:35198808..35198809:
       // deliberately place a deletion first, then an SNV, then insertions, then
       // many deletions/insertions so `vcf_order` vs `length` are distinct and
       // total rows exceed 100 (`125 > 100`).
       const ponVars = [];
       ponVars.push({
         chrom: 'chr1',
         pos: 35198807,
         end_pos: 35198813,
         vcf_pos: 35198808,
         id: 'first_del5',
         ref_allele: 'ATTTTT',
         alt_allele: 'A',
         variant_type: 'Deletion',
         filter: 'PASS',
       });
       ponVars.push({
         chrom: 'chr1',
         pos: 35198808,
         end_pos: 35198809,
         vcf_pos: 35198809,
         id: 'second_snvC',
         ref_allele: 'T',
         alt_allele: 'C',
         variant_type: 'SNV',
         filter: 'PASS',
       });
       ponVars.push({
         chrom: 'chr1',
         pos: 35198807,
         end_pos: 35198808,
         vcf_pos: 35198808,
         id: 'third_ins6',
         ref_allele: 'A',
         alt_allele: 'ATTTTTT',
         variant_type: 'Insertion',
         filter: 'PASS',
       });
       for (let len = 1; len <= 5; len++) {
         ponVars.push({
           chrom: 'chr1',
           pos: 35198807,
           end_pos: 35198808,
           vcf_pos: 35198808,
           id: `ins_${len}`,
           ref_allele: 'A',
           alt_allele: `A${'T'.repeat(len)}`,
           variant_type: 'Insertion',
           filter: 'PASS',
         });
       }
       for (const altBase of ['A', 'G']) {
         ponVars.push({
           chrom: 'chr1',
           pos: 35198808,
           end_pos: 35198809,
           vcf_pos: 35198809,
           id: `snv_${altBase}`,
           ref_allele: 'T',
           alt_allele: altBase,
           variant_type: 'SNV',
           filter: 'PASS',
         });
       }
       for (let dLen = 1; dLen <= 115; dLen++) {
         if (dLen === 5) continue;  // `first_del5` already added at index 0
         ponVars.push({
           chrom: 'chr1',
           pos: 35198807,
           end_pos: 35198808 + dLen,
           vcf_pos: 35198808,
           id: `del_${dLen}`,
           ref_allele: `A${'T'.repeat(dLen)}`,
           alt_allele: 'A',
           variant_type: 'Deletion',
           filter: 'PASS',
         });
       }
       assert.strictEqual(ponVars.length, 124);

       state.data = {
         contig: 'chr1',
         contig_length: 248956422,
         start_0based: 35198790,
         end_0based: 35198860,
         ref_seq: 'ACGT'.repeat(20),
         contigs: [{name: 'chr1', length: 248956422}],
         bam_tracks: [],
         vcf_tracks: [
           {
             track_index: 0,
             uri: ponUri,
             resolved_path: ponUri,
             file_name: 'pon_dense.vcf.gz',
             sample_name: 'PON',
             has_qual: false,
             filter_ids: ['PASS'],
             info_schema: [],
             format_schema: [],
             variants: ponVars,
             bins: [],
           },
         ],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       };

       // 1. Default `vcf_order`: zero overlapping rows across all 124 sites,
       //    full allele glyphs preserved (`isCompactVcf === false`), and >100-row
       //    vertical scrollbar enabled!
       context.invalidatePileupCache();
       const layoutVcfOrder = context.computePileupLayout(state.data);
       const vcfSec0 = layoutVcfOrder.sections.find((s) => s.type === 'vcf');
       assert.ok(vcfSec0, 'Expected VCF section');
       assert.strictEqual(
           vcfSec0.isCompactVcf, false,
           '20-bp zoomed-in PoN window must keep full allele glyphs rather than switching to 4px ticks');
       assert.strictEqual(vcfSec0.numRows, 124);
       const uniqueRows = new Set(vcfSec0.packedVariants.map((v) => v._row));
       assert.strictEqual(
           uniqueRows.size, 124,
           'All 124 overlapping variants at chr1:35198808 must receive distinct rows without colliding');
       assert.strictEqual(vcfSec0.packedVariants[0].id, 'first_del5');
       assert.strictEqual(vcfSec0.packedVariants[1].id, 'second_snvC');
       assert.strictEqual(vcfSec0.packedVariants[2].id, 'third_ins6');

       // Height capped at 100 rows with vertical scrollbar & Option+scroll support
       assert.strictEqual(vcfSec0.isHeightCapped, true);
       assert.strictEqual(vcfSec0.rowsHeight, 100 * vcfSec0.vcfRowPitch + 8);
       assert.ok(vcfSec0.maxScrollY > 0);
       const sbHit = context.findBamScrollbarAt(
           layoutVcfOrder, 960 - state.rightMargin - 5,
           vcfSec0.rowsStartY + 20, 960);
       assert.ok(
           sbHit && sbHit.sec.type === 'vcf',
           'findBamScrollbarAt must hit the >100-row VCF scrollbar');
       const altScrollSec = context.findScrollableTrackSectionAt(
           layoutVcfOrder, vcfSec0.rowsStartY + 30);
       assert.ok(
           altScrollSec && altScrollSec.type === 'vcf',
           'Option+scroll helper must recognize height-capped VCF sections');

       // Scroll to the bottom of the VCF track and verify hit-testing hits row 123
       vcfItem.scrollTop = vcfSec0.maxScrollY;
       context.invalidatePileupCache();
       const layoutScrolled = context.computePileupLayout(state.data);
       const vcfSecScrolled =
           layoutScrolled.sections.find((s) => s.type === 'vcf');
       const proj = context.buildCoordProjector(
           state.leftMargin, 960 - state.leftMargin - state.rightMargin);
       const bottomVar =
           vcfSecScrolled.packedVariants.find((v) => v._row === 123);
       assert.ok(bottomVar);
       const bottomY = vcfSecScrolled.startY + vcfSecScrolled.vcfTopPad +
           123 * vcfSecScrolled.vcfRowPitch - vcfSecScrolled.scrollY + 7;
       const bottomMidX =
           (bottomVar._glyphLayout.x1 + bottomVar._glyphLayout.x2) / 2;
       const hitBottom = context.hitTestPileupAt(
           state.data, bottomMidX, bottomY, state.leftMargin, proj);
       assert.ok(
           hitBottom && hitBottom.variant && hitBottom.variant.id === bottomVar.id,
           'Hit-testing at maxScrollY must hit the bottom VCF row cleanly');

       // 2. Switch to `length` sort via Config sidebar (`Insertions -> SNVs -> Deletions`)
       vcfItem.scrollTop = 0;
       context.openTrackSettingsInSidebar(vcfItem.id);
       const sortLenBtn = context.document
           .getElementById('sidebar-pane-tracks')
           .querySelector('[data-ts-action="vcf-sort-by"][data-val="length"]');
       assert.ok(sortLenBtn, 'Expected Length sort button in VCF Config sidebar');
       sortLenBtn.click();
       assert.strictEqual(vcfItem.vcfSortBy, 'length');

       const layoutLen = context.computePileupLayout(state.data);
       const vcfSecLen = layoutLen.sections.find((s) => s.type === 'vcf');
       const byRowIds = Array.from(
           vcfSecLen.packedVariants
               .slice()
               .sort((a, b) => a._row - b._row)
               .map((v) => v.id));
       assert.deepStrictEqual(
           byRowIds.slice(0, 6),
           ['ins_1', 'ins_2', 'ins_3', 'ins_4', 'ins_5', 'third_ins6'],
           'Insertions must sort first in ascending length order (1..6 bp)');
       assert.deepStrictEqual(
           new Set(byRowIds.slice(6, 9)),
           new Set(['second_snvC', 'snv_A', 'snv_G']),
           'SNVs must sort immediately after insertions and before deletions');
       assert.deepStrictEqual(
           byRowIds.slice(9, 15),
           ['del_1', 'del_2', 'del_3', 'del_4', 'first_del5', 'del_6'],
           'Deletions must sort after SNVs in ascending length order (1..115 bp)');

       // Verify right-click context menu reflects active sort and YAML/URL round-trip
       const ctxMenu = context.document.getElementById('track-context-menu');
       context.openTrackContextMenu(vcfItem, 120, 120);
       const ctxLenBtn =
           ctxMenu.querySelector('[data-action="vcf-sort-by"][data-val="length"]');
       assert.ok(ctxLenBtn && ctxLenBtn.classList.contains('is-active'));

       createdBlobUrls.length = 0;
       context.exportCurrentTracksYaml();
       const yamlText = await createdBlobUrls[createdBlobUrls.length - 1].text();
       assert.ok(
           yamlText.includes('vcf_sort_by: "length"'),
           'YAML export must emit vcf_sort_by: "length"');
       const shareObj = context.buildStatelessShareState();
       assert.strictEqual(shareObj.tr[0].vsb, 'length');
     });
  it('packs a 12,000-read pileup quickly, skips repacking on pan start and end, indexes reads by row, sends per-base depth caps, and caps Inspector feature rows',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       let seed = 4242;
       const rnd = () => {
         seed = (seed * 1103515245 + 12345) & 0x7fffffff;
         return seed / 0x7fffffff;
       };
       const center = 10000000;
       const deepReads = [];
       for (let i = 0; i < 12000; i++) {
         const len = 100 + Math.floor(rnd() * 100);
         const pos = center - Math.floor(rnd() * 60) - Math.floor(len / 2);
         deepReads.push({
           read_name: `deep${i}`,
           pos,
           end_pos: pos + len,
           flag: 0,
           mapq: 60,
           is_reverse: i % 2 === 0,
           is_paired: false,
           haplotype: null,
           cigar: `${len}M`,
           read_len: len,
           spans: [{start: pos, end: pos + len, read_start: 0}],
           mismatches: i % 7 === 0 ?
               [{pos: center, ref_base: 'A', read_base: 'T', qual: 30}] :
               [],
           insertions: [],
           deletions: [],
           ref_skips: [],
           aux_tags: {},
           row: 0,
         });
       }
       deepReads.sort((a, b) => a.pos - b.pos);
       const uri = 'https://example.org/deep.bam';
       const mkData = () => ({
         contig: 'chr20',
         contig_length: 64444167,
         start: center - 499,
         end: center + 500,
         start_0based: center - 500,
         end_0based: center + 500,
         ref_seq: '',
         contigs: [{name: 'chr20', length: 64444167}],
         bam_tracks: [{
           track_index: 0,
           uri,
           file_name: 'deep.bam',
           sample_name: 'Deep',
           data: {reads: deepReads.map((r) => ({...r})), sampled: false},
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });
       state.trackList = [{
         id: 'bam-deep',
         name: 'Deep',
         type: 'bam',
         path: uri,
         hidden: false,
         colorMode: 'strand',
         groupBy: 'none',
         sortBy: 'start',
         readSize: 'normal',
         pairReads: false,
         hideDuplicates: false,
         maxReads: 50000,
         maxHeight: 500,
       }];
       const item = state.trackList[0];
       state.contig = 'chr20';
       state.viewStart0 = center - 86;
       state.viewEnd0 = center + 86;
       state.start = center - 85;
       state.end = center + 86;

       // Row packing stays fast for both the start-sorted and the
       // order-preserving (Center Base) packers. The old linear row scans took
       // seconds here; the bound is loose so slow test machines do not flake.
       for (const sortBy of ['start', 'base']) {
         item.sortBy = sortBy;
         const data = mkData();
         state.data = data;
         const t0 = performance.now();
         const view = context.window.getPackedBamTrackForItem(
             data.bam_tracks[0], item, null, data);
         const elapsedMs = performance.now() - t0;
         assert.strictEqual(view.data.reads.length, 12000);
         assert.ok(
             elapsedMs < 2500,
             `sortBy=${sortBy}: packing 12,000 reads took ${
                 elapsedMs.toFixed(0)} ms`);
         // No two reads on a row may overlap.
         const byRow = view.data._readsByRow;
         assert.ok(Array.isArray(byRow), 'packed view must index reads by row');
         assert.strictEqual(byRow.length, view.data.max_row);
         let indexed = 0;
         for (let rowIdx = 0; rowIdx < byRow.length; rowIdx++) {
           const rowReads = byRow[rowIdx].slice().sort((a, b) => a.pos - b.pos);
           indexed += rowReads.length;
           for (let k = 0; k < rowReads.length; k++) {
             assert.strictEqual(rowReads[k].row, rowIdx);
             if (k > 0) {
               assert.ok(
                   rowReads[k].pos >= rowReads[k - 1].end_pos + 2,
                   `sortBy=${sortBy}: reads overlap on row ${rowIdx}`);
             }
           }
         }
         assert.strictEqual(indexed, 12000);

         // Starting and ending a pan must reuse the packed view as is.
         state.dragState = {active: true, moved: true};
         const dragging = context.window.getPackedBamTrackForItem(
             data.bam_tracks[0], item, null, data);
         state.dragState = null;
         const released = context.window.getPackedBamTrackForItem(
             data.bam_tracks[0], item, null, data);
         assert.strictEqual(
             dragging, view, `sortBy=${sortBy}: repacked when a pan started`);
         assert.strictEqual(
             released, view, `sortBy=${sortBy}: repacked when a pan ended`);

         // While panning, Center Base packing keeps the center it was packed
         // with instead of repacking on every base the view moves.
         if (sortBy === 'base') {
           state.dragState = {active: true, moved: true};
           state.viewStart0 += 5;
           state.viewEnd0 += 5;
           const midPan = context.window.getPackedBamTrackForItem(
               data.bam_tracks[0], item, null, data);
           assert.strictEqual(
               midPan, view, 'Center Base repacked in the middle of a pan');
           state.dragState = null;
           const settled = context.window.getPackedBamTrackForItem(
               data.bam_tracks[0], item, null, data);
           assert.notStrictEqual(
               settled, view,
               'Center Base must repack at the new center once the pan ends');
           state.viewStart0 -= 5;
           state.viewEnd0 -= 5;
         }
       }

       // `/api/region` carries the per-base depth cap separately from the
       // overscan-scaled read budget.
       item.sortBy = 'start';
       item.maxReads = 10000;
       const seenParams = [];
       context.fetch = context.window.fetch = async (url) => {
         const u = String(url);
         const qIdx = u.indexOf('?');
         const params = new URLSearchParams(qIdx >= 0 ? u.slice(qIdx + 1) : '');
         if (u.includes('/api/region')) seenParams.push(params);
         return {
           ok: true,
           status: 200,
           async json() {
             return mkData();
           },
         };
       };
       state.fastaUri = '';
       context.syncDerivedTrackEntriesFromList();
       await context.fetchRegion({keepView: true});
       const bamReq = seenParams.find((p) => p.get('bam'));
       assert.ok(bamReq, 'expected a BAM /api/region request');
       assert.strictEqual(bamReq.get('bam_depth_caps'), '[10000]');
       assert.strictEqual(bamReq.get('bam_max_reads'), '[50000]');

       // The read Inspector lists at most 100 rows per feature type until the
       // user asks for all of them.
       const noisyRead = {
         ...deepReads[0],
         read_name: 'noisy',
         _sampleName: 'Deep',
         mismatches: Array.from(
             {length: 450},
             (_, k) => (
                 {pos: center + k, ref_base: 'A', read_base: 'C', qual: 20})),
       };
       state.selectedItem = {type: 'read', data: noisyRead};
       context.renderSelectionCard();
       const countRows = () =>
           (els.selectionDetails.innerHTML.match(/indel-row-len is-mm/g) || [])
               .length;
       assert.strictEqual(countRows(), 100);
       assert.ok(els.selectionDetails.innerHTML.includes(
           'Show all 450 mismatches'));
       noisyRead._showAllInspectorFeatures = true;
       context.renderSelectionCard();
       assert.strictEqual(countRows(), 450);
       assert.strictEqual(
           els.selectionDetails.innerHTML.includes('Show all 450'), false);
     });

  it('moves every split pane together while SV View is on (pan, zoom, and track row scroll) and leaves panes independent when it is off',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const state = context.__testExports.state;

       state.fastaUri = 'gs://bucket/ref.fa';
       state.trackList = context.buildNormalizedTrackList([{
         name: 'Reads',
         type: 'bam',
         path: 'gs://bucket/sv.bam',
         group_by: 'none',
         sort_by: 'start',
         max_height: 120,
       }]);
       context.syncDerivedTrackEntriesFromList();
       const bamItem = state.trackList.find((t) => t.type === 'bam');
       const makePayload = (contig, s0, e0) => ({
         contig,
         start_0based: s0,
         end_0based: e0,
         contig_length: 50000000,
         ref_seq: '',
         contigs: [
           {name: 'chr1', length: 50000000},
           {name: 'chr2', length: 50000000},
         ],
         bam_tracks: [{
           uri: 'gs://bucket/sv.bam',
           sample_name: 'S',
           file_name: 'sv.bam',
           track_index: 0,
           data: {
             reads: Array.from({length: 60}, (_, i) => ({
               read_name: `${contig}_r${i}`,
               flag: 0,
               pos: s0 + 2000 + i * 3,
               end_pos: s0 + 2400 + i * 3,
               mapq: 60,
               is_reverse: false,
               spans: [{
                 start: s0 + 2000 + i * 3,
                 end: s0 + 2400 + i * 3,
                 read_start: 0,
               }],
               mismatches: [],
               insertions: [],
               deletions: [],
               ref_skips: [],
               row: 0,
             })),
             coverage: [],
             approx_coverage: [],
             splice_junctions: [],
             sampled: false,
             reads_skipped_zoom: false,
           },
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
         warnings: [],
       });
       // Any refetch the lock triggers gets the same shape of data back.
       context.fetch = context.window.fetch = async (url) => {
         const u = String(url);
         const params = new URLSearchParams(u.slice(u.indexOf('?') + 1));
         const s = Number(params.get('start') || 1);
         const e = Number(params.get('end') || s + 1000);
         return {
           ok: true,
           status: 200,
           async json() {
             return makePayload(params.get('contig') || 'chr1', s - 1, e);
           },
         };
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr1';
       state.start = 10002001;
       state.end = 10003000;
       state.viewStart0 = 10002000;
       state.viewEnd0 = 10003000;
       state.data = makePayload('chr1', 10000000, 10005000);
       context.prepareTracksData(null, state.data);
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 2);
       // Pane 1 looks at the other side of the SV at twice the width.
       context.withPaneContext(state.panes[1], () => {
         state.contig = 'chr2';
         state.start = 20002001;
         state.end = 20004000;
         state.viewStart0 = 20002000;
         state.viewEnd0 = 20004000;
         state.data = makePayload('chr2', 20000000, 20006000);
         context.prepareTracksData(null, state.data);
       });
       context.syncActivePaneFromState();
       const view = () => {
         context.syncActivePaneFromState();
         return state.panes.map((p) => ({
           start0: p.viewStart0,
           span: p.viewEnd0 - p.viewStart0,
           scroll: (p.scrollTopByTrackId || {})[bamItem.id] || 0,
         }));
       };
       const activeIdx =
           state.panes.findIndex((p) => p.id === state.activePaneId);
       const otherIdx = 1 - activeIdx;

       // SV View off: panes move on their own.
       assert.strictEqual(context.isSvPaneLockActive(), false);
       let before = view();
       context.svLockPanSiblingsByFraction(null, 0.25);
       context.svLockSyncTrackScroll(bamItem.id, 33);
       let after = view();
       assert.strictEqual(after[otherIdx].start0, before[otherIdx].start0);
       assert.strictEqual(after[otherIdx].scroll, before[otherIdx].scroll);

       // Turning SV View on copies the active pane's row scroll across. There
       // is no extra lock button.
       bamItem.scrollTop = 21;
       context.setSvViewEnabled(true, {skipUrlSync: true});
       assert.strictEqual(context.isSvPaneLockActive(), true);
       assert.strictEqual(view()[otherIdx].scroll, 21);
       assert.strictEqual(
           context.document.getElementById('btn-sv-lock'), null);

       // Track row scroll follows.
       context.svLockSyncTrackScroll(bamItem.id, 48);
       assert.strictEqual(view()[otherIdx].scroll, 48);

       // A drag or wheel pan moves the other pane by the same fraction of its
       // own width.
       before = view();
       context.svLockPanSiblingsByFraction(null, 0.1);
       after = view();
       assert.ok(
           Math.abs(
               (after[otherIdx].start0 - before[otherIdx].start0) -
               0.1 * before[otherIdx].span) < 1e-6);
       assert.strictEqual(after[otherIdx].span, before[otherIdx].span);
       context.svLockSettleSiblings(null);
       assert.strictEqual(
           state.panes[otherIdx].wheelScrollingActive, false,
           'settling must clear the moving flag on the other pane');

       // Keyboard / toolbar pan and zoom move both panes.
       before = view();
       context.panByFraction(0.2);
       after = view();
       const activeSpanBp = Math.round(before[activeIdx].span);
       const otherSpanBp = Math.round(before[otherIdx].span);
       assert.ok(
           Math.abs(
               (state.panes[otherIdx].start - 1) -
               Math.round(before[otherIdx].start0) -
               Math.round(otherSpanBp * 0.2)) <= 1,
           'panByFraction must pan the other pane by 20% of its width');
       assert.strictEqual(state.end - state.start + 1, activeSpanBp);
       if (state.panAnimFrame) {
         context.cancelAnimationFrame(state.panAnimFrame);
         state.panAnimFrame = null;
       }
       context.syncViewFromStartEnd();

       before = view();
       context.zoomByFactor(0.5);
       if (state.panAnimFrame) {
         context.cancelAnimationFrame(state.panAnimFrame);
         state.panAnimFrame = null;
       }
       context.syncViewFromStartEnd();
       assert.strictEqual(
           state.panes[otherIdx].end - state.panes[otherIdx].start + 1,
           Math.round(otherSpanBp * 0.5));
       assert.strictEqual(
           state.end - state.start + 1, Math.round(activeSpanBp * 0.5));

       // Wheel zoom applies the same factor to the other pane.
       before = view();
       context.smoothWheelZoom(1.25);
       context.svLockZoomSiblingsByFactor(null, 1.25);
       after = view();
       assert.ok(
           Math.abs(after[otherIdx].span - before[otherIdx].span * 1.25) <
               1e-6);
       assert.ok(
           Math.abs(after[activeIdx].span - before[activeIdx].span * 1.25) <
               1e-6);
       context.svLockSettleSiblings(null);

       // Turning SV View off restores independent panes.
       context.setSvViewEnabled(false, {skipUrlSync: true});
       before = view();
       context.panByFraction(0.2);
       if (state.panAnimFrame) {
         context.cancelAnimationFrame(state.panAnimFrame);
         state.panAnimFrame = null;
       }
       context.svLockSyncTrackScroll(bamItem.id, 5);
       after = view();
       assert.strictEqual(after[otherIdx].start0, before[otherIdx].start0);
       assert.strictEqual(after[otherIdx].scroll, before[otherIdx].scroll);
       await new Promise((r) => setTimeout(r, 30));
     });

  it('includes manual GCS OAuth token UI and browser token storage in standalone and OSS builds',
     async () => {
       assert.ok(indexHtmlSource.includes('id="btn-gcs-auth"'));
       assert.ok(indexHtmlSource.includes('id="gcs-auth-modal"'));
       assert.ok(indexHtmlSource.includes('print-access-token'));
       assert.ok(appJsSource.includes('spindle.gcs_access_token'));
       assert.ok(workerJsSource.includes('Authorization'));
     });

  it('shows a beta superscript on the title and opens the License dialog from the Info popover',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       const doc = context.document;

       // Beta superscript sits inside the title heading.
       assert.match(
           indexHtmlSource,
           /<h1 class="brand-title">Spindle Genome Browser<sup class="brand-beta-badge"[^>]*>beta<\/sup><\/h1>/);
       assert.ok(stylesCssSource.includes('.brand-beta-badge {'));

       const popover = doc.getElementById('debug-inspector-popover');
       const licenseBtn = doc.getElementById('btn-license');
       const licenseModal = doc.getElementById('license-modal');
       const closeBtn = doc.getElementById('btn-license-close');
       assert.ok(licenseBtn && licenseModal && closeBtn);
       assert.strictEqual(licenseModal.classList.contains('hidden'), true);

       // Clicking License closes the Info popover and opens the dialog.
       doc.getElementById('btn-debug-toggle').click();
       assert.strictEqual(popover.classList.contains('hidden'), false);
       licenseBtn.click();
       assert.strictEqual(popover.classList.contains('hidden'), true);
       assert.strictEqual(licenseModal.classList.contains('hidden'), false);
       assert.strictEqual(
           doc.getElementById('license-version-pill').textContent,
           `Spindle v${context.window.SPINDLE_VERSION}`);

       // The close button, Escape, and a backdrop click each close it.
       closeBtn.click();
       assert.strictEqual(licenseModal.classList.contains('hidden'), true);
       licenseBtn.click();
       context.window.dispatchEvent({
         type: 'keydown',
         key: 'Escape',
         target: doc.body,
         preventDefault() {},
       });
       assert.strictEqual(licenseModal.classList.contains('hidden'), true);
       licenseBtn.click();
       licenseModal.dispatchEvent({type: 'mousedown', target: licenseModal});
       licenseModal.dispatchEvent({type: 'mouseup', target: licenseModal});
       licenseModal.dispatchEvent({type: 'click', target: licenseModal});
       assert.strictEqual(licenseModal.classList.contains('hidden'), true);

       // The dialog states the project license and lists the libraries.
       const modalStart = indexHtmlSource.indexOf('id="license-modal"');
       const modalHtml = indexHtmlSource.slice(
           modalStart,
           indexHtmlSource.indexOf('id="keyboard-shortcuts-modal"'));
       assert.ok(modalHtml.includes('Apache License, Version 2.0'));
       assert.ok(modalHtml.includes(
           'https://www.apache.org/licenses/LICENSE-2.0'));
       assert.ok(modalHtml.includes('id="license-notices"'));
       // The library rows come from the generated notices file, not from
       // hand-written markup.
       assert.ok(!modalHtml.includes('license-deps-table'));
       assert.ok(!modalHtml.includes('class="license-row"'));
       assert.ok(stylesCssSource.includes('.license-row {'));
     });

  it('lists each library with its license in the License dialog and expands a library to show its license text',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       const doc = context.document;
       const rule = '-'.repeat(78);
       const noticesText = [
         'Spindle Genome Browser: third-party notices',
         '===========================================',
         '',
         'Crates (3)',
         '----------',
         '',
         '          axum 0.8.9 | MIT | https://github.com/tokio-rs/axum',
         '[browser] serde 1.0.228 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde',
         '          tinyvec 1.9.0 | Zlib OR Apache-2.0 OR MIT',
         '',
         'Additional bundled code',
         '-----------------------',
         '',
         'SQLite: the native server build compiles the SQLite library source.',
         'SQLite is in the public domain.',
         '',
         'License texts',
         '=============',
         '',
         rule,
         'Applies to:',
         '  axum 0.8.9 (LICENSE)',
         rule,
         '',
         'Copyright (c) 2019 Axum Contributors',
         '',
         'Permission is hereby granted (axum).',
         '',
         rule,
         'Applies to:',
         '  serde 1.0.228 (LICENSE-APACHE)',
         '  tinyvec 1.9.0 (LICENSE-APACHE.md)',
         rule,
         '',
         '                              Apache License',
         '--------------------------------------------------------------------------',
         'Version 2.0, January 2004',
         '',
         rule,
         'Applies to:',
         '  serde 1.0.228 (LICENSE-MIT)',
         rule,
         '',
         'Permission is hereby granted (serde).',
         '',
       ].join('\n');

       const fetchedUrls = [];
       let failNext = true;
       context.fetch = context.window.fetch = async (url) => {
         fetchedUrls.push(String(url));
         if (failNext) {
           failNext = false;
           return {ok: false, status: 503, text: async () => ''};
         }
         return {ok: true, status: 200, text: async () => noticesText};
       };
       const flush = async () => {
         for (let i = 0; i < 8; i++) await Promise.resolve();
       };
       await new Promise((r) => setTimeout(r, 15));
       fetchedUrls.length = 0;
       failNext = true;
       const table = doc.getElementById('license-notices');
       assert.ok(table);
       const noticeFetches = () =>
           fetchedUrls.filter((u) => u.includes('third_party_notices'));
       assert.strictEqual(
           noticeFetches().length, 0, 'the list must not load before opening');

       // First open fails: the dialog says so and names the file.
       context.window.toggleLicenseModal(true);
       await flush();
       let notes = table.querySelectorAll('.license-table-note');
       assert.strictEqual(notes.length, 1);
       assert.ok(notes[0].textContent.includes('Could not load'));
       assert.ok(notes[0].textContent.includes('HTTP 503'));
       assert.ok(notes[0].textContent.includes('third_party_notices.txt'));
       assert.strictEqual(table.querySelectorAll('.license-row').length, 0);

       // Reopening retries and lists the libraries: browser build first.
       context.window.toggleLicenseModal(false);
       context.window.toggleLicenseModal(true);
       await flush();
       const groups = table.querySelectorAll('.license-table-group');
       assert.deepStrictEqual(
           groups.map((g) => g.textContent),
           ['In the browser build (1)', 'Also in the server build (2)']);
       const rows = table.querySelectorAll('.license-row');
       const cell = (row, cls) => row.querySelectorAll(cls)[0].textContent;
       assert.deepStrictEqual(
           rows.map(
               (r) => [cell(r, '.license-name'), cell(r, '.license-version'),
                       cell(r, '.license-kind')]),
           [
             ['serde', '1.0.228', 'MIT OR Apache-2.0'],
             ['axum', '0.8.9', 'MIT'],
             ['tinyvec', '1.9.0', 'Zlib OR Apache-2.0 OR MIT'],
           ]);
       notes = table.querySelectorAll('.license-table-note');
       assert.strictEqual(notes.length, 1);
       assert.strictEqual(
           notes[0].textContent,
           'SQLite: the native server build compiles the SQLite library ' +
               'source. SQLite is in the public domain.');

       // Rows start collapsed with no license text on the page.
       assert.ok(rows.every((r) => r.getAttribute('aria-expanded') === 'false'));
       assert.strictEqual(
           table.querySelectorAll('.license-file-text').length, 0);

       // Expanding serde shows its link and both of its license files only.
       const serdeRow = rows[0];
       const serdeDetail =
           serdeRow.parentElement.querySelectorAll('.license-detail')[0];
       serdeRow.click();
       assert.strictEqual(serdeRow.getAttribute('aria-expanded'), 'true');
       assert.strictEqual(serdeDetail.classList.contains('hidden'), false);
       const link = serdeDetail.querySelectorAll('.license-detail-link')[0];
       assert.strictEqual(link.href, 'https://github.com/serde-rs/serde');
       assert.strictEqual(link.rel, 'noopener noreferrer');
       assert.deepStrictEqual(
           serdeDetail.querySelectorAll('.license-file-name')
               .map((n) => n.textContent),
           ['LICENSE-APACHE', 'LICENSE-MIT']);
       const serdeTexts = serdeDetail.querySelectorAll('.license-file-text')
                              .map((n) => n.textContent);
       // A dashed line inside a license text is kept as text.
       assert.strictEqual(
           serdeTexts[0],
           '                              Apache License\n' +
               '-'.repeat(74) + '\nVersion 2.0, January 2004');
       assert.strictEqual(serdeTexts[1], 'Permission is hereby granted (serde).');
       assert.strictEqual(
           table.querySelectorAll('.license-file-text').length, 2,
           'only the expanded library adds license text');

       // Collapsing hides it; expanding again does not add it twice.
       serdeRow.click();
       assert.strictEqual(serdeRow.getAttribute('aria-expanded'), 'false');
       assert.strictEqual(serdeDetail.classList.contains('hidden'), true);
       serdeRow.click();
       assert.strictEqual(
           serdeDetail.querySelectorAll('.license-file-text').length, 2);

       // A library with no source link shows just its license text.
       const tinyvecRow = rows[2];
       tinyvecRow.click();
       const tinyvecDetail =
           tinyvecRow.parentElement.querySelectorAll('.license-detail')[0];
       assert.strictEqual(
           tinyvecDetail.querySelectorAll('.license-detail-link').length, 0);
       assert.deepStrictEqual(
           tinyvecDetail.querySelectorAll('.license-file-name')
               .map((n) => n.textContent),
           ['LICENSE-APACHE.md']);

       // A third open reuses the loaded list and keeps rows as they were.
       context.window.toggleLicenseModal(false);
       context.window.toggleLicenseModal(true);
       await flush();
       assert.deepStrictEqual(
           noticeFetches(),
           ['third_party_notices.txt', 'third_party_notices.txt']);
       assert.strictEqual(serdeRow.getAttribute('aria-expanded'), 'true');
     });

  it('parses every library and its license text from the checked-in third-party notices',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));
       context.__noticesText = thirdPartyNoticesSource;
       const summary = JSON.parse(vm.runInContext(
           `(() => {
              const parsed = parseThirdPartyNotices(__noticesText);
              const find = (n) => parsed.crates.find((c) => c.name === n);
              return JSON.stringify({
                count: parsed.crates.length,
                browser: parsed.crates.filter((c) => c.browser).length,
                noFiles: parsed.crates.filter((c) => c.files.length === 0)
                             .map((c) => c.name),
                emptyText: parsed.crates.filter(
                    (c) => c.files.some((f) => !f.text.trim()))
                               .map((c) => c.name),
                noLicense: parsed.crates.filter((c) => !c.license)
                               .map((c) => c.name),
                serde: find('serde'),
                ruzstd: find('ruzstd'),
              });
            })()`,
           context));
       const declared = Number(
           /^Crates \((\d+)\)$/m.exec(thirdPartyNoticesSource)[1]);
       assert.ok(declared > 0);
       assert.strictEqual(summary.count, declared);
       assert.strictEqual(summary.browser, summary.count);
       assert.deepStrictEqual(summary.noFiles, []);
       assert.deepStrictEqual(summary.emptyText, []);
       assert.deepStrictEqual(summary.noLicense, []);
       assert.strictEqual(summary.serde.browser, true);
       assert.strictEqual(summary.serde.license, 'MIT OR Apache-2.0');
       assert.ok(summary.serde.repository.startsWith('https://'));
       assert.ok(summary.serde.files.some(
           (f) => f.text.includes('Permission is hereby granted')));
       assert.strictEqual(summary.ruzstd.browser, true);
       assert.strictEqual(summary.ruzstd.license, 'MIT');
     });

  it('reports deletion percentages out of aligned plus deleted reads in the Inspector, coverage summary, and Quick Consensus',
     async () => {
       const env = createBrowserEnv();
       const {context} = env;
       await new Promise((r) => setTimeout(r, 15));

       // 10 aligned reads and 5 reads with a deletion: 5 of 15 is 33.3%.
       assert.ok(
           Math.abs(context.computeDeletionFraction(5, 10) - 5 / 15) < 1e-12);
       assert.strictEqual(context.computeDeletionFraction(0, 10), 0);
       assert.strictEqual(context.computeDeletionFraction(4, 0), 1);
       assert.strictEqual(context.computeDeletionFraction(0, 0), 0);

       // Inspector allele pills.
       const bin = {pos: 100, depth: 10, a: 10, del: 5};
       const pills =
           context.formatInspectorAlleleBoxesHtml(bin, 'A', null, null, 100);
       assert.ok(pills.includes('Del: 5 (33.3%)'), pills);
       assert.strictEqual(pills.includes('50.0%'), false);

       // Coverage hover summary: bases stay out of aligned depth, the deletion
       // is out of aligned plus deleted.
       const info = context.computeCoverageVafInfo(
           {pos: 100, depth: 10, a: 8, c: 2, del: 5}, 'A');
       assert.ok(info.vafSummary.includes('Del: 33.3% (5/15)'), info.vafSummary);
       assert.ok(info.vafSummary.includes('C: 20.0% (2/10)'), info.vafSummary);
       assert.ok(info.alleleBreakdown.includes('Del:5 (33%)'));
       assert.ok(info.alleleBreakdown.includes('A:8 (80%)'));

       // Quick Consensus at a 40% threshold: 5 of 15 (33%) is filtered out,
       // where the old 5 of 10 (50%) passed. A deletion carried by 9 of 10
       // reads passes even though only 1 aligned base remains.
       const qc = context.buildQuickConsensusFilter(
           {
             coverage: [
               {pos: 100, depth: 10, a: 10, del: 5},
               {pos: 101, depth: 1, a: 1, del: 9},
               {pos: 102, depth: 10, a: 10, del: 8},
             ],
             reads: [],
           },
           'AAA', 100, 100, 103, 40);
       assert.strictEqual(qc.passDelPosSet.has(100), false);
       assert.strictEqual(qc.passDelPosSet.has(101), true);
       assert.strictEqual(qc.passDelPosSet.has(102), true);
     });

  it('shows the feature type and gene type of a gene record on separate Inspector rows, as the file gives them',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 15));
       const base = {
         chrom: 'chr20',
         pos: 10637683,
         end_pos: 10673999,
         name: 'JAG1',
         strand: '-',
         blocks: [[10637683, 10638000]],
       };
       const render = (extra) => {
         state.selectedItem = {type: 'bed', data: {...base, ...extra}};
         context.renderSelectionCard();
         return els.selectionDetails.innerHTML;
       };
       const rowValue = (html, id) => {
         const m = new RegExp(
                       `id="${id}"[\\s\\S]*?<span class="kv-val mono">([^<]*)</span>`)
                       .exec(html);
         return m ? m[1] : null;
       };

       // MANE-style record: `type` is protein_coding and `geneType` is mRNA.
       // Each column is shown under its own label, not merged or swapped.
       let html = render({feature_type: 'protein_coding', biotype: 'mRNA'});
       assert.strictEqual(
           rowValue(html, 'sel-bed-feature-type'), 'protein_coding');
       assert.strictEqual(rowValue(html, 'sel-bed-gene-type'), 'mRNA');
       assert.strictEqual(html.includes('protein_coding · mRNA'), false);

       // Both columns holding the same value are still shown once each.
       html = render({feature_type: 'protein_coding', biotype: 'protein_coding'});
       assert.strictEqual(
           html.includes('protein_coding · protein_coding'), false);
       assert.strictEqual(
           rowValue(html, 'sel-bed-feature-type'), 'protein_coding');
       assert.strictEqual(
           rowValue(html, 'sel-bed-gene-type'), 'protein_coding');

       // Only one of the two present.
       html = render({biotype: 'lncRNA'});
       assert.strictEqual(rowValue(html, 'sel-bed-feature-type'), null);
       assert.strictEqual(rowValue(html, 'sel-bed-gene-type'), 'lncRNA');
       html = render({feature_type: 'mRNA'});
       assert.strictEqual(rowValue(html, 'sel-bed-feature-type'), 'mRNA');
       assert.strictEqual(rowValue(html, 'sel-bed-gene-type'), null);
     });

  it('fetchRegion pre-fetches uncached cytobands before concurrent track requests sharing the same UCSC host, then skips when cached',
     async () => {
       const {context, exports} = createBrowserEnv();
       const {state} = exports;
       const win = context.window;
       // Let createBrowserEnv's initial startup fetch settle before installing
       // our spy.
       await new Promise((r) => setTimeout(r, 25));

       const order = [];
       let resolveCytoFetch = null;
       let cytoFetchCount = 0;

       context.fetch = (url) => {
         const u = String(url);
         if (u === win.REMOTE_CYTOBAND_URLS.GRCm39) {
           cytoFetchCount += 1;
           order.push('cyto:start');
           return new Promise((resolve) => {
             resolveCytoFetch = () => {
               order.push('cyto:done');
               const body =
                   'chr1\t0\t10000000\tqA1\tgneg\nchr1\t10000000\t20000000\tqA2\tgpos50\n';
               resolve({
                 ok: true,
                 arrayBuffer: async () => new TextEncoder().encode(body).buffer,
               });
             };
           });
         }
         if (u.startsWith('/api/region')) {
           order.push('region:start');
           return Promise.resolve({
             ok: true,
             json: async () => ({
               contig: 'chr1',
               contig_length: 195154279,
               ref_assembly: 'GRCm39',
               start: 1,
               end: 1000,
               start_0based: 0,
               end_0based: 1000,
               ref_seq: 'A'.repeat(1000),
               contigs: [{name: 'chr1', length: 195154279}],
               bam_tracks: [],
               vcf_tracks: [],
               bed_tracks: [],
               bigwig_tracks: [],
               bedpe_tracks: [],
               seg_tracks: [],
               pangenome_tracks: [],
               warnings: [],
             }),
           });
         }
         return Promise.resolve({ok: false, status: 404, text: async () => ''});
       };

       state.data = null;
       state.cytobandUri = '';
       state.fastaUri = 'gs://bucket/GRCm39.fasta';
       state.bamEntries = [];
       state.vcfEntries = [];
       state.bigwigEntries = [];
       state.bedpeEntries = [];
       state.segEntries = [];
       state.pangenomeEntries = [];
       state.bedEntries = [{
         uri: 'https://hgdownload.soe.ucsc.edu/gbdb/mm39/gencode/gencodeVM36.bb',
         label: 'GENCODE M36',
       }];
       state.contig = 'chr1';
       state.start = 1;
       state.end = 1000;

       // 1. Cold cache + UCSC track: cytoband fetch starts first; `/api/region`
       // must NOT start until cytoband finishes.
       const firstReq = context.fetchRegion({keepView: true});
       await new Promise((r) => setTimeout(r, 10));
       assert.deepStrictEqual(
           order, ['cyto:start'],
           `Expected cytoband fetch to run before region query, got: ${
               JSON.stringify(order)}`);
       assert.ok(resolveCytoFetch, 'Expected cytoband fetch to be in flight');
       resolveCytoFetch();
       await firstReq;
       assert.deepStrictEqual(
           order, ['cyto:start', 'cyto:done', 'region:start'],
           `Expected region query only after cytoband completed, got: ${
               JSON.stringify(order)}`);
       assert.strictEqual(cytoFetchCount, 1);

       // 2. Warm cache: second fetchRegion dispatches `/api/region` immediately
       // with no extra cytoband fetch.
       order.length = 0;
       await context.fetchRegion({keepView: true});
       assert.deepStrictEqual(order, ['region:start']);
       assert.strictEqual(cytoFetchCount, 1);

       // 3. No tracks on UCSC host (e.g. GCS only) with cold cache: does not
       // block `/api/region` on cytoband pre-fetch.
       const env2 = createBrowserEnv();
       await new Promise((r) => setTimeout(r, 25));
       const order2 = [];
       env2.context.fetch = (url) => {
         const u = String(url);
         if (u === env2.context.window.REMOTE_CYTOBAND_URLS.GRCm39) {
           order2.push('cyto:start');
           return new Promise(() => {});
         }
         if (u.startsWith('/api/region')) {
           order2.push('region:start');
           return Promise.resolve({
             ok: true,
             json: async () => ({
               contig: 'chr1',
               contig_length: 195154279,
               ref_assembly: 'GRCm39',
               start: 1,
               end: 1000,
               start_0based: 0,
               end_0based: 1000,
               ref_seq: 'A'.repeat(1000),
               contigs: [{name: 'chr1', length: 195154279}],
               bam_tracks: [],
               vcf_tracks: [],
               bed_tracks: [],
               bigwig_tracks: [],
               bedpe_tracks: [],
               seg_tracks: [],
               pangenome_tracks: [],
               warnings: [],
             }),
           });
         }
         return Promise.resolve({ok: false, status: 404, text: async () => ''});
       };
       env2.exports.state.data = null;
       env2.exports.state.cytobandUri = '';
       env2.exports.state.fastaUri = 'gs://bucket/GRCm39.fasta';
       env2.exports.state.bamEntries = [];
       env2.exports.state.vcfEntries = [];
       env2.exports.state.bedEntries = [];
       env2.exports.state.bigwigEntries = [];
       env2.exports.state.bedpeEntries = [];
       env2.exports.state.segEntries = [];
       env2.exports.state.pangenomeEntries = [];
       env2.exports.state.contig = 'chr1';
       env2.exports.state.start = 1;
       env2.exports.state.end = 1000;
       await env2.context.fetchRegion({keepView: true});
       assert.strictEqual(
           order2[0], 'region:start',
           `Expected non-UCSC query to dispatch region immediately, got: ${
               JSON.stringify(order2)}`);
     });

  it('wasm_worker performSyncXhr retries once on transient NetworkError or HTTP 429/503 and skips retry on HTTP 206',
     () => {
       let script = [];
       let sendCalls = 0;
       class FakeXMLHttpRequest {
         constructor() {
           this.status = 0;
           this.statusText = '';
           this.response = new ArrayBuffer(0);
           this.responseType = '';
           this.headers = {};
         }
         open(method, url, asyncFlag) {
           this.method = method;
           this.url = url;
           this.asyncFlag = asyncFlag;
         }
         setRequestHeader(k, v) {
           this.headers[k] = v;
         }
         send() {
           sendCalls += 1;
           const step = script.shift();
           if (!step) throw new Error('Unexpected XHR send');
           if (step.throwErr) throw step.throwErr;
           this.status = step.status;
           this.statusText = step.statusText || '';
           this.response = step.response || new ArrayBuffer(4);
         }
       }
       const workerEnv = {
         FileReaderSync: class {},
         XMLHttpRequest: FakeXMLHttpRequest,
         self: {postMessage: () => {}},
         Date,
         Map,
         Set,
         ArrayBuffer,
         Uint8Array,
         Error,
         Number,
         String,
         Boolean,
         JSON,
         encodeURIComponent,
       };
       workerEnv.globalThis = workerEnv;
       const ctx = vm.createContext(workerEnv);
       vm.runInContext(workerJsSource, ctx, {filename: 'wasm_worker.js'});

       const testUrl =
           'https://hgdownload.soe.ucsc.edu/goldenPath/hg38/phyloP100way/hg38.phyloP100way.bw';

       // 1. Immediate HTTP 206 succeeds on first attempt without retrying.
       sendCalls = 0;
       script = [{status: 206}];
       let xhr = ctx.performSyncXhr(testUrl, false, 'bytes=0-262143');
       assert.strictEqual(xhr.status, 206);
       assert.strictEqual(sendCalls, 1);

       // 2. Transient thrown NetworkError retries once and recovers with 206.
       sendCalls = 0;
       script = [
         {throwErr: new Error('NetworkError: connection reset')},
         {status: 206},
       ];
       xhr = ctx.performSyncXhr(testUrl, false, 'bytes=0-262143');
       assert.strictEqual(xhr.status, 206);
       assert.strictEqual(sendCalls, 2);

       // 3. Transient HTTP 429 retries once and recovers with 206.
       sendCalls = 0;
       script = [{status: 429}, {status: 206}];
       xhr = ctx.performSyncXhr(testUrl, false, 'bytes=0-262143');
       assert.strictEqual(xhr.status, 206);
       assert.strictEqual(sendCalls, 2);

       // 4. Transient HTTP 500/502/503/504 retries and recovers with 206.
       sendCalls = 0;
       script = [{status: 503}, {status: 502}, {status: 206}];
       xhr = ctx.performSyncXhr(testUrl, false, 'bytes=0-262143');
       assert.strictEqual(xhr.status, 206);
       assert.strictEqual(sendCalls, 3);

       // 5. Persistent NetworkError stops after 3 attempts and rethrows.
       sendCalls = 0;
       script = [
         {throwErr: new Error('NetworkError: reset 1')},
         {throwErr: new Error('NetworkError: reset 2')},
         {throwErr: new Error('NetworkError: reset 3')},
       ];
       assert.throws(
           () => ctx.performSyncXhr(testUrl, false, 'bytes=0-262143'),
           /NetworkError: reset 3/);
       assert.strictEqual(sendCalls, 3);
     });

  it('wasm_worker only attaches GCS Bearer token to exact https://storage.googleapis.com targets',
     async () => {
       const recordedRequests = [];
       class FakeXMLHttpRequest {
         constructor() {
           this.status = 0;
           this.statusText = '';
           this.response = new ArrayBuffer(4);
           this.responseType = '';
           this.headers = {};
         }
         open(method, url, asyncFlag) {
           this.method = method;
           this.url = url;
           this.asyncFlag = asyncFlag;
         }
         setRequestHeader(k, v) {
           this.headers[k] = v;
         }
         getResponseHeader(name) {
           if (this.method === 'HEAD' &&
               String(name).toLowerCase() === 'content-length') {
             return '1024';
           }
           return null;
         }
         send() {
           recordedRequests.push({
             method: this.method,
             url: this.url,
             headers: {...this.headers},
           });
           this.status = this.method === 'HEAD' ? 200 : 206;
           this.response = new ArrayBuffer(1);
         }
       }
       const workerEnv = {
         FileReaderSync: class {},
         XMLHttpRequest: FakeXMLHttpRequest,
         self: {postMessage: () => {}},
         URL,
         Date,
         Map,
         Set,
         ArrayBuffer,
         Uint8Array,
         Error,
         Number,
         String,
         Boolean,
         JSON,
         encodeURIComponent,
       };
       workerEnv.globalThis = workerEnv;
       const ctx = vm.createContext(workerEnv);
       vm.runInContext(workerJsSource, ctx, {filename: 'wasm_worker.js'});

       // Valid GCS targets evaluate `isGcs: true`.
       assert.strictEqual(
           ctx.resolveRemoteHttpTarget(
               'https://storage.googleapis.com/storage/v1/b/my-bucket/o/a%2Fb.bam?alt=media')
               .isGcs,
           true);
       assert.strictEqual(
           ctx.resolveRemoteHttpTarget('gs://my-bucket/a/b.bam').isGcs, true);
       assert.strictEqual(
           ctx.resolveRemoteHttpTarget(
               'https://storage.googleapis.com/my-bucket/a/b.bam')
               .isGcs,
           true);

       // Spoofed hosts, userinfo, non-default ports, plaintext HTTP, and
       // malformed URLs must never receive `isGcs: true`.
       const untrustedUrls = [
         'https://evil.example/leak?storage.googleapis.com',
         'https://storage.googleapis.com.evil.example/file.bam',
         'https://storage.googleapis.com@evil.example/file.bam',
         'http://storage.googleapis.com/storage/v1/b/bucket/o/file.bam?alt=media',
         'https://storage.googleapis.com:8443/storage/v1/b/bucket/o/file.bam?alt=media',
         'https://user:pass@storage.googleapis.com/storage/v1/b/bucket/o/file.bam?alt=media',
         'https://[invalid',
       ];
       for (const badUrl of untrustedUrls) {
         assert.strictEqual(
             ctx.resolveRemoteHttpTarget(badUrl).isGcs, false,
             `Expected isGcs=false for ${badUrl}`);
       }

       // Set a live Bearer token and verify `js_get_file_size` (both GET and
       // HEAD fallback) attaches Authorization only to genuine GCS HTTPS URLs.
       await ctx.handleWorkerMessage({
         data: {id: 1, action: 'set_gcs_token', token: 'fake-test-token'},
       });

       recordedRequests.length = 0;
       ctx.__spindle_js_io.js_get_file_size(
           'https://storage.googleapis.com/storage/v1/b/my-bucket/o/a.bam?alt=media');
       assert.strictEqual(recordedRequests.length, 2);
       for (const req of recordedRequests) {
         assert.strictEqual(
             req.headers['Authorization'], 'Bearer fake-test-token');
       }

       for (const badUrl of untrustedUrls.slice(0, 4)) {
         recordedRequests.length = 0;
         ctx.__spindle_js_io.js_get_file_size(badUrl);
         assert.strictEqual(recordedRequests.length, 2);
         for (const req of recordedRequests) {
           assert.strictEqual(
               req.headers['Authorization'], undefined,
               `Must not send Authorization on ${req.method} ${badUrl}`);
         }
       }
     });

  it('standalone browser mode excludes .gbz.db and .gfa pangenome graph tracks while server mode keeps them',
     () => {
       const {context, exports} = createBrowserEnv();
       const {state} = exports;

       // Server mode (`shouldUseWasmEngine() === false`): still recognized.
       state.serverAvailable = true;
       assert.strictEqual(
           context.inferTrackTypeFromUri('https://example.org/graph.gbz.db'),
           'pangenome');
       assert.strictEqual(
           context.inferTrackTypeFromUri('local://sub.gfa.gz'), 'pangenome');

       // Standalone WASM mode: rejected as unknown and omitted from hints.
       state.serverAvailable = false;
       assert.strictEqual(
           context.inferTrackTypeFromUri('https://example.org/graph.gbz.db'),
           'unknown');
       assert.strictEqual(
           context.inferTrackTypeFromUri('local://sub.gfa.gz'), 'unknown');
       const status = context.computeTrackLoadStatus(
           {type: 'unknown', path: 'local://sub.gfa.gz', hidden: false});
       assert.strictEqual(status.status, 'error');
       assert.strictEqual(status.title.includes('.gbz.db'), false);
       assert.strictEqual(status.title.includes('.gfa'), false);
       const fastaCheck = context.validateFastaUriInput('local://sub.gfa.gz');
       assert.strictEqual(fastaCheck.ok, false);
       assert.ok(fastaCheck.message.includes('not supported in standalone'));
     });

  it('Local Files button exposes a hover tooltip reminding users to select both the file and its index',
     () => {
       assert.ok(
           indexHtmlSource.includes('id="btn-local-files"') &&
               indexHtmlSource.includes('aria-describedby="local-files-tooltip"'),
           'Expected #btn-local-files to reference #local-files-tooltip');
       assert.ok(
           indexHtmlSource.includes('id="local-files-tooltip"') &&
               indexHtmlSource.includes('Select both the file and its index together'),
           'Expected #local-files-tooltip to remind users to select both file and index');
       assert.ok(
           stylesCssSource.includes('.btn-has-tooltip:hover .btn-hover-tooltip'),
           'Expected hover CSS rule for .btn-hover-tooltip');
     });

  it('hasAnyReadyInputInStatelessPayload rejects stale unavailable local:// sessions and accepts remote or ready local inputs',
     () => {
       const {context, exports} = createBrowserEnv();
       const {state} = exports;

       // Empty payload or unavailable local:// files -> false (falls back to default preset)
       assert.strictEqual(
           context.hasAnyReadyInputInStatelessPayload({ref: '', tr: []}),
           false);
       assert.strictEqual(
           context.hasAnyReadyInputInStatelessPayload({
             ref: 'local://missing.fa',
             tr: [{p: 'local://missing.bam', t: 'bam', h: false}],
           }),
           false);

       // Remote track or FASTA -> true
       assert.strictEqual(
           context.hasAnyReadyInputInStatelessPayload({
             ref: 'gs://deepvariant/GRCh38.fa',
             tr: [],
           }),
           true);

       // Registered local:// BED file -> true
       state.localFilesMap.set('regions.bed', {name: 'regions.bed', size: 100});
       assert.strictEqual(
           context.hasAnyReadyInputInStatelessPayload({
             ref: '',
             tr: [{p: 'local://regions.bed', t: 'bed', h: false}],
           }),
           true);
     });

  it('Reference Sequence right-click menu copies window FASTA for active strand, copies active motif hits, and re-fetches ref_seq when zooming in from >100 kb',
     async () => {
       const {context, exports} = createBrowserEnv();
       const {state, els} = exports;
       const copied = [];
       context.navigator.clipboard = {
         writeText: (txt) => {
           copied.push(txt);
           return Promise.resolve();
         },
       };

       // 1. Zooming in from a >100 kb buffer with empty ref_seq must NOT treat
       // the viewport as well-buffered (triggers ref_seq fetch).
       state.contig = 'chr21';
       state.fastaUri =
           'gs://deepvariant/case-study-testdata/GCA_000001405.15_GRCh38_no_alt_analysis_set.fa';
       state.bamEntries = [];
       state.pangenomeEntries = [];
       state.start = 23300000;
       state.end = 23300200;
       state.viewStart0 = 23299999;
       state.viewEnd0 = 23300200;
       state.data = {
         contig: 'chr21',
         contig_length: 46709983,
         start: 23263762,
         end: 23446222,
         start_0based: 23263761,
         end_0based: 23446222,
         ref_seq: '',
         _attemptedFastaUri: state.fastaUri,
         _loadedFastaUri: state.fastaUri,
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
       };
       assert.strictEqual(
           context.isViewportWellBuffered(), false,
           'Zooming in from >100 kb buffer without ref_seq must trigger fetch');

       // 1b. When a custom BAM readVisibilityBp > 100 kb causes the expected
       // overscan buffer at visSpan=40 kb to exceed MAX_FASTA_QUERY_BP (100 kb),
       // missing ref_seq must NOT trigger repeated pan refetches.
       state.bamEntries = [{
         uri: 'gs://deepvariant/sample.bam',
         readVisibilityBp: 500000,
         maxReads: 10000,
       }];
       state.start = 23300000;
       state.end = 23339999;
       state.viewStart0 = 23299999;
       state.viewEnd0 = 23339999;
       state.data = {
         contig: 'chr21',
         contig_length: 46709983,
         start: 23200000,
         end: 23439999,
         start_0based: 23199999,
         end_0based: 23439999,
         ref_seq: '',
         _attemptedFastaUri: state.fastaUri,
         _loadedFastaUri: state.fastaUri,
         bam_tracks: [{
           uri: 'gs://deepvariant/sample.bam',
           _loading: false,
           _bufStart0: 23199999,
           _bufEnd0: 23439999,
           _fetchedVisSpan: 40000,
           _configuredReadVisibilityBp: 500000,
           _configuredMaxReads: 10000,
           data: {reads: [], reads_skipped_zoom: false},
         }],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
       };
       assert.strictEqual(
           context.isViewportWellBuffered(), true,
           'Must not refetch when expected overscan buffer still exceeds MAX_FASTA_QUERY_BP (100 kb)');
       state.bamEntries = [];

       // 2. Single Copy FASTA Sequence action follows active state.refStrand
       // Overscanned buffer [100..120) with visible window [104..112) (1-based 105-112 = 8 bp)
       state.contig = 'chr20';
       state.start = 105;
       state.end = 112;
       state.viewStart0 = 104;
       state.viewEnd0 = 112;
       state.refStrand = '+';
       state.activeMotif = '';
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         ref_assembly: 'GRCh38',
         start: 101,
         end: 120,
         start_0based: 100,
         end_0based: 120,
         ref_seq: 'NNNNACGTATGCNNNNNNNN',
       };

       context.openReferenceContextMenu(100, 80);
       assert.strictEqual(
           els.trackContextMenu.querySelectorAll('[data-ref-copy]').length, 2,
           'Expected Copy Position and Copy FASTA Sequence buttons when no motif is active');
       const copyBtn =
           els.trackContextMenu.querySelector('[data-ref-copy="fasta"]');
       assert.ok(copyBtn && !copyBtn.disabled);
       copyBtn.click();

       // Switch to Reverse Complement (-) and copy again
       state.refStrand = '-';
       context.openReferenceContextMenu(100, 80);
       els.trackContextMenu.querySelector('[data-ref-copy="fasta"]').click();

       // 3. Active motif adds Copy Motif Hits button with reference, region, strand, sequence
       state.refStrand = '+';
       state.activeMotif = 'ATGT';
       // Window [104..112) = 'ACGTATGC', reverse complement of 'ATGT' is 'ACAT' (not in window);
       // use 'ATGC' (hits '+' at 108..112 -> 1-based chr20:109-112) and 'CGTA' (hits '+' at 105..109 -> 1-based chr20:106-109)
       // Actually test a non-palindromic motif 'CGT' (+ at 105..108, and 'ACG' on - at 104..107!)
       state.activeMotif = 'CGT';
       context.openReferenceContextMenu(100, 80, 106);
       const posBtn =
           els.trackContextMenu.querySelector('[data-ref-copy="position"]');
       assert.ok(posBtn && !posBtn.disabled, 'Expected Copy Position button');
       posBtn.click();
       const motifBtn =
           els.trackContextMenu.querySelector('[data-ref-copy="motifs"]');
       assert.ok(motifBtn && !motifBtn.disabled, 'Expected Copy Motif Hits button');
       motifBtn.click();

       await new Promise((r) => setTimeout(r, 10));
       assert.strictEqual(copied[0], '>GRCh38 chr20:105-112 (+)\nACGTATGC');
       assert.strictEqual(copied[1], '>GRCh38 chr20:105-112 (-)\nGCATACGT');
       assert.strictEqual(copied[2], 'chr20:107');
       assert.strictEqual(
           copied[3],
           'reference\tregion\tstrand\tsequence\nGRCh38\tchr20:105-107\t-\tCGT\nGRCh38\tchr20:106-108\t+\tCGT');

       // When no ref_seq is loaded, copy button is disabled
       state.data.ref_seq = '';
       assert.strictEqual(context.buildWindowFastaText(), null);
       context.openReferenceContextMenu(100, 80);
       assert.ok(
           els.trackContextMenu.querySelector('[data-ref-copy="fasta"]')
               .disabled);
     });

  it('reverts Cursor & Locus to centerline for last hovered BAM on mouse leave and highlights its center-rule band',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;

       const makeCov = (depthAtCenter, depthAtHover) => {
         const arr = [];
         for (let pos = 1000; pos < 1100; pos++) {
           const d = pos === 1050 ? depthAtCenter :
                                    (pos === 1020 ? depthAtHover : 10);
           arr.push({
             pos,
             depth: d,
             a: d,
             c: 0,
             g: 0,
             t: 0,
             n: 0,
             del: 0,
             ins: 0,
             mean_qual: 35,
           });
         }
         return arr;
       };

       const bam1 = {
         track_index: 0,
         uri: 'gs://bucket/normal.bam',
         file_name: 'normal.bam',
         sample_name: 'Normal',
         data: {coverage: makeCov(15, 11), reads: []},
       };
       const bam2 = {
         track_index: 1,
         uri: 'gs://bucket/tumor.bam',
         file_name: 'tumor.bam',
         sample_name: 'Tumor',
         data: {coverage: makeCov(42, 27), reads: []},
       };

       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1100;
       state.trackList = [
         {id: 'bam-0', name: 'Normal', type: 'bam', path: bam1.uri, hidden: false},
         {id: 'bam-1', name: 'Tumor', type: 'bam', path: bam2.uri, hidden: false},
       ];
       state.data = {
         contig: 'chr20',
         contig_length: 10000,
         start_0based: 1000,
         end_0based: 1100,
         ref_seq: 'A'.repeat(100),
         bam_tracks: [bam1, bam2],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };
       context.syncViewFromStartEnd(1050);

       // 1. Hovering base 1020 in BAM #2 shows Hover badge and BAM #2 depth (27x).
       state.hoverBase0 = 1020;
       state.hoverBamTrack = {itemId: 'bam-1', track: bam2};
       context.recordLastHoveredBamTrack(bam2, 'bam-1');
       context.updateCursorInspector(1020);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Hover');
       assert.ok(els.cursorSourceBadge.className.includes('is-hover'));
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,021');
       let depthRows =
           Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(depthRows[1].classList.contains('is-active-track'), true);
       assert.ok(depthRows[1].innerHTML.includes('27x'));

       // 2. Mouse leaves canvas: reverts to Centerline (base 1050 -> 1-based 1,051)
       // using last hovered BAM (#2 -> 42x).
       state.hoverBase0 = null;
       state.hoverBamTrack = null;
       state.hoverCoverage = null;
       state.hoverRead = null;
       context.updateCursorInspector(null);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.ok(els.cursorSourceBadge.className.includes('is-centerline'));
       assert.ok(els.cursorSourceBadge.title.includes('Tumor'));
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,051');
       depthRows =
           Array.from(els.inspDepthBox.querySelectorAll('.insp-depth-row'));
       assert.strictEqual(depthRows[1].classList.contains('is-active-track'), true);
       assert.ok(depthRows[1].innerHTML.includes('42x'));
       // Multi-BAM Allele Counts renders a matrix showing both BAMs with Tumor highlighted.
       const allelesHtml = els.inspAlleles.innerHTML;
       assert.ok(allelesHtml.includes('insp-allele-matrix'));
       assert.ok(allelesHtml.includes('Normal') && allelesHtml.includes('>15<'));
       assert.ok(allelesHtml.includes('Tumor') && allelesHtml.includes('>42<'));
       const activeMatrixRow = allelesHtml.match(
           /<tr class="insp-allele-matrix-row is-active-track">[\s\S]*?<\/tr>/);
       assert.ok(
           activeMatrixRow && activeMatrixRow[0].includes('Tumor') &&
               activeMatrixRow[0].includes('>42<'),
           'Expected Tumor row to be highlighted as active in multi-BAM allele matrix');
       // No deletions or insertions at base 1050 -> Del/Ins columns omitted.
       assert.ok(!allelesHtml.includes('base-DEL'));
       assert.ok(!allelesHtml.includes('base-INS'));
       assert.ok(!allelesHtml.includes('insp-allele-extras'));

       // 2b. When deletions and insertions exist, Del and Ins render as
       // dynamic matrix columns AND an Observed Indels Allele x Track matrix
       // appears below for cross-BAM indel comparison.
       const indelHtml = context.formatInspectorMultiBamAlleleMatrixHtml(
           [
             {
               track: {
                 data: {
                   reads: [{
                     pos: 1045,
                     end_pos: 1060,
                     insertions: [{pos: 1050, bases: 'AG', length: 2}],
                     deletions: [],
                   }],
                 },
               },
               label: 'HiFi.sorted.bam',
               bin: {depth: 50, a: 20, c: 30, g: 0, t: 0, del: 0},
               depthStr: '50x',
             },
             {
               track: {
                 data: {
                   reads: [
                     {
                       pos: 1045,
                       end_pos: 1060,
                       insertions: [{pos: 1050, bases: 'AG', length: 2}],
                       deletions: [{start: 1050, end: 1052, length: 2, bases: 'CT'}],
                     },
                     {
                       pos: 1045,
                       end_pos: 1060,
                       insertions: [],
                       deletions: [{start: 1050, end: 1052, length: 2, bases: 'CT'}],
                     },
                   ],
                 },
               },
               label: 'ONT.bam',
               bin: {depth: 76, a: 21, c: 54, g: 1, t: 0, del: 2},
               depthStr: '76x',
             },
           ],
           'C', null, 1050);
       assert.ok(indelHtml.includes('has-2-indel-cols'));
       assert.ok(indelHtml.includes('>Del<') && indelHtml.includes('>Ins<'));
       assert.ok(indelHtml.includes('base-DEL is-alt-nonzero'));
       assert.ok(indelHtml.includes('base-INS is-alt-nonzero'));
       assert.ok(indelHtml.includes('Observed Indels'));
       assert.ok(indelHtml.includes('insp-indel-matrix'));
       assert.ok(indelHtml.includes('insp-im-col-track">Track<'));
       assert.ok(indelHtml.includes('insp-indel-badge is-ins">+AG<'));
       assert.ok(indelHtml.includes('insp-indel-badge is-del">-CT<'));
       assert.ok(
           indelHtml.includes('insp-im-track-cell') &&
           indelHtml.includes('>HiFi.sorted.bam<') &&
           indelHtml.includes('>ONT.bam<'));
       assert.ok(!indelHtml.includes('insp-allele-extras'));

       // Observed Indels renders all alleles without capping at 8.
       const manyIndelReads = Array.from({length: 10}, (_, idx) => ({
         pos: 1000,
         end_pos: 1100,
         insertions: [{pos: 1050, length: idx + 1, bases: 'A'.repeat(idx + 1)}],
         deletions: [],
       }));
       const manyIndelsHtml = context.formatInspectorMultiBamAlleleMatrixHtml(
           [{
             track: {
               id: 'bam-many',
               type: 'bam',
               name: 'Many.bam',
               data: {reads: manyIndelReads},
             },
             label: 'Many.bam',
             bin: {depth: 20, a: 10, c: 10, g: 0, t: 0, del: 0},
             depthStr: '20x',
           }],
           'A', null, 1050);
       assert.ok(manyIndelsHtml.includes('10 alleles'));
       assert.ok(!manyIndelsHtml.includes('more</span>'));
       assert.equal(
           (manyIndelsHtml.match(/class="insp-indel-badge is-ins"/g) || [])
               .length,
           10);

       // 3. drawProminentCursorAndCenterGuide strokes the highlighted band in
       // centerline mode.
       const strokes = [];
       const fakeCtx = {
         save() {},
         restore() {},
         setLineDash() {},
         beginPath() {},
         moveTo() {},
         lineTo() {},
         stroke() {
           strokes.push({
             strokeStyle: this.strokeStyle,
             lineWidth: this.lineWidth,
           });
         },
         fillRect() {},
         closePath() {},
         fill() {},
       };
       const proj = context.buildCoordProjector(state.leftMargin, 800);
       context.drawProminentCursorAndCenterGuide(
           fakeCtx, {textMain: '#fff', accent: '#38bdf8'}, proj,
           state.leftMargin, 800, 0, 480, false, [{startY: 200, endY: 360}]);
       assert.strictEqual(
           strokes.length, 2,
           'Expected base center rule plus 1 highlighted band stroke');
       assert.ok(
           strokes[1].lineWidth > strokes[0].lineWidth,
           'Highlighted BAM band stroke should be slightly more prominent');
     });

  it('resolves pinned read Base @ Cursor for expanded insertions in centerline mode',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;

       const coverage = [];
       for (let pos = 1000; pos < 1100; pos++) {
         coverage.push({
           pos,
           depth: 20,
           a: 20,
           c: 0,
           g: 0,
           t: 0,
           n: 0,
           del: 0,
           ins: pos === 1050 ? 1 : 0,
           mean_qual: 36,
         });
       }
       const readWithIns = {
         read_name: 'read_with_ins',
         pos: 1020,
         end_pos: 1080,
         aligned_quals: new Array(60).fill(33),
         mismatches: [],
         deletions: [],
         ref_skips: [],
         insertions: [{pos: 1050, bases: 'GT', length: 2, mean_qual: 38}],
         _trackIndex: 0,
       };
       const readWithoutIns = {
         read_name: 'read_no_ins',
         pos: 1020,
         end_pos: 1080,
         aligned_quals: new Array(60).fill(31),
         mismatches: [],
         deletions: [],
         ref_skips: [],
         insertions: [],
         _trackIndex: 0,
       };
       const bamTrack = {
         track_index: 0,
         uri: 'gs://bucket/sample.bam',
         file_name: 'sample.bam',
         sample_name: 'Sample',
         data: {coverage, reads: [readWithIns, readWithoutIns]},
       };

       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1100;
       state.trackList = [{
         id: 'bam-0',
         name: 'Sample',
         type: 'bam',
         path: bamTrack.uri,
         hidden: false,
       }];
       state.data = {
         contig: 'chr20',
         contig_length: 10000,
         start_0based: 1000,
         end_0based: 1100,
         ref_seq: 'A'.repeat(100),
         bam_tracks: [bamTrack],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
       };
       state.expandedInsertions = [{contig: 'chr20', pos: 1050, length: 2}];
       // Center the viewport on the first inserted base column (`1050 +1/2`)
       // while hover state is cleared (mouse off-canvas).
       state.viewStart0 = 999.5;
       state.viewEnd0 = 1099.5;
       state.hoverBase0 = null;
       state.hoverExpandedIns = null;
       state.hoverExpandedInsIdx = -1;
       state.hoverRead = null;

       const center = context.resolveCenterRuleCoord();
       assert.ok(center && center.expandedIns);
       assert.strictEqual(center.base0, 1050);
       assert.strictEqual(center.insBaseIdx, 0);

       // 1. Pinned read carrying the insertion shows the inserted base and
       // insertion mean quality rather than falling through to the ref base.
       state.selectedItem = {type: 'read', data: readWithIns};
       context.updateCursorInspector(null);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,050 +1/2');
       assert.strictEqual(els.inspRefBase.textContent, '— (Ins +1)');
       assert.ok(
           els.inspBaseQual.innerHTML.includes('G (Ins +1/2)'),
           `Expected inserted base label, got: ${els.inspBaseQual.innerHTML}`);
       assert.ok(els.inspBaseQual.innerHTML.includes('Ins Mean Q'));
       assert.ok(els.inspBaseQual.innerHTML.includes('Q38'));

       // 2. Pinned read without the insertion shows the insertion gap readout.
       state.selectedItem = {type: 'read', data: readWithoutIns};
       context.updateCursorInspector(null);
       assert.ok(
           els.inspBaseQual.innerHTML.includes('— (Ins +1)'),
           `Expected ins_gap label, got: ${els.inspBaseQual.innerHTML}`);
     });

  it('keeps Centerline Inspector synced on buffered pan, zoom, insertion toggle, and pane switch',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const pileupScroll =
           context.document.getElementById('pileup-scroll-container');
       pileupScroll.clientWidth = 960;
       pileupScroll.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 480});
       els.pileupCanvas.clientWidth = 960;
       els.overviewCanvas.clientWidth = 960;

       const makeRegionData = (contig, start0, end0, depthOffset) => {
         const coverage = [];
         for (let pos = start0; pos < end0; pos++) {
           const d = depthOffset + (pos % 100);
           coverage.push({
             pos,
             depth: d,
             a: d,
             c: 0,
             g: 0,
             t: 0,
             n: 0,
             del: 0,
             ins: 0,
             mean_qual: 35,
           });
         }
         return {
           contig,
           contig_length: 100000,
           start_0based: start0,
           end_0based: end0,
           ref_seq: 'A'.repeat(end0 - start0),
           bam_tracks: [{
             track_index: 0,
             uri: 'gs://bucket/sample.bam',
             file_name: 'sample.bam',
             sample_name: 'Sample',
             data: {coverage, reads: []},
           }],
           vcf_tracks: [],
           bed_tracks: [],
           bigwig_tracks: [],
           bedpe_tracks: [],
           seg_tracks: [],
           pangenome_tracks: [],
         };
       };

       let fetchCalls = 0;
       context.fetch = context.window.fetch = async () => {
         fetchCalls++;
         return {
           ok: true,
           status: 200,
           async json() {
             return state.data;
           },
         };
       };

       context.resetToSingleLocusPane();
       state.contig = 'chr20';
       state.start = 1001;
       state.end = 1100;
       state.trackList = [{
         id: 'bam-0',
         name: 'Sample',
         type: 'bam',
         path: 'gs://bucket/sample.bam',
         hidden: false,
       }];
       context.syncDerivedTrackEntriesFromList();
       // Wide buffer [0, 6000) so pan/zoom stay well-buffered without fetch.
       state.data = makeRegionData('chr20', 0, 6000, 10);
       context.syncViewFromStartEnd(1050);
       state.hoverBase0 = null;
       context.updateCursorInspector(null);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,051');

       // 1. Buffered pan updates Centerline coordinate and depth without fetch.
       fetchCalls = 0;
       context.panByFraction(0.2);
       assert.strictEqual(fetchCalls, 0);
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,071');
       assert.ok(els.inspDepthBox.innerHTML.includes('80x'));

       // 2. Buffered zoom in/out across reference-base resolution updates
       // Centerline alleles between the zoom hint and live allele boxes.
       const plotW = context.getActivePlotWidthPx();
       const wideSpan = Math.ceil(plotW * 1.5);
       const zoomCenter1 = 3000;
       state.start = zoomCenter1 - Math.floor(wideSpan / 2);
       state.end = state.start + wideSpan - 1;
       context.syncViewFromStartEnd(zoomCenter1 - 1);
       context.updateCursorInspector(null);
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), false);
       assert.ok(
           els.inspAlleles.innerHTML.includes('Zoom in to see allele counts'));
       fetchCalls = 0;
       context.zoomByFactor(0.5);
       assert.strictEqual(fetchCalls, 0);
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), true);
       assert.ok(!els.inspAlleles.innerHTML.includes('Zoom in to see allele'));
       context.zoomByFactor(2.0);
       assert.strictEqual(fetchCalls, 0);
       assert.strictEqual(context.window.isZoomedInToReferenceBases(), false);
       assert.ok(
           els.inspAlleles.innerHTML.includes('Zoom in to see allele counts'));

       // 3. Manual insertion toggle updates Centerline coordinate & Ref Base
       // on both expand and collapse.
       state.start = 1001;
       state.end = 1100;
       context.syncViewFromStartEnd(1050);
       context.updateCursorInspector(null);
       assert.strictEqual(els.inspCoord.textContent, 'chr20:1,051');
       assert.strictEqual(els.inspRefBase.textContent, 'A');
       context.toggleExpandedInsertion(1050, 4);
       assert.ok(
           els.inspCoord.textContent.startsWith('chr20:1,050 +'),
           `Expected expanded insertion coord, got: ${
               els.inspCoord.textContent}`);
       assert.ok(els.inspRefBase.textContent.includes('Ins +'));
       context.toggleExpandedInsertion(1050, 4);
       assert.ok(!els.inspCoord.textContent.includes('+'));
       assert.strictEqual(els.inspRefBase.textContent, 'A');

       // 4. Switching split panes updates Centerline Inspector to the focused
       // pane's locus without fetching.
       context.splitActiveLocusPane();
       assert.strictEqual(state.panes.length, 2);
       const pane1Id = state.panes[0].id;
       const pane2Id = state.panes[1].id;
       context.withPaneContext(state.panes[1], () => {
         state.contig = 'chr20';
         state.start = 2001;
         state.end = 2100;
         state.data = makeRegionData('chr20', 1000, 3000, 200);
         context.syncViewFromStartEnd(2050);
         state.hoverBase0 = null;
       });
       context.setActivePane(pane1Id, {skipRender: true, skipUrlSync: true});
       const pane1Coord = els.inspCoord.textContent;
       assert.ok(pane1Coord.startsWith('chr20:1,0'));
       context.setActivePane(pane2Id, {skipRender: true, skipUrlSync: true});
       assert.strictEqual(els.cursorSourceBadge.textContent, 'Centerline');
       assert.strictEqual(els.inspCoord.textContent, 'chr20:2,051');
       assert.ok(els.inspDepthBox.innerHTML.includes('250x'));
       context.setActivePane(pane1Id, {skipRender: true, skipUrlSync: true});
       assert.strictEqual(els.inspCoord.textContent, pane1Coord);
     });

  it('shows double-click center tooltip on ruler hover, centers on double-click, and snaps brush selection to base edges',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));
       els.overviewCanvas.clientWidth = 960;
       els.overviewCanvas.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 960, height: 108});
       state.contig = 'chr1';
       state.start = 1001;
       state.end = 1020;
       state.data = {
         contig: 'chr1',
         contig_length: 100000,
         start_0based: 900,
         end_0based: 1100,
         ref_seq: 'ACGT'.repeat(50),
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
       };
       context.syncViewFromStartEnd();

       const oRect = els.overviewCanvas.getBoundingClientRect();
       const left = state.leftMargin;
       const plotW = Math.max(100, oRect.width - left - state.rightMargin);
       const proj = context.buildCoordProjector(left, plotW);

       // 1. Hovering either the ruler strip (y: 28..58) or the reference base
       // strip (y > 58) sets hoverRulerPos and draws the compact `chr1:1,005`
       // position callout pill (without verbose double-click prompt text).
       const targetBase0 = 1004; // chr1:1,005
       const midBaseX = proj.xAfter(targetBase0) + proj.pxPerBp * 0.5;
       for (const hoverY of [48, 76]) {
         context.handleCanvasMouseMove(
             {clientX: oRect.left + midBaseX, clientY: oRect.top + hoverY},
             false);
         assert.ok(state.hoverRulerPos);
         assert.strictEqual(state.hoverRulerPos.base0, targetBase0);

         const ovCtx =
             context.document.getElementById('overview-canvas').getContext('2d');
         ovCtx.ops = [];
         context.renderOverviewCanvas();
         const calloutDraw = ovCtx.ops.find(
             (op) => op[0] === 'fillText' && String(op[1]) === 'chr1:1,005');
         assert.ok(
             calloutDraw,
             `Hover at y=${hoverY} must render compact chr1:1,005 pill`);
       }

       // 2. centerViewportOnBase centers the current 20 bp span on targetBase0.
       context.centerViewportOnBase(targetBase0);
       const center0 = Math.floor((state.viewStart0 + state.viewEnd0) / 2);
       assert.strictEqual(center0, targetBase0);
       assert.strictEqual(Math.round(state.viewEnd0 - state.viewStart0), 20);

       // 3. resolveSnappedRulerBrush snaps fractional pixel edges to exact
       // integer base boundaries.
       const projAfter = context.buildCoordProjector(left, plotW);
       const fracX1 = projAfter.xAfter(1001) + projAfter.pxPerBp * 0.35;
       const fracX2 = projAfter.xAfter(1006) + projAfter.pxPerBp * 0.65;
       const snapped = context.resolveSnappedRulerBrush(
           {startX: fracX1, currentX: fracX2}, projAfter, left, plotW);
       assert.strictEqual(snapped.startBase0, 1001);
       assert.strictEqual(snapped.endBase0Excl, 1007);
       assert.strictEqual(snapped.s1, 1002);
       assert.strictEqual(snapped.e1, 1007);
       assert.ok(Math.abs(snapped.x1 - projAfter.xAfter(1001)) < 1e-6);
       assert.ok(Math.abs(snapped.x2 - projAfter.xBefore(1007)) < 1e-6);
     });

  it('keeps GCS tokens in memory only and disables FileSystemFileHandle persistence on shared origins like google.github.io',
     async () => {
       let sharedPickerCalls = 0;
       let sharedIdbOpenCalls = 0;
       const sharedEnv = createBrowserEnv({
         standaloneSingleFile: true,
         location: {
           protocol: 'https:',
           hostname: 'google.github.io',
           host: 'google.github.io',
           pathname: '/spindle/',
           search: '',
           href: 'https://google.github.io/spindle/',
         },
         initialSessionStorage: {
           'spindle.gcs_access_token': 'mock-gcs-token-preexisting-shared',
         },
         showOpenFilePicker: async () => {
           sharedPickerCalls += 1;
           return [];
         },
         indexedDB: {
           open() {
             sharedIdbOpenCalls += 1;
             return {};
           },
         },
       });
       const {
         context: sharedCtx,
         document: sharedDoc,
         localStorage: sharedLocalStorage,
         sessionStorage: sharedSessionStorage,
       } = sharedEnv;
       const {state: sharedState, els: sharedEls} = sharedEnv.exports;
       await new Promise((r) => setTimeout(r, 15));

       assert.strictEqual(sharedCtx.isSharedHostingOrigin(), true);
       assert.strictEqual(
           sharedCtx.isLocalFileHandlePersistenceAllowed(), false);
       assert.strictEqual(sharedCtx.isGcsTokenStorageAllowed(), false);

       // Pre-existing sessionStorage tokens are ignored; GCS Auth remains
       // available in memory only without writing to sessionStorage.
       assert.strictEqual(sharedState.gcsAccessToken, '');
       assert.strictEqual(
           sharedEls.btnGcsAuth.classList.contains('hidden'), false);
       assert.strictEqual(
           sharedEls.btnLocalFiles.classList.contains('hidden'), false);
       sharedCtx.openGcsAuthModal();
       assert.strictEqual(
           sharedEls.gcsAuthModal.classList.contains('hidden'), false);
       await sharedCtx.saveGcsAccessToken('mock-gcs-token-memory-only-shared');
       assert.strictEqual(
           sharedState.gcsAccessToken, 'mock-gcs-token-memory-only-shared');
       assert.strictEqual(
           sharedSessionStorage.getItem('spindle.gcs_access_token'),
           'mock-gcs-token-preexisting-shared');

       // File picker falls back to `<input type="file">` without calling
       // showOpenFilePicker or IndexedDB.
       let inputClicked = 0;
       sharedEls.localFilesInput.click = () => {
         inputClicked += 1;
       };
       await sharedCtx.openLocalFilePicker();
       assert.strictEqual(sharedPickerCalls, 0);
       assert.strictEqual(inputClicked, 1);

       // Direct handle persistence and drag-and-drop never touch
       // getAsFileSystemHandle or IndexedDB.
       const fakeHandle = {
         kind: 'file',
         name: 'sample.bam',
         async getFile() {
           return {name: 'sample.bam', size: 12};
         },
       };
       await sharedCtx.saveFileHandlesToIdb([fakeHandle]);
       await sharedCtx.restorePersistedLocalFileHandlesOnStartup();
       assert.strictEqual(sharedIdbOpenCalls, 0);
       assert.strictEqual(sharedState.localFileHandlesMap.size, 0);

       let getHandleCalls = 0;
       sharedCtx.window.dispatchEvent({
         type: 'drop',
         dataTransfer: {
           types: ['Files'],
           files: [],
           items: [
             {
               kind: 'file',
               getAsFileSystemHandle: async () => {
                 getHandleCalls += 1;
                 return fakeHandle;
               },
             },
           ],
         },
       });
       await new Promise((r) => setTimeout(r, 10));
       assert.strictEqual(getHandleCalls, 0);
       assert.strictEqual(sharedIdbOpenCalls, 0);

       // Local track filenames are not persisted to shared localStorage.
       sharedState.trackList = [
         {
           id: 'trk-local',
           name: 'Local BAM',
           type: 'bam',
           path: 'local://patient.bam',
         },
       ];
       sharedCtx.syncUrlPermalink();
       assert.strictEqual(
           sharedLocalStorage.getItem('spindle.local_session_state.v1'), null);

       // Dedicated standalone origin retains GCS Auth, sessionStorage token,
       // showOpenFilePicker, and IndexedDB handle persistence.
       let dedicatedPickerCalls = 0;
       let dedicatedIdbOpenCalls = 0;
       const dedicatedHandle = {
         kind: 'file',
         name: 'dedicated.bam',
         async getFile() {
           return {name: 'dedicated.bam', size: 16};
         },
       };
       const dedicatedEnv = createBrowserEnv({
         standaloneSingleFile: true,
         location: {
           protocol: 'https:',
           hostname: 'spindle.example.org',
           host: 'spindle.example.org',
           pathname: '/',
           search: '',
           href: 'https://spindle.example.org/',
         },
         showOpenFilePicker: async () => {
           dedicatedPickerCalls += 1;
           return [dedicatedHandle];
         },
         indexedDB: {
           open() {
             dedicatedIdbOpenCalls += 1;
             const req = {};
             setTimeout(() => {
               if (req.onerror) req.onerror();
             }, 0);
             return req;
           },
         },
       });
       const {context: dedCtx, sessionStorage: dedSessionStorage} =
           dedicatedEnv;
       const {state: dedState, els: dedEls} = dedicatedEnv.exports;
       await new Promise((r) => setTimeout(r, 15));

       assert.strictEqual(dedCtx.isSharedHostingOrigin(), false);
       assert.strictEqual(dedCtx.isLocalFileHandlePersistenceAllowed(), true);
       assert.strictEqual(dedCtx.isGcsTokenStorageAllowed(), true);
       assert.strictEqual(dedEls.btnGcsAuth.classList.contains('hidden'), false);
       dedCtx.openGcsAuthModal();
       assert.strictEqual(
           dedEls.gcsAuthModal.classList.contains('hidden'), false);
       await dedCtx.saveGcsAccessToken('mock-gcs-token-dedicated');
       assert.strictEqual(dedState.gcsAccessToken, 'mock-gcs-token-dedicated');
       assert.strictEqual(
           dedSessionStorage.getItem('spindle.gcs_access_token'),
           'mock-gcs-token-dedicated');
       await dedCtx.openLocalFilePicker();
       assert.strictEqual(dedicatedPickerCalls, 1);
       assert.ok(dedicatedIdbOpenCalls >= 1);
       assert.strictEqual(
           sharedDoc.getElementById('btn-gcs-auth').classList.contains('hidden'),
           false);

       // Trailing-dot shared host is also treated as shared; file:// and
       // localhost are not.
       sharedCtx.window.location.hostname = 'google.github.io.';
       assert.strictEqual(sharedCtx.isSharedHostingOrigin(), true);
       sharedCtx.window.location.hostname = 'localhost';
       sharedCtx.window.location.host = 'localhost:8080';
       assert.strictEqual(sharedCtx.isSharedHostingOrigin(), false);
       assert.strictEqual(sharedCtx.isGcsTokenStorageAllowed(), true);
       sharedCtx.window.location.protocol = 'file:';
       sharedCtx.window.location.hostname = '';
       sharedCtx.window.location.host = '';
       assert.strictEqual(sharedCtx.isSharedHostingOrigin(), false);
       assert.strictEqual(sharedCtx.isGcsTokenStorageAllowed(), true);
     });

  it('supports mobile responsive styles, auto-collapses drawers, and handles touch pan and pinch zoom',
     async () => {
       assert.ok(
           stylesCssSource.includes('@media (max-width: 768px)'),
           'styles.css should define a mobile media query at <= 768px');
       assert.ok(
           stylesCssSource.includes('height: 100dvh;'),
           'styles.css should use 100dvh for mobile browser chrome');
       assert.ok(
           stylesCssSource.includes('touch-action: pan-y;'),
           'styles.css should preserve native vertical scrolling on canvases');
       assert.ok(
           stylesCssSource.includes('max-width: calc(100vw - 16px);'),
           'styles.css should constrain modals and popovers to phone width');
       const mobileBlockIdx =
           stylesCssSource.indexOf('@media (max-width: 768px)');
       const mobileCss = stylesCssSource.slice(mobileBlockIdx);
       assert.ok(
           /\.inspector-panel-inner\s*\{\s*width:\s*100%;/.test(mobileCss),
           'Mobile drawer should size .inspector-panel-inner to 100%');
       assert.ok(
           /\.workspace-grid\.sidebar-collapsed\s+\.inspector-panel\s*\{[^}]*width:\s*min\(340px,\s*88vw\);[^}]*opacity:\s*1;/
               .test(mobileCss),
           'Mobile collapsed drawer should override desktop width:0/opacity:0 so it slides out cleanly');

       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       // Desktop viewport keeps sidebar state untouched.
       context.window.innerWidth = 1280;
       context.setSidebarCollapsed(false, {skipSync: true});
       context.setTrackLibraryOpen(true, {skipSync: true});
       context.collapseDrawersForMobileViewport();
       assert.strictEqual(state.sidebarCollapsed, false);
       assert.strictEqual(state.trackLibraryOpen, true);

       // Mobile viewport collapses both drawers automatically.
       context.window.innerWidth = 390;
       context.collapseDrawersForMobileViewport();
       assert.strictEqual(state.sidebarCollapsed, true);
       assert.strictEqual(state.trackLibraryOpen, false);

       // Configure canvas geometry and region data for touch gesture tests.
       els.pileupCanvas.clientWidth = 390;
       els.pileupCanvas.getBoundingClientRect = () =>
           ({left: 0, top: 0, width: 390, height: 420});
       state.contig = 'chr1';
       state.start = 1001;
       state.end = 1100;
       state.data = {
         contig: 'chr1',
         contig_length: 100000,
         start_0based: 500,
         end_0based: 2000,
         ref_seq: 'ACGT'.repeat(375),
         bam_tracks: [],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
       };
       context.syncViewFromStartEnd();

       const initialStart0 = state.viewStart0;
       let prevented = 0;
       const makeTouchEvent = (type, touches) => ({
         type,
         touches,
         preventDefault() {
           prevented += 1;
         },
       });

       // 1-finger vertical drag yields to native vertical scrolling.
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchstart', [{clientX: 200, clientY: 100}]));
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchmove', [{clientX: 202, clientY: 160}]));
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchend', []));
       assert.strictEqual(state.viewStart0, initialStart0);
       assert.strictEqual(prevented, 0);

       // 1-finger horizontal drag pans the genomic viewport.
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchstart', [{clientX: 240, clientY: 120}]));
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchmove', [{clientX: 210, clientY: 122}]));
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchmove', [{clientX: 160, clientY: 122}]));
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchend', []));
       assert.ok(
           state.viewStart0 > initialStart0,
           'Dragging finger left should pan viewport right to higher coords');
       assert.ok(prevented > 0);

       // 2-finger pinch-out (fingers moving apart) zooms in (smaller bp span).
       const spanBeforePinch = state.viewEnd0 - state.viewStart0;
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchstart', [
         {clientX: 150, clientY: 200},
         {clientX: 250, clientY: 200},
       ]));
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchmove', [
         {clientX: 100, clientY: 200},
         {clientX: 300, clientY: 200},
       ]));
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchend', []));
       const spanAfterPinchOut = state.viewEnd0 - state.viewStart0;
       assert.ok(
           spanAfterPinchOut < spanBeforePinch,
           'Pinching fingers apart should zoom in and shrink bp span');

       // 1-finger pan followed by placing a 2nd finger down and lifting both
       // without pinching must still settle and clear wheelScrollingActive.
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchstart', [{clientX: 240, clientY: 120}]));
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchmove', [{clientX: 210, clientY: 122}]));
       els.pileupCanvas.dispatchEvent(
           makeTouchEvent('touchmove', [{clientX: 180, clientY: 122}]));
       assert.strictEqual(state.wheelScrollingActive, true);
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchstart', [
         {clientX: 180, clientY: 122},
         {clientX: 260, clientY: 122},
       ]));
       els.pileupCanvas.dispatchEvent(makeTouchEvent('touchend', []));
       assert.strictEqual(
           state.wheelScrollingActive, false,
           'Lifting both fingers after pan->2nd-finger touchstart must settle');
     });

  it('assigns custom per-track colors via UI, renders accents/marks, and persists in YAML and stateless URLs',
     async () => {
       const env = createBrowserEnv();
       const {context, exports} = env;
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       // Hex normalization and sanitization.
       assert.strictEqual(context.normalizeTrackColor('#0fA'), '#00ffaa');
       assert.strictEqual(context.normalizeTrackColor('#2563EB'), '#2563eb');
       assert.strictEqual(context.normalizeTrackColor('red'), '');
       assert.strictEqual(
           context.normalizeTrackColor('#2563eb; background:red'), '');
       assert.strictEqual(context.normalizeTrackColor(''), '');

       // Create tracks and set a custom color on a BigWig, Coverage, BED, and
       // BAM track.
       const bwItem = {
         id: 'trk-bw-color',
         name: 'ATAC Signal',
         type: 'bigwig',
         path: 'https://example.org/atac.bw',
         hidden: false,
         trackColor: '',
       };
       const bamItem = {
         id: 'trk-bam-color',
         name: 'Tumor BAM',
         type: 'bam',
         path: 'https://example.org/tumor.bam',
         hidden: false,
         colorMode: 'none',
         trackColor: '',
       };
       const bedItem = {
         id: 'trk-bed-color',
         name: 'Peaks',
         type: 'bed',
         path: 'https://example.org/peaks.bed',
         hidden: false,
         trackColor: '',
       };
       state.trackList = [bwItem, bamItem, bedItem];
       state.activeSidebarTab = 'tracks';
       state.selectedSettingsTrackId = bwItem.id;

       // Config sidebar always renders the Selected Track card box (even on
       // Default), collapses config sections by default, renders Default as
       // first swatch (no Reset button, no hex text, and no free-form color
       // input), and applies light swatches.
       context.renderTrackSettingsPane();
       assert.ok(
           els.sidebarPaneTracks.querySelector('.track-settings-active-card'),
           'Selected Track card box should always be rendered on Default');
       assert.ok(
           els.sidebarPaneTracks.innerHTML.includes('Selected Track'),
           'Config sidebar heading should say Selected Track');
       const collapseAllRow = els.sidebarPaneTracks.querySelector(
           '.track-settings-collapse-all-row');
       assert.ok(
           collapseAllRow &&
               collapseAllRow.querySelector(
                   '[data-ts-action="toggle-all-config-sections"]'),
           'Expand / Collapse All button should be placed below track color selection');
       const collapsibleSecs = els.sidebarPaneTracks.querySelectorAll(
           '.inspector-section.is-collapsible');
       assert.ok(collapsibleSecs.length > 0);
       assert.ok(
           Array.from(collapsibleSecs)
               .every((el) => el.classList.contains('is-collapsed')),
           'Config sections should start collapsed by default');
       assert.strictEqual(
           els.sidebarPaneTracks.querySelector('[data-track-color-reset]'),
           null, 'Reset button should not be rendered');
       assert.strictEqual(
           els.sidebarPaneTracks.querySelector('input[type="color"]'), null,
           'Free-form color input should not be rendered');
       const allSwatches = els.sidebarPaneTracks.querySelectorAll(
           '[data-track-color-swatch]');
       assert.strictEqual(allSwatches.length, 8);
       assert.strictEqual(
           allSwatches[0].dataset.trackColorSwatch, '',
           'First swatch should be Default');
       const swatchBtn = els.sidebarPaneTracks.querySelector(
           '[data-track-color-swatch="#ede9fe"]');
       assert.ok(
           swatchBtn, 'Config sidebar should render light track color swatches');
       swatchBtn.click();
       assert.strictEqual(bwItem.trackColor, '#ede9fe');
       const activeCard = els.sidebarPaneTracks.querySelector(
           '.track-settings-active-card.has-track-color');
       assert.ok(
           activeCard,
           'Active Track card in Config sidebar should be tinted with track color');

       // Right-click context menu renders Default + light swatches (no color
       // input) and applies on click.
       context.openTrackContextMenu(bamItem, 120, 120);
       assert.strictEqual(
           els.trackContextMenu.querySelector('input[type="color"]'), null,
           'Context menu should not render a free-form color input');
       const ctxSwatch = els.trackContextMenu.querySelector(
           '[data-track-color-swatch="#ccfbf1"]');
       assert.ok(ctxSwatch, 'Context menu should render track color swatches');
       ctxSwatch.click();
       assert.strictEqual(bamItem.trackColor, '#ccfbf1');

       // Tracks drawer row reflects the light background fill without shifting
       // left borders.
       state.theme = 'light';
       context.renderUnifiedTrackRows();
       const bwRow = els.unifiedTracksRows.querySelector(
           '[data-track-id="trk-bw-color"]');
       assert.ok(bwRow);
       assert.strictEqual(bwRow.style.background, '#ede9fe');

       // BAM uniform read color derives vivid mark color from light swatch when
       // colorMode is 'none', but preserves semantic haplotype colors otherwise.
       const pal = context.getPalette();
       assert.strictEqual(
           context.getReadColor(
               {haplotype: 1}, pal, 'none', 'HP', bamItem.trackColor),
           '#0d9488');
       assert.strictEqual(
           context.getReadColor(
               {haplotype: 1}, pal, 'haplotype', 'HP', bamItem.trackColor),
           pal.hp1);

       // BEDPE uniform mode derives vivid mark color from light swatch or keeps
       // explicit saturated hex.
       assert.strictEqual(
           context.resolveBedpeArcColor(
               {chrom1: 'chr1', chrom2: 'chr1'}, 'uniform', 0, 1, true,
               '#ffe4e6'),
           '#e11d48');
       assert.strictEqual(
           context.resolveBedpeArcColor(
               {chrom1: 'chr1', chrom2: 'chr1'}, 'uniform', 0, 1, true,
               '#db2777'),
           '#db2777');

       // PNG and SVG snapshots preserve custom BAM header bar and gutter colors.
       state.contig = 'chr1';
       state.start = 1001;
       state.end = 1100;
       state.data = {
         contig: 'chr1',
         contig_length: 100000,
         start: 1001,
         end: 1100,
         start_0based: 1000,
         end_0based: 1100,
         ref_seq: 'A'.repeat(100),
         bam_tracks: [
           {
             track_index: 0,
             uri: bamItem.path,
             resolved_path: bamItem.path,
             file_name: 'tumor.bam',
             sample_name: 'Tumor BAM',
             data: {
               reads: [],
               coverage: [],
               approx_coverage: [],
               splice_junctions: [],
               hap_groups: [],
               max_row: 0,
               total_reads_in_region: 0,
               sampled: false,
               reads_skipped_zoom: false,
             },
           },
         ],
         vcf_tracks: [],
         bed_tracks: [],
         bigwig_tracks: [],
         bedpe_tracks: [],
         seg_tracks: [],
         pangenome_tracks: [],
       };
       context.syncViewFromStartEnd();
       const bamPanelStyle =
           context.getTrackPanelStyle(bamItem.trackColor, state.theme);
       const snapCanvas = context.buildCompositeSnapshotCanvas('Colored BAM');
       const snapOps = snapCanvas.getContext('2d').ops;
       const snapFillRectColors =
           snapOps.filter((op) => op[0] === 'fillRect').map((op) => op[5]);
       const snapFillTextColors =
           snapOps.filter((op) => op[0] === 'fillText').map((op) => op[4]);
       assert.ok(
           snapFillRectColors.includes(bamPanelStyle.barBg),
           'PNG snapshot BAM header should use custom barBg');
       assert.ok(
           snapFillRectColors.includes(bamPanelStyle.gutterBg),
           'PNG snapshot BAM header gutter should use custom gutterBg');
       assert.ok(
           snapFillTextColors.includes(bamPanelStyle.text),
           'PNG snapshot BAM header gutter label should use custom text color');
       const snapSvg = context.buildCompositeSnapshotSvg('Colored BAM');
       assert.ok(
           snapSvg.includes(bamPanelStyle.barBg),
           'SVG snapshot BAM header should use custom barBg');
       assert.ok(
           snapSvg.includes(bamPanelStyle.gutterBg),
           'SVG snapshot BAM header gutter should use custom gutterBg');
       assert.ok(
           snapSvg.includes(bamPanelStyle.text),
           'SVG snapshot BAM header gutter label should use custom text color');

       // YAML export includes track_color only for tracks with a custom color.
       const yamlOut = context.exportCurrentTracksYaml();
       assert.ok(yamlOut.includes('track_color: "#ede9fe"'));
       assert.ok(yamlOut.includes('track_color: "#ccfbf1"'));

       // Stateless URL payload preserves trackColor via `tc`.
       const payload = context.buildStatelessShareState();
       const bwSpec = payload.tr.find((t) => t.p === bwItem.path);
       const bedSpec = payload.tr.find((t) => t.p === bedItem.path);
       assert.strictEqual(bwSpec.tc, '#ede9fe');
       assert.strictEqual(bedSpec.tc, undefined);

       // Clicking the first (Default) swatch clears trackColor cleanly while
       // keeping the Active Track card box rendered.
       const defaultSwatch = els.sidebarPaneTracks.querySelector(
           '[data-track-color-swatch=""]');
       assert.ok(defaultSwatch);
       defaultSwatch.click();
       assert.strictEqual(bwItem.trackColor, '');
       assert.ok(
           els.sidebarPaneTracks.querySelector('.track-settings-active-card'));
     });

  it('retries HTTP-200 masked transient BAM failures, skips 6x overscan, checks reads_skipped_zoom, and flags incomplete batch captures',
     async () => {
       const {context, exports} = createBrowserEnv();
       const {state, els} = exports;
       await new Promise((r) => setTimeout(r, 20));

       const bamUri = 'https://example.org/batch_retry.bam';
       const fastaUri = 'https://example.org/hg38.fa';
       state.fastaUri = fastaUri;
       state.trackList = [
         {
           id: 'bam-1',
           type: 'bam',
           path: bamUri,
           name: 'Sample BAM',
           hidden: false,
           maxReads: 2000,
           readVisibilityBp: 100000,
         },
       ];
       context.syncDerivedTrackEntriesFromList();

       // 1. Stale zoomed-out data (`reads_skipped_zoom: true`) must NOT pass
       // readiness at a zoomed-in 200 bp viewport even when buffer bounds cover
       // `[state.start, state.end]`.
       state.contig = 'chr20';
       state.start = 100000;
       state.end = 100199;
       state.loading = false;
       state.abortController = null;
       state.data = {
         contig: 'chr20',
         contig_length: 64444167,
         start: 1,
         end: 500000,
         start_0based: 0,
         end_0based: 500000,
         _attemptedFastaUri: fastaUri,
         _loadedFastaUri: fastaUri,
         _fastWavePending: false,
         bam_tracks: [
           {
             track_index: 0,
             uri: bamUri,
             resolved_path: bamUri,
             _loading: false,
             _revalidating: false,
             _fetchFailed: false,
             _bufStart0: 0,
             _bufEnd0: 500000,
             data: {
               reads: [],
               reads_skipped_zoom: true,
             },
           },
         ],
       };
       assert.strictEqual(
           context.window.areAllConfiguredTracksReadyForViewport('chr20'),
           false,
           'Stale zoomed-out BAM with reads_skipped_zoom=true must fail readiness at 200 bp');

       // Mismatched BAM URI must also fail readiness.
       state.data.bam_tracks[0].data.reads_skipped_zoom = false;
       state.data.bam_tracks[0].uri = 'https://example.org/other.bam';
       state.data.bam_tracks[0].resolved_path = 'https://example.org/other.bam';
       assert.strictEqual(
           context.window.areAllConfiguredTracksReadyForViewport('chr20'),
           false, 'Mismatched BAM URI must fail readiness');

       // 2. HTTP 200 response with empty `bam_tracks` and transient warning is
       // automatically retried by `executeSingleSubQuery`, and static batch
       // capture uses tight flanking padding rather than 6x panning overscan.
       const batchTextarea =
           context.document.getElementById('batch-loci-textarea');
       const batchWidthInput =
           context.document.getElementById('batch-default-width-input');
       batchTextarea.value =
           'chr20:100000-100199 LocusOK\nchr20:200000-200199 LocusBroken';
       batchWidthInput.value = '200';
       state.data.contigs = [{name: 'chr20', length: 64444167}];
       context.updateBatchValidationUI();

       assert.strictEqual(
           context.isPermanentTrackWarning('BAM warning: HTTP 410 Gone'), true);
       assert.strictEqual(
           context.isPermanentTrackWarning(
               'BAM warning: HTTP 416 Range Not Satisfiable'),
           true);
       assert.strictEqual(
           context.isPermanentTrackWarning(
               'BAM warning: Cached missing companion index for https://example.org/a.bam.bai'),
           true);
       assert.strictEqual(
           context.isPermanentTrackWarning(
               'BAM warning: HTTP Range GET failed: Operation timed out'),
           false);

       let locusOkBamCalls = 0;
       let locusBrokenBamCalls = 0;
       const observedBamSpans = [];
       const origFetch = context.fetch;
       context.fetch = async (url, init) => {
         const u = String(url);
         if (!u.startsWith('/api/region?')) return origFetch(url, init);
         const params = new URLSearchParams(u.slice('/api/region?'.length));
         const contig = params.get('contig') || 'chr20';
         const qStart = Number(params.get('start')) || 1;
         const qEnd = Number(params.get('end')) || (qStart + 199);
         const hasBam = Boolean(params.get('bam'));
         const isLocusOk = qStart <= 100199 && qEnd >= 100000;
         const isLocusBroken = qStart <= 200199 && qEnd >= 200000;
         if (hasBam && (isLocusOk || isLocusBroken)) {
           observedBamSpans.push(qEnd - qStart + 1);
         }

         if (hasBam && isLocusOk) {
           locusOkBamCalls++;
           if (locusOkBamCalls <= 2) {
             // Simulate backend masking a transient GCS timeout as HTTP 200
             // with empty bam_tracks + warning.
             return {
               ok: true,
               status: 200,
               async json() {
                 return {
                   contig,
                   contig_length: 64444167,
                   start: qStart,
                   end: qEnd,
                   start_0based: qStart - 1,
                   end_0based: qEnd,
                   ref_seq: 'A'.repeat(qEnd - qStart + 1),
                   contigs: [{name: 'chr20', length: 64444167}],
                   bam_tracks: [],
                   warnings: [
                     'BAM warning: HTTP Range GET failed: Operation timed out',
                   ],
                 };
               },
             };
           }
         }

         if (hasBam && isLocusBroken) {
           locusBrokenBamCalls++;
           // Simulate a permanent failure so retries cannot recover it.
           return {
             ok: true,
             status: 200,
             async json() {
               return {
                 contig,
                 contig_length: 64444167,
                 start: qStart,
                 end: qEnd,
                 start_0based: qStart - 1,
                 end_0based: qEnd,
                 ref_seq: 'A'.repeat(qEnd - qStart + 1),
                 contigs: [{name: 'chr20', length: 64444167}],
                 bam_tracks: [],
                 warnings: ['BAM warning: HTTP 404 accessing batch_retry.bam'],
               };
             },
           };
         }

         return {
           ok: true,
           status: 200,
           async json() {
             return {
               contig,
               contig_length: 64444167,
               start: qStart,
               end: qEnd,
               start_0based: qStart - 1,
               end_0based: qEnd,
               ref_seq: 'A'.repeat(qEnd - qStart + 1),
               contigs: [{name: 'chr20', length: 64444167}],
               bam_tracks: hasBam ? [
                 {
                   track_index: 0,
                   uri: bamUri,
                   resolved_path: bamUri,
                   file_name: 'batch_retry.bam',
                   sample_name: 'Sample BAM',
                   data: {
                     reads: [
                       {
                         read_name: 'recovered_read',
                         flag: 99,
                         pos: 100050,
                         end_pos: 100150,
                         mapq: 60,
                         is_reverse: false,
                         is_paired: true,
                         is_proper_pair: true,
                         is_duplicate: false,
                         is_supplementary: false,
                         spans: [{start: 100050, end: 100150}],
                         mismatches: [],
                         insertions: [],
                         deletions: [],
                         ref_skips: [],
                         row: 0,
                       },
                     ],
                     coverage: [{pos: 100100, depth: 30, a: 30}],
                     approx_coverage: [],
                     splice_junctions: [],
                     total_reads_in_region: 1,
                     sampled: false,
                     reads_skipped_zoom: false,
                     max_row: 1,
                   },
                 },
               ] : [],
               warnings: [],
             };
           },
         };
       };

       const bannerTextsBySnap = [];
       context.document.onCanvasToBlob = (outCanvas) => {
         const texts = outCanvas.getContext('2d')
                           .ops.filter((op) => op[0] === 'fillText')
                           .map((op) => op[1]);
         bannerTextsBySnap.push(texts);
       };

       await context.window.runBatchSnapshotCapture();
       context.document.onCanvasToBlob = null;
       context.fetch = origFetch;

       assert.strictEqual(
           locusOkBamCalls, 3,
           'Transient HTTP-200 missing BAM should be retried twice and succeed on attempt 3');
       assert.strictEqual(
           locusBrokenBamCalls, 1,
           'Permanent HTTP 404 BAM failure must stop retrying early instead of re-fetching 3 more times');
       assert.ok(
           observedBamSpans.every((sp) => sp <= 400),
           `Expected batch static BAM span <= 400 bp (no 6x overscan), got ${
               observedBamSpans.join(', ')}`);
       assert.strictEqual(bannerTextsBySnap.length, 2);
       assert.strictEqual(
           bannerTextsBySnap[0].some((t) => t.includes('1 reads in view')),
           true, 'Recovered locus must render loaded BAM read');
       assert.strictEqual(
           bannerTextsBySnap[0].some((t) => t.includes('Incomplete track load')),
           false, 'Recovered locus must not have incomplete warning');
       assert.strictEqual(
           bannerTextsBySnap[1].some((t) => t.includes('Incomplete track load')),
           true, 'Unrecovered locus must be flagged in snapshot header');
       assert.ok(
           els.batchProgressStatus.textContent.includes('1 incomplete'),
           `Expected batch status to mention 1 incomplete, got: ${
               els.batchProgressStatus.textContent}`);

       // 3. Contact sheet HTML highlights incomplete captures cleanly.
       const sheetHtml = context.buildBatchContactSheetHtml([
         {
           contig: 'chr20',
           start: 100000,
           end: 100199,
           spanBp: 200,
           kind: 'region',
           label: 'LocusOK',
           fileName: '001.png',
           incomplete: false,
         },
         {
           contig: 'chr20',
           start: 200000,
           end: 200199,
           spanBp: 200,
           kind: 'region',
           label: 'LocusBroken',
           fileName: '002.png',
           incomplete: true,
           incompleteWarning: 'BAM warning: HTTP 404',
         },
       ]);
       assert.ok(sheetHtml.includes('1 incomplete'));
       assert.ok(sheetHtml.includes('is-incomplete'));
       assert.ok(sheetHtml.includes('Incomplete'));
     });
});

for (const suite of registeredSuites) {
  console.log(`Suite: ${suite.suiteName}`);
  suite.fn();
}

let failed = 0;
for (const t of registeredTests) {
  try {
    await t.fn();
    console.log(`  PASS: ${t.testName}`);
  } catch (err) {
    failed += 1;
    console.error(`  FAIL: ${t.testName}`);
    console.error(err);
  }
}

if (failed > 0) {
  process.exit(1);
}
console.log(`All ${registeredTests.length} frontend tests passed.`);
