#!/usr/bin/env bash
# Build the FAT32 scenarios (1-4) and the wiped-partition-table scenario (8)
# with the real tools: sfdisk, mkfs.vfat, mtools, mkntfs, ntfscp. Nothing is
# mounted and nothing needs root.
#
#   tools/compare/make-fat-images.sh <corpus dir> <out dir>
#
# For each scenario NAME it writes <out>/NAME.img and <out>/NAME.manifest.
# A manifest line is: <role> TAB <corpus path> TAB <path on the drive>
#   role "target": a file the owner lost and wants back
#   role "other":  a file still on the drive (live, or written after the loss)
set -euo pipefail
corpus=$(cd "${1:?corpus dir}" && pwd)
out=${2:?out dir}
mkdir -p "$out"
out=$(cd "$out" && pwd)
export MTOOLS_SKIP_CHECK=1 MTOOLS_NO_VFAT=0

P=$corpus/photos V=$corpus/videos D=$corpus/docs M=$corpus/misc A=$corpus/music

# A 200 MiB card: MBR, one FAT32 partition at 1 MiB, 2 KiB clusters.
new_card() { # img
  rm -f "$1"
  truncate -s 200M "$1"
  echo 'start=2048, type=c' | sfdisk -q "$1"
  quick_format "$1"
}
# mkfs.vfat writes a new boot sector, FATs and root folder and leaves the
# data area alone, like a camera's or Windows' quick format.
quick_format() { mkfs.vfat -F 32 -s 4 --offset 2048 -i 1234ABCD -n EOS_DIGITAL "$1" $((199 * 1024)) >/dev/null; }
# Point FSInfo's "next free cluster" back at the start, so the next write
# fills the first gap (first fit), as a camera does after power-up.
first_fit() { printf '\x02\x00\x00\x00' | dd of="$1" bs=1 seek=$((1048576 + 512 + 0x1EC)) conv=notrunc status=none; }
put() { # img host-file drive-path
  mcopy -i "$1@@1M" -m -o "$2" "::$3"
}

# ---- 1: camera card, photos and videos deleted ------------------------------
img=$out/s1-fat32-deleted.img
new_card "$img"
I="-i $img@@1M"
mmd $I ::DCIM ::DCIM/100CANON ::DCIM/101CANON
for f in IMG_0001 IMG_0002 IMG_0003 IMG_0004 IMG_0005 IMG_0006 IMG_0007 IMG_0008; do
  put "$img" "$P/$f.JPG" "DCIM/100CANON/$f.JPG"
done
put "$img" "$V/MVI_0009.MP4" DCIM/100CANON/MVI_0009.MP4
put "$img" "$V/MVI_0010.MP4" DCIM/100CANON/MVI_0010.MP4
put "$img" "$P/IMG_0101.JPG" DCIM/101CANON/IMG_0101.JPG
put "$img" "$P/IMG_0102.JPG" DCIM/101CANON/IMG_0102.JPG
mdel $I ::DCIM/100CANON/IMG_0002.JPG ::DCIM/100CANON/IMG_0004.JPG ::DCIM/100CANON/IMG_0007.JPG ::DCIM/100CANON/MVI_0009.MP4
mdeltree $I ::DCIM/101CANON
{
  for f in IMG_0002 IMG_0004 IMG_0007; do printf 'target\tphotos/%s.JPG\tDCIM/100CANON/%s.JPG\n' $f $f; done
  printf 'target\tvideos/MVI_0009.MP4\tDCIM/100CANON/MVI_0009.MP4\n'
  for f in IMG_0101 IMG_0102; do printf 'target\tphotos/%s.JPG\tDCIM/101CANON/%s.JPG\n' $f $f; done
  for f in IMG_0001 IMG_0003 IMG_0005 IMG_0006 IMG_0008; do printf 'other\tphotos/%s.JPG\tDCIM/100CANON/%s.JPG\n' $f $f; done
  printf 'other\tvideos/MVI_0010.MP4\tDCIM/100CANON/MVI_0010.MP4\n'
} > "${img%.img}.manifest"

# ---- 2: the same card, then quick-formatted ---------------------------------
img2=$out/s2-fat32-formatted.img
cp "$img" "$img2"
quick_format "$img2"
sed 's/^other/target/' "${img%.img}.manifest" > "${img2%.img}.manifest"

