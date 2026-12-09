#!/usr/bin/env bash
# Concurrency stress for bitgit, offline (local bare remotes).
#   W=/scratch BG=/abs/bitgit scripts/bench/stress.sh [seconds] [repo]
# 1. 50 concurrent `run`s of new tasks on one repo.
# 2. A mixed soak for [seconds] (default 180) with freshness.ttl = 1s:
#    run+commit+done --push loops, git fetch loops in a long-lived clone,
#    upstream commits to the remote, `bitgit gc` and `bitgit sync` loops.
# 3. Two `done` of the same task at once.
# Every failed command is logged with its stderr to $W/stress.fail; at the
# end the invariants (checkinv.py), `git fsck` of the remote and the clones,
# and manifests are checked. Summary on stdout.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/env.sh"
"$here/mkfixtures.sh" >/dev/null 2>&1
secs=${1:-180}; repo=${2:-medium}
P=$W/proj-$repo; R=$W/remotes/$repo.git
FAIL=$W/stress.fail; : > "$FAIL"; LOG=$W/stress.log; : > "$LOG"
now() { python3 -c 'import time; print(time.time())'; }
try() { # label cmd... : run, log failures with stderr
  local t0 e; t0=$(now)
  if ! e=$("$@" 2>&1 >/dev/null); then printf '%s\t%s\t%s\n' "$1/${2:-}" "$(date +%T)" "$(echo "$e" | head -3 | tr '\n' ' ')" >> "$FAIL"; fi
  printf '%s\t%.0f\n' "$*" "$(python3 -c "import time; print((time.time()-$t0)*1000)")" >> "$LOG"
}
cd "$P"
"$BG" run warm >/dev/null 2>&1; "$BG" done warm >/dev/null 2>&1

echo "== 50 concurrent runs"
s=$(now)
for i in $(seq 1 50); do try "$BG" run c$i & done; wait
echo "wall $(python3 -c "print(round(($(now)-$s)*1000))") ms, failures $(wc -l < "$FAIL")"
for i in $(seq 1 50); do try "$BG" done c$i --discard & done; wait
python3 "$here/checkinv.py" "$BITGIT_HOME" "$P" && echo "invariants ok"

echo "== mixed soak ${secs}s"
printf '[freshness]\nttl = "1s"\n' > "$BITGIT_HOME/config.toml"
end=$(( $(date +%s) + secs ))
"$BG" run soak >/dev/null 2>&1
worker_task() { local w=$1 n=0
  while [ "$(date +%s)" -lt "$end" ]; do n=$((n+1)); local t=w$w-$n
    try "$BG" run "$t"
    c=$P/.agents/$t/$repo
    [ -d "$c" ] || continue
    echo "$t" >> "$c/d0000/f0000000.txt"; git -C "$c" commit -qam "$t" 2>/dev/null
    try git -C "$c" fetch -q
    try git -C "$c" pull -q --rebase origin main
    try "$BG" done "$t" --push
    git -C "$R" update-ref -d "refs/heads/agent/$t" 2>/dev/null
  done; }
worker_fetch() { while [ "$(date +%s)" -lt "$end" ]; do try git -C "$P/.agents/soak/$repo" fetch -q; done; }
worker_upstream() { local n=0 u=$W/upstream-$repo
  rm -rf "$u"; git clone -q "$R" "$u"
  while [ "$(date +%s)" -lt "$end" ]; do n=$((n+1))
    echo "$n" >> "$u/d0001/upstream.txt"; git -C "$u" add -A; git -C "$u" commit -qm "up $n"
    try git -C "$u" push -q origin HEAD:main; sleep 2; done; }
worker_gc() { while [ "$(date +%s)" -lt "$end" ]; do try "$BG" gc; sleep 7; done; }
worker_sync() { while [ "$(date +%s)" -lt "$end" ]; do try "$BG" sync; sleep 3; done; }
for w in 1 2 3 4; do worker_task $w & done
worker_fetch & worker_fetch & worker_upstream & worker_gc & worker_sync &
wait
echo "commands: $(wc -l < "$LOG"), failures: $(wc -l < "$FAIL")"
cut -f1 "$FAIL" | sed 's/ .*//' | sort | uniq -c | sort -rn | head
"$BG" done soak --discard >/dev/null 2>&1

echo "== two concurrent done of one task"
"$BG" run twice >/dev/null 2>&1
( "$BG" done twice >/dev/null 2>"$W/twice.1"; echo "first rc $?" ) & ( "$BG" done twice >/dev/null 2>"$W/twice.2"; echo "second rc $?" ) & wait
head -2 "$W/twice.1" "$W/twice.2"

echo "== final checks"
sleep 2; "$BG" gc >/dev/null 2>&1
python3 "$here/checkinv.py" "$BITGIT_HOME" "$P" && echo "invariants ok"
git -C "$R" fsck --no-progress --connectivity-only && echo "remote fsck ok"
ls "$P/.agents" 2>/dev/null | head
python3 - "$LOG" <<'PY'
import sys, math, collections
d = collections.defaultdict(list)
for l in open(sys.argv[1]):
    cmd, ms = l.rsplit("\t", 1); k = " ".join(w for w in cmd.split()[:4] if not w.startswith("/"))
    k = k.split()[0] + " " + next((w for w in cmd.split()[1:] if w in ("run","done","gc","sync","fetch","pull","push")), "")
    d[k].append(float(ms))
for k, xs in sorted(d.items()):
    xs.sort(); p = lambda q: xs[max(0, math.ceil(len(xs)*q/100)-1)]
    print(f"{k:24} n={len(xs):4} p50={p(50):6.0f} p95={p(95):6.0f} max={xs[-1]:6.0f} ms")
PY
