#!/usr/bin/env bash
# Changes bitgit's version everywhere it is quoted, then checks the result.
#
#   scripts/release/bump.sh <new X.Y.Z> [extra-file...]
#
# Rewrites only the files scripts/release/check-version.sh lists:
# Cargo.toml's [package] version, Cargo.lock's bitgit entry (a direct edit,
# no cargo command), and in the others the exact old version and the old
# next patch version (used in upgrade examples). Review `git diff`, commit.
# extra-file: additional files that quote the version, as paths relative to
# the repository root; they are handled like those others.
set -euo pipefail
cd "$(dirname "$0")/../.."

semver='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
[[ $# -ge 1 && $1 =~ $semver ]] || { echo "usage: $0 <new version X.Y.Z> [extra-file...]" >&2; exit 1; }
new=$1
shift
old=$(scripts/release/version.sh)
files=$(scripts/release/check-version.sh --list "$@") # fails on a missing file before anything changes

IFS=. read -r o1 o2 o3 <<< "$old"
IFS=. read -r n1 n2 n3 <<< "$new"
if ! ((n1 > o1 || (n1 == o1 && (n2 > o2 || (n2 == o2 && n3 > o3))))); then
  echo "error: $new is not newer than $old" >&2
  exit 1
fi
old_next=$o1.$o2.$((o3 + 1)) new_next=$n1.$n2.$((n3 + 1))

# shortcut: perl -i on each file in turn; a failure midway leaves earlier files changed (git checkout -- . undoes it).
OLD=$old NEW=$new perl -i -pe '
  $pkg = /^\[package\]$/ if /^\[/;
  s/^version = "\Q$ENV{OLD}\E"$/version = "$ENV{NEW}"/ if $pkg;
' Cargo.toml
OLD=$old NEW=$new perl -i -pe '
  s/^version = "\Q$ENV{OLD}\E"$/version = "$ENV{NEW}"/ if $bitgit;
  $bitgit = /^name = "bitgit"$/;
' Cargo.lock

while IFS= read -r f; do
  [[ $f == Cargo.toml || $f == Cargo.lock ]] && continue
  # Next version first: when new = old next, the other order would turn the
  # just-written new version into new next.
  OLD=$old_next NEW=$new_next perl -i -pe 's/(?<![\d.])\Q$ENV{OLD}\E(?!\.?\d)/$ENV{NEW}/g' "$f"
  OLD=$old NEW=$new perl -i -pe 's/(?<![\d.])\Q$ENV{OLD}\E(?!\.?\d)/$ENV{NEW}/g' "$f"
done <<< "$files"

scripts/release/check-version.sh "$@"
echo "bumped $old -> $new; review git diff, then commit"
