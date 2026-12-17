#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Usage: tools/build-manual.sh
#
# Builds the manual into book/ (English) and book-i18n/<language>/, fails on a
# broken catalog, mdBook warning or broken link, and compares each translation
# with the English pages. Needs mdbook, mdbook-gettext and msgfmt on PATH.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

need() { # <command> <what to install>
  command -v "$1" >/dev/null 2>&1 && return
  echo "$1 not on PATH (install $2)" >&2
  exit 2
}
need mdbook-gettext "mdbook-i18n-helpers 0.4.0"
need msgfmt "gettext"

build() { # <output directory>
  local out
  out="$(mdbook build -d "$1" 2>&1)" || { echo "$out"; return 1; }
  echo "$out"
  if grep -qE '(WARN|ERROR)' <<<"$out"; then
    echo "mdBook reported warnings or errors" >&2
    return 1
  fi
  python3 -I tools/check-book-links.py "$1"
}

build book
for lang in de fr es it; do
  echo "building $lang from po/$lang.po"
  # mdbook-gettext builds from a syntactically broken catalog without a warning.
  msgfmt --check -o /dev/null "po/$lang.po"
  MDBOOK_BOOK__LANGUAGE="$lang" build "book-i18n/$lang"
  python3 -I tools/compare-book-builds.py book "book-i18n/$lang"
done
