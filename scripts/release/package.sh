#!/usr/bin/env bash
# Packages a release build of one target into dist/.
#
#   scripts/release/package.sh <target> <version>
#
# Expects target/<target>/release/bitgit (cargo build --release --locked
# --target <target>) built on a machine that can run it. Checks that
# `bitgit --version` names <version>, then writes
#   dist/bitgit-v<version>-<target>.tar.gz          (one top-level directory)
#   dist/bitgit-v<version>-<target>.tar.gz.sha256   (shasum format)
set -euo pipefail
cd "$(dirname "$0")/../.."

target=$1 version=$2
[[ $target =~ ^[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_-]+$ ]] || { echo "error: bad target '$target'" >&2; exit 1; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "error: bad version '$version'" >&2; exit 1; }
bin=target/$target/release/bitgit
name=bitgit-v$version-$target

out=$("$bin" --version)
echo "$out"
if [[ $out != "bitgit $version "* ]]; then
  echo "error: '$bin --version' does not start with 'bitgit $version '" >&2
  exit 1
fi
if [[ $target == *-linux-gnu ]]; then
  # The newest glibc symbol version the binary needs (its glibc floor).
  echo "glibc floor: $(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)"
fi

mkdir -p dist
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/$name"
cp "$bin" LICENSE README.md README.zh-CN.md "$stage/$name/"
cp -R skills "$stage/$name/"
# No macOS extended-attribute (._*) entries in the archive.
COPYFILE_DISABLE=1 tar -C "$stage" -czf "dist/$name.tar.gz" "$name"
(cd dist && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
cat "dist/$name.tar.gz.sha256"
