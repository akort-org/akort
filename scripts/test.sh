#!/usr/bin/env bash
# Runs the workspace tests fast and within fixed memory limits; `--help` explains it. Works with bash 3.2.
set -euo pipefail

readonly NEXTEST_VERSION=0.9.146
readonly MIN_FREE_KB=$((2 * 1024 * 1024))
readonly MAX_DEFAULT_CAP_MB=16384
readonly MARKER=.akort-test-run
readonly EXIT_TMP_LIMIT=3
readonly EXIT_MEMORY_LIMIT=4
readonly EXIT_NO_CAP=5
readonly EXIT_WORKSPACE_DEPS=6

usage() {
  cat <<'EOF'
Usage: scripts/test.sh [--cargo] [arguments for `cargo nextest run`]

Checks that all crates inherit their dependencies from the root Cargo.toml and that no crate with
`doctest = false` holds a doc test (needs Python 3.11 or newer).
Builds the helper programs once, runs the workspace tests with cargo-nextest, then the doc tests.
`--offline`, `--locked` and `--frozen` apply to every cargo call.
  scripts/test.sh                       all tests
  scripts/test.sh -E 'test(coord_)'     some tests; `-p <package>` skips the rest of the workspace and the doc tests
  scripts/test.sh --cargo [arguments]   plain `cargo test`, which needs no nextest and is slower

The tests get their own temp folder, in memory where that is possible. It is deleted afterwards.
  AKORT_TEST_TMP_BASE    absolute path of the folder to create it in (default: /dev/shm, else /tmp)
  AKORT_TEST_TMP_LIMIT   stop the run when it holds more than this many MB (default: 4096)
  AKORT_TEST_MEMORY_MAX  Linux with systemd: memory cap of the whole run in MB, or `none`
                         (default: half of the machine, at most 16384). Without a working systemd the
                         default only prints a warning, but a number given here stops the script.
  AKORT_REQUIRE_RIGS     when set, a test whose host rig (sandbox, memory group, delegated group,
                         message bus, python3, zip, strict sh) is missing fails instead of skipping.
                         Gates set this on Linux and unset AKORT_JOBS_NO_SYSTEMD.

Inside an akort-run job the memory cap is the job's own, which must not be higher than the cap above.

Exit codes: that of the tests; 2 wrong use, 3 temp folder over its limit, 4 memory cap reached,
5 the requested memory cap does not work, or a test program was found outside it,
6 the check of the workspace dependencies or of the doc tests failed.
Nextest itself also ends with 4 when no test matches; it says so.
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

is_linux() { [ "$(uname -s)" = Linux ]; }

megabytes_from() {
  local name=$1 default=$2 value
  value=${!name:-$default}
  # `10#` keeps 08 from being read as octal; nine digits cannot overflow.
  if ! is_number "$value" || [ "${#value}" -gt 9 ] || [ "$((10#$value))" -eq 0 ]; then
    die 2 "$name must be a whole number of MB, not '$value'"
  fi
  echo "$((10#$value))"
}

# A zombie still answers `kill -0`, so its state is read too.
is_alive() {
  kill -0 "$1" 2>/dev/null || return 1
  case $(ps -o stat= -p "$1" 2>/dev/null) in '' | Z*) return 1 ;; esac
}

own_group() { sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null || true; }

# The scope of the akort-run job that this runs in, or nothing.
own_job() {
  local group
  group=$(own_group)
  case $group in */akort-job-*.scope | */akort-job-*.scope/*) ;; *) return 0 ;; esac
  group=${group##*/akort-job-}
  echo "akort-job-${group%%/*}"
}

unit_group() {
  local group
  group=$(systemctl --user show -p ControlGroup --value "$cap_unit" 2>/dev/null) || return 0
  if [ -n "$group" ] && [ -d "/sys/fs/cgroup$group" ]; then echo "/sys/fs/cgroup$group"; fi
}

# The kernel kills one process at the cap; without this check the run would go on and report a strange failure.
reached_memory_cap() { [ -n "$1" ] && awk '$1 == "oom" && $2 > 0 { hit = 1 } END { exit !hit }' "$1/memory.events.local" 2>/dev/null; }

kill_unit() { systemctl --user kill --signal=KILL "$1" 2>/dev/null; }

