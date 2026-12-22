#!/usr/bin/env bash
# Fails if the tag or a release (draft or published) with that tag exists.
#
#   GH_REPO=owner/repo GH_TOKEN=... scripts/release/unreleased.sh vX.Y.Z
set -euo pipefail

tag=$1
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "error: bad tag '$tag'" >&2; exit 1; }
: "${GH_REPO:?GH_REPO is not set}"

tags=$(gh api "repos/$GH_REPO/git/matching-refs/tags/$tag" --jq '.[].ref')
if grep -qxF "refs/tags/$tag" <<< "$tags"; then
  echo "error: tag $tag already exists in $GH_REPO" >&2
  exit 1
fi
# Drafts have no tag yet, so look them up by their tag name in the list.
releases=$(gh release list --limit 1000 --json tagName --jq '.[].tagName')
if grep -qxF "$tag" <<< "$releases"; then
  echo "error: a release (maybe a draft) for $tag already exists in $GH_REPO; delete the draft or bump the version" >&2
  exit 1
fi
echo "$tag is not released yet"
