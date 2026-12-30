#!/usr/bin/env bash
# Fast-forward a git checkout to origin/main after a landing, so the main checkout follows the trunk. A checkout that is
# an ancestor of origin/main moves forward when no path the incoming commits change has local changes (a tracked
# modification or an untracked file); otherwise the blocking path is named. A diverged or unreachable one is named too,
# and left as it is. A lane worktree (HEAD on a frank/lane/ branch) is refused: its branch is the unit's own base, and
# fast-forwarding it moved a lane under its running unit (measured 2026-12-21: lane worktree 4ec311d4bb9 moved to
# a070560d370 by `merge origin/main: Fast-forward`).
# Never resets, stashes or checks out, skips its own fetch while an install holds the install lock, and without an update
# source always exits 0, so a landing's result does not depend on it.
#
# With an update source (`frank host update` passes the bare repository it pushed its build commit to, and the commit's
# full id), the target is that commit: its refs/frank/host-update/<full id> is fetched from the source, origin is not
# fetched, and no GitHub call is made. The source and the id come together or not at all: one without the other exits 1
# before anything is touched. A fetch from the source that fails is named and exits 1. The refusals and the fast-forward
# keep their exit 0.
#
#   tools/checkout-ff.sh <repo> [<update-source> <update-sha>]
set -uo pipefail

repo=${1:?repo path}
update_source=${2:-}
update_sha=${3:-}
if [ -n "$update_source$update_sha" ] && { [ -z "$update_source" ] || [ -z "$update_sha" ]; }; then
  echo "checkout: the update source and the update sha must be given together"
  exit 1
fi
top=$(git -C "$repo" rev-parse --show-toplevel 2>/dev/null) || { echo "checkout: no git repo at $repo"; exit 0; }
branch=$(git -C "$top" symbolic-ref -q HEAD || true)
case "$branch" in
  refs/heads/frank/lane/*) echo "checkout: refused $top (lane worktree on ${branch#refs/heads/}; a lane is not fast-forwarded)"; exit 0 ;;
esac

if [ -n "$update_source" ]; then
  # The build commit `frank host update` sent, under its own ref. It moves no origin/main, the ref an install reads, so the
  # install lock below does not apply to it. A failed fetch is a real fault and is named.
  ref="refs/frank/host-update/$update_sha"
  if ! git -C "$top" fetch -q "$update_source" "+$ref:$ref"; then
    echo "checkout: fetch of the build commit from $update_source failed; left at $(git -C "$top" rev-parse --short HEAD)"
    exit 1
  fi
  target=$ref
else
  target=origin/main
  # `frank update` builds the sha it reads as `git rev-parse origin/main` in update.repo, the main checkout
  # (crates/frank-update/src/update.rs:372-373, :1242), and the fetch below moves that ref. An install that is running
  # while a landing fetches would then compare its own build against the landing's sha (measured 2026-12-10 17:59:
  # `installed ced42fd7, this run built 5dfece1c` while a landing advanced the main checkout; the installer's exact
  # cause is unverified). So while an install holds its lock this fetch waits; the checkout still advances to the local
  # ref, which is not what the installer reads. A held installer's own fetch and its stale-tree guard are its business
  # (tools/install-verify.sh): a landing whose install meets a held lock is not queued here.
  lock=${INSTALL_VERIFY_LOCK:-/tmp/install-verify.lock}
  holder=$(cat "$lock/pid" 2>/dev/null || true)
  fetched=1
  if [ -n "$holder" ] && kill -0 "$holder" 2>/dev/null; then
    fetched=
    echo "checkout: no fetch (an install holds $lock, pid $holder)"
  fi

  if [ -n "$fetched" ] && ! git -C "$top" fetch -q origin; then
    echo "checkout: fetch failed; left at $(git -C "$top" rev-parse --short HEAD)"
    exit 0
  fi
fi
head=$(git -C "$top" rev-parse HEAD)
short=$(git -C "$top" rev-parse --short HEAD)
trunk=$(git -C "$top" rev-parse "$target")
if [ "$head" = "$trunk" ]; then
  echo "checkout: already at $target"
  exit 0
fi
incoming=()
while IFS= read -r -d '' p; do incoming+=("$p"); done < <(git -C "$top" diff --no-renames --name-only -z "$head" "$target")
blocked=
if [ "${#incoming[@]}" -gt 0 ]; then
  blocked=$(GIT_LITERAL_PATHSPECS=1 git -C "$top" status --porcelain --untracked-files=all --ignored=traditional -- ${incoming[@]+"${incoming[@]}"})
fi
if [ -n "$blocked" ]; then
  echo "checkout: left at $short (dirty tree: $(printf '%s\n' "$blocked" | cut -c4- | paste -sd, -) would be overwritten)"
  exit 0
fi
if ! git -C "$top" merge-base --is-ancestor "$head" "$target"; then
  echo "checkout: left at $short (not an ancestor of $target)"
  exit 0
fi
if ! git -C "$top" merge -q --ff-only --no-overwrite-ignore --no-autostash "$target"; then
  echo "checkout: left at $short (merge failed)"
  exit 0
fi
echo "checkout: fast-forwarded $short..$(git -C "$top" rev-parse --short "$target")"
exit 0
