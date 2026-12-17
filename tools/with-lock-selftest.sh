#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Isolated checks for the lock directory and exclusion behavior.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LOCK_LIB="$REPO/tools/lib/lock.sh"
# Physical path: the lock pool path is canonical, and mktemp may return a symlinked prefix (macOS /var).
TMP="$(cd -P "$(mktemp -d)" && pwd)"
trap 'rm -rf "$TMP"' EXIT

FAIL=0
# The host's real RAM use and a caller's slot settings must not queue these cases; exercise_build_slots fakes them.
export FF_BUILD_RAM_CAP_GB=0
unset FF_BUILD_SLOTS FF_BUILD_PRIORITY
# Run inside a gate's own hold, the cases would reuse its lock, slot and quiet pass instead of taking theirs.
unset FF_LOCK_HELD FF_BUILD_SLOT_HELD FF_QUIET_PASS
# A caller's lock directory would send every case to the real shared locks; cases set it themselves.
unset FF_LOCK_DIR

lock_dir() {
  local checkout="$1"
  (
    cd "$checkout"
    # shellcheck source=lib/lock.sh
    . "$LOCK_LIB"
    _lock_dir
  )
}

compare_dir() {  # compare_dir <name> <expected> <actual>
  if [ "$3" = "$2" ]; then
    echo "ok   [$1]"
  else
    echo "FAIL [$1]: expected $2, got $3" >&2
    FAIL=1
  fi
}

# Checks the derived directory, that an empty FF_LOCK_DIR keeps it, and that a set one replaces it.
expect_dir() {
  local name="$1" checkout="$2" expected="$3" override="$TMP/override lock dir"
  compare_dir "$name" "$expected" "$(lock_dir "$checkout")"
  compare_dir "$name, empty FF_LOCK_DIR" "$expected" "$(FF_LOCK_DIR='' lock_dir "$checkout")"
  compare_dir "$name, FF_LOCK_DIR set" "$override" "$(FF_LOCK_DIR="$override" lock_dir "$checkout")"
}

make_repo() {
  local dir="$1"
  mkdir -p "$dir"
  (
    unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
    git -C "$dir" init -q
  )
}

make_link() {
  local checkout="$1" target="$2"
  mkdir -p "$target"
  ln -s "$target" "$checkout/target"
}

repo="$TMP/repository with spaces"
make_repo "$repo"

make_link "$repo" "$repo/.pool-one/cargo-target/direct"
expect_dir "hidden pool direct" "$repo" "$repo/.locks"

rm "$repo/target"
make_link "$repo" "$repo/.pool-two/cargo-target/slot/leaf"
expect_dir "hidden pool nested" "$repo" "$repo/.locks"

other="$TMP/other repository"
make_repo "$other"
rm "$repo/target"
make_link "$repo" "$repo/.pool-one/cargo-target/hook"
GIT_DIR="$other/.git" GIT_WORK_TREE="$other" GIT_INDEX_FILE="$other/.git/index" \
  expect_dir "hidden pool ignores inherited Git context" "$repo" "$repo/.locks"

plain="$TMP/plain checkout"
mkdir -p "$plain"
expect_dir "plain checkout" "$plain" "$plain/.locks"

plain_alias="$TMP/plain checkout alias"
ln -s "$plain" "$plain_alias"
expect_dir "plain checkout alias" "$plain_alias" "$plain/.locks"

shared="$TMP/shared pool"
plain_link="$TMP/plain linked checkout"
mkdir -p "$plain_link"
make_link "$plain_link" "$shared/cargo-target/slot/leaf"
expect_dir "non-Git pool" "$plain_link" "$shared/.locks"

run_lock() {  # run_lock <checkout> <timeout> <lock args...>
  local checkout="$1" timeout="$2"
  shift 2
  (
    cd "$checkout"
    FF_LOCK_TIMEOUT="$timeout" \
      bash -c '. "$1"; shift; with_lock "$@"' -- "$LOCK_LIB" "$@"
  )
}