# ---- 3: formatted card used again: new photos over the old ones -------------
img3=$out/s3-fat32-reused.img
cp "$img2" "$img3"
I="-i $img3@@1M"
mmd $I ::DCIM ::DCIM/100CANON
for f in IMG_0201 IMG_0202 IMG_0203; do put "$img3" "$P/$f.JPG" "DCIM/100CANON/$f.JPG"; done
put "$img3" "$V/MVI_0204.MP4" DCIM/100CANON/MVI_0204.MP4
{
  cat "${img2%.img}.manifest"
  for f in IMG_0201 IMG_0202 IMG_0203; do printf 'other\tphotos/%s.JPG\tDCIM/100CANON/%s.JPG\n' $f $f; done
  printf 'other\tvideos/MVI_0204.MP4\tDCIM/100CANON/MVI_0204.MP4\n'
} > "${img3%.img}.manifest"

# ---- 4: fragmented photo and video (two pieces each), then deleted ----------
img=$out/s4-fat32-fragmented.img
new_card "$img"
I="-i $img@@1M"
mmd $I ::DCIM ::DCIM/100CANON
d=DCIM/100CANON
put "$img" "$P/IMG_0301.JPG" $d/IMG_0301.JPG   # contiguous, deleted later
put "$img" "$P/IMG_0101.JPG" $d/IMG_0101.JPG   # deleted at once: leaves a gap
put "$img" "$P/IMG_0302.JPG" $d/IMG_0302.JPG   # stays
put "$img" "$P/IMG_0102.JPG" $d/IMG_0102.JPG   # deleted later: a second gap
put "$img" "$V/MVI_0010.MP4" $d/MVI_0010.MP4   # stays
mdel $I ::$d/IMG_0101.JPG
first_fit "$img"
put "$img" "$P/IMG_0303.JPG" $d/IMG_0303.JPG   # gap of IMG_0101, then after MVI_0010
mdel $I ::$d/IMG_0102.JPG
first_fit "$img"
put "$img" "$V/MVI_0304.MP4" $d/MVI_0304.MP4   # gap of IMG_0102, then after IMG_0303
mshowfat $I ::$d/IMG_0303.JPG ::$d/MVI_0304.MP4 > "${img%.img}.layout"
mdel $I ::$d/IMG_0301.JPG ::$d/IMG_0303.JPG ::$d/MVI_0304.MP4
{
  printf 'target\tphotos/IMG_0301.JPG\t%s/IMG_0301.JPG\n' $d
  printf 'target\tphotos/IMG_0303.JPG\t%s/IMG_0303.JPG\n' $d
  printf 'target\tvideos/MVI_0304.MP4\t%s/MVI_0304.MP4\n' $d
  printf 'other\tphotos/IMG_0302.JPG\t%s/IMG_0302.JPG\n' $d
  printf 'other\tvideos/MVI_0010.MP4\t%s/MVI_0010.MP4\n' $d
  for f in IMG_0101 IMG_0102; do printf 'gone\tphotos/%s.JPG\t%s/%s.JPG\n' $f $d $f; done
} > "${img%.img}.manifest"

