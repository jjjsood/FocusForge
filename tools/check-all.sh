#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Usage: tools/check-all.sh [--static|--quick] [--no-extractor] [--verbose] [--tail N] [--log-dir DIR]
#
# Every gate this repository has, in one command, with a pass/fail summary at
# the end. This script is the canonical build gate: local runs remain required
# for acceptance and merges, while hosted CI calls this same command for
# additional native-platform evidence.
#
#   --static     only the fast, read-only checks -- no builds, no test suites.
#                This is the set .githooks/pre-commit runs, so running it by
#                hand tells you whether a commit will pass.
#   --quick      a change's working check; the full run stays the build. The
#                nextest `quick` profile (.config/nextest.toml) instead of the
#                whole workspace, clippy only over the crates with a changed
#                path, and none of the stages that only the full run needs:
#                `build`, `check (no default features)`, `fixture e2e`,
#                `host Lua core`, `cargo test --doc`, `rustdoc`, `trace feature`,
#                `capture backends`, `advisories`.
#   --no-extractor  the `translations` stage skips its template-freshness rule
#                (the one that runs slint-tr-extractor); only .githooks/pre-commit
#                passes it, and a run with it records no green-tree entry.
#   --verbose    also stream every gate's output to the terminal. Unbounded:
#                a caller with a fixed output budget will lose the summary.
#   --tail N     lines of a failing gate's log to print inline (default 40,
#                0 prints none).
#   --log-dir D  write logs to D instead of .logs/gate/run-<stamp>/.
#
# Output contract: gate output goes to per-gate logs; stdout stays two
# lines per gate. `build` copies its CLI to .scratch/gate-cli/; `fixture e2e`,
# `host Lua core` (both background, cargo-free) and `synthetic alignment truth`
# run that copy. A building run takes the build lock once, before its first
# stage, and holds it until the summary; wrapping this script in
# tools/with-lock.sh is refused. Exit 3: lock refused, 4: wait timed out.
# Clippy stays out of --static because it compiles; RUSTFLAGS is never set here.
# Every cargo stage runs with CARGO_BUILD_JOBS=min(24, cores) unless the caller
# sets it. A cold `cargo build --workspace --all-targets` at 24 jobs peaks at
# 13.0 GB.
# `manual book` (tools/build-manual.sh, the manual in every language) runs only
# when mdbook, mdbook-gettext and msgfmt are on PATH; otherwise it prints a SKIP
# line.
#
# Changed paths are those since the merge base with develop (FF_GATE_BASE
# overrides the branch), committed or not. With --quick the selftests of the
# tooling itself run only when tools/, .githooks/, .github/, .config/, python/
# or pyproject.toml changed; the full run always runs them. With --static the
# same selftests are scoped by the paths staged in the index being committed (a
# rename counts both of its sides), and always run in CI or when HEAD does not
# resolve. The full
# run builds, lints and tests the theme sheet (`theme sheet feature`) and checks its size
# budget only when a path under crates/ui*/ or crates/gui/, or the root
# Cargo.toml, Cargo.lock or rust-toolchain.toml, changed; it always does in CI
# and when no merge base resolves.
#
# Green-tree cache: a full or quick run that passes on a clean tree records the
# tree id in the common git dir, shared by every checkout. A later run on
# the same clean tree whose mode a record covers (full covers quick and static,
# quick covers static) prints `CACHED:` and exits 0 without running anything.
# A full run that skipped the theme sheet stage, or ran with
# FOCUSFORGE_WITHOUT_LIGHTROOM=1, records `full-partial`, which covers quick and
# static but not a later full run.
# Off in CI and with FF_GATE_NO_CACHE=1.
#
# Exit code: 0 all gates passed, 1 at least one failed, 3 or 4 the build lock was refused or timed out.
set -uo pipefail  # deliberately not -e: every gate runs, then the summary

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

ARGS=("$@")
STATIC_ONLY=0
QUICK=0
NO_EXTRACTOR=0
VERBOSE=0
TAIL_LINES=40
LOG_DIR=""