wait_ready() {  # wait_ready <holder name> <pid> <ready path>
  local name="$1" holder="$2" ready="$3" deadline=$((SECONDS + 2))
  while [ ! -f "$ready" ]; do
    if ! kill -0 "$holder" 2>/dev/null; then
      echo "$name exited before readiness" >&2
      return 1
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "$name did not signal readiness within 2 seconds" >&2
      return 1
    fi
    sleep 0.02
  done
}

# A holder command: signals readiness through $1, then lives until $2 exists (bounded to about 10 s).
HOLD_UNTIL_RELEASED='printf held >"$1"; n=0; while [ ! -e "$2" ] && [ "$n" -lt 500 ]; do sleep 0.02; n=$((n + 1)); done'

wait_tickets() {  # wait_tickets <queue dir> <count>: until that many waiters are queued
  local queue="$1" want="$2" deadline=$((SECONDS + 10))
  while [ "$(find "$queue" -type f 2>/dev/null | wc -l)" -lt "$want" ]; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "$want waiters did not queue within 10 seconds" >&2
      return 1
    fi
    sleep 0.02
  done
}

reap_holder() {  # reap_holder <pid>; only called for this selftest's children
  local holder="$1"
  kill -TERM "$holder" 2>/dev/null || true
  sleep 0.1
  kill -KILL "$holder" 2>/dev/null || true
  wait "$holder" 2>/dev/null || true
}

require_ready() {  # require_ready <holder name> <pid> <ready path>
  if wait_ready "$@"; then
    return 0
  fi
  echo "FAIL [$1]" >&2
  FAIL=1
  return 1
}

case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) windows=1 ;; *) windows=0 ;; esac

NO_FLOCK_PATH="$TMP/no-flock-bin"
if [ "$windows" = 1 ]; then
  # Git for Windows ships no flock, and a symlinked MSYS tool cannot start away from its DLLs.
  NO_FLOCK_PATH="$PATH"
else
  mkdir -p "$NO_FLOCK_PATH"
  for command in bash basename cat chmod dirname env git grep ln mkdir mktemp ps python3 rm sh sleep touch true; do
    # portability-exempt: not reached on Windows, which keeps the inherited PATH above
    ln -s "$(type -P "$command")" "$NO_FLOCK_PATH/$command"
  done
fi

run_lock_without_flock() {  # run_lock_without_flock <checkout> <timeout> <lock args...>
  local checkout="$1" timeout="$2"
  shift 2
  (
    cd "$checkout"
    PATH="$NO_FLOCK_PATH" FF_LOCK_TIMEOUT="$timeout" \
      bash -c '. "$1"; shift; with_lock "$@"' -- "$LOCK_LIB" "$@"
  )
}

expect_status() {  # expect_status <name> <expected> <command...>
  local name="$1" expected="$2" actual
  shift 2
  set +e
  "$@"
  actual=$?
  set -e
  if [ "$actual" = "$expected" ]; then
    echo "ok   [$name]"
  else
    echo "FAIL [$name]: expected exit $expected, got $actual" >&2
    FAIL=1
  fi
}

# A plain checkout naming a linked checkout's derived directory through FF_LOCK_DIR
# shares its gpu lock in both directions; a missing FF_LOCK_DIR is created.
exercise_override_shares_lock() {
  local repo="$TMP/override repo" plain="$TMP/override plain"
  local ready="$TMP/override-ready" release="$TMP/override-release" holder
  make_repo "$repo"
  make_link "$repo" "$repo/.pool/cargo-target/leaf"
  mkdir -p "$plain"

  rm -f "$ready" "$release"
  FF_LOCK_DIR="$repo/.locks" run_lock "$plain" 5 gpu -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/override-holder.log" 2>&1 &
  holder=$!
  require_ready "FF_LOCK_DIR holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "FF_LOCK_DIR holder blocks a derived taker" 4 \
    run_lock "$repo" 1 gpu -- true
  : >"$release"
  wait "$holder"

  rm -f "$ready" "$release"
  run_lock "$repo" 5 gpu -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/derived-holder.log" 2>&1 &
  holder=$!
  require_ready "derived holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  FF_LOCK_DIR="$repo/.locks" expect_status "derived holder blocks an FF_LOCK_DIR taker" 4 \
    run_lock "$plain" 1 gpu -- true
  : >"$release"
  wait "$holder"

  local fresh="$TMP/fresh lock dir/nested"
  FF_LOCK_DIR="$fresh" expect_status "FF_LOCK_DIR creates a missing directory" 0 \
    run_lock "$plain" 2 gpu -- true
  expect_status "gpu.lock lands in FF_LOCK_DIR" 0 test -f "$fresh/gpu.lock"
}