# ---- 4b: the simple case: each two-piece file has only live files between
# its pieces (in 4 the two deleted files' pieces interleave).
img=$out/s4b-fat32-fragmented-simple.img
new_card "$img"
I="-i $img@@1M"
mmd $I ::DCIM ::DCIM/100CANON
put "$img" "$P/IMG_0301.JPG" $d/IMG_0301.JPG   # stays
put "$img" "$P/IMG_0101.JPG" $d/IMG_0101.JPG   # deleted at once: a gap
put "$img" "$P/IMG_0302.JPG" $d/IMG_0302.JPG   # stays
mdel $I ::$d/IMG_0101.JPG
first_fit "$img"
put "$img" "$P/IMG_0303.JPG" $d/IMG_0303.JPG   # gap, then right after IMG_0302
put "$img" "$V/MVI_0010.MP4" $d/MVI_0010.MP4   # stays
put "$img" "$P/IMG_0102.JPG" $d/IMG_0102.JPG   # deleted at once: a second gap
put "$img" "$V/MVI_0009.MP4" $d/MVI_0009.MP4   # stays
mdel $I ::$d/IMG_0102.JPG
first_fit "$img"
put "$img" "$V/MVI_0304.MP4" $d/MVI_0304.MP4   # second gap, then right after MVI_0009
mshowfat $I ::$d/IMG_0303.JPG ::$d/MVI_0304.MP4 > "${img%.img}.layout"
mdel $I ::$d/IMG_0303.JPG ::$d/MVI_0304.MP4
{
  printf 'target\tphotos/IMG_0303.JPG\t%s/IMG_0303.JPG\n' $d
  printf 'target\tvideos/MVI_0304.MP4\t%s/MVI_0304.MP4\n' $d
  for f in IMG_0301 IMG_0302; do printf 'other\tphotos/%s.JPG\t%s/%s.JPG\n' $f $d $f; done
  for f in MVI_0010 MVI_0009; do printf 'other\tvideos/%s.MP4\t%s/%s.MP4\n' $f $d $f; done
  for f in IMG_0101 IMG_0102; do printf 'gone\tphotos/%s.JPG\t%s/%s.JPG\n' $f $d $f; done
} > "${img%.img}.manifest"

# ---- 8: partition table wiped: FAT32 + NTFS partitions, sector 0 zeroed -----
img=$out/s8-mbr-wiped.img
rm -f "$img"
truncate -s 200M "$img"
printf 'start=2048, size=200704, type=c\nstart=204800, type=7\n' | sfdisk -q "$img"
mkfs.vfat -F 32 -s 4 --offset 2048 -n USBSTICK "$img" $((200704 / 2)) >/dev/null
I="-i $img@@1M"
mmd $I ::Photos ::Documents
for f in IMG_0001 IMG_0003 IMG_0006; do put "$img" "$P/$f.JPG" "Photos/$f.JPG"; done
put "$img" "$V/MVI_0009.MP4" Photos/MVI_0009.MP4
put "$img" "$D/Quarterly report.docx" "Documents/Quarterly report.docx"
put "$img" "$D/Budget 2024.xlsx" "Documents/Budget 2024.xlsx"
put "$img" "$A/01 Morning.mp3" "01 Morning.mp3"
ntfs_sectors=$(( $(stat -c %s "$img") / 512 - 204800 ))
part=$out/s8-ntfs-part.tmp
rm -f "$part"
truncate -s $((ntfs_sectors * 512)) "$part"
mkntfs -q -F -Q -c 4096 -p 204800 -L BACKUP "$part" >/dev/null 2>&1
for f in "Invoice 2024-06.pdf" "Old letter.doc" "Thesis draft.docx" "Notes.odt"; do ntfscp -q "$part" "$D/$f" "$f"; done
ntfscp -q "$part" "$M/messages.sqlite" messages.sqlite
ntfscp -q "$part" "$P/IMG_0008.JPG" IMG_0008.JPG
dd if="$part" of="$img" bs=1M seek=100 conv=notrunc status=none
rm -f "$part"
dd if=/dev/zero of="$img" bs=512 count=1 conv=notrunc status=none   # the wiped table
{
  for f in IMG_0001 IMG_0003 IMG_0006; do printf 'target\tphotos/%s.JPG\tPhotos/%s.JPG\n' $f $f; done
  printf 'target\tvideos/MVI_0009.MP4\tPhotos/MVI_0009.MP4\n'
  printf 'target\tdocs/Quarterly report.docx\tDocuments/Quarterly report.docx\n'
  printf 'target\tdocs/Budget 2024.xlsx\tDocuments/Budget 2024.xlsx\n'
  printf 'target\tmusic/01 Morning.mp3\t01 Morning.mp3\n'
  for f in "Invoice 2024-06.pdf" "Old letter.doc" "Thesis draft.docx" "Notes.odt"; do printf 'target\tdocs/%s\t%s\n' "$f" "$f"; done
  printf 'target\tmisc/messages.sqlite\tmessages.sqlite\n'
  printf 'target\tphotos/IMG_0008.JPG\tIMG_0008.JPG\n'
} > "${img%.img}.manifest"
ls -la "$out"