# Prints the processes of the run with this temp folder. A `cargo` wrapper may replace TMPDIR, so the mark is our own.
processes_of() {
  if is_linux; then
    { grep -lszFx -- "AKORT_TEST_RUN=$1" /proc/[0-9]*/environ || true; } | sed 's|^/proc/||; s|/environ$||'
  else
    ps axeww -o pid= -o command= | awk -v mark="AKORT_TEST_RUN=$1" '{ for (i = 2; i <= NF; i++) if ($i == mark) { print $1; next } }'
  fi
}

# What the scope holds, or without one the children of the run; plus what left both but carries the run's mark.
run_processes() {
  local group
  processes_of "$tmp"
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
  free=$(df -Pk -- "$1" | awk 'NR == 2 { print $4 }')
  if [ "$2" = memory ]; then
    available=$(awk '/^MemAvailable:/ { print $2 }' /proc/meminfo)
    if [ "$available" -lt "$free" ]; then free=$available; fi
  fi
  echo "$free"
}

used_kb() { { du -sk -- "$tmp" 2>/dev/null || true; } | awk '{ kb = $1 } END { print kb + 0 }'; }

remove_folder() {
  [ -d "$1" ] || return 0
  # Tests may leave folders without write permission.
  chmod -R u+rwX -- "$1" 2>/dev/null || true
  # The marker goes last, so that a removal cut short can be finished by the next run.
  find "$1" -mindepth 1 -maxdepth 1 ! -name "$MARKER" -exec rm -rf -- {} + 2>/dev/null || true
  rm -rf -- "$1" || say "could not delete $1"
}

# Prints the real path of a folder.
canonical() { (CDPATH='' cd -P -- "$1" 2>/dev/null && pwd -P); }

# Sets `tmp_base`, empty when the default applies. Nothing is deleted before this check.
check_temp_base() {
  local name=AKORT_TEST_TMP_BASE
  tmp_base=''
  [ -n "${AKORT_TEST_TMP_BASE+set}" ] || return 0
  case $AKORT_TEST_TMP_BASE in
    /*) ;;
    *) die 2 "$name must be an absolute path, not '$AKORT_TEST_TMP_BASE'" ;;
  esac
  tmp_base=$(canonical "$AKORT_TEST_TMP_BASE") || die 2 "$name: $AKORT_TEST_TMP_BASE is not a folder that can be opened"
  if [ "$tmp_base" = / ] || [ "$tmp_base" = // ]; then die 2 "$name must not be the root folder"; fi
  if [ ! -w "$tmp_base" ]; then die 2 "$name: $tmp_base is not writable"; fi
  case $tmp_base in
    *$'\n'*) die 2 "$name must not contain a line break" ;;
    *[[:space:]\\]*) is_linux || die 2 "$name must not contain spaces or backslashes on this system" ;;
  esac
}

remove_leftovers() {
  local base folder pid seen=$'\n'
  for base in /dev/shm /tmp "$tmp_base"; do
    if [ -z "$base" ] || ! base=$(canonical "$base"); then continue; fi
    case $seen in *$'\n'"$base"$'\n'*) continue ;; esac
    seen=$seen$base$'\n'
    for folder in "$base"/ak.*; do
      pid=${folder##*/ak.}
      if ! is_number "$pid" || [ -L "$folder" ] || [ ! -d "$folder" ] || [ ! -O "$folder" ]; then continue; fi
      if is_alive "$pid"; then
        say "left $folder alone: process $pid is running"
        continue
      fi
      if [ -L "$folder/$MARKER" ] || [ "$(cat -- "$folder/$MARKER" 2>/dev/null)" != "$pid" ]; then
        say "left $folder alone: it has no marker of this script"
        continue
      fi
      if command -v systemctl >/dev/null; then kill_unit "akort-test-$pid.scope" || true; fi
      say "deleting $folder, left by a run that was killed"
      for pid in $(processes_of "$folder"); do kill -KILL "$pid" 2>/dev/null || true; done
      remove_folder "$folder"
    done
  done
}

create_temp_folder() {
  local base=/dev/shm kind=memory why='' free
  if [ -n "$tmp_base" ]; then
    base=$tmp_base kind=chosen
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
  # /tmp is a link on macOS, and a later run looks for this path with links resolved.
  base=$(canonical "$base") || die 1 "could not open the temp base"
  mkdir -m 700 -- "$base/ak.$$" || die 1 "could not create $base/ak.$$"
  tmp=$base/ak.$$
  echo "$$" >"$tmp/$MARKER"
  say "temp files: $tmp ($kind), $(gb "$(free_kb "$base" "$kind")") free, limit $(gb "$tmp_limit_kb")"
}

