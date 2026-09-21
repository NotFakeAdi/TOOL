#!/usr/bin/env bash
# Restore a backup made by backup.sh into an EMPTY data directory.
#
#   restore.sh <backup.tar.gz> <new_data_dir> <keystore_dest>
#
# Refuses to write into a non-empty directory (never merges over live state)
# and verifies every file against the manifest before anything is placed.
# The restored engine is not armed: arming is always a person's decision.
set -euo pipefail
umask 077

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <backup.tar.gz> <new_data_dir> <keystore_dest>" >&2
  exit 2
fi
archive=$1
target=$2
keystore_dest=$3

[ -f "$archive" ] || { echo "no archive: $archive" >&2; exit 1; }
if [ -e "$target" ] && [ -n "$(ls -A "$target" 2>/dev/null)" ]; then
  echo "refusing: $target is not empty (restore into a fresh directory)" >&2
  exit 1
fi
[ -e "$keystore_dest" ] && { echo "refusing: $keystore_dest exists" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -C "$work" -xzf "$archive"
snap=$(find "$work" -mindepth 1 -maxdepth 1 -type d -name 'tool-*' | head -1)
[ -n "$snap" ] || { echo "archive has no tool-* snapshot" >&2; exit 1; }
(cd "$snap" && sha256sum --quiet -c SHA256SUMS) || { echo "manifest check FAILED" >&2; exit 1; }

mkdir -p "$target"
cp -rp "$snap/data/." "$target/"
mkdir -p "$(dirname "$keystore_dest")"
cp -p "$snap/keystore" "$keystore_dest"
echo "restored $(find "$target" -type f | wc -l) files into $target; keystore at $keystore_dest"
echo "next: engine inspect --data-dir $target, then start the engine (it re-reads chain holdings and reconciles)"
