#!/usr/bin/env bash
# Prints the version in Cargo.toml's [package] table.
#
#   scripts/release/version.sh [tag]
#
# With a tag (e.g. v1.2.3, the version to release) it first checks the tag is
# vX.Y.Z and names exactly that version, and that every file quoting the
# version agrees (check-version.sh); otherwise it fails and prints nothing to
# stdout.
set -euo pipefail
cd "$(dirname "$0")/../.."

version=$(awk '
  /^\[/ { pkg = ($0 == "[package]") }
  pkg && /^version *= *"/ { sub(/^version *= *"/, ""); sub(/".*$/, ""); print; exit }
' Cargo.toml)
semver='(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
if ! [[ $version =~ ^${semver}$ ]]; then
  echo "error: Cargo.toml version '$version' is not X.Y.Z" >&2
  exit 1
fi
if (($# > 0)); then
  tag=$1
  if ! [[ $tag =~ ^v${semver}$ ]]; then
    echo "error: tag '$tag' is not vX.Y.Z" >&2
    exit 1
  fi
  if [[ ${tag#v} != "$version" ]]; then
    echo "error: tag $tag does not match Cargo.toml version $version" >&2
    exit 1
  fi
  scripts/release/check-version.sh >&2
fi
echo "$version"
