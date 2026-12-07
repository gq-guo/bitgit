#!/usr/bin/env bash
# Checks the four packages in <dist> and adds SHA256SUMS and bitgit.rb.
#
#   scripts/release/assemble.sh <version> <dist>
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)

version=$1 dist=$2
targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
cd "$dist"
for t in "${targets[@]}"; do
  f=bitgit-v$version-$t.tar.gz
  [[ -f $f && -f $f.sha256 ]] || { echo "error: $f or its .sha256 is missing" >&2; exit 1; }
  shasum -a 256 -c "$f.sha256"
done
n=$(find . -maxdepth 1 -name '*.tar.gz' | wc -l)
((n == ${#targets[@]})) || { echo "error: expected ${#targets[@]} packages, found $n" >&2; exit 1; }

cat ./*.tar.gz.sha256 | LC_ALL=C sort -k2 > SHA256SUMS
"$repo/scripts/make-formula.sh" "$version" SHA256SUMS > bitgit.rb
ruby -c bitgit.rb > /dev/null
cat SHA256SUMS