# A cap that was asked for is never dropped with a warning only.
no_memory_cap() {
  if [ -n "${AKORT_TEST_MEMORY_MAX:-}" ]; then
    die "$EXIT_NO_CAP" "STOPPED: AKORT_TEST_MEMORY_MAX asks for a memory cap, but $1. 'none' runs without a cap."
  fi
  say "no memory cap: $1"
}

choose_memory_cap() {
  local total default_mb cap_mb seen job
  if is_linux && [ ! -r /proc/self/cgroup ]; then
    die "$EXIT_NO_CAP" 'STOPPED: /proc/self/cgroup cannot be read, so nobody knows whether this is inside an akort-run job'
  fi
  job=$(own_job)
  if [ -n "$job" ] && [ "${AKORT_TEST_MEMORY_MAX:-}" = none ]; then
    # `verify_cap` then accepts any limit, but not a missing one.
    cap_unit=$job cap_bytes=9223372036854775807
    say "memory cap: that of the akort-run job $job, as AKORT_TEST_MEMORY_MAX=none asks for no lower one"
    return
  fi
  if [ "${AKORT_TEST_MEMORY_MAX:-}" = none ]; then
    say 'no memory cap: AKORT_TEST_MEMORY_MAX=none'
    return
  fi
  cap_mb=$(megabytes_from AKORT_TEST_MEMORY_MAX "$MAX_DEFAULT_CAP_MB")
  if ! is_linux; then
    no_memory_cap 'it needs Linux with systemd'
    return
  fi
  if [ -z "${AKORT_TEST_MEMORY_MAX:-}" ]; then
    total=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
    default_mb=$((total / 2048))
    if [ "$default_mb" -lt "$cap_mb" ]; then cap_mb=$default_mb; fi
  fi
  cap_bytes=$((cap_mb * 1048576))
  if [ -n "$job" ]; then
    # A scope of its own would leave the job's limit and outlive the job.
    cap_unit=$job
    say "memory cap: that of the akort-run job $job, which must be at most $(gb $((cap_mb * 1024)))"
    return
  fi
  scope=(systemd-run --user --scope --quiet -p "MemoryMax=${cap_mb}M" -p MemorySwapMax=0 -p Delegate=yes)
  # Reads the limit back, because systemd accepts it even where the memory controller is missing.
  # shellcheck disable=SC2016
  seen=$("${scope[@]}" -- sh -c 'cat "/sys/fs/cgroup$(sed -n "s/^0:://p" /proc/self/cgroup)/memory.max"' 2>&1) || true
  if ! is_number "$seen"; then
    scope=() cap_bytes=''
    no_memory_cap "systemd-run --user --scope does not work here (${seen:-no output})"
    return
  fi
  unit=akort-test-$$.scope cap_unit=$unit
  scope+=("--unit=$unit" --)
  say "memory cap: $(gb $((cap_mb * 1024))) for the whole run"
}

# Runs inside the scope before any test: the limit that the kernel enforces must be the requested one.
verify_cap() {
  local group limit=''
  group=$(own_group)
  # The run may be in a group below the scope, but the limit is that of the scope.
  case $group in */"$cap_unit" | */"$cap_unit"/*) group=${group%%/"$cap_unit"*}/$cap_unit && limit=$(cat "/sys/fs/cgroup$group/memory.max" 2>/dev/null) || limit='' ;; esac
  if ! is_number "$limit" || [ "$limit" -gt "$cap_bytes" ]; then
    die "$EXIT_NO_CAP" "STOPPED: the memory cap is not in force: $cap_unit should allow at most $cap_bytes bytes, but ${group:-no group} allows ${limit:-an unknown amount}"
  fi
  cap_group=$group
}

# A `cargo` wrapper may run its programs in another control group; a runner brings them back into the cap.
choose_runner() {
  local host
  host=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p' | tr 'a-z-' 'A-Z_') || host=''
  if [ -z "$host" ]; then
    say "note: rustc names no host, so the doc test runs where 'cargo' puts it, possibly outside the memory cap"
    return
  fi
  case $PWD in *[[:space:]]*)
    say "note: the path of this repository contains a space, so the doc test runs where 'cargo' puts it, possibly outside the memory cap"
    return
    ;;
  esac
  runner_variable=CARGO_TARGET_${host}_RUNNER
  if [ -n "${!runner_variable:-}" ]; then
    say "note: $runner_variable is set, so the doc test runs where that runner puts it, possibly outside the memory cap"
    runner_variable=''
  fi
}

kill_run() {
  local pid
  if [ -n "$unit" ]; then
    kill_unit "$unit" || true
  fi
  for pid in $run_pids $(run_processes); do kill -KILL "$pid" 2>/dev/null || true; done
}

# Prints the file name of the program that a process runs.
program_of() {
  local program
  program=$(readlink "/proc/$1/exe" 2>/dev/null) || return 0
  program=${program% (deleted)}
  echo "${program##*/}"
}

