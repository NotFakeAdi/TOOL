#!/usr/bin/env bash
# Back up the engine's durable state and the (already encrypted) keystore.
#
#   backup.sh <data_dir> <keystore_file> <dest_dir>
#
# Produces <dest_dir>/tool-<UTC stamp>.tar.gz with a SHA256SUMS manifest
# inside. Safe while the engine runs: the journal and ledger are append-only
# with per-record checksums, so a copy taken mid-append ends in at most one
# torn record, which recovery cuts off (never guesses). The keystore is
# copied as stored (argon2id + ChaCha20-Poly1305); the passphrase is never
# part of a backup.
set -euo pipefail
umask 077

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <data_dir> <keystore_file> <dest_dir>" >&2
  exit 2
fi
data_dir=$1
keystore=$2
dest=$3

[ -d "$data_dir" ] || { echo "no data dir: $data_dir" >&2; exit 1; }
[ -f "$keystore" ] || { echo "no keystore: $keystore" >&2; exit 1; }
mkdir -p "$dest"

stamp=$(date -u +%Y%m%dT%H%M%SZ)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
snap="$work/tool-$stamp"
mkdir -p "$snap/data"

# Durable state only: the arm file and leases are deliberately excluded (a
# restored engine must be re-armed by a person).
for f in journal.bin ledger.bin audit.jsonl alerts.jsonl; do
  [ -f "$data_dir/$f" ] && cp -p "$data_dir/$f" "$snap/data/$f"
done
if [ -d "$data_dir/backfill" ]; then
  mkdir -p "$snap/data/backfill"
  for f in history.jsonl cursor.json; do
    [ -f "$data_dir/backfill/$f" ] && cp -p "$data_dir/backfill/$f" "$snap/data/backfill/$f"
  done
fi
cp -p "$keystore" "$snap/keystore"

(cd "$snap" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS)
tar -C "$work" -czf "$dest/tool-$stamp.tar.gz.partial" "tool-$stamp"
sync -f "$dest/tool-$stamp.tar.gz.partial" 2>/dev/null || sync
mv "$dest/tool-$stamp.tar.gz.partial" "$dest/tool-$stamp.tar.gz"
echo "$dest/tool-$stamp.tar.gz"
