#!/usr/bin/env bash
# Before/after numbers for several bitgit builds on the paths prototypes touch.
#   S=/scratch scripts/bench/compare.sh NAME=/abs/dir/bitgit ...
# Each build gets its own W=$S/cmp-NAME (own fixtures, Stores, templates).
# Builds are interleaved per case (case outer, build inner) so that load
# drift on a busy machine hits all builds alike.
# Results: $S/compare.tsv  (label prefixed with NAME).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
: "${S:?}"; N=${N:-10}; builds=("$@")
with() { # with SPEC FUNCTION: run FUNCTION in that build's environment
  local name=${1%%=*} bin=${1#*=}
  ( export W=$S/cmp-$name BG=$bin NAME=$name; . "$here/env.sh"; "$2" )
}
T() { python3 "$here/timeit.py" -n "$N" --out "$S/compare.tsv" "$@"; }
fresh_all() { echo "for s in '$BITGIT_HOME'/stores/*.git; do touch \"\$s/bitgit-fetched\"; done"; }
setup() {
  "$here/mkfixtures.sh" >/dev/null 2>&1
  for p in medium large 5 20 pr5; do (cd "$W/proj-$p" && "$BG" run warm >/dev/null 2>&1 && "$BG" done warm >/dev/null 2>&1) || true; done
}
case_run() { for p in medium large 5 20; do cd "$W/proj-$p"
  T --prep "$(fresh_all)" --post "'$BG' done r{i} --discard" "$NAME run/proj-$p/new" "'$BG' run r{i}"; done; }
case_status() { for p in medium large; do cd "$W/proj-$p"
  T --prep "$(fresh_all) && '$BG' run g{i}" --post "'$BG' done g{i} --discard" \
    "$NAME git/$p/first status in new clone" "git -C .agents/g{i}/$p status --porcelain"; done; }
case_conc() { cd "$W/proj-medium"
  for c in 20 50; do eval "$(fresh_all)"
    s=$(python3 -c 'import time; print(time.time())')
    for i in $(seq 1 $c); do "$BG" run k$i >/dev/null 2>&1 & done; wait
    echo -e "$NAME conc/$c runs wall\t1\t$(python3 -c "import time; print(round((time.time()-$s)*1000))")" | tee -a "$S/compare.tsv"
    for i in $(seq 1 $c); do "$BG" done k$i --discard >/dev/null 2>&1 & done; wait
  done; }
case_pr() { cd "$W/proj-pr5"
  FAKE_GH_DELAY=2.5 python3 "$here/timeit.py" -n 3 --out "$S/compare.tsv" \
    --prep "'$BG' run p{i} && for r in pr1 pr2 pr3 pr4 pr5; do echo x >> .agents/p{i}/\$r/d0000/f0000000.txt && git -C .agents/p{i}/\$r commit -qam 'p{i} change'; done" \
    --post "for r in pr1 pr2 pr3 pr4 pr5; do git -C '$W/remotes/'\$r.git branch -qD agent/p{i}; done" \
    "$NAME done/proj-pr5/--pr (gh 2.5s each)" "'$BG' done p{i} --pr"; }
case_done() { for p in medium large; do cd "$W/proj-$p"
  T -n "${NDONE:-5}" --prep "$(fresh_all) && '$BG' run d{i}" "$NAME done/$p/untouched" "'$BG' done d{i}"; done; }
case_status100() { cd "$W/proj-medium"
  for i in $(seq 1 100); do "$BG" run st$i >/dev/null 2>&1; done
  T -n 5 "$NAME status/100 tasks" "'$BG' status"
  for i in $(seq 1 100); do "$BG" done st$i --discard >/dev/null 2>&1; done; }
case_maint() { cd "$W/proj-medium"
  T -n 3 --prep "$(fresh_all)" "$NAME sync/proj-medium (stores fresh)" "'$BG' sync"
  cd "$W/proj-20"; T -n 3 --prep "$(fresh_all)" "$NAME sync/proj-20 (stores fresh)" "'$BG' sync"
  T -n 3 "$NAME gc (all fixtures)" "'$BG' gc"; }
for b in "${builds[@]}"; do with "$b" setup; done
for c in ${CASES:-run status conc pr done status100 maint}; do for b in "${builds[@]}"; do with "$b" "case_$c"; done; done