is_test_program() { [[ $1 =~ -[0-9a-f]{16}$ ]]; }

# Prints `test`, `doc` or `other`, or nothing for a process that has ended. A test's own children are `other`.
kind_of_process() {
  local pid=$1 program
  program=$(program_of "$pid")
  [ -n "$program" ] || return 0
  if [ "$program" = rust_out ]; then
    echo doc
    return
  fi
  if is_test_program "$program"; then
    while pid=$(awk '/^PPid:/ { print $2 }' "/proc/$pid/status" 2>/dev/null) && [ "${pid:-0}" -gt 1 ]; do
      if is_test_program "$(program_of "$pid")"; then
        echo other
        return
      fi
    done
    echo test
    return
  fi
  echo other
}

# Sets `uncapped_test` when a test program runs outside the scope.
check_cap() {
  local pid group name line files=(/dev/null)
  for pid in $(processes_of "$tmp"); do files+=("/proc/$pid/cgroup"); done
  while IFS= read -r line; do
    group=${line#*:0::}
    case $group in '' | */"$cap_unit" | */"$cap_unit"/*) continue ;; esac
    pid=${line#/proc/}
    pid=${pid%%/*}
    name="$(program_of "$pid") in ${group##*/}"
    case $(kind_of_process "$pid") in
      test)
        uncapped_test=$name
        return
        ;;
      doc)
        if [ -n "$runner_variable" ]; then
          uncapped_test=$name
          return
        fi
        if [ -z "$doc_note" ]; then
          doc_note=yes
          say "note: the doc test runs outside the memory cap: $name"
        fi
        ;;
      other)
        if [ -z "$cap_note" ]; then
          cap_note=yes
          say "note: a part of the run other than the test programs is outside the memory cap: $name"
        fi
        ;;
    esac
  done <<<"$(grep -sH '^0::' "${files[@]}" || true)"
}

# The scope can be gone already; then systemd still knows whether the kernel ended it at the cap.
cap_was_hit() {
  [ -n "$unit" ] || return 1
  if [ -z "$scope_group" ]; then scope_group=$(unit_group); fi
  if reached_memory_cap "$scope_group"; then return 0; fi
  [ "$(systemctl --user show -p Result --value "$unit" 2>/dev/null)" = oom-kill ] || return 1
  systemctl --user reset-failed "$unit" 2>/dev/null || true
}

