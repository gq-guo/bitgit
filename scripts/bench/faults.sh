#!/usr/bin/env bash
# Fault injection: SIGKILL/SIGTERM bitgit at chosen git steps, then check
# that nothing is lost, a rerun succeeds, doctor/gc clean up, no lock stays.
#   W=/scratch BG=/abs/bitgit scripts/bench/faults.sh [filter-glob]
# Uses its own BITGIT_HOME ($W/home) and the small fixture; offline.
# Output: $W/faults.tsv, one row per scenario:
#   label  killed_rc  left_behind  rerun_rc  doctor_rc  after_gc  work
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/env.sh"
"$here/mkfixtures.sh" >/dev/null 2>&1
REAL_GIT=$(command -v git); export REAL_GIT
mkdir -p "$W/killbin"; ln -sf "$here/killgit.sh" "$W/killbin/git"
OUT=$W/faults.tsv; : > "$OUT"
P=$W/proj-small; R=$W/remotes/small.git
filter=${1:-*}

reset() { rm -rf "$BITGIT_HOME" "$P/.agents"; git -C "$R" for-each-ref --format='%(refname)' refs/heads/agent | xargs -n1 -r git -C "$R" update-ref -d; }
inv() { python3 "$here/checkinv.py" "$BITGIT_HOME" "$P" | tr '\n' ';'; }

# scenario LABEL SETUP CMD KILL_AT WHEN DELAY RECOVER VERIFY [SIG] [GROUP]
scenario() {
  local label=$1 setup=$2 cmd=$3 at=$4 when=$5 delay=$6 recover=$7 verify=$8 sig=${9:-KILL} group=${10:-}
  [[ $label == $filter ]] || return 0
  reset; cd "$P"
  bash -c "$setup" >/dev/null 2>&1 || { echo "setup failed: $label" >&2; return; }
  rm -f "$W/kill.once"
  PATH="$W/killbin:$PATH" KILL_AT=$at KILL_WHEN=$when KILL_DELAY=$delay KILL_ONCE=$W/kill.once \
    KILL_SIG=$sig KILL_GROUP=$group python3 -c 'import os,sys; os.setsid(); os.execvp(sys.argv[1], sys.argv[1:])' bash -c "$cmd" >/dev/null 2>"$W/kill.err"
  local krc=$?
  [ -e "$W/kill.once" ] || krc="NOT-HIT($krc)"
  sleep 0.3
  local left; left=$(inv)
  bash -c "$recover" >/dev/null 2>"$W/rerun.err"; local rrc=$?
  "$BG" doctor >/dev/null 2>&1; local drc=$?
  "$BG" gc >/dev/null 2>&1
  local after; after=$(inv)
  local work=ok; bash -c "$verify" >/dev/null 2>&1 || work=LOST
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$label" "$krc" "${left:-clean}" "$rrc" "$drc" "${after:-clean}" "$work" | tee -a "$OUT"
  [ "$rrc" = 0 ] || sed 's/^/    rerun: /' "$W/rerun.err" | head -3
}

RUN="'$BG' run T"
OKV="true"
# --- run: Store creation, template creation, task clone
for w in before after; do
  scenario "run/store-init/$w" "" "$RUN" "*init --quiet --bare*" $w 0 "$RUN" "$OKV"
  scenario "run/store-fetch/$w" "" "$RUN" "*stores/*fetch --prune --quiet origin*" $w 0 "$RUN" "$OKV"
  scenario "run/store-symref/$w" "" "$RUN" "*symbolic-ref HEAD refs/heads/main*" $w 0 "$RUN" "$OKV"
  scenario "run/tpl-clone/$w" "" "$RUN" "*clone --quiet --local*templates/*" $w 0 "$RUN" "$OKV"
  scenario "run/tpl-checkout/$w" "" "$RUN" "*templates/*checkout --quiet --detach*" $w 0 "$RUN" "$OKV"
  scenario "run/clone-seturl/$w" "" "$RUN" "*.agents/T/*.tmp*set-url --push*" $w 0 "$RUN" "$OKV"
  scenario "run/clone-fetch/$w" "" "$RUN" "*.agents/T/*.tmp*fetch --quiet --prune --tags*" $w 0 "$RUN" "$OKV"
  scenario "run/clone-checkout/$w" "" "$RUN" "*.agents/T/*.tmp*checkout --quiet --no-track*" $w 0 "$RUN" "$OKV"
  scenario "run/clone-branches/$w" "" "$RUN" "*.agents/T/*.tmp*for-each-ref*refs/heads*" $w 0 "$RUN" "$OKV"