usage() {
  echo "usage: tools/check-all.sh [--static|--quick] [--no-extractor] [--verbose] [--tail N] [--log-dir DIR]" >&2
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --static) STATIC_ONLY=1; shift ;;
    --quick) QUICK=1; shift ;;
    --no-extractor) NO_EXTRACTOR=1; shift ;;
    --verbose|-v) VERBOSE=1; shift ;;
    --tail) [ "$#" -ge 2 ] || usage; TAIL_LINES="$2"; shift 2 ;;
    --log-dir) [ "$#" -ge 2 ] || usage; LOG_DIR="$2"; shift 2 ;;
    *) usage ;;
  esac
done

[ "$STATIC_ONLY" -eq 1 ] && [ "$QUICK" -eq 1 ] && usage

case "$TAIL_LINES" in
  ''|*[!0-9]*) usage ;;
esac

# Cargo's default is the core count; the Slint UI crate is one rustc process of
# over 13 GB, so the jobs are capped at 24.
: "${CARGO_BUILD_JOBS:=$(c=$(getconf _NPROCESSORS_ONLN); echo $((c < 24 ? c : 24)))}"
export CARGO_BUILD_JOBS

# On a Linux desktop the test stages briefly saturate every core and push
# memory into swap, which freezes the session. A building run therefore
# re-executes itself in a transient systemd user scope: above MemoryHigh the
# kernel reclaims from the gate instead of from the desktop, and CPUWeight
# only matters under contention, so an idle machine still runs at full speed.
# A caller already inside a scope with a memory.high keeps that limit, since
# the new scope is a sibling and would otherwise escape it.
# FF_GATE_MEMORY_HIGH / FF_GATE_WEIGHT (CPU and IO) tune it; FF_GATE_SCOPE=0 or CI
# turns it off; without a reachable user manager the run goes on unscoped.
if [ "$STATIC_ONLY" -eq 0 ] && [ -z "${CI:-}" ] && [ "${FF_GATE_SCOPE:-1}" != 0 ] \
   && [ "$(uname -s)" = Linux ] && command -v systemd-run >/dev/null 2>&1 \
   && systemctl --user show -p Version >/dev/null 2>&1; then
  mem_high="${FF_GATE_MEMORY_HIGH:-85%}"
  outer="$(cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.high" 2>/dev/null)"
  [ -z "${FF_GATE_MEMORY_HIGH:-}" ] && [ -n "$outer" ] && [ "$outer" != max ] && mem_high="$outer"
  exec env FF_GATE_SCOPE=0 systemd-run --user --scope --quiet --collect --unit "check-all-$$-$RANDOM" \
    -p MemoryHigh="$mem_high" -p CPUWeight="${FF_GATE_WEIGHT:-50}" -p IOWeight="${FF_GATE_WEIGHT:-50}" \
    "$BASH" "$REPO/tools/check-all.sh" ${ARGS+"${ARGS[@]}"}
fi

[ -f Cargo.toml ] || {
  echo "SKIP check-all: no Cargo.toml"
  exit 0
}

MODE=full
[ "$QUICK" -eq 1 ] && MODE=quick
[ "$STATIC_ONLY" -eq 1 ] && MODE=static

GREEN_TREES=""
CLEAN_TREE=""
if [ -z "${CI:-}" ] && [ -z "${FF_GATE_NO_CACHE:-}" ] \
  && common="$(git rev-parse --git-common-dir 2>/dev/null)" \
  && [ -z "$(git status --porcelain 2>/dev/null)" ]; then
  GREEN_TREES="$(cd "$common" && pwd)/focusforge-green-trees"
  CLEAN_TREE="$(git rev-parse 'HEAD^{tree}')"
  covers='full'
  [ "$MODE" = full ] || covers='full|full-partial|quick'
  if hit="$(grep -E "^$CLEAN_TREE ($covers) " "$GREEN_TREES" 2>/dev/null | tail -n 1)" && [ -n "$hit" ]; then
    read -r _ hit_mode hit_at <<<"$hit"
    echo "CACHED: tree $CLEAN_TREE passed the $hit_mode gate at $hit_at; nothing ran (FF_GATE_NO_CACHE=1 forces a run)"
    exit 0
  fi
fi

