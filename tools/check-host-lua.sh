#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: tools/check-host-lua.sh
#
# Runs the hand-off suite under Lua 5.1 and 5.4 and the Lightroom plug-in suite
# under Lua 5.1 on the built CLI (`CLI` overrides the path), rejects subset breakers
# under integrations/, checks that each plug-in folder's core copy matches the shared
# core and that every Lightroom plug-in file parses under Lua 5.1 (luac5.1) and avoids what
# Lightroom lacks and every darktable plug-in file parses under Lua 5.4 (luac5.4). A missing
# interpreter fails on Linux and skips elsewhere. Exit 0 or 1.
#
# FOCUSFORGE_WITHOUT_LIGHTROOM=1, or no integrations/lightroom/ folder, skips every
# Lightroom-only check (the luac5.1 parse, the forbidden-call grep, the plug-in suite)
# and needs neither lua5.1 nor luac5.1; the darktable checks and the shared suite still
# run, under lua5.1 too when it is installed. Any other value of the variable is the default.

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

# Keeps this gate's own runs out of the developer's real log file.
export FOCUSFORGE_DATA_DIR="$REPO/.scratch/host-lua-data"

CLI="${CLI:-target/debug/focusforge-cli}"
[ -f "$CLI.exe" ] && CLI="$CLI.exe"

LIGHTROOM=1
if [ "${FOCUSFORGE_WITHOUT_LIGHTROOM:-}" = 1 ]; then
  LIGHTROOM=0
  echo "SKIP: Lightroom plug-in checks -- FOCUSFORGE_WITHOUT_LIGHTROOM=1"
elif [ ! -d integrations/lightroom ]; then
  LIGHTROOM=0
  echo "SKIP: Lightroom plug-in checks -- no integrations/lightroom/"
fi

echo "+ grepping integrations/ for constructs outside the Lua 5.1/5.4 subset"
SUBSET_HITS="$({
  grep -rnw -e require --include='*.lua' integrations/shared/ || true
  grep -rnw -e goto -e setfenv -e _ENV --include='*.lua' integrations/ || true
  grep -rnE -e 'utf8\.' -e 'math\.pow' -e '//' --include='*.lua' integrations/ || true
})"
if [ -n "$SUBSET_HITS" ]; then
  echo "FAIL: host Lua core -- outside the Lua 5.1/5.4 subset:" >&2
  echo "$SUBSET_HITS" >&2
  exit 1
fi

echo "+ checking the plug-in folders"
PLUGIN_DIRS=(integrations/darktable/*/)
[ "$LIGHTROOM" -eq 1 ] && PLUGIN_DIRS=(integrations/lightroom/*.lrplugin "${PLUGIN_DIRS[@]}")
for dir in "${PLUGIN_DIRS[@]}"; do
  [ -d "$dir" ] || continue
  dir="${dir%/}"
  if ! cmp -s integrations/shared/focusforge_handoff.lua "$dir/focusforge_handoff.lua"; then
    echo "FAIL: host Lua core -- $dir/focusforge_handoff.lua differs from integrations/shared/focusforge_handoff.lua" >&2
    exit 1
  fi
done
if [ "$LIGHTROOM" -eq 1 ]; then
  # Lightroom's Lua has no package library and only clock/date/time/tmpname in os; comment
  # lines may name them.
  LR_HITS="$({
    grep -rnE -e '\bos\.(execute|remove|rename|exit|getenv)\b' -e '\bio\.popen\b' -e '\bpackage\.' \
      --include='*.lua' integrations/lightroom/*.lrplugin/ | grep -vE ':[0-9]+:[[:space:]]*--' || true
    grep -rn -e '/Applications/' -e 'Program Files' integrations/lightroom/ || true
  })"
  if [ -n "$LR_HITS" ]; then
    echo "FAIL: host Lua core -- a Lightroom plug-in file uses a function Lightroom lacks or names an install path:" >&2
    echo "$LR_HITS" >&2
    exit 1
  fi
fi

REQUIRED=(lua5.4 luac5.4)
[ "$LIGHTROOM" -eq 1 ] && REQUIRED=(lua5.1 lua5.4 luac5.1 luac5.4)
MISSING=""
for lua in "${REQUIRED[@]}"; do
  command -v "$lua" >/dev/null 2>&1 || MISSING="$MISSING $lua"
done
if [ -n "$MISSING" ]; then
  if [ "$(uname -s)" = Linux ]; then
    echo "FAIL: host Lua core -- missing interpreter(s):$MISSING; install with: sudo apt install lua5.1 lua5.4 (luac5.1 ships in lua5.1, luac5.4 in lua5.4)" >&2
    exit 1
  fi
  echo "SKIP: host Lua core -- missing interpreter(s):$MISSING"
  exit 0
fi

if [ ! -x "$CLI" ]; then
  echo "FAIL: host Lua core -- no CLI binary ($CLI); build it first" >&2
  exit 1
fi

if [ "$LIGHTROOM" -eq 1 ]; then
  for f in integrations/lightroom/*.lrplugin/*.lua; do
    [ -f "$f" ] || continue
    luac5.1 -p "$f" || { echo "FAIL: host Lua core -- $f does not parse under Lua 5.1" >&2; exit 1; }
  done
fi

for f in integrations/darktable/*/*.lua; do
  [ -f "$f" ] || continue
  luac5.4 -p "$f" || { echo "FAIL: host Lua core -- $f does not parse under Lua 5.4" >&2; exit 1; }
done

for lua in lua5.1 lua5.4; do
  command -v "$lua" >/dev/null 2>&1 || continue
  echo "+ $lua integrations/shared/test/handoff_suite.lua $CLI .scratch/host-lua-core"
  "$lua" integrations/shared/test/handoff_suite.lua "$CLI" .scratch/host-lua-core \
    || { echo "FAIL: host Lua core -- suite failed under $lua" >&2; exit 1; }
done

if [ "$LIGHTROOM" -eq 0 ]; then
  echo "OK: host Lua core -- suite passed under lua5.4 (and lua5.1 when installed), darktable plug-in files match the core and parse under lua5.4; Lightroom checks skipped"
  exit 0
fi

echo "+ lua5.1 integrations/lightroom/test/plugin_suite.lua $CLI .scratch/host-lua-plugin"
lua5.1 integrations/lightroom/test/plugin_suite.lua "$CLI" .scratch/host-lua-plugin \
  || { echo "FAIL: host Lua core -- Lightroom plug-in suite failed under lua5.1" >&2; exit 1; }

echo "OK: host Lua core -- suite passed under lua5.1 and lua5.4, Lightroom plug-in suite under lua5.1, darktable plug-in files match the core and parse under lua5.4"