done
for d in 0 0.001 0.003 0.01 0.03; do
  scenario "run/after-rename/+$d" "" "$RUN" "*.agents/T/*.tmp*for-each-ref*refs/heads*" after $d "$RUN" "$OKV"
done
scenario "run/store-fetch/TERM" "" "$RUN" "*stores/*fetch --prune --quiet origin*" before 0 "$RUN" "$OKV" TERM
scenario "run/tpl-checkout/group" "" "$RUN" "*templates/*checkout --quiet --detach*" before 0 "$RUN" "$OKV" KILL 1
# template refresh (max_age 0s forces it)
TPLOLD="$RUN && '$BG' done T && printf '[template]\nmax_age = \"1s\"\n' > \"\$BITGIT_HOME/config.toml\" && sleep 1.1"
for w in before after; do
  scenario "run/tpl-refresh-fetch/$w" "$TPLOLD" "$RUN" "*templates/*fetch --quiet --prune --tags*" $w 0 "$RUN" "$OKV"
  scenario "run/tpl-refresh-checkout/$w" "$TPLOLD" "$RUN" "*templates/*checkout --quiet --detach*" $w 0 "$RUN" "$OKV"
done

# --- done: a pushed-or-not commit must never be lost
WORK="$RUN && echo precious > .agents/T/small/precious.txt && git -C .agents/T/small add precious.txt && git -C .agents/T/small commit -qm precious"
SAFE="git -C '$R' log agent/T --format=%s | grep -q precious || git -C .agents/T/small log --format=%s | grep -q precious || (cd .agents/T/small && git stash list | grep -q .)"
for w in before after; do
  scenario "done/status/$w" "$WORK" "'$BG' done T --push" "*status --porcelain*" $w 0 "'$BG' done T --push" "$SAFE"
  scenario "done/ls-remote/$w" "$WORK" "'$BG' done T --push" "*ls-remote*" $w 0 "'$BG' done T --push" "$SAFE"
  scenario "done/push/$w" "$WORK" "'$BG' done T --push" "*push --porcelain*" $w 0 "'$BG' done T --push" "$SAFE"
  scenario "done/store-update/$w" "$WORK" "'$BG' done T --push" "*stores/*fetch --quiet --no-tags*" $w 0 "'$BG' done T --push" "$SAFE"
done
# the last git call of done is `worktree list`; then archive, rename, spawn rm-trash
for d in 0 0.001 0.002 0.004 0.008 0.016; do
  scenario "done/after-checks/+$d" "$RUN" "'$BG' done T" "*worktree list*" after $d "'$BG' done T || '$BG' run T" "$OKV"
done
# killed between renaming the task directory away and archiving its manifest
# (no git call there): a preloaded link() kills bitgit as it archives
if [ "$(uname)" = Darwin ]; then pre=DYLD_INSERT_LIBRARIES; lib=$W/killlink.dylib; cc -dynamiclib -o "$lib" "$here/killlink.c"
else pre=LD_PRELOAD; lib=$W/killlink.so; cc -shared -fPIC -o "$lib" "$here/killlink.c" -ldl; fi
ARCHIVED="ls \"\$BITGIT_HOME\"/archive | grep -q -- '-T-' && [ ! -e .agents/T ] && ! ls -d .agents/.trash-* 2>/dev/null"
scenario "done/archive/kill" "$RUN" "$pre='$lib' KILL_LINK_ONCE='$W/kill.once' '$BG' done T" "*never*" before 0 "'$BG' gc" "$ARCHIVED"
scenario "done/push/TERM" "$WORK" "'$BG' done T --push" "*push --porcelain*" before 0 "'$BG' done T --push" "$SAFE" TERM

# --- gc and sync
GCSET="$RUN && '$BG' done T"
for w in before after; do
  scenario "gc/repack/$w" "$GCSET" "'$BG' gc" "*repack*" $w 0 "'$BG' gc" "$OKV"
  scenario "gc/commit-graph/$w" "$GCSET" "'$BG' gc" "*commit-graph*" $w 0 "'$BG' gc" "$OKV"
  scenario "gc/tpl-rebuild-clone/$w" "$GCSET" "'$BG' gc" "*clone --quiet --local*templates/*" $w 0 "'$BG' gc" "$OKV"
  scenario "gc/tpl-rebuild-checkout/$w" "$GCSET" "'$BG' gc" "*templates/*checkout --quiet --detach*" $w 0 "'$BG' gc && $RUN" "$OKV"
  scenario "sync/store-fetch/$w" "$GCSET && touch -t 200001010000 \$BITGIT_HOME/stores/*/bitgit-fetched" "'$BG' sync" "*stores/*fetch --prune --quiet origin*" $w 0 "'$BG' sync" "$OKV"
done