# A building run holds the build lock for all of its stages: re-execute once
# under it. The marker counts only while the lock marker is set too, so a stray
# FF_GATE_BUILD_LOCK still takes the lock.
if [ "$MODE" != static ] && ! { [ -n "${FF_GATE_BUILD_LOCK:-}" ] && [ -n "${FF_LOCK_HELD:-}" ]; }; then
  FF_GATE_BUILD_LOCK=1 exec "$REPO"/tools/with-lock.sh build -- "$BASH" "$REPO/tools/check-all.sh" ${ARGS+"${ARGS[@]}"}
fi

# Paths changed since the merge base, committed or not, plus untracked ones;
# fails when no base resolves (a CI clone without develop).
changed_paths() {
  local base
  base="$(git merge-base HEAD "${FF_GATE_BASE:-develop}" 2>/dev/null)" || return 1
  { git diff --name-only "$base" --; git ls-files --others --exclude-standard; } | sort -u
}
CHANGED=ALL
[ -n "${CI:-}" ] || CHANGED="$(changed_paths)" || CHANGED=ALL

# The paths that decide the tooling selftests: the staged ones under --static
# (git reads GIT_INDEX_FILE, so `commit -a` and `commit <path>` see their own
# index), the changed ones otherwise.
TOOLS_PATHS="$CHANGED"
TOOLS_SCOPE="the merge base"
if [ "$MODE" = static ]; then
  TOOLS_SCOPE="the staged paths"
  TOOLS_PATHS=ALL
  if [ -z "${CI:-}" ] && git rev-parse -q --verify HEAD >/dev/null 2>&1; then
    TOOLS_PATHS="$(git diff --cached --name-only --no-renames)" || TOOLS_PATHS=ALL
  fi
fi
TOOLS_CHANGED=1
if [ "$MODE" != full ] && [ "$TOOLS_PATHS" != ALL ] \
  && ! grep -qE '^(tools/|\.githooks/|\.github/|\.config/|python/|pyproject\.toml$)' <<<"$TOOLS_PATHS"; then
  TOOLS_CHANGED=0
fi

# 1 when the theme sheet stages run: a UI crate, the GUI or a root workspace input changed.
UI_CHANGED=0
if [ "$CHANGED" = ALL ] \
  || grep -qE '^(crates/(ui[^/]*|gui)/|Cargo\.(toml|lock)$|rust-toolchain\.toml$)' <<<"$CHANGED"; then
  UI_CHANGED=1
fi

RUNLOG_ROOT="$REPO/.logs/gate"
RUNLOG_DIR="$LOG_DIR"
RUNLOG_VERBOSE="$VERBOSE"
RUNLOG_TAIL="$TAIL_LINES"
# shellcheck source=lib/run-logged.sh
. "$REPO/tools/lib/run-logged.sh"
runlog_init run || exit $?

# A hosted runner that is lost takes its step logs with it. With FF_GATE_HEARTBEAT=<seconds> a
# resource line is printed on that interval, and the streamed job log keeps the last ones.
if [ -n "${FF_GATE_HEARTBEAT:-}" ]; then
  (
    while sleep "$FF_GATE_HEARTBEAT"; do
      echo "heartbeat $(date +%H:%M:%S)" \
        "$(free -m 2>/dev/null | awk '/^Mem/ {print "mem_used_mb=" $3 " mem_avail_mb=" $7}')" \
        "$(df -Pm "$REPO" | awk 'NR==2 {print "disk_avail_mb=" $4}')" \
        "target_mb=$(du -sm "$REPO/target" 2>/dev/null | cut -f1)" \
        "top_rss_kb=$(ps -eo rss=,comm= --sort=-rss 2>/dev/null | head -1)"
    done
  ) &
  heartbeat_pid=$!
  trap 'kill "$heartbeat_pid" 2>/dev/null' EXIT
fi

# A failing gate must not stop the run: every gate reports, then the summary.
run_gate() { run_logged "$@" || true; }

# A selftest of the tooling: skipped while the tooling is unchanged.
tool_selftest() {
  if [ "$TOOLS_CHANGED" -eq 1 ]; then
    run_gate "$@"
  else
    echo "SKIP $1: no tooling path changed in $TOOLS_SCOPE"
  fi
}

