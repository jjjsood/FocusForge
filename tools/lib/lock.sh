#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Cross-process mutex for target/ and the GPU, shared by every checkout
# whose `target` points into the same cargo-target pool:
#
#   build  target/ and the binaries under it. Cargo already takes its own
#          exclusive lock on target/ during compilation, so two `cargo build`
#          calls from different checkouts already queue on each other. What
#          cargo's lock does NOT cover is a process invoking the already-built
#          binary directly (`target/debug/focusforge-cli ...`, the sanctioned
#          way to drive the CLI without re-linking) while another checkout's
#          `cargo build`/`clippy`/`test` relinks that exact file underneath
#          it -- the stale-binary race ("unexpected argument" from a binary
#          that was mid-overwrite, not a real code bug).
#   gpu    the one physical GPU. Cargo's target/ lock is released once
#          compilation finishes; the actual test/binary EXECUTION that follows
#          runs unlocked, so two checkouts each driving a GPU-touching run
#          (`cargo test --features gpu-tests`, `focusforge-cli stack|align|fuse`,
#          a GUI launch) at the same time compete for the same VRAM and can
#          OOM-kill each other.
#
# Usage (sourced):
#   . tools/lib/lock.sh
#   with_lock build -- cargo build --workspace --all-targets
#   with_lock gpu   -- cargo test --features gpu-tests -- --test-threads=1
#
# tools/with-lock.sh is the command-line front end for a raw shell command
# that isn't already going through a script that sources this.
#
# Never wrap a script that already takes a lock itself (check-all.sh takes
# the build lock once for the whole run) in with-lock.sh again from the outside -- the
# outer call holds the lock for the whole run, so the inner call asks for a
# lock its own ancestor holds. The held-resource marker refuses that shape;
# FF_LOCK_TIMEOUT (default 1800s) bounds other waits.
#
# One lock per resource; a command that compiles and executes holds it for both.
#
# The build lock is per target directory: checkouts with separate targets
# build side by side. With flock, a build also takes one of the machine-wide
# build slots (default 1: one build at a time), and only while used RAM (MemTotal minus
# MemAvailable) is below FF_BUILD_RAM_CAP_GB (default 40, 0 disables). Slot
# waiters queue in arrival order, except that builds of the priority target
# go first. `slots=N` and `priority=<target>` in build.conf in the lock
# directory set both; FF_BUILD_SLOTS and FF_BUILD_PRIORITY override it.
#
# FF_LOCK_TARGET names the target directory by path when the cwd has no `target`
# symlink. Off by default: FF_BUILD_MEM_MAX_GB above 0 caps a build's memory in
# a systemd scope (no swap), FF_LOCK_ON_CHANGE is a shell command run with the
# lock directory as $1 when a slot waiter queues, takes, gives up or frees a slot.
#
# Without flock (or below Bash 4) the command runs unlocked, with a line on
# stderr saying so.

# The lock directory has to be the ONE physical location every checkout's
# `target` symlink points into. Walk up from the resolved link to the
# `cargo-target` directory itself (not into a pool slot below it), then use
# its containing Git checkout when present. Non-Git pools keep `.locks` next
# to the pool. A non-empty FF_LOCK_DIR names the lock directory and skips the
# derivation; build.conf, the build queue and quiet mode follow it.
_lock_dir() {
  [ -n "${FF_LOCK_DIR:-}" ] && { echo "$FF_LOCK_DIR"; return; }
  if [ -L target ]; then
    local p pool repo
    p="$(cd -P target && pwd)"
    for _ in 1 2 3; do
      [ "$(basename "$p")" = "cargo-target" ] && break
      p="$(dirname "$p")"
    done
    pool="$(dirname "$p")"
    repo="$(
      env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE \
        git -C "$pool" rev-parse --show-toplevel 2>/dev/null
    )" || repo=""
    # Git for Windows answers with a drive-letter path; the shell's own paths are MSYS ones.
    if [ -n "$repo" ] && command -v cygpath >/dev/null 2>&1; then repo="$(cygpath -u "$repo")"; fi
    echo "${repo:-$pool}/.locks"
  else
    # No shared-target symlink -- most likely a plain checkout. A local
    # .locks/ still makes the function safe to call, it just isn't shared
    # with anyone.
    echo "$(pwd -P)/.locks"
  fi
}