exercise_lock_basics() {
  local space="$TMP/lock space" ready="$TMP/ready" release="$TMP/release" holder out
  mkdir -p "$space"

  expect_status "child exit" 37 \
    run_lock "$space" 2 build -- sh -c 'exit 37'

  rm -f "$release"
  run_lock "$space" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/holder.log" 2>&1 &
  holder=$!
  require_ready "contention holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "timeout" 4 \
    run_lock "$space" 1 build -- true
  : >"$release"
  wait "$holder"
  expect_status "competing process" 0 \
    run_lock "$space" 2 build -- true

  out="$(run_lock "$space" 2 build -- \
    bash -c '. "$1"; with_lock build -- true' -- "$LOCK_LIB" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'refusing to wait'; then
    echo "ok   [nested acquisition]"
  else
    echo "FAIL [nested acquisition]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual

  rm -f "$ready"
  run_lock "$space" 5 build -- \
    sh -c 'printf held >"$1"; kill -KILL $$' sh "$ready" >"$TMP/killed.log" 2>&1 &
  holder=$!
  require_ready "killed holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  wait "$holder" || true
  expect_status "holder exit releases" 0 \
    run_lock "$space" 2 build -- true
}

exercise_resource_identity() {
  local outer="$TMP/outer space" inner="$TMP/inner space" alias out actual cycle nested
  mkdir -p "$outer" "$inner"

  expect_status "same name different lock directory" 0 \
    run_lock "$outer" 2 build -- \
      bash -c 'cd "$2"; . "$1"; with_lock build -- true' -- "$LOCK_LIB" "$inner"

  cycle="$TMP/lock cycle.sh"
  nested="$TMP/lock cycle nested.sh"
  printf '%s\n' '#!/usr/bin/env bash' '. "$1"' 'with_lock gpu -- bash "$2" "$1"' >"$cycle"
  printf '%s\n' '#!/usr/bin/env bash' '. "$1"' 'with_lock build -- true' >"$nested"
  chmod +x "$cycle" "$nested"
  out="$(run_lock "$outer" 2 build -- bash "$cycle" "$LOCK_LIB" "$nested" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'refusing to wait'; then
    echo "ok   [build gpu build nested cycle]"
  else
    echo "FAIL [build gpu build nested cycle]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual

  alias="$TMP/outer alias"
  ln -s "$outer" "$alias"
  out="$(run_lock "$outer" 2 build -- \
    bash -c 'cd "$2"; . "$1"; with_lock build -- true' -- "$LOCK_LIB" "$alias" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'refusing to wait'; then
    echo "ok   [same directory symlink nested]"
  else
    echo "FAIL [same directory symlink nested]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual

  out="$(run_lock "$outer" 2 build -- \
    bash -c 'unset FF_LOCK_HELD; . "$1"; with_lock build -- true' -- "$LOCK_LIB" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'held by an ancestor'; then
    echo "ok   [owner ancestor]"
  else
    echo "FAIL [owner ancestor]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual
}

