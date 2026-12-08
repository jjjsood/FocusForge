#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Selftest for tools/check-host-lua.sh: runs copies of the gate against synthetic
# integrations/ trees with logging shims for the Lua interpreters, so no real Lua or
# CLI is needed. Proves that FOCUSFORGE_WITHOUT_LIGHTROOM=1 and an absent
# integrations/lightroom/ skip exactly the Lightroom checks, the comparison of the
# Lightroom core copy with the darktable copy included, and that the darktable checks
# and the `require` ban on every core copy run in every mode.
#
# Usage: tools/check-host-lua-selftest.sh
set -uo pipefail

SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GATE="$SELF/tools/check-host-lua.sh"
WORK="$SELF/.scratch/host-lua-selftest"
LR=integrations/lightroom/focusforge.lrplugin
DT=integrations/darktable/focusforge

PASS=0
FAIL=0

unset FOCUSFORGE_WITHOUT_LIGHTROOM

shim() {  # shim <bindir> <name> -- an interpreter that appends "<name> <args>" to $SHIM_LOG
  printf '#!/bin/sh\necho "%s $*" >>"$SHIM_LOG"\n' "$2" >"$1/$2"
  chmod +x "$1/$2"
}

make_root() {  # make_root <root> -- full synthetic tree, copied gate, shim PATH directory
  local root="$1" bin="$1-bin" tool
  rm -rf "$root" "$bin"
  mkdir -p "$root/tools" "$root/target/debug" "$root/integrations/shared/test" \
    "$root/$LR" "$root/integrations/lightroom/test" "$root/$DT" "$bin"
  cp "$GATE" "$root/tools/check-host-lua.sh"
  printf '#!/bin/sh\nexit 0\n' >"$root/target/debug/focusforge-cli"
  chmod +x "$root/target/debug/focusforge-cli"
  printf 'local M = {}\nreturn M\n' >"$root/$DT/focusforge_handoff.lua"
  cp "$root/$DT/focusforge_handoff.lua" "$root/$LR/"
  echo 'print("handoff suite")' >"$root/integrations/shared/test/handoff_suite.lua"
  echo 'print("plugin suite")' >"$root/integrations/lightroom/test/plugin_suite.lua"
  echo 'local x = 1' >"$root/$LR/Plugin.lua"
  echo 'local y = 2' >"$root/$DT/main.lua"
  # A wrapper, not a symlink: on Windows a linked tool cannot load its DLLs from here
  # and fails without a message.
  for tool in dirname grep cmp uname; do
    printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v "$tool")" >"$bin/$tool"
    chmod +x "$bin/$tool"
  done
  for tool in lua5.1 lua5.4 luac5.1 luac5.4; do
    shim "$bin" "$tool"
  done
}

# check <name> <want-exit> <root> <var|-> <expectation>...
# <var> is the value of FOCUSFORGE_WITHOUT_LIGHTROOM ("-" leaves it unset). An
# expectation is out:<text>, !out:<text>, log:<text> or !log:<text>: fixed text
# the gate's output or the shim log must (not) contain.
check() {
  local name="$1" want_exit="$2" root="$3" var="$4" out rc exp ok=1 where text
  shift 4
  : >"$root-log"
  out="$(
    cd "$root" || exit 99
    export PATH="$root-bin" SHIM_LOG="$root-log"
    [ "$var" = "-" ] || export FOCUSFORGE_WITHOUT_LIGHTROOM="$var"
    "$BASH" tools/check-host-lua.sh 2>&1
  )"
  rc=$?
  if [ "$rc" -ne "$want_exit" ]; then
    echo "FAIL [$name]: expected exit $want_exit, got $rc"
    ok=0
  fi
  for exp in "$@"; do
    where="${exp%%:*}"
    text="${exp#*:}"
    case "$where" in
      out) printf '%s\n' "$out" | grep -qF -e "$text" || { echo "FAIL [$name]: output never said \"$text\""; ok=0; } ;;
      '!out') ! printf '%s\n' "$out" | grep -qF -e "$text" || { echo "FAIL [$name]: output said \"$text\""; ok=0; } ;;
      log) grep -qF -e "$text" "$root-log" || { echo "FAIL [$name]: no interpreter call \"$text\""; ok=0; } ;;
      '!log') ! grep -qF -e "$text" "$root-log" || { echo "FAIL [$name]: interpreter call \"$text\""; ok=0; } ;;
    esac
  done
  if [ "$ok" -eq 1 ]; then
    echo "ok   [$name]"
    PASS=$((PASS + 1))
  else
    printf '%s\n' "$out" | sed 's/^/        /'
    sed 's/^/        log: /' "$root-log"
    FAIL=$((FAIL + 1))
  fi
}

mkdir -p "$WORK"
trap 'rm -rf "$WORK"' EXIT

# --- default path: every Lightroom check runs ------------------------------
d="$WORK/default"; make_root "$d"
check "no variable runs the Lightroom checks" 0 "$d" - \
  '!out:SKIP:' 'out:OK: host Lua core' 'out:Lightroom plug-in suite' \
  'log:luac5.1 -p' 'log:lua5.1 integrations/lightroom/test/plugin_suite.lua' \
  'log:luac5.4 -p' 'log:lua5.4 integrations/shared/test/handoff_suite.lua'

