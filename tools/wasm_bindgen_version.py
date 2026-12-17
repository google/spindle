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

"""Prints the wasm-bindgen version pinned in Cargo.lock.

The Dockerfile needs the CLI to match the crate exactly. This mirrors what
the CI workflow does inline, so the two cannot disagree.
"""

import re

text = open("Cargo.lock", encoding="utf-8").read()
m = re.search(r'name = "wasm-bindgen"\nversion = "([^"]+)"', text)
assert m, "wasm-bindgen version not found in Cargo.lock"
print(m.group(1))
