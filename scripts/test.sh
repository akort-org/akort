#!/usr/bin/env bash
# Runs the workspace tests fast and within fixed memory limits; `--help` explains it. Works with bash 3.2.
set -euo pipefail

readonly NEXTEST_VERSION=0.9.146
readonly MIN_FREE_KB=$((2 * 1024 * 1024))
readonly MAX_DEFAULT_CAP_MB=16384
readonly EXIT_TMP_LIMIT=3
readonly EXIT_MEMORY_LIMIT=4
readonly EXIT_NO_CAP=5

usage() {
  cat <<'EOF'
Usage: scripts/test.sh [--cargo] [arguments for `cargo nextest run`]

Builds the helper programs once, runs the workspace tests with cargo-nextest, then the doc tests.
  scripts/test.sh                       all tests
  scripts/test.sh -E 'test(coord_)'     some tests; `-p <package>` skips the rest of the workspace and the doc tests
  scripts/test.sh --cargo [arguments]   plain `cargo test`, which needs no nextest and is slower

The tests get their own temp folder, in memory where that is possible. It is deleted afterwards.
  AKORT_TEST_TMP_BASE    where to create it (default: /dev/shm, else /tmp)
  AKORT_TEST_TMP_LIMIT   stop the run when it holds more than this many MB (default: 4096)
  AKORT_TEST_MEMORY_MAX  Linux with systemd: memory cap of the whole run in MB, or `none`
                         (default: half of the machine, at most 16384)

Exit codes: that of the tests; 2 wrong use, 3 temp folder over its limit, 4 memory cap reached,
5 a test program was found outside the memory cap.
EOF
}

say() { printf 'test.sh: %s\n' "$*" >&2; }

die() {
  local code=$1
  shift
  say "$@"
  exit "$code"
}

gb() { LC_ALL=C awk -v kb="$1" 'BEGIN { if (kb < 1048576) printf "%d MB", kb / 1024; else printf "%.1f GB", kb / 1048576 }'; }

is_number() { case $1 in '' | *[!0-9]*) return 1 ;; esac; }

megabytes_from() {
  local name=$1 default=$2 value
  value=${!name:-$default}
  if ! is_number "$value" || [ "$value" -eq 0 ]; then
    die 2 "$name must be a whole number of MB, not '$value'"
  fi
  echo "$value"
}

# A zombie still answers `kill -0`, so its state is read too.
is_alive() {
  kill -0 "$1" 2>/dev/null || return 1
  case $(ps -o stat= -p "$1" 2>/dev/null) in '' | Z*) return 1 ;; esac
}

# The kernel kills one process at the cap; without this check the run would go on and report a strange failure.
reached_memory_cap() { [ -n "$1" ] && awk '$1 == "oom" && $2 > 0 { hit = 1 } END { exit !hit }' "$1/memory.events.local" 2>/dev/null; }

unit_group() {
  local group
  group=$(systemctl --user show -p ControlGroup --value "$unit" 2>/dev/null) || return 0
  if [ -n "$group" ] && [ -d "/sys/fs/cgroup$group" ]; then echo "/sys/fs/cgroup$group"; fi
}

kill_unit() { systemctl --user kill --signal=KILL "$1" 2>/dev/null; }

with_temp_folder() {
  ps axeww -o pid= -o command= | awk -v mark="TMPDIR=$1" '{ for (i = 2; i <= NF; i++) if ($i == mark) { print $1; next } }'
}

# What the scope holds, or without one the children of the run; plus what left both but has the run's own TMPDIR.
run_processes() {
  local group
  with_temp_folder "$tmp"
  if [ -n "$unit" ]; then
    group=$(unit_group)
    if [ -n "$group" ]; then find "$group" -name cgroup.procs -exec cat {} + 2>/dev/null || true; fi
    return
  fi
  ps -A -o pid= -o ppid= | awk -v root="$run_pid" '
    { parent[$1] = $2 }
    END { for (pid in parent) { p = pid; while (p != root && p in parent && p > 1) p = parent[p]; if (p == root) print pid } }'
}

free_kb() {
  local free available
  free=$(df -Pk "$1" | awk 'NR == 2 { print $4 }')
  if [ "$2" = memory ]; then
    available=$(awk '/^MemAvailable:/ { print $2 }' /proc/meminfo)
    if [ "$available" -lt "$free" ]; then free=$available; fi
  fi
  echo "$free"
}

used_kb() { { du -sk "$tmp" 2>/dev/null || true; } | awk '{ kb = $1 } END { print kb + 0 }'; }

remove_folder() {
  [ -d "$1" ] || return 0
  rm -rf "$1" 2>/dev/null && return 0
  # Tests may leave folders without write permission.
  chmod -R u+rwX "$1" 2>/dev/null || true
  rm -rf "$1" || say "could not delete $1"
}

