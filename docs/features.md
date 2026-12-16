# What Foundling can do

The full list, with the details behind each item. The short version is in the
[README](../README.md). How each part works is in [architecture.md](architecture.md).

- **Asks what happened first** (deleted? formatted? clicking?) and plans
  the search, or tells you to stop and power off a failing drive.
- **Looks for deleted files on a laptop with one drive.** Choose
  Downloads, Desktop, Documents, Pictures, another local folder
  or This computer. A quick search reads file records. A deeper search also
  looks for file contents across all file types. Folder results include
  subfolders. Files with an unknown folder appear under **Found by content**.
  **Show all files** lets you check other locations and return to the selected
  folder. Preview before connecting a second drive to save.
- **Protects other drives while it works.** It unmounts the drive (with your OK), keeps the
  computer from mounting it again, blocks TRIM and makes it read-only, so the computer
  can't erase deleted data mid-scan. All of it is undone afterwards, even after a crash.
  The startup drive cannot be locked. Searching it requires a separate
  confirmation because the running computer can still overwrite files.
- **Copies a drive first** (`foundling image`), gently and resumably, using ddrescue's map
  format. Bad sectors are mapped exactly. Blank areas take no space.
- **Says up front when free space is already blank** (erased by TRIM or a full format),
  before a long search.
- **Finds files by content** when names are gone: photos (JPEG, PNG, HEIC,
  GIF, BMP, TIFF, Photoshop, JPEG 2000, icons), camera RAW (CR2, CR3, NEF,
  ARW, DNG, RAF, ORF, RW2, PEF, SRW, X3F, MRW and more), video (MP4, MOV,
  AVI, MKV, WebM, AVCHD/MTS, MPEG/VOB, WMV, FLV, Ogg, RealMedia, DV), music
  and recordings (MP3, FLAC, M4A, WAV, Ogg/Opus, WMA, AIFF, AAC, AMR, APE,
  WavPack, MIDI, DSF), PDF, Office documents old and new
  (DOC, XLS, PPT, DOCX, XLSX, PPTX, Visio, Publisher, OneNote), RTF,
  WordPerfect, OpenDocument, Apple Pages/Numbers/Keynote, e-books (EPUB,
  Mobipocket, DjVu), archives (ZIP, 7-Zip, RAR, gzip, tar, bzip2, xz, CAB,
  ISO images), e-mail (EML, MBOX, Outlook MSG and PST, Outlook Express),
  contacts and calendars (vCard, iCalendar), KeePass password databases,
  app databases (SQLite, where phones and browsers keep messages and
  history; Access), web pages, and plain text and CSV files; and more:
  sports watch activities (Garmin FIT, GPX tracks), GIMP images, SVG and
  Windows metafiles, fonts, colour profiles, medical images (DICOM),
  certificates and keys, project files (Blender, Ableton, FL Studio,
  Premiere), JSON and XML, PostScript, Windows help, Apple Mail, more
  archives (Debian and RPM packages, WIM, ARJ, LHA, StuffIt, Zstandard,
  LZ4), and programs (a limited number, since system drives hold so many).
  Each one is checked, and named
  from its own details, e.g. `2024-06-01 12-30-10 Canon EOS R6.jpg` or
  `Band - Song.mp3`. Chunk header scanning runs in parallel across CPU cores
  (up to 8 threads by default) for faster deep scans. When a carved JPEG's main
  image body is damaged or overwritten, Foundling can also salvage its intact
  embedded EXIF thumbnail separately.
- **Looks for missing pieces.** Some photos and videos can be joined from
  up to six pieces. For baseline JPEGs without restart markers, Foundling
  can try up to three pieces and checks the whole picture. It can follow
  a document or video around another file and keep separate PDFs apart.
  It also looks for three pieces written out of order or in turns with
  other files. Each file must pass its own checks. Some results remain
  unverified, especially recordings and pictures without checksums.
  Missing pieces or irregular changes in write order can defeat the search.
- **Checks for older recordings.** Some cameras reserve more space than a
  recording needs. A content search can look inside that spare space for
  a previous clip. A clip with no index may need a working example to
  repair it. The current recording is never changed.
