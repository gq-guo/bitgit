#!/usr/bin/env bash
# A `git` wrapper for fault injection, put first on PATH (as .../git).
# When the git command line matches the glob $KILL_AT (e.g. '*templates/*checkout*';
# fires once per $KILL_ONCE marker file), it SIGKILLs (or $KILL_SIG) the process that started
# it - bitgit - either before running git ($KILL_WHEN=before, default) or
# $KILL_DELAY seconds after git finished ($KILL_WHEN=after). Everything else
# is passed to the real git ($REAL_GIT). No hook lives in bitgit itself.
real=${REAL_GIT:?}
args=" $* "
if [ -n "${KILL_AT:-}" ] && [[ $args == $KILL_AT ]] && [ ! -e "${KILL_ONCE:?}" ]; then
  : > "$KILL_ONCE"
  parent=$PPID
  # KILL_GROUP=1: the whole process group, like a closed terminal
  [ -n "${KILL_GROUP:-}" ] && parent=-$(ps -o pgid= -p "$PPID" | tr -d ' ')
  if [ "${KILL_WHEN:-before}" = before ]; then
    kill -"${KILL_SIG:-KILL}" -- "$parent"; exit 137
  fi
  "$real" "$@"; rc=$?
  ( sleep "${KILL_DELAY:-0}"; kill -"${KILL_SIG:-KILL}" -- "$parent" ) &
  exit $rc
fi
exec "$real" "$@"
