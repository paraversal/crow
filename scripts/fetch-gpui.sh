#!/usr/bin/env bash
# Fetch GPUI (zed-industries/gpui) at a pinned commit into vendor/gpui and apply Crow's patches.
# Depth 1 and blobless: the history isn't needed.
set -euo pipefail

GPUI_REV="${GPUI_REV:-5a8fc7705245321f2b099136710c4085c74b39ba}"

cd "$(dirname "$0")/.."
dest=vendor/gpui
if [ ! -d "$dest/.git" ]; then
  git init -q "$dest"
  git -C "$dest" remote add origin https://github.com/zed-industries/gpui.git
  git -C "$dest" config extensions.partialClone origin
fi
git -C "$dest" fetch -q --depth 1 --filter=blob:none origin "$GPUI_REV"

# Check whether $dest is already at FETCH_HEAD with every patch applied in order,
# without touching file mtimes (preserving Cargo and CI rust-cache fingerprints).
already_patched() {
  [ "$(git -C "$dest" rev-parse HEAD 2>/dev/null || true)" = "$(git -C "$dest" rev-parse FETCH_HEAD)" ] || return 1
  local tmp_index
  tmp_index=$(mktemp "${TMPDIR:-/tmp}/crow-gpui-index.XXXXXX") || return 1
  cp "$dest/.git/index" "$tmp_index"
  for patch in patches/gpui-*.patch; do
    [ -e "$patch" ] || continue
    if ! GIT_INDEX_FILE="$tmp_index" git -C "$dest" apply --cached "$PWD/$patch" 2>/dev/null; then
      rm -f "$tmp_index"
      return 1
    fi
  done
  local status=0
  GIT_INDEX_FILE="$tmp_index" git -C "$dest" diff --quiet || status=$?
  rm -f "$tmp_index"
  return "$status"
}

# Crow's small fixes to GPUI, kept as patches so a fresh fetch (and CI) has them.
if ! already_patched; then
  git -C "$dest" checkout -q -f --detach FETCH_HEAD
  for patch in patches/gpui-*.patch; do
    [ -e "$patch" ] || continue
    git -C "$dest" apply "$PWD/$patch"
  done
fi
echo "GPUI at $(git -C "$dest" rev-parse --short HEAD) in $dest"