FF_LOCK_TIMEOUT="${FF_LOCK_TIMEOUT:-1800}"
FF_BUILD_RAM_CAP_GB="${FF_BUILD_RAM_CAP_GB:-40}"
FF_BUILD_MEM_MAX_GB="${FF_BUILD_MEM_MAX_GB:-0}"

# The target directory below `cargo-target/`, with `/` as `-`; empty without
# a `target` symlink, which keeps the plain `build.lock` name. A non-empty
# FF_LOCK_TARGET names the target directory by path instead of the symlink.
_lock_target_key() {
  local p
  if [ -n "${FF_LOCK_TARGET:-}" ]; then
    p="$(realpath -m "$FF_LOCK_TARGET")"
  else
    [ -L target ] || return 0
    p="$(cd -P target && pwd)"
  fi
  case "$p" in
    */cargo-target/*) p="${p##*/cargo-target/}" ;;
    *) p="$(basename "$p")" ;;
  esac
  printf '%s' "${p//\//-}"
}

# Used RAM in whole GiB; 0 where meminfo does not exist (FF_LOCK_MEMINFO lets the selftest fake it).
_lock_ram_used_gb() {
  local meminfo="${FF_LOCK_MEMINFO:-/proc/meminfo}"
  [ -r "$meminfo" ] || { echo 0; return; }
  awk '/^MemTotal:/ {t = $2} /^MemAvailable:/ {a = $2} END {print int((t - a) / 1048576)}' "$meminfo"
}

# _lock_conf <dir> <key>: last `key=value` of <dir>/build.conf, empty without one.
_lock_conf() {
  [ -r "$1/build.conf" ] || return 0
  sed -n "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*//p" "$1/build.conf" | tail -n 1 | tr -d '[:space:]'
}

# _lock_changed <dir>: when FF_LOCK_ON_CHANGE is set, run it as `bash -c` with
# <dir> as $1, in the background with every lock fd closed so it cannot extend
# a lock. Its failure never touches the lock.
_lock_changed() {
  [ -n "${FF_LOCK_ON_CHANGE:-}" ] || return 0
  (
    [ -z "${fd:-}" ] || exec {fd}>&-
    [ -z "${sfd:-}" ] || exec {sfd}>&-
    [ -z "${slot_fd:-}" ] || exec {slot_fd}>&-
    [ -z "${_lock_slot_fd:-}" ] || exec {_lock_slot_fd}>&-
    [ -z "${quiet_fd:-}" ] || exec {quiet_fd}>&-
    bash -c "$FF_LOCK_ON_CHANGE" _ "$1" || true
  ) </dev/null >/dev/null 2>&1 &
  disown 2>/dev/null || true
}

# _lock_queue <dir> <priority>: live waiter tickets (<arrival-ns>.<pid>.<target key>)
# in grant order -- the priority target (key P or P-*) first, then arrival.
# A ticket whose pid is gone is dropped.
# ponytail: liveness is `kill -0 pid`; a sourcing shell that survives an
# interrupted wait keeps its ticket until it exits.
_lock_queue() {
  local q="$1/build-queue" prio="$2" t pid key rank
  for t in "$q"/*; do
    [ -e "$t" ] || continue
    t="${t##*/}"
    pid="${t#*.}"
    pid="${pid%%.*}"
    kill -0 "$pid" 2>/dev/null || { rm -f "$q/$t"; continue; }
    key="${t#*.*.}"
    rank=1
    if [ -n "$prio" ] && { [ "$key" = "$prio" ] || [ "${key#"$prio"-}" != "$key" ]; }; then rank=0; fi
    printf '%s %s\n' "$rank" "$t"
  done | sort -k1,1n -k2,2n | cut -d' ' -f2
}