remove_leftovers() {
  local base folder pid
  for base in /dev/shm /tmp "${AKORT_TEST_TMP_BASE:-/tmp}"; do
    for folder in "$base"/ak.*; do
      pid=${folder##*/ak.}
      if ! is_number "$pid" || [ -L "$folder" ] || [ ! -d "$folder" ] || [ ! -O "$folder" ]; then continue; fi
      if is_alive "$pid"; then
        say "left $folder alone: process $pid is running"
        continue
      fi
      if command -v systemctl >/dev/null; then kill_unit "akort-test-$pid.scope" || true; fi
      say "deleting $folder, left by a run that was killed"
      for pid in $(with_temp_folder "$folder"); do kill -KILL "$pid" 2>/dev/null || true; done
      remove_folder "$folder"
    done
  done
}

create_temp_folder() {
  local base=/dev/shm kind=memory why='' free
  if [ -n "${AKORT_TEST_TMP_BASE:-}" ]; then
    base=${AKORT_TEST_TMP_BASE%/} kind=chosen
    if [ ! -d "$base" ] || [ ! -w "$base" ]; then die 2 "AKORT_TEST_TMP_BASE: $base is not a writable folder"; fi
  elif [ ! -d /dev/shm ]; then
    why='there is no /dev/shm'
  elif [ ! -w /dev/shm ]; then
    why='/dev/shm is not writable'
  elif [ "$(stat -f -c %T /dev/shm 2>/dev/null)" != tmpfs ]; then
    why='/dev/shm is not a tmpfs'
  elif free=$(free_kb /dev/shm memory) && [ "$free" -lt "$MIN_FREE_KB" ]; then
    why="only $(gb "$free") of memory is free for /dev/shm"
  fi
  if [ -n "$why" ]; then
    base=/tmp kind=slower
    say "$why, so temp files go to $base, which is slower"
  fi
  mkdir -m 700 "$base/ak.$$" || die 1 "could not create $base/ak.$$"
  tmp=$base/ak.$$
  say "temp files: $tmp ($kind), $(gb "$(free_kb "$base" "$kind")") free, limit $(gb "$tmp_limit_kb")"
}

choose_memory_cap() {
  local total default_mb cap_mb seen
  if [ "$(uname -s)" != Linux ]; then
    say 'no memory cap: it needs Linux with systemd'
    return
  fi
  if [ "${AKORT_TEST_MEMORY_MAX:-}" = none ]; then
    say 'no memory cap: AKORT_TEST_MEMORY_MAX=none'
    return
  fi
  total=$(awk '/^MemTotal:/{ print $2 }' /proc/meminfo)
  default_mb=$((total / 2048))
  if [ "$default_mb" -gt "$MAX_DEFAULT_CAP_MB" ]; then default_mb=$MAX_DEFAULT_CAP_MB; fi
  cap_mb=$(megabytes_from AKORT_TEST_MEMORY_MAX "$default_mb")
  scope=(systemd-run --user --scope --quiet -p "MemoryMax=${cap_mb}M" -p MemorySwapMax=0 -p Delegate=yes)
  # Reads the limit back, because systemd accepts it even where the memory controller is missing.
  # shellcheck disable=SC2016
  seen=$("${scope[@]}" -- sh -c 'cat "/sys/fs/cgroup$(sed -n "s/^0:://p" /proc/self/cgroup)/memory.max"' 2>&1) || true
  if ! is_number "$seen"; then
    scope=()
    say "no memory cap: systemd-run --user --scope does not work here (${seen:-no output})"
    return
  fi
  unit=akort-test-$$.scope
  scope+=("--unit=$unit" --)
  say "memory cap: $(gb $((cap_mb * 1024))) for the whole run"
}

kill_run() {
  local pid
  if [ -n "$unit" ]; then
    kill_unit "$unit" || true
  fi
  for pid in $run_pids $(run_processes); do kill -KILL "$pid" 2>/dev/null || true; done
}

# Prints `<pid> test` for test programs, known by the hash in their name, and `<pid> other` for the rest of the run.
kinds_of_processes() {
  ps axeww -o pid= -o ppid= -o command= | awk -v mark="TMPDIR=$tmp" '
    { program = $3; is_test[$1] = program ~ /-[0-9a-f]+$/ && length(program) > 17 && substr(program, length(program) - 16) ~ /^-[0-9a-f]+$/ }
    { for (i = 4; i <= NF; i++) if ($i == mark) { parent[$1] = $2; break } }
    END { for (pid in parent) print pid, (is_test[pid] && !is_test[parent[pid]] ? "test" : "other") }'
}

# A `cargo` wrapper can move its work to another control group. A test program there means that the cap does nothing.
check_cap() {
  local pid kind group name
  while read -r pid kind; do
    group=$(sed -n 's/^0:://p' "/proc/$pid/cgroup" 2>/dev/null) || continue
    [ -n "$group" ] || continue
    name=$(ps -o comm= -p "$pid" 2>/dev/null)
    case "$kind $group/" in
      test*"/$unit/"*) cap_seen=yes ;;
      test*)
        uncapped_test="$name in ${group##*/}"
        return
        ;;
      other*"/$unit/"*) ;;
      *)
        if [ -z "$cap_note" ]; then
          cap_note="$name in ${group##*/}"
          say "note: a part of the run other than the test programs is outside the memory cap: $cap_note"
        fi
        ;;
    esac
  done <<<"$(kinds_of_processes)"
}

