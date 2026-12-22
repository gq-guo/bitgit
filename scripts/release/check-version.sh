#!/usr/bin/env bash
# Checks that the files quoting bitgit's version all name Cargo.toml's.
#
#   scripts/release/check-version.sh [extra-file...]          # check
#   scripts/release/check-version.sh --list [extra-file...]   # print the files, one per line
#
# extra-file: additional files that quote the version, as paths relative to
# the repository root; they are handled like the built-in ones.
#
# Cargo.lock: the bitgit package entry. The other files show the version in
# examples (`bitgit X.Y.Z (abc1234 ...)`, `you have X.Y.Z`, `X.Y.Z is the
# latest release`, ...) and the next patch version where an example offers
# an upgrade (`X.Y.Z+1 is available`, `latest   X.Y.Z+1`). Every such
# occurrence must match. scripts/release/bump.sh rewrites these files.
set -euo pipefail
cd "$(dirname "$0")/../.."

list=
if [[ ${1:-} == --list ]]; then
  list=1
  shift
fi
files=(README.md README.zh-CN.md docs/index.html docs/zh/index.html "$@")
for f in "${files[@]}"; do
  [[ -f $f && $f != /* && $f != *..* ]] || { echo "error: '$f' is not a file in the repository" >&2; exit 1; }
done
if [[ $list ]]; then
  printf '%s\n' Cargo.toml Cargo.lock "${files[@]}"
  exit 0
fi

version=$(scripts/release/version.sh)
IFS=. read -r major minor patch <<< "$version"
next=$major.$minor.$((patch + 1))
bad=0

lock=$(awk '/^name = "bitgit"$/ { getline; print; exit }' Cargo.lock)
if [[ $lock != "version = \"$version\"" ]]; then
  echo "Cargo.lock: bitgit entry has '$lock', expected version = \"$version\"" >&2
  bad=1
fi

for f in "${files[@]}"; do
  V=$version N=$next perl -ne '
    BEGIN { $v = $ENV{V}; $n = $ENV{N}; $bad = 0; $seen = 0 }
    my $s = qr/(\d+\.\d+\.\d+)/;
    while (/(?:\bbitgit |you have |class="ver">|^current +|\(v)$s|$s(?= is the latest release)/g) {
      my $x = $1 // $2;
      if ($x eq $v) { $seen++ } else { print STDERR "$ARGV:$.: $x, expected $v\n"; $bad = 1 }
    }
    while (/$s(?= is available)|^latest +$s/g) {
      my $x = $1 // $2;
      if ($x ne $n) { print STDERR "$ARGV:$.: $x, expected $n (the next version)\n"; $bad = 1 }
    }
    END {
      print STDERR "$ARGV: no example names $v\n" and $bad = 1 unless $seen;
      exit $bad;
    }
  ' "$f" || bad=1
done

if ((bad)); then
  echo "error: files above do not match Cargo.toml version $version; run scripts/release/bump.sh" >&2
  exit 1
fi
echo "every file names version $version"
