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

"""Bundles Spindle Genome Browser into a single self-contained HTML file.

Combines `static/index.html`, `static/styles.css`, `static/favicon.svg`,
`static/app.js`, `static/wasm_worker.js`, and the compiled Rust WebAssembly
artifacts (`spindle_wasm_bin.js` and `spindle_wasm_bin.wasm`) into a single
portable `spindle_standalone.html` file that runs directly from `file://` or
any static host with zero external asset requests.
"""

import argparse
import base64
import gzip
import html as html_lib
import pathlib
import re
import sys

# Local filesystem path prefixes that must never be baked into a portable
# standalone HTML bundle (for example via compiler panic file paths).
_LOCAL_PATH_PATTERNS = (
    re.compile(r'/Users/[A-Za-z0-9._-]+/'),
    re.compile(r'/home/[A-Za-z0-9._-]+/'),
    re.compile(r'/usr/local/'),
    re.compile(r'C:\\Users\\[A-Za-z0-9._-]+\\', re.IGNORECASE),
)


def _assert_no_leaks(
    html_shell: str,
    payloads: dict[str, bytes],
    forbidden_terms: list[str],
) -> None:
  """Raises ValueError if local paths or forbidden terms appear in the output."""
  sections: list[tuple[str, str]] = [('HTML shell', html_shell)]
  for name, raw in payloads.items():
    sections.append((name, raw.decode('latin-1')))

  clean_terms = [
      term.strip()
      for term in forbidden_terms
      if term.strip() and not term.strip().startswith('#')
  ]
  findings: list[str] = []
  for section_name, text in sections:
    for pat in _LOCAL_PATH_PATTERNS:
      m = pat.search(text)
      if m:
        findings.append(f'{section_name}: local path {m.group(0)!r}')
    lower = text.lower()
    for term in clean_terms:
      if term.lower() in lower:
        findings.append(f'{section_name}: forbidden term {term!r}')
  if findings:
    raise ValueError(
        'Standalone HTML leak check failed:\n  ' + '\n  '.join(findings)
    )


def _gzip_base64(raw_bytes: bytes) -> str:
  """Compresses `raw_bytes` with deterministic gzip and returns base64 text."""
  compressed = gzip.compress(raw_bytes, compresslevel=9, mtime=0)
  return base64.b64encode(compressed).decode('ascii')


def _escape_inline_style(css_text: str) -> str:
  """Escapes closing `</style` sequences inside an inline `<style>` block."""
  return re.sub(r'</(style)', r'<\\/\1', css_text, flags=re.IGNORECASE)


def _escape_inline_script(js_text: str) -> str:
  """Escapes closing `</script` sequences inside an inline `<script>` block."""
  return re.sub(r'</(script)', r'<\\/\1', js_text, flags=re.IGNORECASE)


def _candidate_base_dirs() -> list[pathlib.Path]:
  """Returns base directories to search (cwd, runfiles dir, and source dir)."""
  dirs = [
      pathlib.Path('.'),
      pathlib.Path(__file__).parent,
      pathlib.Path(__file__).resolve().parent,
  ]
  unique: list[pathlib.Path] = []
  for d in dirs:
    if d not in unique:
      unique.append(d)
  return unique


def _resolve_asset_path(rel_or_abs: str) -> pathlib.Path:
  """Resolves an input asset path relative to cwd, runfiles, or source dir."""
  direct = pathlib.Path(rel_or_abs)
  if direct.is_file():
    return direct
  for base_dir in _candidate_base_dirs():
    candidate = base_dir / rel_or_abs
    if candidate.is_file():
      return candidate
  return direct


def _resolve_wasm_paths(
    wasm_dir: str,
    wasm_glue_js: str,
    wasm_binary: str,
    wasm_files: list[str],
) -> tuple[pathlib.Path, pathlib.Path]:
  """Resolves the paths to the JS glue file and `.wasm` binary."""
  if wasm_glue_js and wasm_binary:
    return (
        _resolve_asset_path(wasm_glue_js),
        _resolve_asset_path(wasm_binary),
    )

  resolved_glue = _resolve_asset_path(wasm_glue_js) if wasm_glue_js else None
  resolved_wasm = _resolve_asset_path(wasm_binary) if wasm_binary else None

  for f in wasm_files:
    p = pathlib.Path(f)
    if resolved_glue is None and p.name in (
        'spindle_wasm_bin.js',
        'spindle_wasm.js',
    ):
      resolved_glue = p
    elif resolved_wasm is None and p.name in (
        'spindle_wasm_bin.wasm',
        'spindle_wasm_bin_bg.wasm',
        'spindle_wasm_bg.wasm',
    ):
      resolved_wasm = p

  if resolved_glue is not None and resolved_wasm is not None:
    return resolved_glue, resolved_wasm

  search_dirs: list[pathlib.Path] = []
  if wasm_dir:
    for base_dir in _candidate_base_dirs():
      search_dirs.append(base_dir / wasm_dir)
  else:
    for base_dir in _candidate_base_dirs():
      search_dirs.append(base_dir / 'spindle_wasm')
      search_dirs.append(base_dir / 'static')

  glue_names = ('spindle_wasm_bin.js', 'spindle_wasm.js')
  wasm_names = (
      'spindle_wasm_bin.wasm',
      'spindle_wasm_bin_bg.wasm',
      'spindle_wasm_bg.wasm',
  )

  if resolved_glue is None:
    for d in search_dirs:
      for name in glue_names:
        candidate = d / name
        if candidate.is_file():
          resolved_glue = candidate
          break
      if resolved_glue is not None:
        break

  if resolved_wasm is None:
    for d in search_dirs:
      for name in wasm_names:
        candidate = d / name
        if candidate.is_file():
          resolved_wasm = candidate
          break
      if resolved_wasm is not None:
        break

  if resolved_glue is None or not resolved_glue.is_file():
    raise FileNotFoundError(
        'Could not find WebAssembly JS glue '
        f'(searched {[str(d) for d in search_dirs]})'
    )
  if resolved_wasm is None or not resolved_wasm.is_file():
    raise FileNotFoundError(
        'Could not find WebAssembly .wasm binary '
        f'(searched {[str(d) for d in search_dirs]})'
    )
  return resolved_glue, resolved_wasm