exercise_owner_cleanup() {
  local space="$TMP/owner cleanup" ready="$TMP/owner-ready" release="$TMP/owner-release" holder before after owner
  mkdir -p "$space"
  owner="$space/.locks/build.lock.owner"
  rm -f "$release"
  run_lock "$space" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/owner-holder.log" 2>&1 &
  holder=$!
  require_ready "owner holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  before="$(cat "$owner")"
  expect_status "timeout preserves foreign owner" 4 \
    run_lock "$space" 1 build -- true
  after="$(cat "$owner" 2>/dev/null || true)"
  if [ "$after" = "$before" ]; then
    echo "ok   [foreign owner retained]"
  else
    echo "FAIL [foreign owner retained]: expected $before, got $after" >&2
    FAIL=1
  fi
  : >"$release"
  wait "$holder"
  expect_status "owner cleanup" 0 \
    run_lock "$space" 2 build -- true
  if [ ! -e "$owner" ]; then
    echo "ok   [owner cleanup removed own marker]"
  else
    echo "FAIL [owner cleanup removed own marker]: $owner remains" >&2
    FAIL=1
  fi
}

# Without flock the command still runs: its status comes back and one stderr line says it ran unlocked.
exercise_unlocked() {
  local space="$TMP/unlocked" err="$TMP/unlocked.err"
  mkdir -p "$space"
  expect_status "no flock runs the command unlocked" 7 \
    run_lock_without_flock "$space" 2 build -- sh -c 'exit 7' 2>"$err"
  if [ "$(wc -l <"$err")" -eq 1 ] && grep -q '^with_lock: flock unavailable; running build unlocked$' "$err"; then
    echo "ok   [no flock says so once]"
  else
    echo "FAIL [no flock says so once]: $(cat "$err")" >&2
    FAIL=1
  fi
}

exercise_readiness_failure() {
  local ready="$TMP/never-ready" holder
  bash -c 'exit 7' &
  holder=$!
  if wait_ready "intentional failed holder" "$holder" "$ready"; then
    echo "FAIL [failed holder readiness]" >&2
    FAIL=1
  else
    echo "ok   [failed holder readiness]"
  fi
  wait "$holder" || true
}

exercise_live_holder_timeout() {
  local ready="$TMP/live-never-ready" holder started elapsed
  bash -c 'sleep 60' &
  holder=$!
  started=$SECONDS
  if wait_ready "intentional live holder" "$holder" "$ready"; then
    echo "FAIL [live holder readiness]" >&2
    FAIL=1
  else
    elapsed=$((SECONDS - started))
    if [ "$elapsed" -le 3 ]; then
      echo "ok   [live holder readiness]"
    else
      echo "FAIL [live holder readiness]: returned after ${elapsed}s" >&2
      FAIL=1
    fi
  fi
  reap_holder "$holder"
}

# One build slot by default queues separate targets; two slots let them build side by side; the RAM cap queues too.
exercise_build_slots() {
  local pool="$TMP/slot pool" ready="$TMP/slot-ready" release="$TMP/slot-release" meminfo="$TMP/meminfo" holder
  mkdir -p "$pool/a" "$pool/b"
  make_link "$pool/a" "$pool/cargo-target/a"
  make_link "$pool/b" "$pool/cargo-target/b"
  rm -f "$release"
  run_lock "$pool/a" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  require_ready "slot holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "default slot queues separate target" 4 run_lock "$pool/b" 0 build -- true
  FF_BUILD_SLOTS=2 expect_status "two slots build separate targets alongside" 0 run_lock "$pool/b" 0 build -- true
  : >"$release"
  wait "$holder"
  printf 'MemTotal: %s kB\nMemAvailable: %s kB\n' 62914560 10485760 >"$meminfo"
  FF_LOCK_MEMINFO="$meminfo" FF_BUILD_RAM_CAP_GB=50 \
    expect_status "RAM cap queues build" 4 run_lock "$pool/b" 0 build -- true
  FF_LOCK_MEMINFO="$meminfo" FF_BUILD_RAM_CAP_GB=51 \
    expect_status "RAM below cap builds" 0 run_lock "$pool/b" 0 build -- true
  exercise_build_queue "$pool"
}

