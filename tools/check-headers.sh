#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Usage: tools/check-headers.sh
#
# Checks SPDX headers on project-authored source files.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

python3 - "$REPO" <<'PY'
from __future__ import annotations

import os
import sys
from pathlib import Path

root = Path(sys.argv[1])
spdx = "SPDX-License-Identifier: GPL-3.0-only"

# Checked: the classes below, book.toml and every .githooks/ file. Unchecked:
# assets/ (vendored or binary), fixtures/, target/ and .scratch/ (generated),
# Cargo manifests and lockfiles, Markdown, plist/wxs, and .github/ outside
# workflows/ (issue templates, FUNDING.yml).
patterns = {
    "crates": {".rs", ".slint", ".wgsl"},
    "tools": {".sh", ".py", ".ps1"},
    "spikes": {".rs", ".wgsl", ".py"},
    "integrations": {".lua"},
    "packaging": {".toml"},
    ".config": {".toml"},
    ".github/workflows": {".yml"},
    "theme": {".css", ".js"},
}


def sources() -> list[Path]:
    found = [path for path in [root / "book.toml"] if path.is_file()]
    for base, suffixes in patterns.items():
        found += sorted(
            path
            for path in (root / base).rglob("*")
            if path.is_file() and path.suffix in suffixes and "target" not in path.relative_to(root).parts
        )
    return found + sorted(path for path in (root / ".githooks").rglob("*") if path.is_file())


def header_line(path: Path) -> str:
    lines = path.read_text(encoding="utf-8").splitlines()
    index = 0
    if lines and lines[0].startswith("#!"):
        index += 1
    if index < len(lines) and "coding" in lines[index] and lines[index].lstrip().startswith("#"):
        index += 1
    return lines[index] if index < len(lines) else ""


def expected_header(path: Path) -> str:
    if path.suffix == ".css":
        return f"/* {spdx} */"
    if path.suffix == ".lua":
        return f"-- {spdx}"
    hashed = path.suffix in {".sh", ".py", ".ps1", ".toml", ".yml"} or path.parent.name == ".githooks"
    return f"{'#' if hashed else '//'} {spdx}"


bad: list[str] = []
checked = 0
for path in sources():
    checked += 1
    try:
        line = header_line(path)
    except UnicodeDecodeError:
        bad.append(f"{path.relative_to(root).as_posix()}: not UTF-8 source")
        continue
    if line != expected_header(path):
        bad.append(f"{path.relative_to(root).as_posix()}: missing opening SPDX header")

if bad:
    print("FAIL: source files missing SPDX-License-Identifier: GPL-3.0-only:", file=sys.stderr)
    print(*[f"  {line}" for line in bad], sep="\n", file=sys.stderr)
    raise SystemExit(1)
print(f"OK: SPDX headers cover {checked} project-authored source files")
PY
