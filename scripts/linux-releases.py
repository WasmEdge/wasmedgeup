"""Regenerate the historical Linux runtime inventory from GitHub release names.

gh api --paginate 'repos/WasmEdge/WasmEdge/releases?per_page=50' \
  --jq '.[] | [.tag_name, [.assets[].name]] | @json' \
  | python3 scripts/linux-releases.py > src/target/linux-releases.txt
"""

import json
import re
import sys
from collections import defaultdict

# Freeze the #423 snapshot. Later releases are resolved from live metadata.
archive = re.compile(r"(manylinux2014|manylinux_2_28|ubuntu20\.04)_(aarch64|x86_64)\.tar\.gz")
groups = defaultdict(list)
for row in sys.stdin:
    tag, names = json.loads(row)
    version = tag.split("-", 1)[0]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or tuple(map(int, version.split("."))) > (0, 18, 1):
        continue
    prefix = f"WasmEdge-{tag}-"
    keys = sorted(
        name[len(prefix) : -len(".tar.gz")]
        for name in names
        if name.startswith(prefix) and archive.fullmatch(name[len(prefix) :])
    )
    if keys:
        groups[" ".join(keys)].append(tag)

for platforms, tags in sorted(groups.items()):
    print(platforms, "|", *sorted(tags))