# Slot waiters queue in arrival order; the build.conf priority target and its
# sub-targets go first; build.conf sets the slot count; a dead waiter is skipped.
queue_order() {  # queue_order <pool> <build.conf> <first> <second>
  local pool="$1" ready="$TMP/queue-ready" release="$TMP/queue-release" holder w pids=()
  printf '%s' "$2" >"$pool/.locks/build.conf"
  rm -f "$ready" "$release" "$TMP/order"
  mkdir -p "$pool/$3" "$pool/$4"
  [ -L "$pool/$3/target" ] || make_link "$pool/$3" "$pool/cargo-target/$3"
  [ -L "$pool/$4/target" ] || make_link "$pool/$4" "$pool/cargo-target/$4"
  run_lock "$pool/a" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  wait_ready "queue holder" "$holder" "$ready" >&2 || { reap_holder "$holder"; return; }
  for w in "$3" "$4"; do
    run_lock "$pool/$w" 10 build -- sh -c 'echo "$1" >>"$2"' sh "$w" "$TMP/order" >/dev/null 2>&1 &
    pids+=("$!")
    # A waiter's ticket exists once it queues; the next one must arrive after it.
    wait_tickets "$pool/.locks/build-queue" "${#pids[@]}" >&2 || break
  done
  : >"$release"
  wait "$holder" "${pids[@]}"
  tr -d '\n' <"$TMP/order"
}

expect_order() {  # expect_order <name> <wanted> <queue_order args...>
  local name="$1" wanted="$2" got
  shift 2
  got="$(queue_order "$@")"
  if [ "$got" = "$wanted" ]; then
    echo "ok   [$name]"
  else
    echo "FAIL [$name]: order $got, wanted $wanted" >&2
    FAIL=1
  fi
}

exercise_build_queue() {  # exercise_build_queue <pool>
  local pool="$1" ready="$TMP/queue-ready" release="$TMP/queue-conf-release" holder dead
  rm -f "$pool/.locks/build.conf"
  expect_status "no build.conf builds under set -euo pipefail" 0 \
    bash -c 'set -euo pipefail; cd "$1"; . "$2"; with_lock build -- true' -- "$pool/b" "$LOCK_LIB"
  expect_order "waiters get the slot in arrival order" bc "$pool" "" b c
  expect_order "priority target jumps the queue" cb "$pool" $'priority=c\n' b c
  expect_order "priority covers the target's sub-targets" c-xb "$pool" $'priority=c\n' b c-x
  printf 'slots=2\n' >"$pool/.locks/build.conf"
  rm -f "$ready" "$release"
  run_lock "$pool/a" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  require_ready "conf slot holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "build.conf slots=2 builds separate targets alongside" 0 run_lock "$pool/b" 0 build -- true
  : >"$release"
  wait "$holder"
  : >"$pool/.locks/build.conf"
  sh -c true &
  dead=$!
  wait "$dead"
  : >"$pool/.locks/build-queue/1.$dead.x"
  expect_status "a dead waiter's ticket does not block the queue" 0 run_lock "$pool/b" 0 build -- true
}

# A live quiet.owner holds a command back until its pid is gone; a command that
# is already running keeps quiet.lock shared, so an exclusive taker waits for it.
exercise_quiet_mode() {
  local checkout="$TMP/quiet" holder waiter
  mkdir -p "$checkout/.locks"
  sleep 30 &
  holder=$!
  echo "$holder 0 tester latency" >"$checkout/.locks/quiet.owner"
  run_lock "$checkout" 5 build -- touch "$checkout/ran" 2>"$checkout/err" &
  waiter=$!
  sleep 1.5
  if [ -e "$checkout/ran" ] || ! grep -q "quiet mode -- tester is measuring (latency)" "$checkout/err"; then
    echo "FAIL [quiet mode holds a command back]" >&2
    FAIL=1
  else
    echo "ok   [quiet mode holds a command back]"
  fi
  kill "$holder"
  wait "$holder" 2>/dev/null || true
  wait "$waiter" || true
  expect_status "command runs once the quiet holder is gone" 0 test -e "$checkout/ran"
  run_lock "$checkout" 5 build -- sleep 1.5 &
  waiter=$!
  sleep 0.5
  expect_status "a running command keeps quiet.lock shared" 1 flock -n "$checkout/.locks/quiet.lock" true
  wait "$waiter"
  expect_status "quiet.lock is free after the command" 0 flock -n "$checkout/.locks/quiet.lock" true
}

