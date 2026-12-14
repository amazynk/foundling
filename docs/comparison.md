# Recovery quality: Foundling compared with PhotoRec, foremost and scalpel

This compares **what comes back, and how complete it is**. It does not
compare speed. All tests use **synthetic drive images** built on one Linux
machine. A run on real cards and drives is still to do (see the end).

Run: November 2026. Foundling at pre-squash commit `b82b235` plus uncommitted
work (`target/debug/foundling`, debug build; pre-dates later parallel carving
and EXIF thumbnail salvage changes), run twice: before and after the
fixes for the two wrong "full" verdicts this comparison found (see
[Foundling weaknesses found](#foundling-weaknesses-found)). The tables show
the second run; only Foundling's s4 row changed. PhotoRec 7.2, foremost
1.5.7, scalpel (Ubuntu package).

## Method

**Files.** `tools/compare/make-corpus.sh` makes about 40 MB of real files,
all with ordinary installed tools and none with Foundling's own sample
generators, so no tool gets files shaped to suit it:

| Kind | How it's made |
|---|---|
| Photos | 16 JPEGs, 1–3.3 MB. ImageMagick (fractal plus noise), then exiftool adds Canon EXIF and a thumbnail, as a camera does |
| Videos | 4 MP4s, 1–2.7 MB. ffmpeg (H.264 + AAC, index at the end, as cameras write it) |
| Music | 2 MP3s with ID3 tags (ffmpeg/LAME) |
| Documents | DOCX (pandoc); DOC, XLSX, ODT (LibreOffice headless); PDF (pdflatex) |
| Other | SQLite database (sqlite3), PNG, CSV, TXT |

**Drives.** Each image is at most 200 MB. Nothing is mounted and nothing
needs root.

| # | Scenario | How it's built |
|---|---|---|
| s1 | FAT32 camera card: 3 photos and a video deleted, plus a whole folder (`DCIM/101CANON`) | sfdisk, mkfs.vfat, mtools (`mcopy -m`, `mdel`, `mdeltree`). The names are 8.3 only, as a camera writes them |
| s2 | s1, then quick-formatted | mkfs.vfat again over the same partition (new FATs and root, data left alone) |
| s3 | s2, then used again: 3 new photos and a video | mtools. They land on the start of the old data, including the old folder records |
| s4 | FAT32: a photo and a video, each in two pieces whose pieces **interleave** with each other, then both deleted (plus one unfragmented photo) | mtools. FSInfo's "next free" is reset so writes fill the first gap (first fit). Layout confirmed with `mshowfat`: photo `<1629-2163> <5203-6271>`, video `<3787-4318> <6272-7078>` |
| s4b | FAT32: a photo and a video in two pieces, with **only live files between** each one's pieces, then deleted | as s4 |
| s5 | exFAT card: photos, a video, a photo in two pieces (FAT chain) and a whole `Documents` folder (DOCX, PDF, XLSX, MP3) deleted, Windows-style | Foundling's testkit exFAT writer. No installed tool writes exFAT without mounting. The image passes `fsck.exfat` |
| s6 | NTFS drive: documents in `Documents/Work` and `Documents/Personal`, two of them in two pieces (XLSX, PDF), some deleted and the whole `Personal` folder deleted | Foundling's testkit NTFS writer (no installed tool deletes from NTFS without mounting) |
| s7 | ext4 data disk (no partition table, 4 KiB blocks): photos, a video, documents, SQLite, TXT and MP3 deleted the way Linux's ext4 driver deletes them | Real mke2fs and debugfs. The deletion uses the testkit's `delete_all_like_linux`: block map emptied, size 0, older inode copies left in the journal. `e2fsck` clean |
| s8 | Wiped partition table: a FAT32 partition and an NTFS partition with live files, then sector 0 zeroed | sfdisk, mkfs.vfat, mtools, mkntfs, ntfscp, dd |

**How each tool is run** (`tools/compare/run-all.sh`):

- **Foundling:**
  ```
  foundling recover IMG --to OUT --no-questions --what … --media …
  ```
  The answers are the ones the owner would give: `deleted`; `formatted --format-took quick --used-since no|little`; `not-working --all` for s8. The media is `card`, `external-hdd` or `usb-stick`. Foundling's default plan is used: its file-system search, then a by-content search of free space.
- **PhotoRec** (the person who'd use it is the same as Foundling's):
  ```
  photorec /log /d OUT /cmd IMG 1,freespace,search
  ```
  That is partition 1, free space only, which PhotoRec's guide advises for deleted files. It uses the default file types. For s7: `partition_none,options,mode_ext2,freespace,search`. For s8: `partition_none,wholespace,search`.
- **foremost:**
  ```
  foremost -Q -t all -i IMG -o OUT
  ```
- **scalpel:** the packaged `/etc/scalpel/scalpel.conf` ships with every type commented out. The script switches on jpg, png, pdf, zip, doc and mov (moov/mdat).

**Scoring** (`tools/compare/score.py`), by content only. Each output file is
sorted into one of five groups:

- **Exact:** SHA-256 equal to an original.
- **Whole + extra bytes:** the whole original followed by padding. Usually opens, but isn't the file.
- **Partial:** the share of the original's 512-byte blocks it holds.
- **Piece:** part of an original, such as an EXIF thumbnail PhotoRec extracts as its own file.
- **Junk:** matches nothing that was on the drive.

For each lost file, the best output counts:

- **Name kept:** same file name.
- **Folder kept:** the output sits in the original folder path. Where only the innermost folder survived, that's shown as "innermost only".
- **Date kept:** modification time within a day of what the file system recorded.
- **Whole on disk:** an upper bound, the files whose blocks are all still somewhere on the image.

For Foundling, the script also checks the verdict `scan --json` gives each
file (intact, or partly overwritten) against the copy actually restored.

## Results

"Lost files" are the files the owner wants back (deleted, or lost in the
format or wiped table). Files still live on the drive are scored separately,
in the last column.

| Scenario | Tool | Lost files (whole on disk) | Exact | Whole + extra bytes | Partial | Missing | Name kept | Folder kept | Date kept | Other outputs: real files / pieces / junk |
|---|---|---|---|---|---|---|---|---|---|---|
| s1 FAT32 deleted | **Foundling** | 6 (6) | **6** | 0 | 0 | 0 | 6¹ | 6 | 6 | 0 / 0 / 0 |
| | PhotoRec | 6 (6) | **6** | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 5 / 0 |
| | foremost | 6 (6) | 5 | 0 | 0 | 1 | 0 | 0 | 0 | 5 / 0 / 0 |
| | scalpel | 6 (6) | 1 | 4 | 0 | 1 | 0 | 0 | 0 | 5 / 1 / 13 |
| s2 FAT32 quick format | **Foundling** | 12 (12) | **12** | 0 | 0 | 0 | 12¹ | 0 (+12 innermost only)² | 12 | 0 / 0 / 0 |
| | PhotoRec | 12 (12) | **12** | 0 | 0 | 0 | 0 | 0 | 1³ | 0 / 10 / 0 |
| | foremost | 12 (12) | 10 | 0 | 0 | 2 | 0 | 0 | 0 | 0 / 0 / 0 |
| | scalpel | 12 (12) | 1 | 9 | 0 | 2 | 0 | 0 | 0 | 0 / 1 / 13 |
| s3 FAT32 format, reused | Foundling | 12 (8) | **8** | 0 | 0 | 4 | 0 | 0 | 1³ | 0 / 0 / 0 |
| | PhotoRec | 12 (8) | **8** | 0 | 0 | 4 | 0 | 0 | 1³ | 0 / 6 / 0 |
| | foremost | 12 (8) | 6 | 0 | 0 | 6 | 0 | 0 | 0 | 3 / 0 / 0 |
| | scalpel | 12 (8) | 1 | 5 | 0 | 6 | 0 | 0 | 0 | 3 / 1 / 14 |
| s4 FAT32 interleaved fragments | **Foundling** | 3 (3) | **3** | 0 | 0 | 0 | 3¹ | 3 | 3 | 0 / 0 / 0 |
| | PhotoRec | 3 (3) | 1 | 0 | 1 | 1 | 0 | 0 | 0 | 0 / 2 / 0 |
| | foremost | 3 (3) | 1 | 0 | 1 | 1 | 0 | 0 | 0 | 0 / 0 / 0 |
| | scalpel | 3 (3) | 0 | 1 | 0 | 2 | 0 | 0 | 0 | 1 / 0 / 7 |
| s4b FAT32 simple fragments | **Foundling** | 2 (2) | **2** | 0 | 0 | 0 | 2¹ | 2 | 2 | 0 / 0 / 0 |
| | PhotoRec | 2 (2) | **2** | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 1 / 0 |
| | foremost | 2 (2) | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 1 / 0 / 0 |
| | scalpel | 2 (2) | 0 | 0 | 0 | 2 | 0 | 0 | 0 | 2 / 1 / 8 |
| s5 exFAT deleted | **Foundling** | 8 (8) | **8** | 0 | 0 | 0 | 8 | 8 | 8 | 0 / 0 / 0 ⁴ |
| | PhotoRec | 8 (8) | **8** | 0 | 0 | 0 | 0 | 0 | 2³ | 0 / 3 / 0 |
| | foremost | 8 (8) | 5 | 0 | 1 | 2 | 0 | 0 | 0 | 3 / 0 / 0 |
| | scalpel | 8 (8) | 1 | 4 | 1 | 2 | 0 | 0 | 0 | 4 / 0 / 33 |
| s6 NTFS deleted docs | **Foundling** | 7 (7) | **7** | 0 | 0 | 0 | 7 | 7 | 7 | 0 / 0 / 0 |
| | PhotoRec | 7 (7) | 5 | 0 | 0 | 2 | 0 | 0 | 0 | 0 / 0 / 0 |
| | foremost | 7 (7) | 3 | 1 | 2 | 1 | 0 | 0 | 0 | 2 / 0 / 0 |
| | scalpel | 7 (7) | 0 | 3 | 3 | 1 | 0 | 0 | 0 | 0 / 4 / 50 |
| s7 ext4 deleted | **Foundling** | 8 (8) | **8** | 0 | 0 | 0 | 8 | 8 | 8 | 0 / 0 / 0 |
| | PhotoRec | 8 (8) | **8** | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 2 / 0 |
| | foremost | 8 (8) | 4 | 0 | 0 | 4 | 0 | 0 | 0 | 3 / 0 / 0 |
| | scalpel | 8 (8) | 1 | 3 | 0 | 4 | 0 | 0 | 0 | 3 / 0 / 30 |
| s8 wiped partition table | **Foundling** | 13 (13) | **13** | 0 | 0 | 0 | 13 | 6 (7 in root)⁵ | 7⁵ | 0 / 0 / 0 |
| | PhotoRec | 13 (13) | **13** | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 4 / 0 |
| | foremost | 13 (13) | 9 | 1 | 0 | 3 | 0 | 0 | 0 | 0 / 1 / 0 |
| | scalpel | 13 (13) | 2 | 6 | 1 | 4 | 0 | 0 | 0 | 0 / 11 / 43 |

Notes:

1. On FAT, a deleted file with only an 8.3 name comes back with `_` in place of its first letter (`_MG_0002.JPG`), as documented. The column counts these as kept.
2. The quick format wiped the root folder, so the name `DCIM` is gone. Foundling restores `Lost folders/Folder 1 (cluster 3)/100CANON/IMG_0001.JPG`, with `100CANON` and `101CANON` intact.
3. PhotoRec and Foundling's content search date a photo from its EXIF. This test's file-system dates differ from the EXIF dates on purpose, so these matches are coincidences.
4. `IMG_0101.JPG`, deleted before `IMG_0301.JPG` reused its clusters, is reported "name only" (overwritten) and, by default, not restored. Before the fix it was restored as "full" holding the start of `IMG_0301.JPG` (see fixed weakness 2).
5. ntfscp writes the current time, so the NTFS partition's files have no meaningful original date, and they sit in its root folder. All 7 FAT-side checks pass.

**Totals over all 9 scenarios (71 lost files, 67 of them still whole on disk):**

| | Foundling | Foundling before the fixes | PhotoRec | foremost | scalpel |
|---|---|---|---|---|---|
| Exact | **67** | 65 | 63 | 43 | 7 |
| Whole + extra bytes | 0 | 0 | 0 | 2 | 35 |
| Partial | 0 | 1 | 1 | 5 | 5 |
| Missing | 4 | 5 | 7 | 21 | 24 |
| With original name | 59 (+8 carved) | 57 (+8 carved) | 0 | 0 | 0 |
| Said "full" but restored wrong | **0** | 2 | – | – | – |
| Said "partial" but restored exact | **0** | 1 | – | – | – |
| Thumbnails and other pieces as extra files | 0 | 0 | 33 | 1 | 19 |
| Junk files | 0 | 0 | 0 | 0 | 211 |

Every lost file still whole on the drive now comes back exact from
Foundling (67 of 67); the 4 missing ones are the s3 photos the new photos
overwrote. Its verdict from `scan --json` matches the restored copy for
every file (`score.py` lists any that disagree; it lists none).

### Per file, where the tools differ

The other lost files are exact for both Foundling and PhotoRec.

| Scenario | File | Foundling | PhotoRec | Why |
|---|---|---|---|---|
| s6 | `Documents/Work/Budget 2024.xlsx` (2 pieces) | exact, name, folder, date | **missing** | Carving can't know where the second piece is. NTFS keeps the runlist of a deleted file, and Foundling reads it |
| s6 | `Documents/Personal/Manual.pdf` (2 pieces) | exact, name, folder, date | **missing** | Same reason |
| s4 | `IMG_0303.JPG` (2 pieces, interleaved) | exact, name, folder, date | first half | The pieces interleave with the movie's. Foundling checks both by content and puts each back together (fixed weakness 1) |
| s4 | `MVI_0304.MP4` (2 pieces, interleaved) | exact, name, folder, date | missing | Same. Before the fix: wrong file, said **"full"** |
| s3 | 4 old photos overwritten by new ones | missing | missing | Gone from the drive (0% or 48% left) |

## Where each tool is better

**Foundling is better at:**

- **Names, folders and dates.** It keeps them on every file system and in every scenario where the folder records survive (59 of 67 exact files). PhotoRec names files `f0013232.jpg` and dates photos from their EXIF.
- **Fragmented documents on NTFS** (s6). It reads the deleted file's runlist, so both two-piece documents come back exact. PhotoRec misses both.
- **Interleaved pieces on FAT** (s4). Two deleted files whose pieces alternate both come back exact, with their names. PhotoRec gets half of the photo and none of the movie.
- **No noise.** It produced no junk or thumbnail files on any test drive. PhotoRec writes every photo's EXIF thumbnail as a separate `t*.jpg` file (33 extra files here, harmless but clutter). Scalpel produced 211 junk files.
- **Quick format** (s2). It finds the lost `100CANON`/`101CANON` folders, so the names survive, inside a "Lost folders" folder.
- **Wiped partition table** (s8). It finds both volumes without a deep search and restores the files with names and folders.

**PhotoRec matches Foundling** where only the content is left to go on:

- When names are gone (s3), both get the same 8 files.
- On simple two-piece files (s4b), both are exact.

PhotoRec found nothing that Foundling missed.

**foremost and scalpel** are far behind with their default configurations:

- foremost doesn't know MP4, MP3, SQLite or TXT.
- scalpel ends JPEGs at the first `FFD9`, which is often the end of the EXIF thumbnail. It also pads most files to a fixed size and writes many junk files.

## Foundling weaknesses found

Both weaknesses below were cases where Foundling called a file **full**
that wasn't. They are fixed; the sections say what went wrong and what
changed, and the tables above are from the run after the fix.

### 1. Interleaved fragments on FAT: a broken video reported as intact (s4) — fixed

**What happened:** `scan` reported `DCIM/100CANON/_VI_0304.MP4` as **full**,
and `recover` restored it without a warning. Only its first 532 clusters
(40%) were the video; the rest was the second half of the deleted photo
`IMG_0303.JPG`, and `ffprobe` said "moov atom not found". The photo
(`_MG_0303.JPG`) was reported "partial (33%)"; that was honest, but its
second piece wasn't found.

**Why:**
- Deleting on FAT clears the chain, so a deleted file's data is assumed
  contiguous from its first cluster, skipping clusters live files use.
- The photo is `<1629-2163> <5203-6271>` and the video `<3787-4318>
  <6272-7078>`, with live files between. So the photo's assumed run went on
  into the video's first piece, and the video's into the photo's second
  piece. The newer video won the shared clusters, so it looked whole.
- Nothing checked the video's content. The two-piece photo repair did run,
  but it searched only free space no other file claimed, and the video's
  (wrong) claim covered the photo's second piece.

**The fix:**
- A deleted file placed by assumption, or sharing clusters with another
  deleted file, is now checked by its content before it's called full:
  JPEG to its end marker with every Huffman code, MP4/MOV box sizes and
  sample tables (and H.264/HEVC samples), PNG chunks, ZIP CRCs, PDF xref,
  and so on (`foundling_engine::mend`, using the carver's validators).
  One that doesn't check out is reported partial (good up to where it goes
  bad) or damaged, never full.
- One that doesn't check out is looked for again: laid out afresh around
  the files that did check out, then as a photo or movie in two pieces.
  Another deleted file's *assumed* clusters no longer hide a second piece;
  only its first cluster, which its record names, is off limits. The
  photo's exact seam goes first, which frees the video's real second piece.
- The FAT reader stops counting an assumed run where it reaches another
  deleted file's start (a cluster that file's record names and whose
  content begins the way that file's type does), so the older file isn't
  written off as overwritten by the newer one's guess.

Both files now come back exact, under their names and marked full.

### 2. exFAT: two deleted entries sharing clusters judged the wrong way round (s5) — fixed

**The setup:** `IMG_0101.JPG` was deleted. Its clusters were then reused by
the first piece of `IMG_0301.JPG`, which has a FAT chain. Then
`IMG_0301.JPG` was deleted too. Windows leaves exFAT chains in place.

**What happened:** `IMG_0101.JPG` was **full**, but the restored file was
the first 1 MB of `IMG_0301.JPG` (EXIF 2024-08-01, "Premature end of JPEG
file"). `IMG_0301.JPG` was "partial (66%)", yet its copy was byte-exact.

**Why:** when two deleted records claim the same clusters, the newer one
owns them. The test kit gives every exFAT entry the same time, so the tie
went to whichever record came first in the folder: the old one.

**The fix:**
- On a tie in time, the record whose FAT chain still runs through the
  shared clusters wins. A record stored without a chain ("contiguous") or
  only assumed contiguous can't show it wrote there, so it gives way.
- The content check above also covers every deleted file that shares
  clusters with another one, so a wrong owner would be caught as damaged.

`IMG_0301.JPG` now comes back exact and marked full. `IMG_0101.JPG` is
"name only" (overwritten), and is restored only with
`--include-overwritten`.

The EXIF date was considered as a tie-breaker and not used: in this very
corpus the file dates are deliberately earlier than the EXIF dates, as
happens when a camera's clock is wrong, so "taken after it was saved" would
have marked good photos damaged.

**Regression tests** (no external tools; images from `foundling-testkit`):
- `crates/foundling-engine/tests/split_deleted.rs`: s4 with a real H.264
  movie and a photo interleaved with live files, in both orders; the same
  with the movie's second piece overwritten (never "full"); s5's
  same-time overlap (labels and restored bytes).
- `crates/foundling-fat/tests/recovery.rs`
  `assumed_run_stops_at_another_deleted_files_start` (FAT12/16/32).
- `crates/foundling-exfat/tests/recovery.rs`
  `same_time_overlap_goes_to_the_record_whose_chain_runs_there`.

### 3. Smaller points

- **Foundling never returns a partly overwritten file without being asked.** In s3, `IMG_0004.JPG` is 48% on the drive (the start overwritten) and nobody gets it back. PhotoRec doesn't either. Foundling's `--include-overwritten` only applies to files it still has a record for.
- **The quick-format "Lost folders" path loses the top folder name** (`DCIM`). This is inherent: the format zeroed the root folder.
- **Every FAT-scenario run printed "99% of the free space reads as blank … searching by content will likely find little".** *Fixed.* The CLI sampled only the free space the file-system pass hadn't already accounted for, so on s2 the 12 lost files (found by that pass) were left out and the never-used rest read as blank. The check now samples all the free space, as the app always did: s2 reads 89% blank with about 21 MB of data (20.9 MiB of lost files), and no note is printed. When a note is printed it now says how much data is left to search rather than that the files were erased. Regression tests: `free_space_full_of_lost_files_is_not_blank` in `crates/foundling-engine/src/carving.rs` and `blank_note_says_what_is_left_to_search` in the CLI.

## Caveats

- **These are synthetic images.**
  - Cards made with mtools have 8.3-only names, like most cameras, but no long names.
  - exFAT and NTFS come from Foundling's own testkit, because nothing installed can delete from them without mounting. The writers are independent of Foundling's readers and are checked with `fsck.exfat` and `ntfscat`. Still, they write what the testkit's author understood of the format, which may favour Foundling. The NTFS writer also doesn't write folder index entries, and `ntfsls` can't list the volume. PhotoRec doesn't need them.
  - ext4 deletion is the testkit's emulation of the Linux driver, not a real kernel.
- **The cards are small and mostly empty**, and the files are few (71 lost files). A real card has thousands of files, more fragmentation and partly overwritten data.
- **Each tool ran with its defaults**, as an everyday user would. PhotoRec with all file types, or `wholespace`, would produce more output, mostly live files and pieces.
- **TestDisk's undelete (name-keeping) mode was not compared.** It is the fairer comparison for s1, s5 and s6. Its non-interactive `/cmd` mode for copying files out wasn't worked out here.

## Reproduce

```sh
tools/compare/run-all.sh            # work dir: target/tmp/compare
KEEP=1 tools/compare/run-all.sh     # keep images and outputs for a closer look
```

`run-all.sh` does the following:

1. Makes the files (`make-corpus.sh`).
2. Builds the images: `make-fat-images.sh` for s1–s4b and s8, and `tools/compare/mkimages` for s5–s7. mkimages is a small standalone cargo package that uses `foundling-testkit` and builds into `target/compare-build`.
3. Runs the four tools and saves Foundling's `scan --json`.
4. Writes one JSON result per tool and scenario, plus `results/tables.md`.

The list of tools it needs is at the top of `run-all.sh`. It takes about
5 minutes and up to 1.5 GB of space, and deletes the images unless `KEEP` is
set. ImageMagick and ffmpeg output can differ slightly between versions, so
the files' hashes may change. The scores shouldn't.

## Follow-up: real cards

- The scenarios above hold files in at most two pieces. Photos, movies, PNGs,
  and bzip2 archives in three or more pieces (e.g. a burst written while
  recording, interleaved cluster by cluster) are put back together since this
  comparison ran; they're covered by `crates/foundling-carve/tests/pieces.rs`,
  `crates/foundling-carve/tests/bzip2_pieces.rs`, and
  `crates/foundling-engine/tests/split_deleted.rs`, but not yet scored
  against the other tools. Add such a card to `run-all.sh`.

- Run the same scoring on a real camera card. Photograph, delete, format and reuse it in the camera, image it with `foundling image`, and keep the camera's own copies as the originals.
- Do the same with a USB stick that Windows has used, on NTFS and exFAT, and with a real Linux ext4 deletion.
- Add TestDisk undelete.
