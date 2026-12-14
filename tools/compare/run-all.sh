#!/usr/bin/env bash
# Reproduce the whole recovery comparison (docs/comparison.md):
#
#   tools/compare/run-all.sh [work dir]     # default: target/tmp/compare
#
# 1. makes the test files (make-corpus.sh)
# 2. builds the nine drive images (make-fat-images.sh, mkimages/)
# 3. runs Foundling (target/debug/foundling, built if missing), PhotoRec,
#    foremost and scalpel on each image
# 4. scores every output by content (score.py) and prints the tables
#
# Needs: ImageMagick, exiftool, ffmpeg (libx264, libmp3lame), pandoc,
# LibreOffice, pdflatex, sqlite3, dosfstools, mtools, util-linux sfdisk,
# ntfs-3g tools (mkntfs, ntfscp), e2fsprogs, photorec, foremost, scalpel.
# No root, no mounting. About 1.5 GB of space while it runs (images are
# sparse where possible); set KEEP=1 to keep the images and outputs.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
work=${1:-$repo/target/tmp/compare}
mkdir -p "$work"
work=$(cd "$work" && pwd)
export TMPDIR=${TMPDIR:-$repo/target/tmp}
mkdir -p "$TMPDIR"
here=$repo/tools/compare
foundling=${FOUNDLING:-$repo/target/debug/foundling}
[ -x "$foundling" ] || cargo build -p foundling-cli --manifest-path "$repo/Cargo.toml"

[ -f "$work/corpus/SHA256SUMS" ] || "$here/make-corpus.sh" "$work/corpus"
"$here/make-fat-images.sh" "$work/corpus" "$work/images" >/dev/null
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/target/compare-build} \
  cargo run -q --manifest-path "$here/mkimages/Cargo.toml" -- "$work/corpus" "$work/images"

# Scalpel ships with every type commented out: switch on the usual ones.
sed -E 's/^#[[:space:]]*((jpg|png|pdf|zip)[[:space:]])/\1/; s/^#[[:space:]]*(mov[[:space:]].*(moov|mdat))/\1/;
        s/^#[[:space:]]*(doc[[:space:]]+y[[:space:]]+10000000[[:space:]]+\\xd0\\xcf\\x11\\xe0\\xa1\\xb1)$/\1/' \
  /etc/scalpel/scalpel.conf > "$work/scalpel.conf"

# Per scenario: Foundling's answers to "what happened", and PhotoRec's
# command (partition 1 and its free space, as PhotoRec's guide advises for
# deleted files; the whole disk where there is no partition table).
declare -A F P
F[s1-fat32-deleted]="--what deleted --media card"
F[s2-fat32-formatted]="--what formatted --format-took quick --used-since no --media card"
F[s3-fat32-reused]="--what formatted --format-took quick --used-since little --media card"
F[s4-fat32-fragmented]="--what deleted --media card"
F[s4b-fat32-fragmented-simple]="--what deleted --media card"
F[s5-exfat-deleted]="--what deleted --media card"
F[s6-ntfs-deleted]="--what deleted --media external-hdd"
F[s7-ext4-deleted]="--what deleted --media external-hdd"
F[s8-mbr-wiped]="--what not-working --media usb-stick --all"
for s in s1-fat32-deleted s2-fat32-formatted s3-fat32-reused s4-fat32-fragmented s4b-fat32-fragmented-simple s5-exfat-deleted s6-ntfs-deleted; do
  P[$s]="1,freespace,search"
done
P[s7-ext4-deleted]="partition_none,options,mode_ext2,freespace,search"
P[s8-mbr-wiped]="partition_none,wholespace,search"

mkdir -p "$work/results"
for s in s1-fat32-deleted s2-fat32-formatted s3-fat32-reused s4-fat32-fragmented s4b-fat32-fragmented-simple s5-exfat-deleted s6-ntfs-deleted s7-ext4-deleted s8-mbr-wiped; do
  img=$work/images/$s.img
  man=$work/images/$s.manifest
  o=$work/out/$s
  rm -rf "$o"
  mkdir -p "$o/photorec"
  echo "== $s" >&2
  # shellcheck disable=SC2086
  "$foundling" recover "$img" --to "$o/foundling" --no-questions ${F[$s]} > "$o/foundling.log" 2>&1 || echo "foundling failed on $s" >&2
  # What Foundling says about each file (intact / partly overwritten), to check against the copies.
  # shellcheck disable=SC2086
  "$foundling" scan "$img" --json --no-questions ${F[$s]} > "$o/foundling-scan.json" 2>/dev/null || true
  (cd "$o/photorec" && photorec /log /d recup /cmd "$img" "${P[$s]}" > /dev/null 2>&1) || echo "photorec failed on $s" >&2
  foremost -Q -t all -i "$img" -o "$o/foremost" > /dev/null 2>&1 || echo "foremost failed on $s" >&2
  scalpel -c "$work/scalpel.conf" -o "$o/scalpel" "$img" > /dev/null 2>&1 || echo "scalpel failed on $s" >&2
  for t in foundling photorec foremost scalpel; do
    python3 -I "$here/score.py" "$work/corpus" "$img" "$man" "$o/$t" "$t" "${s%%-*}" > "$work/results/$s.$t.json"
  done
done
python3 -I "$here/score.py" --table "$work"/results/*.json | tee "$work/results/tables.md"
if [ -z "${KEEP:-}" ]; then rm -rf "$work/images" "$work/out"; fi
