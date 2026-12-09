#!/usr/bin/env bash
# Benchmark matrix for bitgit. Offline: every remote is a local bare repo.
#   W=/scratch BG=/abs/path/bitgit scripts/bench/bench.sh [section...]
# Sections: run git done status maint conc base (default: all).
# Results are appended to $W/results.tsv:
#   label  n  p50  p95  min  max  mean   (milliseconds)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/env.sh"
"$here/mkfixtures.sh"
N=${N:-10}
OUT=$W/results.tsv
T() { python3 "$here/timeit.py" -n "$N" --out "$OUT" "$@"; }
store() { ls -d "$BITGIT_HOME"/stores/*"$1".git; }
fresh() { touch "$(store "$1")/bitgit-fetched"; }          # inside the TTL
stale() { touch -t 200001010000 "$(store "$1")/bitgit-fetched"; }  # far outside it
warm() { (cd "$W/proj-$1" && "$BG" run warm >/dev/null 2>&1 && "$BG" done warm >/dev/null 2>&1) || true; }

sec_run() {
  for p in small medium large; do
    warm $p; cd "$W/proj-$p"
    T --prep "touch '$(store $p)/bitgit-fetched'" --post "'$BG' done r{i} --discard" \
      "run/$p/new,fresh" "'$BG' run r{i}"
    T --prep "touch -t 200001010000 '$(store $p)/bitgit-fetched'" --post "'$BG' done s{i} --discard" \
      "run/$p/new,stale" "'$BG' run s{i}"
    "$BG" run keep >/dev/null 2>&1
    T "run/$p/resume" "'$BG' run keep"
    "$BG" done keep --discard >/dev/null
  done
  warm 5; warm 20
  for p in 5 20; do
    cd "$W/proj-$p"
    T --prep "for s in '$BITGIT_HOME'/stores/*.git; do touch \"\$s/bitgit-fetched\"; done" \
      --post "'$BG' done r{i} --discard" "run/proj-$p/new,fresh" "'$BG' run r{i}"
  done
  cd "$W/proj-20"
  T --post "'$BG' done q{i} --discard" "run/proj-20/--repo 1 of 20" "'$BG' run q{i} --repo m07"
}

sec_git() {
  for p in medium large; do
    warm $p; cd "$W/proj-$p"
    "$BG" run g >/dev/null; c=$W/proj-$p/.agents/g/$p
    T --prep "rm -rf '$W/gc' && cp -cR '$c' '$W/gc'" "git/$p/status (first in clone)" "git -C '$W/gc' status --porcelain"
    T "git/$p/status (warm)" "git -C '$c' status --porcelain"
    T --prep "touch '$(store $p)/bitgit-fetched'" "git/$p/fetch (TTL fresh)" "git -C '$c' fetch -q"
    T --prep "touch -t 200001010000 '$(store $p)/bitgit-fetched'" "git/$p/fetch (TTL expired, no news)" "git -C '$c' fetch -q"
    T --post "git -C '$c' checkout -q -" "git/$p/checkout main~200 and back" "git -C '$c' checkout -q --detach main~200 2>/dev/null || git -C '$c' checkout -q --detach origin/main~200"
    "$BG" done g --discard >/dev/null; rm -rf "$W/gc"
  done
}

sec_done() {
  for p in medium large; do
    warm $p; cd "$W/proj-$p"
    T --prep "'$BG' run d{i}" "done/$p/untouched" "'$BG' done d{i}"
    T --prep "'$BG' run u{i} && git -C .agents/u{i}/$p commit -q --allow-empty -m wip" --post "'$BG' done u{i} --discard" \
      --allow-fail "done/$p/unpushed commit (blocked)" "'$BG' done u{i}"
    T --prep "'$BG' run p{i} && echo x >> .agents/p{i}/$p/d0000/f0000000.txt && git -C .agents/p{i}/$p commit -qam wip" \
      --post "git -C '$W/remotes/$p.git' branch -qD agent/p{i}" "done/$p/--push" "'$BG' done p{i} --push"
  done
  warm pr; cd "$W/proj-pr"
  T --prep "'$BG' run p{i} && echo x >> .agents/p{i}/pr/d0000/f0000000.txt && git -C .agents/p{i}/pr commit -qam wip" \
    --post "git -C '$W/remotes/pr.git' branch -qD agent/p{i}" "done/pr/--pr (fake gh)" "'$BG' done p{i} --pr"
  warm 5; cd "$W/proj-5"
  T --prep "'$BG' run d{i}" "done/proj-5/untouched" "'$BG' done d{i}"
  T --prep "'$BG' run p{i} && for r in m01 m02 m03 m04 m05; do echo x >> .agents/p{i}/\$r/d0000/f0000000.txt && git -C .agents/p{i}/\$r commit -qam wip; done" \
    --post "for r in m01 m02 m03 m04 m05; do git -C '$W/remotes/'\$r.git branch -qD agent/p{i}; done" "done/proj-5/--push" "'$BG' done p{i} --push"
}

sec_status() {
  warm medium; cd "$W/proj-medium"
  for n in 0 10 100; do
    have=$(ls .agents 2>/dev/null | grep -c '^st' || true)
    for i in $(seq $((have + 1)) $n); do "$BG" run st$i >/dev/null; done
    T "status/$n tasks" "'$BG' status"
  done
  for i in $(seq 1 100); do "$BG" done st$i >/dev/null & [ $((i % 10)) = 0 ] && wait; done; wait
}

sec_maint() {
  warm medium; warm large; cd "$W/proj-medium"
  T -n 3 "sync/medium (stores fresh)" "'$BG' sync"
  T -n 3 "doctor" "'$BG' doctor"
  T -n 3 "gc (medium+large+5+20+pr)" "'$BG' gc"
}

sec_conc() {
  warm medium; cd "$W/proj-medium"
  for c in 1 5 20 50; do
    for rep in 1 2 3; do
      touch "$(store medium)/bitgit-fetched"
      s=$(python3 -c 'import time; print(time.time())')
      for i in $(seq 1 $c); do
        ( t0=$(python3 -c 'import time; print(time.time())'); "$BG" run c$i >/dev/null 2>>"$W/conc.err" || echo FAIL >>"$W/conc.err"
          python3 -c "import time; print((time.time()-$t0)*1000)" >> "$W/conc-$c.txt" ) &
      done; wait
      e=$(python3 -c "import time; print((time.time()-$s)*1000)")
      echo -e "conc/$c runs wall (rep $rep)\t1\t${e%.*}" | tee -a "$OUT"
      for i in $(seq 1 $c); do "$BG" done c$i --discard >/dev/null & done; wait
    done
    python3 -c "
import math; xs=sorted(float(l) for l in open('$W/conc-$c.txt')); p=lambda q: xs[max(0,math.ceil(len(xs)*q/100)-1)]
print(f'conc/$c per-run latency\t{len(xs)}\t{p(50):.0f}\t{p(95):.0f}\t{xs[0]:.0f}\t{xs[-1]:.0f}\t{sum(xs)/len(xs):.0f}')" | tee -a "$OUT"
    rm -f "$W/conc-$c.txt"
  done
}

sec_base() {
  for p in medium large; do
    cd "$W"
    T --post "rm -rf '$W/b{i}'" "baseline/$p/git clone file:// (full copy)" "git clone -q 'file://$W/remotes/$p.git' '$W/b{i}'"
    T --post "rm -rf '$W/b{i}'" "baseline/$p/git clone --local (hardlinks)" "git clone -q '$W/remotes/$p.git' '$W/b{i}'"
    rm -rf "$W/main-$p"; git clone -q "$W/remotes/$p.git" "$W/main-$p"
    T --post "git -C '$W/main-$p' worktree remove --force '$W/wt{i}'" "baseline/$p/git worktree add" \
      "git -C '$W/main-$p' worktree add -q -b wt{i} '$W/wt{i}' origin/main"
    rm -rf "$W/main-$p"
  done
}

sections=${*:-run git done status maint conc base}
for s in $sections; do echo "== $s" >&2; "sec_$s"; done