# FF_LOCK_TARGET names the target directory by path, so a caller with no `target` symlink gets a per-target build lock.
exercise_lock_target() {
  local locks="$TMP/lt locks" plain="$TMP/lt plain"
  mkdir -p "$plain"
  FF_LOCK_DIR="$locks" FF_LOCK_TARGET="$TMP/lt pool/cargo-target/leaf" \
    expect_status "FF_LOCK_TARGET builds with no target symlink" 0 run_lock "$plain" 2 build -- true
  expect_status "FF_LOCK_TARGET names the build lock after the target" 0 test -f "$locks/build-leaf.lock"
}

# FF_BUILD_MEM_MAX_GB caps the command's cgroup; 0 runs it uncapped.
exercise_memory_cap() {
  local plain="$TMP/cap plain" got
  # portability-exempt: only run where systemd-run exists, see the skip below
  local read_cap='cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max"'
  mkdir -p "$plain"
  if ! command -v systemd-run >/dev/null 2>&1 || ! systemd-run --user --scope --quiet -- true 2>/dev/null; then
    echo "skip [memory cap]: no user systemd"
    return
  fi
  got="$(FF_BUILD_MEM_MAX_GB=1 run_lock "$plain" 5 build -- sh -c "$read_cap" 2>/dev/null)" || true
  compare_dir "FF_BUILD_MEM_MAX_GB=1 caps memory.max" 1073741824 "$got"
  got="$(FF_BUILD_MEM_MAX_GB=0 run_lock "$plain" 5 build -- sh -c "$read_cap" 2>/dev/null)" || true
  if [ "$got" != 1073741824 ]; then
    echo "ok   [FF_BUILD_MEM_MAX_GB=0 runs uncapped]"
  else
    echo "FAIL [FF_BUILD_MEM_MAX_GB=0 runs uncapped]: memory.max $got" >&2
    FAIL=1
  fi
}

wait_lines() {  # wait_lines <file> <count>: until the file has that many lines
  local file="$1" want="$2" deadline=$((SECONDS + 10))
  while [ "$(wc -l <"$file" 2>/dev/null || echo 0)" -lt "$want" ]; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "$file did not reach $want lines within 10 seconds" >&2
      return 1
    fi
    sleep 0.02
  done
}

# FF_LOCK_ON_CHANGE runs with the lock directory as $1 when a waiter queues, a slot is
# granted, a waiter gives up and a slot is released; its failure never touches the lock.
exercise_on_change() {
  local pool="$TMP/change pool" locks="$TMP/change locks" log="$TMP/change.log"
  local ready="$TMP/change-ready" release="$TMP/change-release" holder
  local hook="printf '%s\\n' \"\$1\" >>'$log'"
  mkdir -p "$pool/a" "$pool/b"
  make_link "$pool/a" "$pool/cargo-target/a"
  make_link "$pool/b" "$pool/cargo-target/b"
  : >"$log"
  rm -f "$ready" "$release"
  export FF_LOCK_DIR="$locks"
  FF_LOCK_ON_CHANGE="$hook" run_lock "$pool/a" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >/dev/null 2>&1 &
  holder=$!
  require_ready "change holder" "$holder" "$ready" || { reap_holder "$holder"; unset FF_LOCK_DIR; return; }
  wait_lines "$log" 2 || FAIL=1
  FF_LOCK_ON_CHANGE="$hook" expect_status "busy slot times out with the change command set" 4 \
    run_lock "$pool/b" 0 build -- true
  if wait_lines "$log" 4; then
    echo "ok   [change command runs on queue, grant and give-up]"
  else
    echo "FAIL [change command runs on queue, grant and give-up]: $(wc -l <"$log") lines" >&2
    FAIL=1
  fi
  : >"$release"
  wait "$holder"
  if wait_lines "$log" 5 && [ "$(sort -u "$log")" = "$(realpath "$locks")" ]; then
    echo "ok   [change command runs on release with the lock directory as \$1]"
  else
    echo "FAIL [change command runs on release with the lock directory as \$1]: $(cat "$log")" >&2
    FAIL=1
  fi
  FF_LOCK_ON_CHANGE="exit 9" expect_status "a failing change command leaves the build alone" 0 \
    run_lock "$pool/a" 2 build -- true
  unset FF_LOCK_DIR
}