- **Repairs videos that won't play** because the camera or phone stopped
  before writing the video's index (a flat battery, a full card, a crash).
  Choose a video that plays, recorded on the same camera or phone with the
  same settings, and Foundling learns from it how the video was stored and
  rebuilds the index: H.264, HEVC, AV1, ProRes and Motion JPEG video with AAC
  or uncompressed sound, in MP4 or MOV, as phones, action cameras and DSLRs
  record, and Motion JPEG AVIs from older cameras, webcams and dashcams (with
  uncompressed or IMA ADPCM sound). It keeps
  everything up to the first part that doesn't check out, says how much
  that is ("3 min 12 s of about 3 min 40 s kept"), and writes a new copy
  next to your recovered files. Multiple unplayable clips can be repaired in
  one batch (**Repair all videos…**) using one working reference video. Extra
  tracks it can't rebuild (timecode, sensor data) are left out, and it says so.
- Deleted files on FAT32, FAT16, FAT12, exFAT and NTFS, including whole
  deleted folders, with original names, folders and dates. (On FAT, a deleted
  file with only a short 8.3 name loses its first letter; it's shown as `_`.
  Files Windows deleted on large FAT32 cards are found even though Windows
  erases part of where they start, and folders that grew while files were
  added can come back as one folder.) When a deleted file has lost the
  links between its pieces, Foundling checks the proposed location against
  the contents where it can. A damaged or uncertain entry on free space
  still leaves that area open for a search by content.
  On NTFS, fragmented files come back whole, and small files kept inside the
  file table survive even when the free space has been reused. Files in
  folders Windows compressed ("Compress contents to save disk space") are
  decompressed, live or deleted, and preview like any other. A file with hard
  links shows up in each folder it was in. Files encrypted with Windows' EFS
  are listed but can't be restored: they can only be opened on the Windows
  account that encrypted them, and Foundling says so rather than hand back
  scrambled data.
  On a Windows drive, the **earlier copies Windows keeps** (System Restore,
  Windows Backup and "Previous Versions": shadow copies) are read too. A file
  deleted since one was made comes back whole from it, even when its space
  has been reused since, and a file changed since is offered in its earlier
  version beside the one on the drive, marked "Earlier version" with the
  copy's date. The newest 8 copies are read.
- Deleted files on **Linux drives** (ext2, ext3, ext4). Linux empties a
  deleted file's record, so Foundling looks for the older copies its journal
  keeps, as `extundelete` does, and for the blocks that described large
  files. Names it finds without their data are still listed, with the
  reason. Files encrypted by Linux or Android are listed but can't be
  restored, and a card an Android phone set up as its internal storage is
  recognised and explained (it's encrypted with a key that never leaves the
  phone).
- Deleted files on **Btrfs** (Fedora, openSUSE, Synology and other NAS
  boxes) and **XFS** (Red Hat and its relatives, many NAS and video
  servers). Btrfs never overwrites its records in place, so Foundling reads
  the older copies it leaves behind, with real names and folders, and checks
  each deleted file against the checksums Btrfs stored when it was written:
  only a file whose every checksum still matches is called intact.
  Subvolumes and snapshots are folders; files compressed with zlib, zstd or
  LZO are decompressed. A Btrfs spread over several drives (its own RAID 0,
  1, 10, 5 or 6) is put together from the drives or disk images found, even
  with a drive missing where RAID 5/6 parity or a mirror covers it; what
  only a missing drive held is reported missing, never guessed. On XFS, names of deleted files are read back
  from the folder blocks they were removed from, with their size and dates;
  when Linux has erased where the data was, the search by content finds it.
  Files on a separate XFS realtime device are read when it uses realtime
  groups (Linux 6.13 and later) and that drive is connected too; files on
  older realtime devices are listed as unreadable.
