#!/usr/bin/env bash
# Wait for master's CI to push the images built from a commit.
#
# Prints `found=true` once both are in the registry. Prints `found=false` when
# they aren't coming: the commit has no master run, or its run ended without
# them (a later merge cancels it). The caller then builds them itself.
#
# usage: wait_for_image.sh <commit>        needs GH_TOKEN with actions: read
set -euo pipefail

image=ghcr.io/cycle-five/cracktunes
commit=${1:?usage: wait_for_image.sh <commit>}
poll=${POLL_SECONDS:-20}
# A run can take a moment to appear when the tag is pushed right after the merge.
grace=${GRACE_POLLS:-6}

pushed() {
  docker buildx imagetools inspect "$image:sha-$commit" >/dev/null 2>&1 \
    && docker buildx imagetools inspect "$image-migrate:sha-$commit" >/dev/null 2>&1
}

for ((n = 1; ; n++)); do
  # 🔑 The run's state is read BEFORE the registry: the other way round, a run
  # that pushes and ends between the two reads would look like a failure.
  state=$(gh run list --workflow ci_workflow.yml --event push --branch master \
    --commit "$commit" --limit 1 --json status --jq '.[0].status // "none"')
  if pushed; then
    echo "found=true"
    exit 0
  fi
  echo "poll $n: master's CI run is '$state', no image yet" >&2
  if [ "$state" = completed ] || { [ "$state" = none ] && [ "$n" -ge "$grace" ]; }; then
    echo "found=false"
    exit 0
  fi
  sleep "$poll"
done
