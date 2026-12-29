#!/usr/bin/env bash
# Checks out turul-rt and turul-http into .turul/ at the revisions in ci/*.rev.
#
# They are not on crates.io yet, and Cargo cannot fetch repositories that use SHA-256 objects, so the workspace depends
# on these checkouts by path. turul-http finds turul-rt beside it. Run this after a clone and after a revision changes.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
base=${TURUL_GIT_BASE:-https://github.com/aussierobots}

for name in turul-rt turul-http; do
  revision=$(<"$root/ci/$name.rev")
  checkout=$root/.turul/$name
  if [ ! -d "$checkout/.git" ]; then
    git clone --quiet --no-checkout "$base/$name.git" "$checkout"
  elif [ -n "$(git -C "$checkout" status --porcelain)" ]; then
    echo "$checkout has local changes" >&2
    exit 1
  fi
  git -C "$checkout" cat-file -e "$revision^{commit}" 2>/dev/null || git -C "$checkout" fetch --quiet origin
  git -C "$checkout" checkout --quiet --detach "$revision"
  echo "$name $(git -C "$checkout" rev-parse HEAD)"
done