# Runs beside the tests in its own process group; it outlives the script to clean up after a SIGKILL.
watch_run() {
  local used peak=0 group='' cap_seen='' cap_note='' uncapped_test=''
  set +e
  measure() {
    used=$(used_kb)
    if [ "$used" -gt "$peak" ]; then peak=$used; fi
  }
  report() { say "highest use of the temp folder: $(gb "$peak") of $(gb "$tmp_limit_kb")"; }
  trap 'measure; report; exit 0' TERM
  while is_alive "$$"; do
    measure
    if [ "$used" -gt "$tmp_limit_kb" ]; then
      say "STOPPED: the temp folder $tmp holds $(gb "$used"), more than its limit of $(gb "$tmp_limit_kb"). Largest entries:"
      trap '' TERM
      du -sk "$tmp"/* 2>/dev/null | sort -rn | head -n 5 >&2
      kill_run
      report
      exit "$EXIT_TMP_LIMIT"
    fi
    if [ -n "$unit" ] && [ -z "$group" ]; then group=$(unit_group); fi
    if reached_memory_cap "$group"; then
      say 'STOPPED: the run reached its memory cap; AKORT_TEST_MEMORY_MAX changes it'
      trap '' TERM
      kill_run
      report
      exit "$EXIT_MEMORY_LIMIT"
    fi
    if [ -n "$unit" ] && [ -z "$cap_seen" ]; then
      check_cap
      if [ -n "$uncapped_test" ]; then
        say "STOPPED: a test program runs outside the memory cap: $uncapped_test. AKORT_TEST_MEMORY_MAX=none runs without a cap."
        trap '' TERM
        kill_run
        report
        exit "$EXIT_NO_CAP"
      fi
    fi
    sleep 1 &
    wait $!
  done
  say 'the script was killed, so its run is stopped too'
  kill_run
  sleep 1
  remove_folder "$tmp"
}

stop_processes_left_behind() {
  local names
  names=$(for pid in $(run_processes | sort -u); do ps -o comm= -p "$pid" || true; done |
    sort | uniq -c | awk '{ printf "%s%s x%s", sep, $2, $1; sep = ", " }')
  [ -n "$names" ] || return 0
  say "stopping processes that the run left behind: $names"
  kill_run
}

finish() {
  local code=$? watcher_code=0
  trap - EXIT
  trap '' INT TERM HUP
  if [ -n "$run_pid" ]; then stop_processes_left_behind; fi
  if [ -n "$watcher_pid" ]; then
    kill -TERM "$watcher_pid" 2>/dev/null || true
    wait "$watcher_pid" 2>/dev/null || watcher_code=$?
    case $watcher_code in
      0) ;;
      "$EXIT_TMP_LIMIT" | "$EXIT_MEMORY_LIMIT" | "$EXIT_NO_CAP") code=$watcher_code ;;
      *) say "the watcher of the temp folder ended early with code $watcher_code, so its limit was not enforced to the end" ;;
    esac
  fi
  if [ -n "$tmp" ]; then remove_folder "$tmp"; fi
  exit "$code"
}

interrupted() {
  local signal=$1 code=$2 tries=0
  trap '' INT TERM HUP
  say "stopping the run ($signal)"
  if [ -n "$run_pid" ]; then
    run_pids=$(run_processes)
    kill -s "$signal" -- "-$run_pid" 2>/dev/null || true
    while [ "$tries" -lt 50 ] && is_alive "$run_pid"; do
      sleep 0.1
      tries=$((tries + 1))
    done
    kill_run
  fi
  exit "$code"
}

find_nextest() { command -v cargo-nextest || PATH=${CARGO_HOME:-$HOME/.cargo}/bin command -v cargo-nextest; }

helper_program() {
  printf '%s\n' "$1" | grep "/$2\$" || die 1 "cargo reported no $2 program"
}

# The part that runs inside the memory cap; its caller turns `set -e` off, so every step checks for errors.
run_tests() {
  local mode=$1 programs argument whole=--workspace nextest='' code=0 doc_code=0
  shift
  if [ "$mode" = nextest ]; then nextest=$(find_nextest) || return; fi
  command -v cargo >/dev/null || die 2 'cargo is not installed'
  say 'building the helper programs'
  programs=$(cargo build --message-format=json-render-diagnostics \
    -p akort-mcp-bridge -p akort-shim -p akort-browser-host | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p') || return
  AKORT_MCP_BRIDGE_BIN=$(helper_program "$programs" akort-mcp-bridge) || return
  AKORT_SHIM_BIN=$(helper_program "$programs" akort-shim) || return
  AKORT_BROWSER_HOST_BIN=$(helper_program "$programs" akort-browser-host) || return
  export AKORT_MCP_BRIDGE_BIN AKORT_SHIM_BIN AKORT_BROWSER_HOST_BIN

  # Cargo ignores `-p` beside `--workspace`.
  for argument in "$@"; do
    case $argument in
      --) break ;;
      -p* | --package | --package=*) whole='' ;;
    esac
  done
  if [ "$mode" = cargo ]; then
    cargo test ${whole:+"$whole"} --no-fail-fast "$@"
    return
  fi
  if [ -z "${CARGO:-}" ] && ! cargo --color=auto metadata --no-deps --format-version 1 >/dev/null 2>&1; then
    say "note: this 'cargo' refuses options before the subcommand, so nextest calls it through this script"
    export CARGO=$PWD/scripts/test.sh AKORT_TEST_AS_CARGO=1
  fi
  # Not through cargo: a wrapper of that name could take the tests out of the memory cap.
  "$nextest" nextest run ${whole:+"$whole"} "$@" || code=$?
  if [ -z "$whole" ]; then
    say 'doc tests skipped because of -p'
  else
    cargo test --workspace --doc || doc_code=$?
  fi
  if [ "$code" -eq 0 ]; then code=$doc_code; fi
  return "$code"
}

main() {
  local mode=nextest code=0
  case ${1:-} in
    -h | --help)
      usage
      return
      ;;
    --cargo)
      mode=cargo
      shift
      ;;
  esac
  if [ "$mode" = nextest ] && ! find_nextest >/dev/null; then
    die 2 "cargo-nextest is not installed. Install it with
  cargo install --locked cargo-nextest --version $NEXTEST_VERSION
or run the slower plain \`cargo test\` with scripts/test.sh --cargo"
  fi

  is_alive "$$" || die 2 "'ps -o stat= -p <pid>' does not work here; install procps"

  tmp='' unit='' run_pid='' run_pids='' watcher_pid='' scope=()
  tmp_limit_kb=$(megabytes_from AKORT_TEST_TMP_LIMIT 4096)
  tmp_limit_kb=$((tmp_limit_kb * 1024))
  trap finish EXIT
  trap 'interrupted INT 130' INT
  trap 'interrupted TERM 143' TERM
  trap 'interrupted HUP 129' HUP

  remove_leftovers
  create_temp_folder
  choose_memory_cap
  if [ -z "${AKORTD_CREDENTIAL_VAULT:-}" ]; then
    export AKORTD_CREDENTIAL_VAULT=memory
    say 'AKORTD_CREDENTIAL_VAULT=memory: tests do not touch your keyring'
  fi

  if [ -n "$unit" ]; then
    if command -v setpriv >/dev/null; then
      scope=(setpriv --pdeathsig KILL -- "${scope[@]}")
    else
      say 'setpriv is missing: after a SIGKILL of this script only the watcher stops the run, within about a second'
    fi
  fi
  # Job control gives both jobs their own process group and keeps Ctrl-C working in the tests.
  set -m
  TMPDIR=$tmp ${scope[@]+"${scope[@]}"} "$BASH" "$PWD/scripts/test.sh" __run_tests "$mode" "$@" </dev/null &
  run_pid=$!
  watch_run &
  watcher_pid=$!
  set +m
  wait "$run_pid" 2>/dev/null || code=$?
  return "$code"
}

# As $CARGO, for nextest and the tests: moves the color option behind the subcommand and never starts a test run.
if [ -n "${AKORT_TEST_AS_CARGO:-}" ]; then
  unset CARGO AKORT_TEST_AS_CARGO
  case ${1:-} in
    --color=*)
      color=$1 subcommand=$2
      shift 2
      set -- "$subcommand" "$color" "$@"
      ;;
  esac
  exec cargo "$@"
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
if [ "${1:-}" = __run_tests ]; then
  shift
  code=0
  run_tests "$@" || code=$?
  own_group=$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null) || own_group=''
  case $own_group in
    */akort-test-*.scope)
      if reached_memory_cap "/sys/fs/cgroup$own_group"; then
        die "$EXIT_MEMORY_LIMIT" 'the run reached its memory cap; AKORT_TEST_MEMORY_MAX changes it'
      fi
      ;;
  esac
  exit "$code"
else
  main "$@"
fi