# A background process the command leaves behind does not hold the lock.
exercise_detached_child() {
  local space="$TMP/detached" pidfile="$TMP/detached.pid"
  mkdir -p "$space"
  expect_status "command starts a detached child" 0 \
    run_lock "$space" 2 build -- sh -c 'sleep 30 </dev/null >/dev/null 2>&1 & echo $! >"$1"' sh "$pidfile"
  expect_status "a detached child does not hold the lock" 0 run_lock "$space" 0 build -- true
  kill "$(cat "$pidfile")" 2>/dev/null || true
}

# A TERM during the wrapped command removes the owner record and exits 143.
exercise_term_cleanup() {
  local space="$TMP/term cleanup" ready="$TMP/term-ready" release="$TMP/term-release" holder owner
  mkdir -p "$space"
  owner="$space/.locks/build.lock.owner"
  rm -f "$ready" "$release"
  (
    cd "$space"
    FF_LOCK_TIMEOUT=5 exec bash -c '. "$1"; shift; with_lock "$@"' -- "$LOCK_LIB" \
      build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release"
  ) >/dev/null 2>&1 &
  holder=$!
  require_ready "term holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  kill -TERM "$holder"
  : >"$release"
  expect_status "TERM'd holder exits 143" 143 wait "$holder"
  expect_status "TERM'd holder leaves no owner record" 1 test -e "$owner"
}

# A background sibling in the same shell holds the lock without being an ancestor: waiting
# on it times out (exit 4) instead of being refused (exit 3).
exercise_background_sibling() {
  local space="$TMP/sibling" ready="$TMP/sibling-ready" release="$TMP/sibling-release"
  mkdir -p "$space"
  rm -f "$ready" "$release"
  expect_status "a background sibling is waited on, not refused" 4 \
    bash -c 'cd "$1"; export FF_LOCK_TIMEOUT=1; . "$2"
      with_lock build -- sh -c "$5" sh "$3" "$4" >/dev/null 2>&1 &
      h=$!; n=0
      while [ ! -e "$3" ] && [ "$n" -lt 200 ]; do sleep 0.05; n=$((n + 1)); done
      with_lock build -- true 2>/dev/null; s=$?
      : >"$4"; wait "$h"; exit "$s"' -- "$space" "$LOCK_LIB" "$ready" "$release" "$HOLD_UNTIL_RELEASED"
}

if command -v flock >/dev/null 2>&1; then
  exercise_lock_basics
  exercise_override_shares_lock
  exercise_build_slots
  exercise_quiet_mode
  exercise_resource_identity
  exercise_owner_cleanup
  exercise_lock_target
  exercise_memory_cap
  exercise_on_change
  exercise_detached_child
  exercise_term_cleanup
  exercise_background_sibling
fi
exercise_unlocked
exercise_readiness_failure
exercise_live_holder_timeout

[ "$FAIL" -eq 0 ] || exit 1
echo "OK: lock directory selftest"
