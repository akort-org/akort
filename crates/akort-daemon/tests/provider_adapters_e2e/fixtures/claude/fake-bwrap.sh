#!/bin/sh
set -eu

chdir=
expect_chdir=0
for arg in "$@"; do
  if [ "$expect_chdir" = 1 ]; then
    chdir=$arg
    expect_chdir=0
  elif [ "$arg" = "--chdir" ]; then
    expect_chdir=1
  fi
done
# Written whole, then renamed into place, so a reader never sees a partial argv.
if [ -n "$chdir" ]; then
  : > "$chdir/bwrap.argv.tmp"
  for arg in "$@"; do
    printf '%s\n' "$arg" >> "$chdir/bwrap.argv.tmp"
  done
  mv -f "$chdir/bwrap.argv.tmp" "$chdir/bwrap.argv"
fi

while [ $# -gt 0 ]; do
  case "$1" in
  --)
    shift
    break
    ;;
  --setenv)
    export "$2=$3"
    shift 3
    ;;
  --chdir)
    shift 2
    ;;
  --bind|--ro-bind|--symlink)
    shift 3
    ;;
  --proc|--dev|--tmpfs|--seccomp)
    shift 2
    ;;
  --unshare-user|--unshare-pid|--unshare-ipc|--unshare-net|--die-with-parent|--new-session|--clearenv|--disable-userns)
    shift
    ;;
  *)
    echo "fake-bwrap: unexpected flag $1" >&2
    exit 64
    ;;
  esac
done

if [ "$#" -eq 3 ] && [ "$1" = "/bin/sh" ] && [ "$2" = "-c" ] && [ "$3" = "true" ]; then
  exit 0
fi
if [ -z "$chdir" ]; then
  echo "fake-bwrap: launch without --chdir" >&2
  exit 64
fi
cd "$chdir"
exec "$@"