for v in 0 ''; do
  d="$WORK/default-$v"; make_root "$d"
  check "variable \"$v\" is the default path" 0 "$d" "$v" \
    '!out:SKIP:' 'log:luac5.1 -p' 'log:plugin_suite.lua'
done

# --- the switch -------------------------------------------------------------
d="$WORK/switch"; make_root "$d"
check "variable 1 skips the Lightroom checks" 0 "$d" 1 \
  'out:SKIP: Lightroom plug-in checks -- FOCUSFORGE_WITHOUT_LIGHTROOM=1' \
  'out:OK: host Lua core' '!out:Lightroom plug-in suite' \
  'log:luac5.4 -p' 'log:lua5.4 integrations/shared/test/handoff_suite.lua' \
  'log:lua5.1 integrations/shared/test/handoff_suite.lua' \
  '!log:plugin_suite.lua' '!log:luac5.1'

d="$WORK/switch-no51"; make_root "$d"
rm "$d-bin/lua5.1" "$d-bin/luac5.1"
check "variable 1 needs no lua5.1 or luac5.1" 0 "$d" 1 \
  'out:SKIP: Lightroom plug-in checks' 'out:OK: host Lua core' \
  'log:lua5.4 integrations/shared/test/handoff_suite.lua' '!log:lua5.1' '!log:luac5.1'

# --- the folder absent ------------------------------------------------------
d="$WORK/nofolder"; make_root "$d"
rm -rf "$d/integrations/lightroom"
check "no Lightroom folder skips without the variable" 0 "$d" - \
  'out:SKIP: Lightroom plug-in checks -- no integrations/lightroom/' \
  '!out:No such file' 'out:OK: host Lua core' '!log:plugin_suite.lua' '!log:luac5.1'
check "no Lightroom folder skips with the variable" 0 "$d" 1 \
  'out:SKIP: Lightroom plug-in checks' 'out:OK: host Lua core'

# --- the core copies --------------------------------------------------------
d="$WORK/differs"; make_root "$d"
echo 'local changed = true' >"$d/$LR/focusforge_handoff.lua"
check "a differing Lightroom core copy fails without the variable" 1 "$d" - \
  "out:FAIL: host Lua core -- $LR/focusforge_handoff.lua differs from $DT/focusforge_handoff.lua"
check "a differing Lightroom core copy passes with the variable" 0 "$d" 1 \
  'out:SKIP: Lightroom plug-in checks' 'out:OK: host Lua core'

d="$WORK/require-dt"; make_root "$d"
echo 'local x = require("x")' >>"$d/$DT/focusforge_handoff.lua"
for v in - 1; do
  check "require in the darktable core copy fails (variable $v)" 1 "$d" "$v" \
    'out:outside the Lua 5.1/5.4 subset' "out:$DT/focusforge_handoff.lua:"
done
rm -rf "$d/integrations/lightroom"
check "require in the darktable core copy fails with no Lightroom folder" 1 "$d" - \
  'out:outside the Lua 5.1/5.4 subset' "out:$DT/focusforge_handoff.lua:"

d="$WORK/require-lr"; make_root "$d"
echo 'local x = require("x")' >>"$d/$LR/focusforge_handoff.lua"
for v in - 1; do
  check "require in the Lightroom core copy fails (variable $v)" 1 "$d" "$v" \
    'out:outside the Lua 5.1/5.4 subset' "out:$LR/focusforge_handoff.lua:"
done

d="$WORK/require-host"; make_root "$d"
echo 'local dt = require("darktable")' >"$d/$DT/focusforge.lua"
for v in - 1; do
  check "require outside the core copies is allowed (variable $v)" 0 "$d" "$v" \
    'out:OK: host Lua core'
done

# --- a missing interpreter --------------------------------------------------
d="$WORK/no51"; make_root "$d"
rm "$d-bin/lua5.1"
if [ "$(uname -s)" = Linux ]; then
  check "missing lua5.1 fails on Linux without the variable" 1 "$d" - \
    'out:FAIL: host Lua core -- missing interpreter(s): lua5.1'
else
  check "missing lua5.1 skips off Linux without the variable" 0 "$d" - \
    'out:SKIP: host Lua core -- missing interpreter(s)'
fi

# --- the Lightroom function ban ---------------------------------------------
d="$WORK/execute"; make_root "$d"
echo 'os.execute("true")' >>"$d/$LR/Plugin.lua"
check "a planted os.execute fails without the variable" 1 "$d" - \
  'out:FAIL: host Lua core -- a Lightroom plug-in file uses a function Lightroom lacks'
check "a planted os.execute passes with the variable" 0 "$d" 1 \
  'out:SKIP: Lightroom plug-in checks' 'out:OK: host Lua core'

echo
echo "--- $PASS passed, $FAIL failed ---"
[ "$FAIL" -eq 0 ] || exit 1
exit 0