# _lock_take_slot <dir> <target key>: queue for one of the build slots and flock
# a free build-slot-N.lock once at the head of the queue and RAM is below the
# cap, polling until FF_LOCK_TIMEOUT. Slot count and priority target come from
# FF_BUILD_SLOTS / FF_BUILD_PRIORITY, else <dir>/build.conf (`slots=`,
# `priority=`), re-read every poll. Sets _lock_slot_fd.
_lock_take_slot() {
  local dir="$1" limit="${FF_LOCK_TIMEOUT%%.*}" start="$SECONDS" i sfd reason said="" slots prio ticket queue pos
  limit="${limit:-0}"
  mkdir -p "$dir/build-queue"
  ticket="$(date +%s%N).${BASHPID:-$$}.$2"
  : >"$dir/build-queue/$ticket"
  _lock_changed "$dir"
  while :; do
    slots="${FF_BUILD_SLOTS:-$(_lock_conf "$dir" slots)}"
    [[ "$slots" =~ ^[1-9][0-9]*$ ]] || slots=1
    prio="${FF_BUILD_PRIORITY-$(_lock_conf "$dir" priority)}"
    queue="$(_lock_queue "$dir" "$prio")"
    if [ "$(head -n 1 <<<"$queue")" != "$ticket" ]; then
      pos="$(grep -nxF "$ticket" <<<"$queue" | cut -d: -f1)"
      reason="queue position ${pos:-?}, behind earlier or priority builds"
    elif [ "$FF_BUILD_RAM_CAP_GB" -gt 0 ] && [ "$(_lock_ram_used_gb)" -ge "$FF_BUILD_RAM_CAP_GB" ]; then
      reason="used RAM at or above ${FF_BUILD_RAM_CAP_GB} GB"
    else
      for ((i = 1; i <= slots; i++)); do
        exec {sfd}>"$dir/build-slot-$i.lock"
        if flock -n "$sfd"; then
          _lock_slot_fd="$sfd"
          _lock_slot_owner="$dir/build-slot-$i.owner"
          printf '%s %s %s\n' "$2" "${BASHPID:-$$}" "$(date +%s)" >"$_lock_slot_owner"
          rm -f "$dir/build-queue/$ticket"
          _lock_changed "$dir"
          [ -z "$said" ] || echo ">>> got build slot $i after $((SECONDS - start))s -- running now" >&2
          return 0
        fi
        exec {sfd}>&-
        sfd=""
      done
      reason="all $slots build slots busy ($(cat "$dir"/build-slot-*.owner 2>/dev/null | cut -d' ' -f1 | paste -sd, -))"
    fi
    if [ $((SECONDS - start)) -ge "$limit" ]; then
      rm -f "$dir/build-queue/$ticket"
      _lock_changed "$dir"
      echo "with_lock: timed out after ${FF_LOCK_TIMEOUT}s waiting for a build slot ($reason)" >&2
      return 4
    fi
    # One line per change of reason, so a reader of the log sees where it stands.
    [ "$said" = "$reason" ] || { echo ">>> waiting for a build slot -- $reason (still waiting, do not restart)" >&2; said="$reason"; }
    sleep 1
  done
}

_lock_ppid() {  # _lock_ppid <pid>
  local stat rest ppid fields
  if [ -r "/proc/$1/stat" ]; then
    stat="$(cat "/proc/$1/stat" 2>/dev/null)" || return 1
    rest="${stat##*) }"
    read -r -a fields <<<"$rest"
    printf '%s' "${fields[1]:-}"
  else
    ppid="$(ps -o ppid= -p "$1" 2>/dev/null)" || return 1
    printf '%s' "${ppid//[[:space:]]/}"
  fi
}

_lock_is_ancestor() {  # _lock_is_ancestor <candidate-pid>
  local target="$1" pid="${BASHPID:-$$}" hop
  for ((hop = 0; hop < 64; hop++)); do
    [ "$pid" = "$target" ] && return 0
    [ "$pid" -le 1 ] && return 1
    pid="$(_lock_ppid "$pid")" || return 1
    [ -n "$pid" ] || return 1
  done
  return 1
}

_lock_is_held() {  # _lock_is_held <file>
  local held
  while IFS= read -r held; do
    [ -n "$held" ] && [ "$held" = "$1" ] && return 0
  done <<<"${FF_LOCK_HELD:-}"
  return 1
}

_lock_held_with() {  # _lock_held_with <file>
  if [ -n "${FF_LOCK_HELD:-}" ]; then
    printf '%s\n%s' "$FF_LOCK_HELD" "$1"
  else
    printf '%s' "$1"
  fi
}

