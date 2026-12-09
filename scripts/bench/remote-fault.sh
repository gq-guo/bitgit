#!/usr/bin/env bash
# N concurrent `bitgit run`s while the remote fails or hangs. Offline: the
# Store's URL is pointed at ssh://bench.invalid and GIT_SSH is a fake ssh.
#   W=/scratch BG=/abs/bitgit scripts/bench/remote-fault.sh fail|hang [N] [ARGS...]
# fail: the fake ssh exits 255 after 1 s ("Permission denied").
# hang: the fake ssh never returns (a passphrase prompt nobody answers).
# ARGS are passed to every `bitgit run` (e.g. --fresh).
# CAP=<s>: after this many seconds keep killing the fake ssh, so a build
#   that never gives up still ends (its wall time is then >= CAP).
# FETCH_TIMEOUT=<dur>: written as [freshness] fetch_timeout to config.toml
#   (only for builds that know the key).
# Prints: wall time until all runs ended, exit codes, failed fetch events.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/env.sh"
"$here/mkfixtures.sh" >/dev/null 2>&1
mode=${1:?fail or hang}; n=${2:-10}; shift $(( $# < 2 ? $# : 2 ))
P=$W/proj-small
cd "$P"
"$BG" run rf-warm >/dev/null 2>&1; "$BG" done rf-warm >/dev/null 2>&1
S=$(ls -d "$BITGIT_HOME"/stores/*small.git)
url=$(git -C "$S" config remote.origin.url)
git -C "$S" config remote.origin.url ssh://git@bench.invalid/bench/small.git
case $mode in
  fail) printf '#!/bin/sh\nsleep 1\necho "Permission denied (publickey)." >&2\nexit 255\n' > "$W/fake-ssh" ;;
  # no exec: the shell keeps the fake-ssh name, so pkill -f finds it
  hang) printf '#!/bin/sh\nwhile :; do sleep 1; done\n' > "$W/fake-ssh" ;;
  *) echo "mode: fail or hang" >&2; exit 2 ;;
esac
chmod +x "$W/fake-ssh"
cfg=$BITGIT_HOME/config.toml
rm -f "$cfg"
[ -n "${FETCH_TIMEOUT:-}" ] && printf '[freshness]\nfetch_timeout = "%s"\n' "$FETCH_TIMEOUT" > "$cfg"
if [ -n "${CAP:-}" ]; then
  ( sleep "$CAP"; while :; do pkill -f "$W/fake-ssh" 2>/dev/null; sleep 1; done ) &
  watchdog=$!
fi
touch -t 200001010000 "$S/bitgit-fetched"
events=$BITGIT_HOME/logs/events.jsonl
before=$( (grep -c '"fetch"' "$events" 2>/dev/null) || echo 0)
t0=$(python3 -c 'import time; print(time.time())')
pids=()
for i in $(seq 1 "$n"); do
  ( GIT_SSH=$W/fake-ssh "$BG" run "rf$i" "$@" >/dev/null 2>"$W/rf$i.err"; echo "$i $? $(python3 -c "import time; print(int((time.time()-$t0)*1000))")" >> "$W/rf.codes" ) &
  pids+=($!)
done
wait "${pids[@]}"
[ -n "${watchdog:-}" ] && kill "$watchdog" 2>/dev/null
wall=$(python3 -c "import time; print(int((time.time()-$t0)*1000))")
after=$( (grep -c '"fetch"' "$events" 2>/dev/null) || echo 0)
echo "mode=$mode runs=$n wall_ms=$wall fetch_events=$((after - before))"
sort -n "$W/rf.codes" | awk '{c[$2]++; if ($3 > m) m = $3} END {for (k in c) printf "exit %s: %d\n", k, c[k]; printf "slowest run ms: %d\n", m}'
printf 'per-run ms:'; sort -k3 -n "$W/rf.codes" | awk '{printf " %s", $3} END {print ""}'
head -2 "$W/rf1.err"
pkill -f "$W/fake-ssh" 2>/dev/null || true
for i in $(seq 1 "$n"); do "$BG" done "rf$i" --discard >/dev/null 2>&1; done
rm -f "$W/rf.codes" "$W"/rf*.err
rm -f "$cfg"
git -C "$S" config remote.origin.url "$url"
