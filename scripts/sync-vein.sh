#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Sync vendored pkg/vein from the standalone MIT vein repository.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
vein_repo="${1:-/home/codebam/Documents/git/vein}"
ref="${2:-HEAD}"

if [ ! -d "$vein_repo/.git" ]; then
    echo "sync-vein: not a git repo: $vein_repo" >&2
    exit 2
fi

rev="$(git -C "$vein_repo" rev-parse --verify "${ref}^{commit}")"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

git -C "$vein_repo" archive "$rev" pkg/vein LICENSE | tar -x -C "$tmp"
rm -rf "$root/pkg/vein"
cp -a "$tmp/pkg/vein" "$root/pkg/vein"
cp "$tmp/LICENSE" "$root/pkg/vein/LICENSE"
printf '%s\n' "$rev" > "$root/pkg/vein/UPSTREAM_COMMIT"
echo "sync-vein: vendored pkg/vein @ $rev"
