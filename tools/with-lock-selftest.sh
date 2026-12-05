#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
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

run_lock() {  # run_lock <checkout> <backend> <timeout> <lock args...>
  local checkout="$1" backend="$2" timeout="$3"
  shift 3
  (
    cd "$checkout"
    FF_LOCK_BACKEND="$backend" FF_LOCK_TIMEOUT="$timeout" \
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
exercise_override_shares_lock() {  # exercise_override_shares_lock <flock|native>
  local backend="$1" repo="$TMP/override repo $1" plain="$TMP/override plain $1"
  local ready="$TMP/$1-override-ready" release="$TMP/$1-override-release" holder
  make_repo "$repo"
  make_link "$repo" "$repo/.pool/cargo-target/leaf"
  mkdir -p "$plain"

  rm -f "$ready" "$release"
  FF_LOCK_DIR="$repo/.locks" run_lock "$plain" "$backend" 5 gpu -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/$backend-override-holder.log" 2>&1 &
  holder=$!
  require_ready "$backend FF_LOCK_DIR holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "$backend FF_LOCK_DIR holder blocks a derived taker" 4 \
    run_lock "$repo" "$backend" 0.1 gpu -- true
  : >"$release"
  wait "$holder"

  rm -f "$ready" "$release"
  run_lock "$repo" "$backend" 5 gpu -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/$backend-derived-holder.log" 2>&1 &
  holder=$!
  require_ready "$backend derived holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  FF_LOCK_DIR="$repo/.locks" expect_status "$backend derived holder blocks an FF_LOCK_DIR taker" 4 \
    run_lock "$plain" "$backend" 0.1 gpu -- true
  : >"$release"
  wait "$holder"

  local fresh="$TMP/fresh lock dir $backend/nested"
  FF_LOCK_DIR="$fresh" expect_status "$backend FF_LOCK_DIR creates a missing directory" 0 \
    run_lock "$plain" "$backend" 2 gpu -- true
  expect_status "$backend gpu.lock lands in FF_LOCK_DIR" 0 test -f "$fresh/gpu.lock"
}

exercise_backend() {  # exercise_backend <flock|native>
  local backend="$1" space="$TMP/lock space $1" ready="$TMP/$1-ready" release="$TMP/$1-release" holder out script
  mkdir -p "$space"

  expect_status "$backend child exit" 37 \
    run_lock "$space" "$backend" 2 build -- sh -c 'exit 37'

  if [ "$backend" = native ]; then
    script="$TMP/native shell child.sh"
    printf '%s\n' '#!/usr/bin/env bash' 'exit 23' >"$script"
    chmod +x "$script"
    expect_status "native shell script" 23 \
      run_lock "$space" "$backend" 2 build -- "$script"
    expect_status "native rejects nonfinite timeout" 2 \
      python3 "$REPO/tools/lib/native-lock.py" "$space/nonfinite.lock" nan -- true

    rm -f "$ready" "$TMP/native-escaped" "$TMP/native-contender"
    python3 "$REPO/tools/lib/native-lock.py" "$space/lifetime.lock" 5 -- \
      bash -c 'printf held >"$1"; sleep 1; [ ! -e "$2" ] || printf escaped >"$3"' \
      bash "$ready" "$TMP/native-contender" "$TMP/native-escaped" &
    holder=$!
    require_ready "native lifetime holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
    kill -KILL "$holder"
    wait "$holder" || true
    expect_status "native immediate contender" 0 \
      python3 "$REPO/tools/lib/native-lock.py" "$space/lifetime.lock" 2 -- touch "$TMP/native-contender"
    sleep 1.1
    if [ -f "$TMP/native-escaped" ]; then
      echo "FAIL [native holder death]: protected child outlived its lock holder" >&2
      FAIL=1
    else
      echo "ok   [native holder death terminates child]"
    fi
    expect_status "native killed holder releases" 0 \
      python3 "$REPO/tools/lib/native-lock.py" "$space/lifetime.lock" 2 -- true
    rm -f "$ready"
  fi

  rm -f "$release"
  run_lock "$space" "$backend" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/$backend-holder.log" 2>&1 &
  holder=$!
  require_ready "$backend contention holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "$backend timeout" 4 \
    run_lock "$space" "$backend" 0.1 build -- true
  : >"$release"
  wait "$holder"
  expect_status "$backend competing process" 0 \
    run_lock "$space" "$backend" 2 build -- true

  out="$(run_lock "$space" "$backend" 2 build -- \
    bash -c '. "$1"; with_lock build -- true' -- "$LOCK_LIB" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'refusing to wait'; then
    echo "ok   [$backend nested acquisition]"
  else
    echo "FAIL [$backend nested acquisition]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual

  rm -f "$ready"
  run_lock "$space" "$backend" 5 build -- \
    sh -c 'printf held >"$1"; kill -KILL $$' sh "$ready" >"$TMP/$backend-killed.log" 2>&1 &
  holder=$!
  require_ready "$backend killed holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  wait "$holder" || true
  expect_status "$backend holder exit releases" 0 \
    run_lock "$space" "$backend" 2 build -- true
}

exercise_resource_identity() {
  local outer="$TMP/outer space" inner="$TMP/inner space" alias out actual cycle nested backend
  mkdir -p "$outer" "$inner"

  expect_status "same name different lock directory" 0 \
    run_lock "$outer" native 2 build -- \
      bash -c 'cd "$2"; . "$1"; with_lock build -- true' -- "$LOCK_LIB" "$inner"

  cycle="$TMP/lock cycle.sh"
  nested="$TMP/lock cycle nested.sh"
  printf '%s\n' '#!/usr/bin/env bash' '. "$1"' 'with_lock gpu -- bash "$2" "$1"' >"$cycle"
  printf '%s\n' '#!/usr/bin/env bash' '. "$1"' 'with_lock build -- true' >"$nested"
  chmod +x "$cycle" "$nested"
  out="$(run_lock "$outer" native 2 build -- bash "$cycle" "$LOCK_LIB" "$nested" 2>&1)" || actual=$?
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
  out="$(run_lock "$outer" native 2 build -- \
    bash -c 'cd "$2"; . "$1"; with_lock build -- true' -- "$LOCK_LIB" "$alias" 2>&1)" || actual=$?
  actual="${actual:-0}"
  if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'refusing to wait'; then
    echo "ok   [same directory symlink nested]"
  else
    echo "FAIL [same directory symlink nested]: exit $actual: $out" >&2
    FAIL=1
  fi
  unset actual

  for backend in native; do
    if [ "$backend" = flock ] && ! command -v flock >/dev/null 2>&1; then
      continue
    fi
    if [ "$windows" = 1 ]; then
      # The native holder's process id is a Windows one, which the MSYS process table cannot walk;
      # the nested cases above cover the same refusal through the held-lock marker.
      echo "skip [$backend owner ancestor]: not detectable by process id on Windows"
      continue
    fi
    out="$(run_lock "$outer" "$backend" 2 build -- \
      bash -c 'unset FF_LOCK_HELD; . "$1"; with_lock build -- true' -- "$LOCK_LIB" 2>&1)" || actual=$?
    actual="${actual:-0}"
    if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'held by an ancestor'; then
      echo "ok   [$backend owner ancestor]"
    else
      echo "FAIL [$backend owner ancestor]: exit $actual: $out" >&2
      FAIL=1
    fi
    unset actual
  done
  if command -v flock >/dev/null 2>&1; then
    backend=flock
    out="$(run_lock "$outer" "$backend" 2 build -- \
      bash -c 'unset FF_LOCK_HELD; . "$1"; with_lock build -- true' -- "$LOCK_LIB" 2>&1)" || actual=$?
    actual="${actual:-0}"
    if [ "$actual" = 3 ] && printf '%s' "$out" | grep -q 'held by an ancestor'; then
      echo "ok   [$backend owner ancestor]"
    else
      echo "FAIL [$backend owner ancestor]: exit $actual: $out" >&2
      FAIL=1
    fi
    unset actual
  fi
}

exercise_owner_cleanup() {  # exercise_owner_cleanup <flock|native>
  local backend="$1" space="$TMP/owner cleanup $1" ready="$TMP/owner-ready-$1" release="$TMP/owner-release-$1" holder before after owner
  mkdir -p "$space"
  owner="$space/.locks/build.lock.owner"
  rm -f "$release"
  run_lock "$space" "$backend" 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/owner-holder.log" 2>&1 &
  holder=$!
  require_ready "$backend owner holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  before="$(cat "$owner")"
  expect_status "native timeout preserves foreign owner" 4 \
    run_lock "$space" native 0.1 build -- true
  after="$(cat "$owner" 2>/dev/null || true)"
  if [ "$after" = "$before" ]; then
    echo "ok   [foreign owner retained]"
  else
    echo "FAIL [foreign owner retained]: expected $before, got $after" >&2
    FAIL=1
  fi
  : >"$release"
  wait "$holder"
  expect_status "native owner cleanup" 0 \
    run_lock "$space" native 2 build -- true
  if [ ! -e "$owner" ]; then
    echo "ok   [native owner cleanup removed own marker]"
  else
    echo "FAIL [native owner cleanup removed own marker]: $owner remains" >&2
    FAIL=1
  fi
}

exercise_cleanup_handoff() {
  local space="$TMP/cleanup handoff" ready="$TMP/cleanup-handoff-ready" release="$TMP/cleanup-handoff-release" holder owner before after
  mkdir -p "$space"
  mkdir -p "$space/.locks"
  owner="$space/.locks/build.lock.owner"
  printf '%s\n' "stale old-token" >"$owner"
  rm -f "$release"
  run_lock "$space" native 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" \
    >"$TMP/cleanup-handoff-holder.log" 2>&1 &
  holder=$!
  require_ready "cleanup handoff holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  before="$(cat "$owner")"
  expect_status "native cleanup yields to successor" 4 \
    python3 "$REPO/tools/lib/native-lock.py" --cleanup "$space/.locks/build.lock" 0 "$owner" old-token
  after="$(cat "$owner" 2>/dev/null || true)"
  if [ "$after" = "$before" ] && kill -0 "$holder" 2>/dev/null; then
    echo "ok   [native successor owner retained]"
  else
    echo "FAIL [native successor owner retained]: owner changed or holder exited" >&2
    FAIL=1
  fi
  : >"$release"
  wait "$holder"
  if [ ! -e "$owner" ]; then
    echo "ok   [native successor cleanup]"
  else
    echo "FAIL [native successor cleanup]: $owner remains" >&2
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
  run_lock "$pool/a" flock 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  require_ready "slot holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "default slot queues separate target" 4 run_lock "$pool/b" flock 0 build -- true
  FF_BUILD_SLOTS=2 expect_status "two slots build separate targets alongside" 0 run_lock "$pool/b" flock 0 build -- true
  : >"$release"
  wait "$holder"
  printf 'MemTotal: %s kB\nMemAvailable: %s kB\n' 62914560 10485760 >"$meminfo"
  FF_LOCK_MEMINFO="$meminfo" FF_BUILD_RAM_CAP_GB=50 \
    expect_status "RAM cap queues build" 4 run_lock "$pool/b" flock 0 build -- true
  FF_LOCK_MEMINFO="$meminfo" FF_BUILD_RAM_CAP_GB=51 \
    expect_status "RAM below cap builds" 0 run_lock "$pool/b" flock 0 build -- true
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
  run_lock "$pool/a" flock 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  wait_ready "queue holder" "$holder" "$ready" >&2 || { reap_holder "$holder"; return; }
  for w in "$3" "$4"; do
    run_lock "$pool/$w" flock 10 build -- sh -c 'echo "$1" >>"$2"' sh "$w" "$TMP/order" >/dev/null 2>&1 &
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
  run_lock "$pool/a" flock 5 build -- sh -c "$HOLD_UNTIL_RELEASED" sh "$ready" "$release" >/dev/null 2>&1 &
  holder=$!
  require_ready "conf slot holder" "$holder" "$ready" || { reap_holder "$holder"; return; }
  expect_status "build.conf slots=2 builds separate targets alongside" 0 run_lock "$pool/b" flock 0 build -- true
  : >"$release"
  wait "$holder"
  : >"$pool/.locks/build.conf"
  sh -c true &
  dead=$!
  wait "$dead"
  : >"$pool/.locks/build-queue/1.$dead.x"
  expect_status "a dead waiter's ticket does not block the queue" 0 run_lock "$pool/b" flock 0 build -- true
}

# A live quiet.owner holds a command back until its pid is gone; a command that
# is already running keeps quiet.lock shared, so an exclusive taker waits for it.
exercise_quiet_mode() {
  local checkout="$TMP/quiet" holder waiter
  mkdir -p "$checkout/.locks"
  sleep 30 &
  holder=$!
  echo "$holder 0 tester latency" >"$checkout/.locks/quiet.owner"
  run_lock "$checkout" flock 5 build -- touch "$checkout/ran" 2>"$checkout/err" &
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
  run_lock "$checkout" flock 5 build -- sleep 1.5 &
  waiter=$!
  sleep 0.5
  expect_status "a running command keeps quiet.lock shared" 1 flock -n "$checkout/.locks/quiet.lock" true
  wait "$waiter"
  expect_status "quiet.lock is free after the command" 0 flock -n "$checkout/.locks/quiet.lock" true
}

if command -v flock >/dev/null 2>&1; then
  exercise_backend flock
  exercise_override_shares_lock flock
  exercise_build_slots
  exercise_quiet_mode
fi
if [ ! -x "$REPO/tools/lib/native-lock.py" ]; then
  echo "FAIL [native helper]: tools/lib/native-lock.py is not executable" >&2
  FAIL=1
fi
exercise_backend native
exercise_override_shares_lock native
mkdir -p "$TMP/auto native"
expect_status "auto native without flock" 0 \
  run_lock_without_flock "$TMP/auto native" 2 build -- bash -c 'exit 0'
exercise_resource_identity
exercise_owner_cleanup native
if command -v flock >/dev/null 2>&1; then
  exercise_owner_cleanup flock
fi
exercise_cleanup_handoff
exercise_readiness_failure
exercise_live_holder_timeout

[ "$FAIL" -eq 0 ] || exit 1
echo "OK: lock directory selftest"
