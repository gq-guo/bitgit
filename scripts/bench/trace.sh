#!/usr/bin/env bash
# Time one command and break it down by the git processes it started.
#   scripts/bench/trace.sh CMD [ARGS...]
# (run it in the env.sh environment). Prints trace2sum.py's table.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
f=$(mktemp "${TMPDIR:-/tmp}/bitgit-trace2.XXXXXX")
t0=$(python3 -c 'import time; print(time.time())')
GIT_TRACE2_EVENT=$f "$@" >/dev/null 2>"$f.err"; rc=$?
t1=$(python3 -c 'import time; print(time.time())')
[ $rc = 0 ] || { echo "exit $rc:"; head -3 "$f.err"; }
python3 "$here/trace2sum.py" "$f" "$(python3 -c "print(($t1-$t0)*1000)")"
rm -f "$f" "$f.err"
