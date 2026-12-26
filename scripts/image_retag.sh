#!/usr/bin/env bash
# Give the images built from one commit another name, without rebuilding them.
#
# docker.yml pushes the bot and the migrate image as `sha-<commit>`. Everything
# else (`master`, `vX.Y.Z`, `latest`) is a second name for those two, put on both
# together: a deploy pulls them as a pair.
#
# usage: image_retag.sh <commit> <tag>...
set -euo pipefail

image=ghcr.io/cycle-five/cracktunes
commit=${1:?usage: image_retag.sh <commit> <tag>...}
shift
[ "$#" -gt 0 ] || { echo "no tag given" >&2; exit 2; }

for name in "$image" "$image-migrate"; do
  names=()
  for tag in "$@"; do names+=(--tag "$name:$tag"); done
  docker buildx imagetools create "${names[@]}" "$name:sha-$commit"
done