def build_standalone_html(
    index_html_path: pathlib.Path,
    styles_css_path: pathlib.Path,
    app_js_path: pathlib.Path,
    worker_js_path: pathlib.Path,
    favicon_svg_path: pathlib.Path,
    wasm_glue_path: pathlib.Path,
    wasm_binary_path: pathlib.Path,
    default_preset: str = '',
    third_party_notices_path: pathlib.Path | None = None,
    forbidden_terms: list[str] | None = None,
) -> str:
  """Assembles the single-file standalone HTML document string."""
  html = index_html_path.read_text(encoding='utf-8')
  styles_css = styles_css_path.read_text(encoding='utf-8')
  app_js = app_js_path.read_text(encoding='utf-8')
  worker_js_bytes = worker_js_path.read_bytes()
  favicon_bytes = favicon_svg_path.read_bytes()
  wasm_glue_bytes = wasm_glue_path.read_bytes()
  wasm_binary_bytes = wasm_binary_path.read_bytes()

  favicon_b64 = base64.b64encode(favicon_bytes).decode('ascii')
  favicon_data_uri = f'data:image/svg+xml;base64,{favicon_b64}'
  wasm_gz_b64 = _gzip_base64(wasm_binary_bytes)
  glue_gz_b64 = _gzip_base64(wasm_glue_bytes)
  worker_gz_b64 = _gzip_base64(worker_js_bytes)

  html = html.replace('href="/favicon.svg"', f'href="{favicon_data_uri}"')
  html = html.replace('src="/favicon.svg"', f'src="{favicon_data_uri}"')

  style_link_tag = '<link rel="stylesheet" href="/styles.css" />'
  if style_link_tag not in html:
    raise ValueError(f'Expected {style_link_tag!r} in {index_html_path}')
  safe_styles_css = _escape_inline_style(styles_css)
  html = html.replace(
      style_link_tag, f'<style>\n{safe_styles_css}\n</style>', 1
  )

  preset_trimmed = default_preset.strip()
  if preset_trimmed:
    escaped_preset = html_lib.escape(preset_trimmed, quote=True)
    meta_tag = (
        '<meta id="spindle-default-preset-meta"'
        f' name="spindle-default-preset" content="{escaped_preset}" />'
    )
    if '</head>' not in html:
      raise ValueError(f'Expected </head> in {index_html_path}')
    html = html.replace('</head>', f'  {meta_tag}\n</head>', 1)

  script_tag = '<script src="/app.js"></script>'
  if script_tag not in html:
    raise ValueError(f'Expected {script_tag!r} in {index_html_path}')

  safe_app_js = _escape_inline_script(app_js)
  notices_script = ''
  notices_bytes: bytes | None = None
  if third_party_notices_path is not None:
    notices_bytes = third_party_notices_path.read_bytes()
    notices_gz_b64 = _gzip_base64(notices_bytes)
    notices_script = (
        '  <script id="spindle-embedded-notices-gz-b64" type="text/plain">'
        f'{notices_gz_b64}</script>\n'
    )
  embedded_bundle = (
      '<script id="spindle-embedded-wasm-gz-b64" type="text/plain">'
      f'{wasm_gz_b64}</script>\n'
      '  <script id="spindle-embedded-wasm-glue-b64" type="text/plain">'
      f'{glue_gz_b64}</script>\n'
      '  <script id="spindle-embedded-worker-b64" type="text/plain">'
      f'{worker_gz_b64}</script>\n'
      f'{notices_script}'
      '  <script>window.SPINDLE_STANDALONE_SINGLE_FILE = true;</script>\n'
      f'  <script>\n{safe_app_js}\n  </script>'
  )
  # Use lambda replacement in case app_js contains backslash sequences.
  idx = html.index(script_tag)
  html_shell = html[:idx] + safe_app_js + html[idx + len(script_tag) :]
  payloads: dict[str, bytes] = {
      'wasm binary': wasm_binary_bytes,
      'wasm glue JS': wasm_glue_bytes,
      'worker JS': worker_js_bytes,
  }
  if notices_bytes is not None:
    payloads['third-party notices'] = notices_bytes
  _assert_no_leaks(html_shell, payloads, forbidden_terms or [])
  html = html[:idx] + embedded_bundle + html[idx + len(script_tag) :]
  return html


