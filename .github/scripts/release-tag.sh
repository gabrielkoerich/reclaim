#!/bin/sh
# Prints absent or match for a release tag. Fails when the tag is at a commit other than GITHUB_SHA,
# so a second push that computed the same version cannot ship under it, or is missing with "required"
set -eu
tag="$1"
mode="${2:-}"

if ! ref=$(gh api "repos/$GITHUB_REPOSITORY/git/ref/tags/$tag" --jq '.object.type + " " + .object.sha' 2>/dev/null); then
  if [ "$mode" = required ]; then
    echo "::error::$tag does not exist" >&2
    exit 1
  fi
  echo absent
  exit 0
fi

type="${ref%% *}"
sha="${ref#* }"
# An annotated tag points at a tag object, which points at the commit
if [ "$type" = tag ]; then
  sha=$(gh api "repos/$GITHUB_REPOSITORY/git/tags/$sha" --jq '.object.sha')
fi

if [ "$sha" != "$GITHUB_SHA" ]; then
  echo "::error::$tag points at $sha, this run builds $GITHUB_SHA" >&2
  exit 1
fi
echo match