- Deleted files on **Mac drives**: APFS (every Mac since 2017, and
  external SSDs formatted on a Mac) and Mac OS Extended (HFS+, older Macs,
  Time Machine and many external drives), with names, folders and dates.
  On APFS, earlier copies of the file system and Time Machine's local
  snapshots still list files deleted since; snapshots are also offered as
  earlier versions of changed files. A drive with several APFS volumes shows
  each as a folder; a software FileVault-encrypted volume can be unlocked from
  the command line with your Mac password or 24-character Personal Recovery
  Key (`--key` / `FOUNDLING_KEY`), and hardware T2/Secure Enclave volumes
  without software unlock records stay safely flagged as locked. On HFS+,
  deleted files come back from the journal's older copies of the file table and from what's left in it; a drive pulled
  out without ejecting is read as macOS would after replaying its journal.
  Files macOS compressed are decompressed (zlib and LZVN; LZFSE files are
  listed but can't be restored yet), and hard links and resource forks are
  shown.
- **Encrypted drives:** BitLocker (most Windows 11 laptops, and BitLocker To
  Go on USB sticks), LUKS (Linux), VeraCrypt / TrueCrypt AES-256-XTS (`--veracrypt`,
  including custom `--pim`, backup headers, and hidden primary/backup headers on
  the CLI), and Apple APFS software FileVault (`--key` / `FOUNDLING_KEY`, Mac
  password or 24-character Personal Recovery Key on the CLI). Foundling asks for
  the key, the 48-digit BitLocker recovery key (from aka.ms/myrecoverykey, a
  printout, a USB stick or your IT department) or the drive's password, then
  searches it like any other drive, read-only. The key is never saved or logged.
  Without the key an encrypted drive is just noise, and Foundling says so
  rather than search it. A drive whose BitLocker protection is paused opens
  without a key.
- Files from before a **quick format**, by finding lost subfolders in free
  space (and, on NTFS, the old file records, top-level names included).
- Damaged boot sectors (using the backup copy) and wiped partition tables
  (found by searching for boot sectors; Mac volumes by their headers, and
  an HFS+ volume with a damaged header by its copy at the end). An NTFS volume that lost both its
  partition entry and its main boot sector is found by its backup, at the end
  of the drive or just before the next volume, without a deep search.
- **Shows which files need checking.** “Looks complete” means the file has
  reliable records or passed a content check. “Unverified” means Foundling
  could not confirm all the bytes. A missing name, a measurable loss and
  damage are also reported. [Public test results](recovery-benchmarks.md)
  show where these checks help and where they can still miss a file.
- Unreadable sectors are worked around and reported, never fatal.
- ddrescue mapfiles (`--mapfile`), so you can scan a partial rescue image
  safely.
- **Virtual machine disks and disk images** (**Open a disk image…** or **Open a NAS image folder…** on the drive screen,
  passing a disk image path on the command line, dropping an image file or multi-disk NAS/RAID folder onto the window, or choosing Foundling in "Open With"), opened as the disk inside: VHD,
  VHDX, VMDK, QCOW2, VDI, Parallels, E01/Ex01, AFF/AFF4, DMG, `.sparseimage`,
  `.sparsebundle` and split raw images (`.001`, `.002`, …). Snapshots and
  differencing disks work when their parent is in the same folder.
- **Tells you when the drive itself is in trouble:** its own health report
  (S.M.A.R.T., via smartmontools) and any parts that can't be read during the
  search, with plain advice ("Stop and copy it first").
- **Previews before you save:** photos (damaged parts in grey), HEIC/AVIF embedded
  previews and dimensions, Photoshop PSD/PSB thumbnails and 8-bit composite images, ICO/CUR
  icons, binary Netpbm (`P5`/`P6` PGM/PPM), SVG metadata/dimensions, RAW embedded previews,
  audio cover art and tags (MP3 ID3v2, FLAC, M4A), videos (a still frame
  of Motion-JPEG videos, or the picture a camera or app stored inside the file; otherwise
  its length, picture size and kind), and documents (the first lines of PDFs, Word,
  Excel, PowerPoint and OpenDocument files, old Office files, e-mails and text files, or
  the small page picture a document keeps). Click a preview or **Inspect larger…**
  to zoom photos up to 300%, step between files, or read full document text snippets. A
  preview that hit an unreadable part says so.
- **Filter, sort, bulk-pick, save anywhere safe, and export reports:** search found files
  (`⌘F` on macOS, `Ctrl+F` elsewhere) by name, folder or camera. Open **Filter and sort** to
  group by folder or date, filter for complete files, earlier versions or repairable videos,
  or sort by date, size or name. Switch between **Grid** and **List**, collapse groups, bulk-select
  (`⌘A`/`Ctrl+A`, `⌘⇧A`/`Ctrl+Shift+A` to clear, `Shift+Click`, **Select complete**),
  choose any safe destination folder for saving or **Copy first** (never the drive being
  recovered), switch Appearance, Contrast, Language, and Sound cues live in **About**, and
  export the full file list or recovery summary as CSV or JSON.
- **Share saved copies with Zynk.** Choose individual files after a completed
  save. Zynk opens its device and contact picker or its download link form.
  This needs a desktop installation of Zynk. The demo, disk images, empty
  saves and cancelled saves cannot pass files to another app.
- **Community and apps.** The sidebar has a direct Discord invite and
  a directory of Zynk, Specular, Baler, Pagebara and Haul. On Linux it also lists Dozed.
- **Carries on after a restart.** If Foundling is closed or crashes during a search, it
  offers to carry on next time: it checks it's the same drive and that it hasn't changed,
  protects it again, brings back what was found, and searches the rest.
- **Phones:** phones and tablets plugged in by USB can't be searched (they only share a
  list of files, and their storage is encrypted). Foundling notices an iPhone, an Android
  phone or a PTP camera plugged in (on Linux, macOS, and Windows), or when you say the
  files were on a phone, and explains what works instead: the phone's own Recently
  Deleted, the cloud's trash, and the phone's memory card in a card reader.