# The packages --quick lints: every crate under crates/ with a changed path, or
# the workspace when a workspace-wide input changed or no base resolves. Empty
# when no crate changed. gpu-tests stays on for the crates that have it.
quick_clippy_args() {
  CLIPPY_ARGS=()
  if [ "$CHANGED" = ALL ] || grep -qE '^(Cargo\.(toml|lock)|rust-toolchain\.toml|clippy\.toml|\.cargo/)' <<<"$CHANGED"; then
    local all_gpu_tests="focusforge-gpu/gpu-tests,focusforge-gui/gpu-tests,focusforge-cli/gpu-tests"
    CLIPPY_ARGS=(--workspace --features "$all_gpu_tests")
    return
  fi
  local dir name feats=()
  while read -r dir; do
    [ -f "crates/$dir/Cargo.toml" ] || continue
    name="$(awk -F'"' '/^name = /{print $2; exit}' "crates/$dir/Cargo.toml")"
    CLIPPY_ARGS+=(-p "$name")
    grep -q '^gpu-tests' "crates/$dir/Cargo.toml" && feats+=("$name/gpu-tests")
  done < <(sed -nE 's#^crates/([^/]+)/.*#\1#p' <<<"$CHANGED" | sort -u)
  [ "${#feats[@]}" -eq 0 ] || CLIPPY_ARGS+=(--features "$(IFS=,; echo "${feats[*]}")")
}

# What the workspace test run left in the temporary directory it was given.
# Anything at all is a failure: every test owns its directory through a guard
# that removes it. The entries are listed, not counted, because cargo and
# rustc write here too when a stage of this script compiles anything.
test_tmp_residue() {
  local dir="$1"
  local left
  left="$(ls -A "$dir" 2>/dev/null)"
  [ -z "$left" ] && return 0
  echo "the workspace test run left these behind in ${dir#"$REPO"/}:"
  ls -lA "$dir"
  # What a folder still holds, and how its files start, tells which test made
  # it: a capture log's first line names the run's targets.
  (cd "$dir" && for entry in * .[!.]*; do
    [ -e "$entry" ] || continue
    find "$entry" | head -n 10
    find "$entry" -type f | head -n 3 | while IFS= read -r file; do
      printf '%s starts: ' "$file"
      head -n 1 "$file" | head -c 300 | LC_ALL=C tr -cd '[:print:]'
      echo
    done
  done)
  return 1
}

# The CLI the stages that run it use: a copy made by `build`, so a later stage
# that relinks target/debug cannot change the binary under a background run.
GATE_CLI_DIR=".scratch/gate-cli"
GATE_CLI="$GATE_CLI_DIR/focusforge-cli"

build_gate_cli() {
  local exe
  rm -rf "$GATE_CLI_DIR"
  mkdir -p "$GATE_CLI_DIR"
  cargo build --workspace --all-targets || return 1
  for exe in target/debug/focusforge-cli target/debug/focusforge-cli.exe; do
    [ -f "$exe" ] && cp "$exe" "$GATE_CLI_DIR/"
  done
  [ -f "$GATE_CLI" ] || [ -f "$GATE_CLI.exe" ]
}

# The capture crate is the hardware-neutral half of the capture boundary: a
# serial, USB, Bluetooth or camera crate in its normal dependency graph means
# a device leaked into the logic.
capture_boundary() {
  local tree hits
  tree="$(cargo tree -p focusforge-capture -e normal --prefix none)" || return 1
  hits="$(grep -E '^(serialport|tokio-serial|mio-serial|btleplug|bluer|rusb|nusb|hidapi|libusb)' <<<"$tree")"
  [ -z "$hits" ] && return 0
  echo "focusforge-capture depends on a hardware I/O crate:"
  echo "$hits"
  return 1
}