_lock_owner_is_ancestor() {  # _lock_owner_is_ancestor <file>
  local holder ignored
  holder=""
  read -r holder ignored 2>/dev/null <"$1.owner" || [ -n "$holder" ] || return 1
  [ -n "$holder" ] && _lock_is_ancestor "$holder"
}

# Quiet mode: a measurer writes `pid epoch who reason` into quiet.owner and
# holds quiet.lock exclusively. While that pid lives, a command waits here;
# otherwise it holds quiet.lock shared while it runs, so the measurer starts
# only after running commands have ended. An ancestor's hold (FF_QUIET_PASS,
# its live pid) passes straight through. No timeout: the holder is alive.
_lock_quiet_gate() {  # _lock_quiet_gate <lock dir>
  local dir="$1" pid who reason said=""
  _lock_quiet_fd=""
  if [ -n "${FF_QUIET_PASS:-}" ] && kill -0 "$FF_QUIET_PASS" 2>/dev/null; then return 0; fi
  exec {_lock_quiet_fd}>>"$dir/quiet.lock"
  while :; do
    pid=""
    if [ -s "$dir/quiet.owner" ]; then read -r pid _ who reason <"$dir/quiet.owner" || true; fi
    if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
      if flock -n -s "$_lock_quiet_fd"; then
        [ -z "$said" ] || echo ">>> quiet mode ended -- running now" >&2
        return 0
      fi
    fi
    [ -n "$said" ] || { echo ">>> quiet mode -- ${who:-someone} is measuring (${reason:-no reason given}); this command starts when they finish (still waiting, do not restart)" >&2; said=1; }
    sleep 1
  done
}

# _lock_scope_prefix <command>: set _lock_wrap to the systemd-run prefix that
# caps the command's memory at FF_BUILD_MEM_MAX_GB with no swap, or leave it
# empty (cap off, a shell function, or no usable user systemd).
_lock_scope_prefix() {
  _lock_wrap=()
  [ "$FF_BUILD_MEM_MAX_GB" -gt 0 ] || return 0
  [ -n "$(type -P "$1")" ] && command -v systemd-run >/dev/null || return 0
  systemd-run --user --scope --quiet -- true 2>/dev/null || return 0
  _lock_wrap=(systemd-run --user --scope --quiet
    -p "MemoryMax=${FF_BUILD_MEM_MAX_GB}G" -p MemorySwapMax=0 --)
}