- **Runs without admin rights** in the window; only the part that reads
  drives asks for permission, through your system's own prompt, and it can
  only touch what you could. Guides you straight to macOS Full Disk Access or
  Windows Controlled Folder Access settings when the system blocks reading or
  saving.
- **Standalone tools & scan depth options:** from **Other tools** in the sidebar
  while answering the opening questions (or the macOS **Tools** menu), repair a broken MP4/MOV/AVI video file on
  disk using a reference clip from the same camera, copy a failing or SSD drive to a
  disk image file without searching yet (with a shortcut to open that copy right away),
  or use **Undo protection** to remove leftover drive protections. On **Review plan**, **More options** also
  lets you include live (undeleted) files or overwritten name-only entries in the search.
- **Command line for scripts, terminals, and rescue drives (`foundling`):** supports
  `devices`, `health` (S.M.A.R.T.), `info` (partitions, containers, volumes, encryption
  without scanning), `scan`, `recover`, `image`, `repair-video`, `unprotect`, `completions`
  (bash, zsh, fish, PowerShell), and `man` (`foundling.1`). All 8 operational subcommands
  (`devices`, `health`, `info`, `scan`, `recover`, `image`, `repair-video`, `unprotect`)
  support `--json`. `scan` supports `--save-scan` manifests and `--checkpoint` / `--resume`
  carving resume; `recover` supports `--from-scan`, `--dedup` (SHA-256 duplicate skipping),
  `--dry-run`, and `--include-overwritten`; both share `--all`, `--only`, `--exclude`,
  `--match`, `--exclude-path`, `--min-size`, `--max-size`, `--since`, `--until`, and
  `--only-intact`. JSON includes a `confidence` field. The intact filter skips
  unverified files. Use `-v` to see diagnostic details including logical
  source bytes read, `-q` for quiet output and `--log-file` to save a log.
- **Keeps the computer awake and lets you know when a long job needs you:** stops idle sleep
  during scans, copies, saves and video repairs (in both the app and the CLI's `scan`,
  `recover`, `image` and `repair-video` commands, using `caffeinate`, `systemd-inhibit` with
  `gnome-session-inhibit` fallback in Flatpak/desktop sessions, or Windows
  execution-state requests), sends focus-aware desktop notifications with taskbar/dock
  attention cues, live window title & launcher progress, and an optional completion/alert sound
  when Foundling is in the background, asks before closing while saving recovered files,
  copying a drive to an image, safely ejecting a drive, or repairing videos, remembers
  window size/position, accepts drag-and-drop disk images, `.sparsebundle`/NAS folders, and
  broken video files, follows OS High Contrast (WCAG AAA) and Reduced Motion settings, and
  lets you safely eject removable drives once recovery is done.
