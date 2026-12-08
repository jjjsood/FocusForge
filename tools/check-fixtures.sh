#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Usage: tools/check-fixtures.sh
#
# Checks fixtures/MANIFEST.sha256 both ways: every listed file still hashes
# to what it says, and no file present under fixtures/ is unlisted (a
# fixture added by hand, which no generator run would reproduce).
#
# Regenerating needs FOCUSFORGE_REFERENCE_STACK set: tools/make-fixtures.sh
#
# Exit: 0 pass or skip, 1 fail.

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

if [ ! -f fixtures/MANIFEST.sha256 ]; then
  echo "SKIP: no fixtures yet"
  exit 0
fi

cd fixtures
export LC_ALL=C

# Windows sha256sum marks binary mode with " *" in place of the second space.
if grep -Ev '^[0-9a-f]{64} [ *].+$' MANIFEST.sha256 >/dev/null; then
  echo "FAIL: malformed MANIFEST.sha256." >&2
  exit 1
fi

status=0
# Short option only: macOS's sha256sum takes no long ones.
if ! report=$(sha256sum -c MANIFEST.sha256 2>&1); then
  grep -v ': OK$' <<<"$report" >&2
  echo "FAIL: a fixture does not match MANIFEST.sha256." >&2
  echo "  Regenerate with FOCUSFORGE_REFERENCE_STACK set: tools/make-fixtures.sh" >&2
  status=1
fi

unlisted="$(comm -13 <(cut -c67- MANIFEST.sha256 | sort) \
  <(find . -type f ! -name MANIFEST.sha256 | sed 's|^\./||' | sort))"
if [ -n "$unlisted" ]; then
  echo "FAIL: files under fixtures/ that MANIFEST.sha256 does not list:" >&2
  printf '%s\n' "$unlisted" | sed 's/^/  /' >&2
  echo "  A fixture is generated, never added by hand. Regenerate with" >&2
  echo "  FOCUSFORGE_REFERENCE_STACK set (tools/make-fixtures.sh) so the" >&2
  echo "  manifest covers it." >&2
  status=1
fi

if [ "$status" -eq 0 ]; then
  echo "OK: $(grep -c . MANIFEST.sha256) fixture files match the manifest"
fi
exit "$status"
