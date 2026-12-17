#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Regenerates the window's translation catalogs from its `.slint` files.
# Needs slint-tr-extractor 1.19.1, the gettext tools and python3.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
catalogs=crates/ui/translations
template=$catalogs/focusforge-ui.pot

for tool in slint-tr-extractor msgcat msgmerge msgattrib msgen msgfilter python3; do
  command -v "$tool" >/dev/null || {
    echo "FAIL: $tool is not on PATH (see tools/README.md)" >&2
    exit 1
  }
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mapfile -t sources < <(find crates/ui/ui -name '*.slint' | LC_ALL=C sort)
# The extractor garbles the references of a message that several files use, so
# each file is extracted on its own and msgcat joins them.
mkdir "$work/extracted"
for i in "${!sources[@]}"; do
  slint-tr-extractor --no-default-translation-context --package-name focusforge-ui \
    -o "$work/extracted/$(printf %04d "$i").pot" "${sources[$i]}"
done
# One date for all: msgcat writes headers that differ into the result as a conflict.
stamp=$(date -u '+%Y-%m-%d %H:%M+0000')
sed -i 's/^\("POT-Creation-Date: \)[^\\]*/\1'"$stamp"'/' "$work/extracted"/*.pot
# Source references name the file only: line numbers would change the catalogs on
# every unrelated edit.
msgcat --force-po --add-location=file -o "$work/new.pot" "$work/extracted"/*.pot

# The extractor stamps each new file with the current time, so the template is
# replaced only when something else in it changed.
undated() { grep -v '^"POT-Creation-Date:' "$1"; }
if [ ! -f "$template" ] || ! cmp -s <(undated "$template") <(undated "$work/new.pot"); then
  cp "$work/new.pot" "$template"
fi

# No fuzzy matching: the window shows a fuzzy guess like a translation.
for lang in de fr es it; do
  po=$catalogs/$lang/LC_MESSAGES/focusforge-ui.po
  msgmerge --quiet --update --backup=none --no-fuzzy-matching --add-location=file "$po" "$template"
  # msgmerge keeps the translation of a removed text as an obsolete entry.
  msgattrib --no-obsolete -o "$po" "$po"
done

# qps: accented English about 30 % longer. Placeholders, escapes, line breaks and
# the product name stay as they are.
pseudo=$(cat <<'PY'
import math, re, sys

accents = str.maketrans(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "ábçďéfĝĥíĵķļmñópqŕšţúvŵxýžÁBÇĎÉFĜĤÍĴĶĻMÑÓPQŔŠŢÚVŴXÝŽ",
)
text = sys.stdin.buffer.read().decode("utf-8")
end = "\n" if text.endswith("\n") else ""
parts = re.split(r"(\{\{|\}\}|\{[^{}]*\}|\\.|\n|FocusForge)", text.removesuffix(end))
plain = parts[::2]
parts[::2] = [part.translate(accents) for part in plain]
extra = math.ceil(0.3 * sum(map(len, plain)))
padding = "".join(" " + "~" * min(4, extra - at) for at in range(0, extra, 4))
sys.stdout.buffer.write(("".join(parts) + padding + end).encode("utf-8"))
PY
)

qps=$catalogs/qps/LC_MESSAGES/focusforge-ui.po
# msgen declares ASCII while every string is ASCII; the accented output is not.
msgen --force-po -o - "$template" | sed 's/charset=ASCII/charset=UTF-8/' >"$work/en.po"
msgfilter --force-po --keep-header -i "$work/en.po" -o "$work/qps.po" python3 -I -c "$pseudo"
# The catalog keeps its own header paragraph; the entries are the generated ones.
{
  awk -v RS= 'NR == 1' "$qps"
  echo
  sed '1,/^$/d' "$work/qps.po"
} >"$work/merged.po"
cp "$work/merged.po" "$qps"