# Lints and tests the off-by-default capture features that no other stage
# turns on (`--all-features` is not used: it pulls in gpu-tests).
capture_backends() {
  cargo clippy -p focusforge-capture-backends -p focusforge-cli \
    --features focusforge-cli/capture-simulator,focusforge-capture-backends/simulator,focusforge-capture-backends/folder \
    --all-targets -- -D warnings || return 1
  # nextest, not `cargo test`: it runs every test binary of a call at once
  # instead of one after another (the stage's test runs: 146 s before, 70 s after).
  cargo nextest run -p focusforge-capture-backends --features simulator || return 1
  cargo nextest run -p focusforge-capture-backends --features folder,simulator || return 1
  cargo nextest run -p focusforge-capture-backends --features process,simulator || return 1
  # `capture-process` is a default feature, so one call covers capture_process too.
  cargo nextest run -p focusforge-cli --features capture-simulator --bin focusforge-cli \
    --test capture_cli --test capture_run --test capture_search --test capture_setup \
    --test capture_process || return 1
  cargo clippy -p focusforge-gui --features capture-simulator --all-targets -- -D warnings || return 1
  cargo nextest run -p focusforge-gui --features capture-simulator,capture-process \
    --test capture_rig --test capture_motion --test capture_run || return 1
}

# --- static checks: seconds each, no side effects ---------------------------
run_gate "rustfmt"          cargo fmt --all --check
run_gate "licenses"         tools/check-licenses.sh
run_gate "source headers"   tools/check-headers.sh
tool_selftest "source headers selftest" tools/check-headers-selftest.sh
# cargo tree/metadata --offline only: no build slot needed.
run_gate "NOTICE"           tools/check-notice.sh
tool_selftest "NOTICE selftest"  tools/check-notice-selftest.sh
tool_selftest "logging selftest" tools/check-logging-selftest.sh
tool_selftest "release assets selftest" python3 tools/check-release-assets-selftest.py
tool_selftest "python locator selftest" python3 -I tools/python-locator-selftest.py
tool_selftest "release smoke selftest" tools/smoke-release-selftest.sh
run_gate "fixture manifest" tools/check-fixtures.sh
tool_selftest "fixture manifest selftest" tools/check-fixtures-selftest.sh
tool_selftest "host Lua selftest" tools/check-host-lua-selftest.sh
tool_selftest "lock directory selftest" tools/with-lock-selftest.sh
tool_selftest "tiff-diff selftest" python3 tools/tiff-diff.py --selftest
tool_selftest "image-metrics selftest" python3 tools/image-metrics.py --selftest
tool_selftest "editor-latency selftest" python3 tools/editor-latency.py --selftest
tool_selftest "perf-summary selftest" python3 tools/perf-summary.py --selftest
tool_selftest "rawtiff selftest" python3 tools/lib/rawtiff.py --selftest
tool_selftest "make-fixtures selftest" python3 tools/lib/make_fixtures.py --selftest
run_gate "test bodies"      python3 tools/check-test-bodies.py
tool_selftest "test bodies selftest" python3 tools/check-test-bodies.py --selftest
tool_selftest "generated UI size selftest" python3 tools/check-ui-size.py --selftest
tool_selftest "manual screenshot lists" python3 tools/manual-screenshots.py --selftest
run_gate "manual coverage" python3 tools/check-manual-coverage.py
tool_selftest "manual coverage selftest" python3 tools/check-manual-coverage.py --selftest
TR_ARGS=()
[ "$NO_EXTRACTOR" -eq 1 ] && TR_ARGS=(--no-extractor)
run_gate "translations" python3 -I tools/check-translations.py ${TR_ARGS+"${TR_ARGS[@]}"}
tool_selftest "translations selftest" python3 -I tools/check-translations.py --selftest
tool_selftest "book build comparison selftest" python3 tools/compare-book-builds.py --selftest