def parse_args(argv: list[str]) -> argparse.Namespace:
  """Parses command-line arguments."""
  parser = argparse.ArgumentParser(
      description=(
          'Bundles Spindle Genome Browser and its Rust WebAssembly runtime '
          'into a single standalone HTML file.'
      )
  )
  parser.add_argument(
      '--index_html',
      default='static/index.html',
      help='Path to static/index.html template.',
  )
  parser.add_argument(
      '--styles_css',
      default='static/styles.css',
      help='Path to static/styles.css.',
  )
  parser.add_argument(
      '--app_js',
      default='static/app.js',
      help='Path to static/app.js.',
  )
  parser.add_argument(
      '--worker_js',
      default='static/wasm_worker.js',
      help='Path to static/wasm_worker.js.',
  )
  parser.add_argument(
      '--favicon_svg',
      default='static/favicon.svg',
      help='Path to static/favicon.svg.',
  )
  parser.add_argument(
      '--third_party_notices',
      default='third_party/THIRD_PARTY_NOTICES.txt',
      help=(
          'Path to THIRD_PARTY_NOTICES.txt, the license texts of'
          ' the '
          'libraries Spindle is built on. Pass an empty string to leave them '
          'out.'
      ),
  )
  parser.add_argument(
      '--wasm_dir',
      default='',
      help=(
          'Directory containing spindle_wasm_bin.js and spindle_wasm_bin.wasm.'
      ),
  )
  parser.add_argument(
      '--wasm_glue_js',
      default='',
      help='Explicit path to spindle_wasm_bin.js (overrides --wasm_dir).',
  )
  parser.add_argument(
      '--wasm_binary',
      default='',
      help='Explicit path to spindle_wasm_bin.wasm (overrides --wasm_dir).',
  )
  parser.add_argument(
      '--wasm_files',
      nargs='*',
      default=[],
      help=(
          'List of candidate WebAssembly output files (e.g. from a build'
          ' system).'
      ),
  )
  parser.add_argument(
      '--output_html',
      default='spindle_standalone.html',
      help='Output path for the bundled standalone HTML file.',
  )
  parser.add_argument(
      '--default_preset',
      default='',
      help=(
          'Optional preset ID or name to activate on startup when no ?preset= '
          'query parameter is present.'
      ),
  )
  parser.add_argument(
      '--forbidden_terms_file',
      default='',
      help=(
          'Optional file of newline-separated terms (ignoring blank lines and '
          '# comments) that must not appear in the bundled HTML or its '
          'embedded payloads.'
      ),
  )
  parser.add_argument(
      '--output_wasm_dir',
      default='',
      help=(
          'Optional directory to also copy spindle_wasm_bin.js and '
          'spindle_wasm_bin.wasm into (e.g. for container staging).'
      ),
  )
  return parser.parse_args(argv)


def main(argv: list[str]) -> int:
  """Entry point for standalone HTML bundler."""
  args = parse_args(argv)
  glue_path, wasm_path = _resolve_wasm_paths(
      args.wasm_dir,
      args.wasm_glue_js,
      args.wasm_binary,
      args.wasm_files,
  )
  notices_path = (
      _resolve_asset_path(args.third_party_notices)
      if args.third_party_notices
      else None
  )
  forbidden_terms = None
  if args.forbidden_terms_file:
    forbidden_terms = (
        _resolve_asset_path(args.forbidden_terms_file)
        .read_text(encoding='utf-8')
        .splitlines()
    )
  standalone_html = build_standalone_html(
      index_html_path=_resolve_asset_path(args.index_html),
      styles_css_path=_resolve_asset_path(args.styles_css),
      app_js_path=_resolve_asset_path(args.app_js),
      worker_js_path=_resolve_asset_path(args.worker_js),
      favicon_svg_path=_resolve_asset_path(args.favicon_svg),
      wasm_glue_path=glue_path,
      wasm_binary_path=wasm_path,
      default_preset=args.default_preset,
      third_party_notices_path=notices_path,
      forbidden_terms=forbidden_terms,
  )
  out_path = pathlib.Path(args.output_html)
  out_path.parent.mkdir(parents=True, exist_ok=True)
  out_path.write_text(standalone_html, encoding='utf-8')
  if args.output_wasm_dir:
    wasm_out_dir = pathlib.Path(args.output_wasm_dir)
    wasm_out_dir.mkdir(parents=True, exist_ok=True)
    (wasm_out_dir / 'spindle_wasm_bin.js').write_bytes(glue_path.read_bytes())
    (wasm_out_dir / 'spindle_wasm_bin.wasm').write_bytes(wasm_path.read_bytes())
  return 0


if __name__ == '__main__':
  sys.exit(main(sys.argv[1:]))