_with_flock() {  # _with_flock <resource> <file> <command...>
  local name="$1" f="$2" owner="$2.owner" fd status holder ignored held quiet_fd quiet_pass="${FF_QUIET_PASS:-}"
  local pid="${BASHPID:-$$}"
  shift 2
  _lock_quiet_gate "$(dirname "$f")"
  quiet_fd="$_lock_quiet_fd"
  [ -z "$quiet_fd" ] || quiet_pass="$pid"
  exec {fd}>"$f"
  if ! flock -n "$fd"; then
    holder=""
    read -r holder ignored 2>/dev/null <"$owner" || [ -n "$holder" ] || holder=""
    if [ -n "$holder" ] && _lock_is_ancestor "$holder"; then
      echo "with_lock: refusing to wait for the $name lock ($f) -- held by an ancestor of this process" >&2
      exec {fd}>&-
      [ -z "$quiet_fd" ] || exec {quiet_fd}>&-
      return 3
    fi
    echo ">>> waiting for the $name lock ($f) -- another process holds it (still waiting, do not restart)" >&2
    local waited="$SECONDS"
    if ! flock -w "$FF_LOCK_TIMEOUT" "$fd"; then
      echo "with_lock: timed out after ${FF_LOCK_TIMEOUT}s waiting for the $name lock ($f)" >&2
      exec {fd}>&-
      [ -z "$quiet_fd" ] || exec {quiet_fd}>&-
      return 4
    fi
    echo ">>> got the $name lock after $((SECONDS - waited))s -- running now" >&2
  fi
  printf '%s\n' "$pid" >"$owner"
  # A nested build under a held slot reuses it instead of queueing for another.
  local slot_fd="" slot_owner="" slot_held="${FF_BUILD_SLOT_HELD:-}" _lock_slot_owner="" _lock_wrap=()
  if [ "$name" = build ] && [ -z "$slot_held" ]; then
    if ! _lock_take_slot "$(dirname "$f")" "$(_lock_target_key)"; then
      rm -f "$owner"
      exec {fd}>&-
      [ -z "$quiet_fd" ] || exec {quiet_fd}>&-
      return 4
    fi
    slot_fd="$_lock_slot_fd"
    slot_owner="$_lock_slot_owner"
    slot_held=1
    _lock_scope_prefix "$1"
  fi
  held="$(_lock_held_with "$f")"
  # A signal closes the lock fds but leaves the owner records; clear them too.
  _lock_release() {
    rm -f "$owner" ${slot_owner:+"$slot_owner"}
    [ -z "$slot_fd" ] || exec {slot_fd}>&-
    exec {fd}>&-
    [ -z "$quiet_fd" ] || exec {quiet_fd}>&-
    [ -z "$slot_owner" ] || _lock_changed "$(dirname "$f")"
  }
  local saved_hup saved_int saved_term
  saved_hup="$(trap -p HUP)"
  saved_int="$(trap -p INT)"
  saved_term="$(trap -p TERM)"
  trap '_lock_release; trap - HUP INT TERM; return 129' HUP
  trap '_lock_release; trap - HUP INT TERM; return 130' INT
  trap '_lock_release; trap - HUP INT TERM; return 143' TERM
  # The command runs in a subshell with the lock fds closed, so a detached
  # descendant cannot hold the lock after this call returns.
  if (
    exec {fd}>&-
    [ -z "$slot_fd" ] || exec {slot_fd}>&-
    [ -z "$quiet_fd" ] || exec {quiet_fd}>&-
    FF_QUIET_PASS="$quiet_pass" FF_LOCK_HELD="$held" FF_BUILD_SLOT_HELD="$slot_held" \
      ${_lock_wrap[@]+"${_lock_wrap[@]}"} "$@"
  ); then
    status=0
  else
    status=$?
  fi
  eval "${saved_hup:-trap - HUP}"
  eval "${saved_int:-trap - INT}"
  eval "${saved_term:-trap - TERM}"
  _lock_release
  return "$status"
}

# with_lock <build|gpu> [--] <command> [args...]
# Blocks until the named lock is free (printing to stderr when it starts to
# wait, when the reason changes and when it gets its turn, so a wait reads as
# contention, not a hang), then runs
# the command while holding it. Exit code is the command's own, except 2 on a
# usage error, 3 refusing a self-deadlock, and 4 on an FF_LOCK_TIMEOUT wait
# that never got the lock. The command runs with every lock fd closed; HUP, INT
# and TERM remove the owner records and end the call with 129, 130 or 143.
#
with_lock() {
  local name="$1"
  shift
  case "$name" in
    build|gpu) ;;
    *)
      echo "with_lock: unknown lock '$name' (want build or gpu)" >&2
      return 2
      ;;
  esac
  [ "${1:-}" = "--" ] && shift
  [ "$#" -ge 1 ] || { echo "with_lock: need a command" >&2; return 2; }

  local dir
  dir="$(_lock_dir)"
  mkdir -p "$dir"
  dir="$(cd -P "$dir" && pwd)"
  local f="$dir/$name.lock" key
  if [ "$name" = build ]; then
    key="$(_lock_target_key)"
    [ -z "$key" ] || f="$dir/build-$key.lock"
  fi
  if _lock_owner_is_ancestor "$f"; then
    echo "with_lock: refusing to wait for the $name lock ($f) -- held by an ancestor of this process" >&2
    return 3
  fi
  if _lock_is_held "$f"; then
    echo "with_lock: refusing to wait for the $name lock ($f) -- held by an ancestor of this process" >&2
    return 3
  fi
  if command -v flock >/dev/null 2>&1 && [ "${BASH_VERSINFO[0]:-0}" -ge 4 ]; then
    _with_flock "$name" "$f" "$@"
  else
    echo "with_lock: flock unavailable; running $name unlocked" >&2
    FF_LOCK_HELD="$(_lock_held_with "$f")" "$@"
  fi
}