if [ "$STATIC_ONLY" -eq 0 ]; then
  # Type-checks the no-GPU path, test targets included, and writes no binary.
  # The UI crates are excluded: their Cargo.toml pins the wgpu-only Slint
  # backend (`renderer-femtovg-wgpu`) unconditionally, not behind the `gpu`
  # feature, so with them in this stage would still compile wgpu and prove
  # nothing about the no-GPU path.
  [ "$QUICK" -eq 1 ] || run_gate "check (no default features)" \
                             cargo check --workspace --all-targets \
                             --no-default-features --exclude focusforge-gui \
                             --exclude 'focusforge-ui*'

  # Must come first among the GPU-enabled stages: it produces the binary the
  # stages below run. A stage that runs it starts only when this one passed.
  # --quick leaves this stage and the no-GPU check to the full run: nextest
  # builds what the tests need, and clippy type-checks the remaining targets.
  GATE_CLI_OK=0
  if [ "$QUICK" -eq 0 ]; then
    run_logged "build" build_gate_cli && GATE_CLI_OK=1

    if [ "$GATE_CLI_OK" -eq 1 ]; then
      # The long background stage, started now and joined at the end. Not a
      # cargo command -- see the header.
      run_logged_bg "fixture e2e" env CLI="$GATE_CLI" tools/fixture-e2e.sh

      # Cargo-free like the stage above: runs the suite against the built binary.
      run_logged_bg "host Lua core" env CLI="$GATE_CLI" tools/check-host-lua.sh
    else
      echo "SKIP fixture e2e: the CLI build failed"
      echo "SKIP host Lua core: the CLI build failed"
    fi
  fi

  # Cargo-free. Linux only: several groups feed /bin/true to a
  # parser that accepts only x86-64 ELF, and shell out to bash. The two PowerShell groups stay in
  # the full run before package builds.
  if [ "$(uname -s)" = Linux ]; then
    if [ "$TOOLS_CHANGED" -eq 1 ]; then
      run_logged_bg "packaging selftest" python3 tools/check-packaging-selftest.py --no-pwsh
    else
      echo "SKIP packaging selftest: no tooling path changed in $TOOLS_SCOPE"
    fi
  fi

  # Foreground and BEFORE `cargo test`, never a background stage: `cargo
  # test` reads what this writes (.scratch/synth-align/measurement.json), so
  # a background stage joined at the end would race the test into skipping.
  if [ "$QUICK" -eq 1 ]; then
    run_gate "synthetic alignment truth" tools/synth-align.sh
  elif [ "$GATE_CLI_OK" -eq 1 ]; then
    run_gate "synthetic alignment truth" env CLI="$GATE_CLI" tools/synth-align.sh
  else
    echo "SKIP synthetic alignment truth: the CLI build failed"
  fi

  # --- remaining gates --------------------------------------------------
  # The gpu-tests parity test tree is linted here, never run.
  if [ "$QUICK" -eq 0 ]; then
    run_gate "clippy"         cargo clippy --workspace --all-targets --features focusforge-gpu/gpu-tests,focusforge-gui/gpu-tests,focusforge-cli/gpu-tests -- -D warnings
  else
    quick_clippy_args
    if [ "${#CLIPPY_ARGS[@]}" -eq 0 ]; then
      echo "SKIP clippy: no crate changed since the merge base"
    else
      run_gate "clippy"       cargo clippy "${CLIPPY_ARGS[@]}" --all-targets -- -D warnings
    fi
  fi

  # FF_REQUIRE_SYNTH_ALIGN=1 turns the test's skip into a failure when the
  # artefact exists: a skip inside the gate must read as a bug, not a pass.
  REQUIRE_SYNTH=0
  [ -f .scratch/synth-align/measurement.json ] && REQUIRE_SYNTH=1
  # nextest runs binaries in parallel; doctests need the separate `cargo
  # test --doc` invocation right after, since nextest cannot run them.
  #
  # A private TMPDIR, emptied first, so the stage after can see what the run
  # abandoned. /tmp is a bounded tmpfs on a current Linux desktop, which a
  # leaking test fills within a few runs.
  TEST_TMP="$REPO/.scratch/test-tmp"
  rm -rf "$TEST_TMP"
  mkdir -p "$TEST_TMP"
  NEXTEST_PROFILE=default
  [ "$QUICK" -eq 1 ] && NEXTEST_PROFILE=quick
  run_gate "cargo nextest"  env FF_REQUIRE_SYNTH_ALIGN="$REQUIRE_SYNTH" TMPDIR="$TEST_TMP" TMP="$TEST_TMP" TEMP="$TEST_TMP" \
                              cargo nextest run --workspace --no-fail-fast \
                              --profile "$NEXTEST_PROFILE"
  run_gate "test tmp residue" test_tmp_residue "$TEST_TMP"
  [ "$QUICK" -eq 1 ] || run_gate "cargo test --doc" env FF_REQUIRE_SYNTH_ALIGN="$REQUIRE_SYNTH" cargo test --doc --workspace
  # The off-by-default `trace` feature's own suite: the stage above resolves
  # no profiling crate at all, and the clippy stage compiles the feature
  # without running anything. ~35s on an already-compiled tree: ~24s of
  # `trace_cli`, whose tests run focusforge-cli over fixtures/mantis-512, and
  # ~9s of `editor_trace`, whose two traced tests need a graphics adapter and
  # skip without one, and the live preview's span test, which only compiles
  # with the feature and runs in the `--lib` target.
  [ "$QUICK" -eq 1 ] || run_gate "trace feature"  sh -c 'cargo test -p focusforge-cli --features trace --test trace_cli \
                                && cargo test -p focusforge-gui --features trace --test editor_trace \
                                && cargo test -p focusforge-gui --features trace --lib live_stack::tests::live_preview_records'
  [ "$QUICK" -eq 1 ] || run_gate "capture backends" capture_backends
  run_gate "capture boundary" capture_boundary
  # The theme sheet is built out of the stages above; this one lints it and runs
  # its tests, when a UI path or workspace input changed.
  if [ "$QUICK" -eq 0 ]; then
    if [ "$UI_CHANGED" -eq 1 ]; then
      run_gate "theme sheet feature" sh -c 'cargo clippy -p focusforge-gui --features theme-sheet --all-targets -- -D warnings \
                                && cargo nextest run -p focusforge-gui --features theme-sheet --test theme'
    else
      echo "SKIP theme sheet feature: no UI path or workspace input changed since the merge base"
    fi
  fi
  # Asks cargo for the builds the stages above made and compares the generated Slint files
  # with their budgets. Linux only: the sizes come from the .slint sources, not the OS.
  if [ "$(uname -s)" = Linux ]; then
    UI_SIZE_BUILDS="--build tests"
    [ "$QUICK" -eq 0 ] && [ "$UI_CHANGED" -eq 1 ] && UI_SIZE_BUILDS="--build tests --build theme-sheet"
    # shellcheck disable=SC2086
    run_gate "generated UI size" python3 tools/check-ui-size.py $UI_SIZE_BUILDS
  fi
  [ "$QUICK" -eq 1 ] || run_gate "rustdoc"        env RUSTDOCFLAGS="-D warnings" \
                              cargo doc --workspace --no-deps --document-private-items
  # Separate from `licenses` on purpose: an advisory is a fact about the world
  # that can turn red without this repository changing, so it must not be able
  # to block a commit through the pre-commit hook.
  [ "$QUICK" -eq 1 ] || run_gate "advisories"     tools/check-licenses.sh --advisories

  # Needs the mdbook and mdbook-i18n-helpers versions pinned in
  # .github/workflows/book.yml, and gettext; without them the book job in CI is
  # the only check.
  if ! command -v mdbook >/dev/null 2>&1; then
    echo "SKIP manual book: mdbook not on PATH (see MDBOOK_VERSION in .github/workflows/book.yml)"
  elif ! command -v mdbook-gettext >/dev/null 2>&1; then
    echo "SKIP manual book: mdbook-gettext not on PATH (install mdbook-i18n-helpers, see MDBOOK_I18N_HELPERS_VERSION in .github/workflows/book.yml)"
  elif ! command -v msgfmt >/dev/null 2>&1; then
    echo "SKIP manual book: msgfmt not on PATH (install gettext)"
  else
    run_gate "manual book"  tools/build-manual.sh
  fi

  runlog_join || true
fi

runlog_summary gate

if [ "$RUNLOG_FAILED" -eq 0 ] && [ -n "$CLEAN_TREE" ] && [ "$MODE" != static ] && [ "$NO_EXTRACTOR" -eq 0 ] \
  && [ -z "$(git status --porcelain)" ] && [ "$(git rev-parse 'HEAD^{tree}')" = "$CLEAN_TREE" ]; then
  rec_mode="$MODE"
  [ "$MODE" = full ] && { [ "$UI_CHANGED" -eq 0 ] || [ "${FOCUSFORGE_WITHOUT_LIGHTROOM:-}" = 1 ]; } && rec_mode=full-partial
  echo "$CLEAN_TREE $rec_mode $(date -u +%Y-%m-%dT%H:%M:%SZ)" >>"$GREEN_TREES"
fi
exit "$RUNLOG_FAILED"