# Runs beside the tests in its own process group; it outlives the script to clean up after a SIGKILL.
watch_run() {
  # The TERM trap can run inside any function below, so no function may have a local of these names.
  local used peak=0 scope_group='' cap_note='' doc_note='' uncapped_test=''
  set +e
  measure() {
    used=$(used_kb)
    if [ "$used" -gt "$peak" ]; then peak=$used; fi
  }
  report() { say "highest use of the temp folder: $(gb "$peak") of $(gb "$tmp_limit_kb")"; }
  stop_run() {
    kill_run
    report
    exit "$1"
  }
  # shellcheck disable=SC2329  # the TERM trap calls it
  finish_watching() {
    local code=0
    trap '' TERM
    measure
    if cap_was_hit; then
      say 'STOPPED: the run reached its memory cap; AKORT_TEST_MEMORY_MAX changes it'
      code=$EXIT_MEMORY_LIMIT
    fi
    report
    exit "$code"
  }
  trap finish_watching TERM
  while is_alive "$$"; do
    measure
    if [ "$used" -gt "$tmp_limit_kb" ]; then
      trap '' TERM
      say "STOPPED: the temp folder $tmp holds $(gb "$used"), more than its limit of $(gb "$tmp_limit_kb"). Largest entries:"
      du -sk -- "$tmp"/* 2>/dev/null | sort -rn | head -n 5 >&2
      stop_run "$EXIT_TMP_LIMIT"
    fi
    if [ -n "$unit" ]; then
      if [ -z "$scope_group" ]; then scope_group=$(unit_group); fi
      if reached_memory_cap "$scope_group"; then
        trap '' TERM
        say 'STOPPED: the run reached its memory cap; AKORT_TEST_MEMORY_MAX changes it'
        stop_run "$EXIT_MEMORY_LIMIT"
      fi
    fi
    if [ -n "$cap_unit" ]; then
      check_cap
      if [ -n "$uncapped_test" ]; then
        trap '' TERM
        say "STOPPED: a test program runs outside the memory cap: $uncapped_test. AKORT_TEST_MEMORY_MAX=none runs without a cap."
        stop_run "$EXIT_NO_CAP"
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
  # Before anything is killed, because the watcher still reads the scope's record of the memory cap.
  if [ -n "$watcher_pid" ]; then
    kill -TERM "$watcher_pid" 2>/dev/null || true
    wait "$watcher_pid" 2>/dev/null || watcher_code=$?
    case $watcher_code in
      0) ;;
      "$EXIT_TMP_LIMIT" | "$EXIT_MEMORY_LIMIT" | "$EXIT_NO_CAP") code=$watcher_code ;;
      *) say "the watcher of the temp folder ended early with code $watcher_code, so its limit was not enforced to the end" ;;
    esac
  fi
  if [ -n "$run_pid" ]; then stop_processes_left_behind; fi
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

cargo_test_in_cap() {
  if [ -n "$runner_variable" ]; then export "$runner_variable=$PWD/scripts/test.sh __in_cap $cap_unit"; fi
  cargo test "$@"
}

# Sets `doc_packages`: the crates with doc tests, one per line, or `--workspace` when they are not known.
check_workspace() {
  doc_packages=--workspace
  if ! python3 -c 'import tomllib' >/dev/null 2>&1; then
    say 'WARNING: skipped the checks of the workspace dependencies and the doc tests: they need python3 3.11 or newer. CI enforces them. The doc test step runs for every crate, which is slower.'
    return
  fi
  python3 scripts/check_workspace_deps.py >&2 || die "$EXIT_WORKSPACE_DEPS" 'STOPPED: the check of the workspace dependencies failed'
  doc_packages=$(python3 scripts/check_doc_tests.py --packages) || die "$EXIT_WORKSPACE_DEPS" 'STOPPED: the check of the doc tests failed'
}

# The part that runs inside the memory cap; its caller turns `set -e` off, so every step checks for errors.
run_tests() {
  local mode=$1 packages=$2 programs argument whole=--workspace nextest='' code=0 doc_code=0
  local cargo_options=() doc_options=()
  shift 2
  if [ "$mode" = nextest ]; then nextest=$(find_nextest) || return; fi
  command -v cargo >/dev/null || die 2 'cargo is not installed'
  # Cargo ignores `-p` beside `--workspace`.
  for argument in "$@"; do
    case $argument in
      --) break ;;
      -p* | --package | --package=*) whole='' ;;
      --offline | --locked | --frozen) cargo_options+=("$argument") ;;
    esac
  done
  say 'building the helper programs'
  programs=$(cargo build ${cargo_options[@]+"${cargo_options[@]}"} --message-format=json-render-diagnostics \
    -p akort-mcp-bridge -p akort-shim -p akort-browser-host | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p') || return
  AKORT_MCP_BRIDGE_BIN=$(helper_program "$programs" akort-mcp-bridge) || return
  AKORT_SHIM_BIN=$(helper_program "$programs" akort-shim) || return
  AKORT_BROWSER_HOST_BIN=$(helper_program "$programs" akort-browser-host) || return
  export AKORT_MCP_BRIDGE_BIN AKORT_SHIM_BIN AKORT_BROWSER_HOST_BIN

  if [ "$mode" = cargo ]; then
    cargo_test_in_cap ${whole:+"$whole"} --no-fail-fast "$@"
    return
  fi
  if [ -z "${CARGO:-}" ] && ! cargo --color=auto metadata ${cargo_options[@]+"${cargo_options[@]}"} --no-deps --format-version 1 >/dev/null 2>&1; then
    say "note: this 'cargo' refuses options before the subcommand, so nextest calls it through this script"
    export CARGO=$PWD/scripts/test.sh AKORT_TEST_AS_CARGO=1
  fi
  # Not through cargo: a wrapper of that name could take the tests out of the memory cap.
  "$nextest" nextest run ${whole:+"$whole"} "$@" || code=$?
  if [ -z "$whole" ]; then
    say 'doc tests skipped because of -p'
  elif [ -z "$packages" ]; then
    say 'no crate has doc tests'
  else
    # An explicit `--doc` ignores `doctest = false`, so the crates are named.
    for argument in $packages; do
      case $argument in
        --workspace) doc_options+=("$argument") ;;
        *) doc_options+=(-p "$argument") ;;
      esac
    done
    cargo_test_in_cap ${cargo_options[@]+"${cargo_options[@]}"} --doc "${doc_options[@]}" || doc_code=$?
  fi
  if [ "$code" -eq 0 ]; then code=$doc_code; fi
  return "$code"
}

main() {
  local mode=nextest code=0 doc_packages=''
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
  if is_linux && ! printf 'a\0b c\0' | grep -qzFx -- 'b c' 2>/dev/null; then
    die 2 "'grep -z' does not work here; install GNU grep"
  fi
  check_workspace

  tmp='' unit='' cap_unit='' cap_bytes='' runner_variable='' run_pid='' run_pids='' watcher_pid='' scope=()
  tmp_limit_kb=$(megabytes_from AKORT_TEST_TMP_LIMIT 4096)
  tmp_limit_kb=$((tmp_limit_kb * 1024))
  check_temp_base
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

  if [ -n "$cap_unit" ]; then choose_runner; fi
  if [ -n "$unit" ]; then
    if command -v setpriv >/dev/null; then
      scope=(setpriv --pdeathsig KILL -- "${scope[@]}")
    else
      say 'setpriv is missing: after a SIGKILL of this script only the watcher stops the run, within about a second'
    fi
  fi
  # Job control gives both jobs their own process group and keeps Ctrl-C working in the tests.
  set -m
  AKORT_TEST_RUN=$tmp TMPDIR=$tmp ${scope[@]+"${scope[@]}"} "$BASH" "$PWD/scripts/test.sh" \
    __run_tests "$cap_unit" "$cap_bytes" "$runner_variable" "$mode" "$doc_packages" "$@" </dev/null &
  run_pid=$!
  watch_run &
  watcher_pid=$!
  set +m
  wait "$run_pid" 2>/dev/null || code=$?
  return "$code"
}

# As a cargo runner: `__in_cap <unit> <program> ..` moves itself into the scope and becomes the program.
if [ "${1:-}" = __in_cap ]; then
  cap_unit=$2
  shift 2
  group=$(unit_group)
  if [ -z "$group" ] || ! { echo "$$" >"$group/cgroup.procs"; } 2>/dev/null; then
    die "$EXIT_NO_CAP" "could not move $1 into the memory cap of $cap_unit, so it does not run"
  fi
  export TMPDIR=${AKORT_TEST_RUN:-${TMPDIR:-/tmp}}
  exec "$@"
fi

# As $CARGO, for nextest and the tests: moves the color option behind the subcommand and never starts a test run.
if [ -n "${AKORT_TEST_AS_CARGO:-}" ]; then
  unset CARGO AKORT_TEST_AS_CARGO
  case ${1:-} in
    --color=*)
      if [ "$#" -ge 2 ]; then
        color=$1 subcommand=$2
        shift 2
        set -- "$subcommand" "$color" "$@"
      fi
      ;;
  esac
  exec cargo "$@"
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
if [ "${1:-}" = __run_tests ]; then
  cap_unit=$2 cap_bytes=$3 runner_variable=$4 code=0
  shift 4
  if [ -n "$cap_unit" ]; then verify_cap; fi
  run_tests "$@" || code=$?
  if [ -n "$cap_unit" ] && reached_memory_cap "/sys/fs/cgroup$cap_group"; then
    die "$EXIT_MEMORY_LIMIT" 'the run reached its memory cap; AKORT_TEST_MEMORY_MAX changes it'
  fi
  exit "$code"
else
  main "$@"
fi
