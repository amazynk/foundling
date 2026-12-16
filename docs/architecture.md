# Foundling architecture

Foundling uses Rust and Slint. The desktop app guides a person through a
recovery, and the command line exposes the same readers and checks for
scripts. Start with [the feature list](features.md) for support and limits.

## Crates

```
foundling-block    BlockSource trait, status-aware reads, sector maps (ddrescue mapfile)
foundling-core     Recovery model: Listing / Entry / Extent / Evidence / Recoverability, read_at, restore_to, LZNT1,
                   decmpfs, compressed pieces (Btrfs zlib/zstd/LZO)
foundling-part     MBR (+ extended), GPT (+ backup header) parsing
foundling-exfat    exFAT reader: deleted entries, orphan-folder scan, backup boot region
foundling-fat      FAT12/16/32 reader: deleted files and folders, lost-folder scan, backup boot sector
foundling-ntfs     NTFS reader: deleted MFT records, lost folders, records left by a quick format, backup boot sector,
                   compressed files, hard links
foundling-ext      ext2/3/4 reader: deleted inodes, older inode and folder copies in the jbd2 journal, extent blocks
                   left in free space, backup superblocks, inline data, htree folders, fscrypt detection
foundling-btrfs    Btrfs reader: superblock copies and backup roots, chunk mapping (single/DUP/RAID0/1/1C3/1C4/10 on
                   one device), subvolumes and snapshots, deleted files from older trees and leftover tree blocks,
                   checked against the data checksums (crc32c, xxhash64, sha256, blake2b); zlib/zstd/LZO files
foundling-xfs      XFS v4/v5 reader: allocation groups, inode B+trees, every fork and folder format, freed inodes,
                   removed names left in folder blocks, CRC-checked metadata
foundling-hfs      HFS+/HFSX reader ("Mac OS Extended"): deleted catalog records from node slack and the journal,
                   journal replay, alternate header, extents overflow, resource forks, hard links, decmpfs
foundling-apfs     APFS reader: checkpoints (falls back to older ones), object maps, several volumes per container,
                   deleted files from older checkpoints/snapshots/leftover tree nodes, snapshots as earlier versions,
                   clones, sparse files, software FileVault unlocking (`keybag`/`crypto`; hardware T2/Secure Enclave volumes stay locked)
foundling-vss      Windows' Volume Shadow Copies (System Restore, Windows Backup): each earlier copy of an NTFS
                   volume as a read-only BlockSource over the live volume
foundling-crypt    Encrypted volumes, read-only: BitLocker (incl. To Go), LUKS1/2, and VeraCrypt/TrueCrypt AES-256-XTS
                   unlocked into a decrypted BlockSource (RustCrypto, zeroized keys)
foundling-container Disk image containers and virtual machine disks read as the disk inside: VHD, VHDX, VMDK,
                   QCOW2/QCOW/QED, VDI, Parallels, E01/Ex01/S01, AFF/AFF4, DMG, sparseimage/sparsebundle, split raw
foundling-raid     Linux software RAID (md 0.90/1.x; linear, RAID 0/1/4/5/6/10) and LVM2 put together read-only from
                   their disks, missing members rebuilt from parity on the fly (NAS boxes, Synology SHR, Linux PCs)
foundling-carve    Carving: search-space stream, parallel chunk header matching, structure-aware formats, verification,
                   EXIF thumbnail salvage, naming; rebuilding a lost movie index from a reference video
foundling-engine   intake (triage) → discover → open → scan → carve → deduplicate → recover_to_dir (shared by CLI and GUI);
                   file systems plug in through its `FileSystem` trait; multi-disk storage, VSS, locking, mending, video repair
foundling-image    Imager: copy → scrape → retry, ddrescue-compatible map, resumable, sparse
foundling-sys      Platform layer: devices, same-disk guard, source protection, S.M.A.R.T. health, keep-awake, notifications,
                   sound, taskbar progress, safe eject, accessibility prefs, known user folders, program discovery (the only crate allowed `unsafe`)
foundling-cli      `foundling devices | health | info | scan | recover | image | repair-video | unprotect | completions | man`;
                   `foundling --gui` opens the window
foundling-testkit  Independent image builder for realistic damage (delete, overwrite, quick format)

foundling-api      The window ↔ session contract: Command / Event, all serde (JSON lines over IPC), and
                   `Message`: every sentence for the person, as a key with typed arguments
foundling-session  Runs a whole recovery as a job: plan, protect, copy, search, thumbnails, save, video repair,
                   unlock, safe eject, manual unprotect, S.M.A.R.T. health, cross-platform USB phone detection, NAS assembly
foundling-preview  Safe previews: thumbnails (JPEG incl. damaged, PNG, GIF, BMP, WebP, TIFF, HEIC/AVIF, PSD/PSB,
                   ICO/CUR, binary Netpbm P5/P6, SVG dimensions, RAW previews); audio (MP3/FLAC/M4A cover art & tags);
                   videos (Motion-JPEG still frames, embedded covers/thumbnails, length/size/codec); documents (PDF, OOXML,
                   ODF, old Office, e-mail, text: first lines, facts, embedded page pictures)
foundling-ipc      Transport + elevation: pkexec (Linux), osascript (macOS), UAC (Windows)
foundling-helper   The privileged helper binary: `foundling_session::serve` behind foundling-ipc
foundling-gui      The Slint app (Harbour blue, Light/Dark/WCAG AAA High Contrast, Reduced Motion, live language/settings),
                   with a demo backend
foundling-update   "Is a newer Foundling out?": one small HTTPS GET, opt-out, off the UI thread (feature `https`)
```

## One command, three programs

Foundling is three programs: `foundling` (the command line, `foundling-cli`, needs only
libc), `foundling-gui` (the window, Slint) and `foundling-helper` (the privileged helper).
They stay separate, so the command line runs where there are no fonts or display and the
helper stays small. People only need `foundling`:

- **`foundling` in a terminal** (stdin or stdout is one, `std::io::IsTerminal`) with nothing
  after it shows its short help and "To use the window instead, run `foundling --gui`."
- **`foundling --gui [options…]`** starts the window with those options and returns at once
  (stdin from `/dev/null`, its own process group; stdout and stderr stay, so problems
  starting show; `--help` is waited for).
- **`foundling` with nothing after it and no terminal** (a file manager, a desktop
  launcher) opens the window, as with `--gui`.
- **`--cli`** is removed and changes nothing else, except that the window is never opened:
  for scripts. `--gui` and `--cli` together are an error (exit code 2). Both are recognised
  anywhere before `--`.
- **`foundling-gui --cli …`** runs `foundling` with the rest, waits and ends with its exit
  code, before any window or log is made. `foundling-gui --gui` is the window, as without it.

`crates/foundling-cli/src/launch.rs` sorts this out before clap parses the subcommands;
`crates/foundling-gui/src/launch.rs` is the window's side. Each finds the other with
`foundling_sys::programs::find`: next to its own program file (links resolved), then the
Linux layout (`<prefix>/bin/foundling` ↔ `<prefix>/libexec/foundling/foundling-gui`), then
`/usr/libexec/foundling/` or, on a Mac, `Foundling.app` in `/Applications` and
`~/Applications`; never itself. `FOUNDLING_GUI_PATH` / `FOUNDLING_CLI_PATH` name the
program instead, which is how `tests/launch.rs` (CLI) and `tests/cli_switch.rs` (window)
use stand-in shell scripts and never open a window. A missing window is explained: where
it looked, and how to get it on that system.

On Windows a program is either a console program or a GUI program, decided when it is
linked. The installer gives both the name `foundling`: the window is `foundling.exe`
(`windows_subsystem = "windows"`, no console flash on a double-click) and the command line
is `foundling.com`, an ordinary console program with another extension, which a console
runs first because `PATHEXT` lists `.COM` before `.EXE` (the `devenv.com` trick). Desktop
entries, the Start menu, the Flatpak's `command` and the macOS bundle's
`CFBundleExecutable` all start the window directly. Details in
[packaging/README.md](../packaging/README.md#one-command-foundling).

## The app: window, session, helper

```
 foundling-gui (runs as you)                 foundling-session
 ┌──────────────────────┐   Command   ┌─────────────────────────────┐
 │ state machine, views │ ──────────▶ │ job thread · save thread ·  │
 │ never touches drives │ ◀────────── │ thumbnail pool · 2 s poll   │
 └──────────────────────┘    Event    └─────────────────────────────┘
           in-process (mpsc), or JSON lines to foundling-helper (admin)
```

- **Window layout.** The sidebar (`ui/sidebar.slint`) follows the six recovery steps.
  It only enables steps allowed by `AppState::can_go_back_to`. The intake questions
  also show **Other tools**. Narrow windows and the file browser can use an icon-only
  sidebar with tooltips and accessible labels. The file browser keeps search, file
  types and the save action visible. **Filter and sort** opens the grouping, order
  and quality controls. Long previews scroll independently of the file list.
- **What happened, one question at a time.** What happened to the files, whether anything
  was saved to the drive since (only after "deleted" or "formatted"), when, and what matters
  most. A click on a one-answer question moves on by itself a moment later; keys never do
  (arrows or 1–4 pick, Enter continues, Escape or Alt+Left goes back), so nobody is rushed.
  Back keeps the answers. The order and skipping live in `AppState` (`state.rs`) and are
  unit-tested.
- **Tab scrolls the focused control into view.** Slint 1.18 does this by itself for a
  control inside a `ScrollView` (`publish_focus_item` → `try_scroll_into_visible`, the
  smallest move), which covers every `Page` (drive list, plan steps, places to save). The
  found files are a `ListView`, though, which only makes the rows on screen: Slint's
  smallest move left the next row unmade, so Tab jumped from the last card on screen to
  the buttons below, and Shift+Tab back up could overshoot and leave a card cut off. Each
  `Clickable` says when Tab focused it (`key-focused`, again a moment later once Slint's
  own scrolling has settled), and the grid then scrolls with `view::reveal_y`: the whole
  control plus 40 px of the row beyond it, so that row exists for the next Tab.
  `reveal_y` is unit-tested; `tests/keyboard_scroll.rs` runs the demo's keyboard tour
  (`FOUNDLING_TOUR_ONLY=keys`) under `xvfb-run` in a 1000×600 window and checks after
  every press, through the `FocusProbe` global, that the focused control isn't cut off
  and that Tab stays in the grid. It compares both axes so controls beside the grid
  don't count as files in it.
- **Offscreen demo tours.** The screenshot script runs on a virtual X server
  on Linux when available. Otherwise it runs one isolated test process per
  tour with Slint's software testing backend installed before creating a
  window. Failure to install that backend stops the test. It never falls
  back to a window on the user's desktop. Set `FOUNDLING_SHOTS_DIR` to
  redirect captures and `FOUNDLING_SHOTS_TOURS=main` for the main tour.
- **The window never reads a drive.** It sends `Command`s and receives `Event`s over a
  `Connection`. Until a physical-drive search starts, the other end is a session thread in the
  same process. Disk images and NAS image folders (`AppState::needs_elevation() == false`) skip
  elevation altogether and run in-process. Starting a physical-drive search asks for permission
  through the system's own prompt and switches to the privileged helper; if the person declines,
  the window offers "Search without full protection?" and carries on in-process. Standalone
  **Undo protection** also asks for permission. If declined, it stops and shows a message.
- **Words for the person are `Message`s, not sentences.** The engine and the session don't
  know the window's language, so everything they have to say to the person (the plan's
  headline, explanation and advice, drive health, read trouble, protection steps, encrypted
  drives, errors, why a file wasn't saved, a preview's note and the names of its facts) is a
  `foundling_api::Message`: which sentence, plus its numbers, sizes, drive kind and names as
  typed arguments (`PendingAreas { n: 12 }`, `NotSameDrive { kind: SdCard }`). The window words
  each one in its language (`foundling-gui/src/text.rs`, one arm per variant, plurals through
  `trn`, one whole sentence per kind of drive). `Message::english()` (and `Display`) is the
  single English wording, used by the CLI (the intake's plan and an encrypted volume's
  reason come from the engine as `Message`s too), the logs and the Get help summary. Errors
  from the engine and the system (container, crypt, I/O) are turned into a `Message` where the
  session meets them; their details only go to the log. On the wire a message is
  `{"msg":"pending_areas","n":12}`; one the window doesn't know (a newer helper) arrives as
  `Message::Unknown` and is shown as a general "can't describe this" sentence. The protocol
  version became 4 when messages became structured, 5 with repairing videos
  (`RepairVideo`, `FoundItem::repairable`), 6 when found items began to say when they
  are an earlier version (`FoundItem::earlier_version`), 7 with storage made of
  several disks (`DriveInfo::group`, see below), 8 with Btrfs and firmware RAID
  (`Storage::Btrfs`, `Storage::Raid`), 9 with XFS (`Storage::Xfs`), 10 with
  safe hardware eject (`Command::Eject`, `Event::Ejected`, `Event::EjectFailed`), and
  11 with standalone video repair (`STANDALONE_REPAIR_ITEM`), unprotect, NAS folder opening,
  VeraCrypt/TrueCrypt locked messaging, and scan/item flags (`Command::RepairVideoFile`,
  `Command::Unprotect`, `Event::Unprotected`, `StartScan::{include_live, include_overwritten,
  image_only}`, `FoundItem::name_only`, `Message::FolderNoDiskImages`, `Message::LockedVeraCrypt`,
  plus `FsFamily::of` recognizing VeraCrypt/TrueCrypt/FileVault). Version 12
  adds `ItemState::Unverified`. The window and helper must agree before
  exchanging any search results.
- **The helper** (`foundling-helper`) is started by `pkexec` (Linux, with the polkit policy
  in `packaging/linux`), `osascript … with administrator privileges` (macOS, connecting
  back over a 0700 Unix socket), or `Start-Process -Verb RunAs` (Windows, connecting back
  over loopback TCP). The connect-back is authenticated with a 256-bit token. It serves
  exactly one window and undoes the drive protection when that window goes away.
- **The helper stays inside your own rights** (`foundling_session::caller`). Running as
  root for a user, it reads only drives in the list or image files that user owns,
  writes only into folders that user owns (or the drives it offered as save targets),
  hands everything it creates back to that user, and offers *their* home folder.
  `pkexec`/`sudo` name the user in the environment. On macOS the owner of the window's
  0700 socket folder does, and on Windows the window passes its account's SID as
  `--for-sid`.
- **One job at a time.** Pause, Resume, Stop and Thumbnail are answered while a search
  runs. Items stream out as they're found: the folder walk of each volume first, then
  what the slower orphan scan adds, then files found by content. On the startup
  drive and in folder searches, file type preferences pick the first results
  tab. Other searches limit content matches to the requested types.
  Item ids are never reused, even across jobs.
- **Keeping it quick.**
  - *Thumbnails:* made on up to four threads, newest request first. The window keeps the
    latest 600 and asks again for any others that scroll back into view.
  - *Drive list:* checked every 2 s. Where a full listing is slow (PowerShell on Windows,
    `diskutil` on macOS), a quick look at which device nodes and drive letters exist comes
    first, and the full listing runs only when that changes, or every 30 s. On Windows the
    quick look opens `\\.\PhysicalDriveN` and `\\.\X:` asking for no access, which never
    touches the media (looking at `X:\` with an empty card reader brought up "There is no
    disk in the drive"). An empty reader slot has its drive letter already, so a card put
    into it is noticed by the 30 s refresh.
  - *Startup disk:* whether a drive holds the running system is remembered per drive.
  - *Deep searches:* a deep search for lost volumes skips volumes already found, which
    are read later anyway.
  - *Startup timing:* `FOUNDLING_TIMING=1` prints how long each startup step took.
- **Previews.** `Thumbnail` is answered with a `Thumbnail` (pixels) when there is a picture
  and a `Preview` (the first lines of text, facts such as length, picture size, pages and
  title, where the picture comes from, a note, and whether anything was unreadable) when
  there is more to say. Both come from `foundling_preview::preview` (see below). The window
  keeps the newest 4000 previews; a card without a picture shows the text on a little page,
  and the length or page count in its corner.
  `foundling_preview::preview` reads only what it needs, bounded (8 MiB of metadata and text,
  embedded pictures up to 16 MiB each, 10,000 boxes/elements/objects, nesting 8 deep, every
  inflate capped at 8 MiB). Images cover JPEG (including damaged rows painted grey), PNG, GIF,
  BMP, WebP, TIFF, RAW embedded previews, HEIF/HEIC/AVIF embedded previews and dimensions
  (`heif.rs`), Photoshop PSD/PSB thumbnails and 8-bit composite images (`psd.rs`), ICO/CUR
  icons, binary Netpbm `P5`/`P6` (PGM/PPM), and SVG metadata/dimensions (`extra_img.rs`). Audio
  files (`audio.rs`) surface embedded cover art and tags from MP3 (ID3v2), FLAC, and M4A.
  Videos: there is no mature pure-Rust H.264/HEVC/VP9/AV1 decoder and Foundling uses no C
  libraries, so a video shows a decoded still frame only when it is Motion JPEG (many older
  cameras: MOV, AVI, MKV); else the cover or thumbnail the camera or app stored in it (MP4/MOV
  `covr`, Canon's `uuid` thumbnails, Matroska attachments); else a placeholder with its length,
  picture size and kind of video read from the container. Documents: PDF text (Flate streams,
  ToUnicode maps; text that doesn't read as words is dropped rather than shown as gibberish)
  and, for a scanned first page, its JPEG page image; DOCX/XLSX/PPTX/ODF text and their stored
  thumbnail; old Office text by a strict heuristic over UTF-16 and 8-bit runs; e-mail headers
  and body; plain text. Text stops at the first unreadable byte and the preview says it's
  damaged; a damaged picture is greyed from the first missing row, as for photos.
- **Results triage, Lightbox, standalone tools, and close confirmation.** On the Results screen
  (`results.rs`, `report.rs`, `ui/results.slint`), users can search (`⌘F`/`Ctrl+F`), filter
  (complete, earlier versions, repairable videos), sort, toggle between card Grid and compact
  Details List views, collapse folder/date groups (keyed by typed `GroupKey`), bulk-select
  (`⌘A`/`Ctrl+A`, `⌘⇧A`/`Ctrl+Shift+A`, `Shift+Click`, **Select complete**), open the full-resolution
  Lightbox (`1600 px`, Fit/150%/200%/300% zoom, keyboard step, document reader), batch-repair
  videos (**Repair all videos…**), and export the list or recovery summary as CSV or JSON
  (forced to English in `report.rs`). **Other tools** in the sidebar (and the macOS **Tools**
  menu) offers standalone video repair, image-only drive copy, and **Undo protection**.
  On **Review plan**, **More options** exposes `include_live` and
  `include_overwritten`; the Done screen offers **Eject safely** for removable/external drives;
  **About** exposes live Appearance, Contrast (WCAG AAA, verified by `tests/contrast.rs`),
  Language, and Sound cues toggles; and `Overlay::CloseConfirm` guards against closing while
  saving recovered files, copying a drive to an image, safely ejecting, or repairing videos.
- **Sharing after a save.** The window's `AppState::share_folder` only
  exposes a finished, nonempty file save on Done. The native picker starts
  there. A dated output folder can contain multiple recoveries, so only the
  regular files the person selects are passed to Zynk. The GUI worker in
  `src/zynk.rs` canonicalizes each path and rejects the entire selection on
  missing files, symlinks or paths outside the saved folder. No share request
  goes through the privileged helper. Neither a disk image nor the original
  drive is offered. The demo opens no picker. The macOS Services, Windows
  desktop launcher or Store app pipe, and Linux desktop executable open a
  recipient picker or link form. Only the separate Zynk app handles transfer.
  The sidebar opens the Discord invite and fixed product URLs via the
  system browser. The Discord link names Foundling as the source. No recovery
  data goes into the URL. Only Linux builds offer the Dozed link.
- **Disk images and NAS folders.** "Open a disk image…" and "Open a NAS image folder…" on the
  drive screen (plus passing a path on the command line / OS "Open With", or dropping an image
  file, `.sparsebundle`/NAS folder, or broken video onto the window) open the system's file
  window (`rfd`: the desktop portal on Linux; without one, a field to type the path) and send
  `OpenImage` (or open standalone video repair for dropped videos). The session checks the person
  may read it (`Caller::may_read`), opens it as `open_any` does (containers as the disk inside,
  or a multi-disk RAID/Btrfs/LVM folder), looks for volumes and answers `ImageOpened` with a
  `DriveInfo` of kind `Image`. The window keeps the images it opened in its drive list (the
  privileged helper's list doesn't have them); the path is the drive id.
- **Phones.** `Phones` lists phones, tablets and cameras plugged in by USB that can't be
  searched, detected across all three OSes (`foundling-session/src/phones.rs`): on Linux by
  reading `/sys/bus/usb/devices` every poll (Apple `05ac` with iPhone/iPad PIDs `0x1290`–`0x12af`,
  "MTP" interfaces, or PTP class 6 / subclass 1); on macOS via `ioreg -p IOUSB -l -w 0` and
  `ioreg -r -c IOUSBHostInterface -d 1 -l -w 0`; and on Windows via hidden PowerShell
  `Get-CimInstance Win32_PnPEntity` filtering `WPD`/`Image`/`Camera` or `VID_05AC`. On macOS and
  Windows polling is throttled to initial poll, drive-snapshot changes, or every 15 s. The advice
  (the phone's Recently Deleted, the cloud's trash, the memory card in a card reader, why the
  built-in storage can't be searched) opens by itself when a phone is seen, when the person says
  on the first question that the files were on a phone, or when no drive that can be searched
  shows up.
- **Carrying on after a restart.** The job sends `Checkpoint`s: once it has opened the drive
  (with its `DriveFingerprint`: size, serial and model from the system, and an FNV-1a hash of
  the first 64 KiB), then every 5 s while searching by content, after each area and when
  stopped. Each carries how many bytes of the search by content are done and where the files
  found by content since the last one lie (`FoundSpot`: area index, extents). The window ignores
  these events for a startup-drive search. For other searches the window,
  which runs as the person, folds them into `unfinished-search.json` (0600, in the user state
  folder — `$XDG_STATE_HOME/foundling`, `~/Library/Application Support/Foundling`, or
  `%LOCALAPPDATA%\Foundling` — with read fallback to the legacy log folder) and deletes it
  when the search finishes, is stopped, or the person starts over: the privileged helper never
  writes it. `foundling.lock` in the same state folder keeps only one window open per user. At
  startup an unfinished search is offered ("Carry on" / "Start a new search"); carrying on waits
  for the drive (same id, else same name and size), asks for permission, and starts with
  `StartScan::resume`. The job protects the drive again, refuses if the fingerprint differs,
  reads the file system again (quick, and it brings back the deleted files with their names;
  an interrupted orphan scan starts over), carves each earlier find again where it lies (so
  it's checked again and gets an item id), and searches the rest: the search space minus what
  was searched and minus the earlier finds, every piece starting on a 512-byte boundary as
  the search expects. A "Copy it first" job carries on its copy from the copy's map file.
- **Unplugged mid-search:** reads wait instead of failing (`DriveGone`). When the same
  drive (by serial and size) returns, it is protected again and the job carries on by
  itself (`DriveBack`).
- **Already-erased SSDs:** a self-erasing (TRIM) drive whose free space the quick check
  finds blank ends the job right after `BlankCheck`. The window shows why, and "Search
  anyway" starts again with `search_anyway`.

### The drive layer on each system

`foundling-sys` hides the differences. Each system's parsers are unit-tested on sample
output, and CI runs `foundling-cli devices` on all three.

| | Linux | macOS | Windows |
|---|---|---|---|
| Listing drives | `/sys/block` | `diskutil list -plist`, `info -plist` | PowerShell `Get-Disk`/`Get-Partition` as JSON |
| Reading a drive | `/dev/sdX` | `/dev/rdiskN` (size and sector size from `diskutil info`) | `\\.\PhysicalDriveN` (size and sector size from the list) |
| Keeping it unmounted / read-only | `blockdev --setro`, unmount | `diskutil unmountDisk` | `Set-Disk -IsReadOnly`, offline |
| Admin prompt | `pkexec` + polkit policy | `osascript … with administrator privileges` | UAC (`Start-Process -Verb RunAs`) |
| Who the helper works for | `PKEXEC_UID` / `SUDO_UID` | owner of the 0700 socket folder | `--for-sid` (from `whoami /user`) |
| Handing files back | `lchown` | `lchown` | `icacls /setowner` |
| Health | `smartctl /dev/sdX` | `smartctl /dev/diskN` | `smartctl /dev/pdN` |
| Keep awake (`foundling_sys::awake`) | `systemd-inhibit --what=idle:sleep --mode=block -- cat` (`gnome-session-inhibit` fallback; `flatpak-spawn --host` in Flatpak) | `caffeinate -i -s -w <pid>` | PowerShell `SetThreadExecutionState` |
| Desktop alerts (`foundling_sys::notify`) | `notify-send` / XDG portal / `gdbus` | `osascript display notification` | PowerShell WinRT Toast |
| Sound cues (`foundling_sys::sound`) | `canberra-gtk-play` / `paplay` / `pw-play` (host sounds path in Flatpak) | `afplay` (Glass / Basso) | PowerShell `SystemSounds` |
| Taskbar / dock progress (`foundling_sys::taskbar`) | `gdbus` `com.canonical.Unity.LauncherEntry` | Window title % + `winit` attention | Window title % + `winit` attention |
| Safe eject (`foundling_sys::eject`) | `udisksctl unmount` + `udisksctl power-off` (`eject` fallback) | `diskutil eject` | PowerShell `CM_Locate_DevNodeW` + `CM_Get_Parent`/`DN_REMOVABLE` + `CM_Request_Device_EjectW` |
| Known user folders (`helplog`, `foundling_sys`) | `user-dirs.dirs` | `$HOME/Downloads`, `$HOME/Desktop` | PowerShell Known Folders (OneDrive-aware) |
| A11y preferences (`foundling_sys::a11y`) | XDG portal / `gsettings` / GTK `settings.ini` | `defaults read com.apple.universalaccess` | PowerShell HighContrast registry + WinRT `UISettings::AnimationsEnabled` |

When the window runs on macOS (`Ui.is-macos`), it also defines a native Slint `MenuBar`
(`File`, `Tools`, `View`, `Help`), and permission errors on macOS and Windows offer direct
settings deep-links (macOS Full Disk Access and Windows Controlled Folder Access). On Windows
when elevation is needed for a physical drive, Start/Copy buttons display a UAC shield cue
(`Ui.need-admin`). Via Slint's `winit` accessor, background notifications check window focus
first, request dock/taskbar attention (`request_user_attention`), accept drag-and-drop disk
images, `.sparsebundle`/NAS folders, and broken video files (`DroppedFile`), and
restore/persist window geometry within connected monitor bounds.

Tool calls go through `foundling_sys::command`, which starts each system tool by its full
path (`foundling_sys::system_tool`) and, on Windows, without a console window:

- **Windows** looks for a bare program name in the program's own folder before `System32`,
  so a portable copy in Downloads would run a planted `net.exe`, even elevated. Every tool is
  `%SystemRoot%\System32\<tool>.exe` (PowerShell: `System32\WindowsPowerShell\v1.0\`),
  with `%SystemRoot%` accepted only as a plain `X:\folder` path, else `C:\Windows`.
- **Linux** looks only in `/usr/sbin`, `/usr/bin`, `/sbin`, `/bin` (and NixOS's
  `/run/wrappers/bin`, `/run/current-system/sw/bin`); **macOS** in `/usr/bin`, `/bin`,
  `/usr/sbin`, `/sbin`. Only a process that isn't root falls back to `$PATH`.
- `smartctl` may also come from `/usr/local`, Homebrew (`/opt/homebrew/bin` and
  `/opt/homebrew/sbin`), MacPorts, or on Windows `C:\Program Files\smartmontools\bin`. As root,
  `$PATH` isn't searched, and every candidate path must pass `trust::root_only_executable`
  (root-owned, not group/world-writable, checked on both the path and canonicalized target plus
  every ancestor directory down to `/`).

### Telling people when the drive itself is in trouble

- **Health (S.M.A.R.T.).** `foundling_sys::health` asks the drive through `smartctl --json`
  (smartmontools) and keeps only what predicts data loss: the drive's own verdict,
  pending and uncorrectable sectors, NVMe media errors and its degraded and read-only
  warnings (*failing*); reallocated sectors, reported uncorrectable errors, low spare,
  ≥ 90 % wear, an NVMe drive that says it is too hot (*worn*).
  Cable CRC errors are reported as a cable problem, not a drive problem. Memory cards
  and most USB sticks can't answer, and that's said once, quietly. The session asks after
  `ListDrives`, at `Plan`, and again after a long search. A worn or failing drive turns on
  "Copy it first" in the plan and lowers the outlook.
- **Read trouble.** Every read of the job's drive (and of its copy) goes through
  `watch::Watched`. Failed ranges are kept as unreadable areas, and shrink again as
  sector-by-sector retries succeed. Reads over 3 s count as slow. `ReadTrouble` goes to
  the window when this changes (at most once a second). With ≥ 100 areas, ≥ 20 slow reads
  or ≥ 64 MiB unreadable, it recommends stopping and copying the drive first. Items that
  touch a known unreadable area come as *may be damaged*.

### The run's log

The window keeps a log in memory until the person reviews a non-system
drive. A startup-drive search keeps the log in memory only.

- **At most one file per run**, named by its creation time (UTC), the newest 20 kept, private to
  the person (0700 folder, 0600 file): `$XDG_STATE_HOME/foundling/logs` (else
  `~/.local/state/foundling/logs`) on Linux, `~/Library/Logs/Foundling` on macOS,
  `%LOCALAPPDATA%\Foundling\logs` on Windows. `FOUNDLING_LOG_DIR` overrides it (and also
  isolates settings, resume checkpoints, and `foundling.lock` unless `FOUNDLING_CONFIG_DIR` or
  `FOUNDLING_STATE_DIR` are set). Remembered settings (`settings.txt`: zoom, appearance,
  contrast, language, view mode, sound cues, update check, and window size/position/maximize
  state) live in `$XDG_CONFIG_HOME/foundling`, `~/Library/Application Support/Foundling`, or
  `%LOCALAPPDATA%\Foundling`, with fallback reading from the log folder.
- **Only the window writes it**, because it runs as the person. Everything uses the `log`
  crate. Once enabled, `runlog` writes each line to the file at once and keeps the latest
  5000 in memory. The helper (root) never writes a file: `foundling_ipc` forwards its log
  lines as `Event::Log { level, component, message }` on the event stream, and the window
  files them under `helper/…`. An in-process session logs straight into the window's
  logger. Disk logging stops while the selected drive is running the computer.
- **A line** is `[+elapsed wall-clock-UTC] LEVEL component: message`, with the values and
  the reason: the startup facts (version, commit, OS, CPUs, display, renderer, scale,
  theme, locale, privileges), every command and event (busy ones summed up every 5 s),
  each drive's raw facts and why it was classed as it was, smartctl's command line, exit
  status and report, the plan's inputs and outputs, each protection step, elevation and
  the connect-back, the volumes found and those that wouldn't open, per-phase timings and
  counts, every failed read (offset, length, the OS's error kind and number) and retry,
  slow reads, every file that couldn't be saved, and panics with a backtrace (from the
  helper too).
- **Why things were missed.** The engine says why it rejected, skipped or dropped
  something, without growing with the drive. Readers count what they skip in a
  `foundling_block::diag::Tally` (a count per kind and reason) and log one summary line
  (counts and reasons only, at info or debug), with the first 3 examples at debug, and each
  case on its own only at trace. Examples and file names (the person's data) are only ever
  logged at debug or trace, and nothing is formatted unless its level is on. Keys and
  passwords are never logged (`luks::tests::unlocking_never_logs_the_secret`,
  `bitlocker_real::unlocking_never_logs_the_key`).
  - *Discovery*: a structure that isn't a volume is rejected with a `diag::Reason`: bad
    magic, checksum failed, implausible field, size mismatch, unsupported version,
    unreadable, or inconsistent (in the wrong place, points outside the volume), plus a
    detail such as the field's name. A partition the table points to where nothing opens
    gets one info line with every file system's reason
    (`FAT: implausible field (BytesPerSector); exFAT: bad magic …`). Search hits that
    aren't volumes are summed up at debug. Main boot sectors, superblocks and headers
    replaced by their backup say why (debug), as do damaged BitLocker metadata copies,
    LUKS2 header copies and key slots (what was tried, never the key), APFS checkpoints
    and containers that won't open (reason category at info, the file's name at debug).
  - *Reads*: a read that fails as a whole is retried sector by sector; one debug line
    says how many sectors were retried and how many bytes in how many ranges were
    zero-filled and skipped. Each failed sector is at trace.
  - *Carving*: per format, candidates dropped (`failed validation`, `too small`,
    `truncated`, `checksum failed`, `empty`, `limit reached`, and a few format-specific
    ones such as `no image data`), files kept but damaged (`truncated`, `doesn't
    decode`), and broken photos and movies looked at again (`two pieces joined`, `no
    second piece found`, `repaired from its sample tables`, `couldn't be repaired`).
    Formats give their reason through `foundling_carve::why`. Mending deleted photos
    assumed contiguous logs its outcomes the same way.
  - *File systems*: per scan, FAT and exFAT folder entries that don't parse (and why),
    folders not followed, exFAT entry sets that fail their checksum; NTFS MFT records
    skipped (bad magic, fixup mismatch, marked bad, unreadable; never-used blank ones are
    only counted at debug); ext inode tables and inodes skipped, inode checksums failed and
    damaged or reused folder blocks; HFS+ live B-tree records and nodes that don't parse
    or can't be read; APFS tree nodes skipped (not in the object map, unreadable,
    checksum failed, malformed, not the node expected).
  - *Restore*: one line per `recover_to_dir` (info when something went wrong): files
    saved, partial (bytes left as zeros), not saved (per reason), renamed because the
    name was taken, and names changed to suit the system. Each extent read failure, clash
    and changed name is at debug.
- **Get help** shows the latest 2000 lines, and has "Copy log", "Save log…" (the system's
  save dialog through `rfd`: the desktop portal on Linux; without one, into Downloads, the Desktop or the home
  folder, whichever exists first)
  and "Open log folder". Its summary, which has no names, stays as it was.

## Invariants

1. **Read-only by construction.** `BlockSource` has no write method. Sources
   are opened read-only (`File::open`, or `OpenOptions::read(true)` with
   `O_DIRECT` on Linux devices falling back to `File::open`). Both the CLI and
   the session/GUI refuse to save, copy, or repair onto the source's physical
   disk (`same_device` / `same_physical_disk` across Linux sysfs `slaves/`,
   macOS `df`/`diskutil` APFS physical stores, and Windows `Get-Volume`/`Get-Partition`).
2. **Every read reports a status.** `read_at` fills the whole buffer or says
   why it can't: `BadSector`, `NotImaged`, `OutOfBounds`, or `Io`.
   `read_tolerant` retries sector by sector, zero-fills failures and reports
   exactly which ranges are missing. A partial image (`MappedImage`) never
   passes zeros off as data.
3. **Results are extent lists plus evidence.** Nothing is copied until the
   user restores. Each entry carries the facts behind it (checksum valid,
   contiguous by flag, chain followed, contiguity assumed, clusters reused,
   overlaps a newer file). `Recoverability` is derived from those facts and
   never asserted on its own. `Entry::confidence` distinguishes a content
   check (`ContentVerified`) from reliable metadata (`LikelyComplete`).
   These two qualify for `--only-intact`. A placement guess, a conflicting
   claim or a structural check alone on carved data is `Unverified` unless
   stronger evidence resolves it. An unexplained tail, a suspect starting
   location or storage reuse overrides a successful decode. A content
   check does not authenticate the original name. `scan` and `recover` JSON
   include both `confidence` and the recovery tier. Saved entries are
   reassessed on load.
4. **Clusters have one rightful owner.** After an entry is found, overlaps
   are resolved: in-use records beat deleted ones, then newer beats older.
   This catches overwrites the current bitmap can't show, such as after a
   quick format.
5. **Hostile input never panics.** Parsers bound-check everything, guard
   against cycles, and treat every on-disk number as a claim to verify.
   `unwrap_used` and `expect_used` warn workspace-wide. Every parser of
   on-disk data is fuzzed ([fuzzing.md](fuzzing.md)).

## Protecting the source from TRIM

An SSD erases deleted data once it receives a TRIM for it. Foundling never
sends one (it has no write path), but the OS does, always through a
**mounted** filesystem: on delete (Windows NTFS, Linux `discard`), on a
schedule (Linux `fstrim.timer`, Windows "Optimize Drives"), or at mount time
(macOS APFS trims free space when a volume mounts). A long scan of a mounted
SSD can be overtaken by a scheduled TRIM.

Before reading a device, `foundling_sys::protect` does the following, and the CLI shows each
step with ✓ / – / ✗:

| Step | Linux | macOS | Windows |
|---|---|---|---|
| Block TRIM to the drive | `discard_max_bytes = 0` (admin) | — (no per-drive switch) | covered by offline |
| Stop automatic mounting | udev rule in `/run/udev/rules.d` (`UDISKS_IGNORE`) | `/etc/fstab` `noauto` by volume UUID | `Set-Disk -IsOffline` |
| Unmount | `umount` (root) or `udisksctl` (user) | `diskutil unmountDisk` | offline |
| Read-only | `blockdev --setro` | — | `Set-Disk -IsReadOnly` |
| TRIM off system-wide (opt-in) | stop `fstrim.timer` | — (`trimforce` needs a reboot) | `fsutil … DisableDeleteNotify 1` |

- **Unmounting needs consent.** The CLI asks, or takes `--yes`. Use `--allow-mounted` to
  scan a drive while it stays mounted, or `--no-protect` to skip protection.
- **Undo records are written before each change**, to `/run/foundling`, `/var/db/foundling`
  or `%ProgramData%\Foundling`. They're undone when the command finishes. After a crash,
  the next run undoes them, or `foundling unprotect` does. Ctrl-C stops at the next safe
  point.
- **Only records nobody else could have written are acted on** (`foundling_sys::trust`),
  since undoing runs as administrator and does what the record says. On Linux and macOS the
  folder (0700), each folder above it and the record (0600) must belong to root (or to the
  process's own user when it isn't root) and not be writable by group or others. On Windows,
  where every user may create files in `%ProgramData%`, the elevated helper makes the folder
  admin-only (`icacls /inheritance:r /grant:r` for Administrators and SYSTEM, owner
  Administrators) and hands each record to Administrators; before undoing, `Get-Acl` must
  show an Administrators or SYSTEM owner and no write rights for anyone else. Anything
  else is left alone with a warning in the log. A process without administrator rights on
  Windows keeps no records there.
- **The startup drive** cannot be unmounted. The planner and ordinary
  `Start` still refuse it. The CLI requires both `--anyway` and `--allow-mounted`.
  Protocol 13 adds `StartSystem` for a separate desktop flow after a warning
  and confirmation. This accepts only Deleted or Not sure, an enumerated
  physical device verified as the running system, and no failing health report.
  The helper opens it read-only without protection, imaging or resume.
  The operating system can still write to it. A quick search reads file
  records even after a mostly blank check. If no file system opens, the quick
  search reports `SystemRecordsUnavailable` and offers a deeper search.
  Locked storage reports `StaysLocked` when nothing could be unlocked.
  A deeper search enables the orphan scan and content search.
  Saves and repairs require a confirmed separate physical disk. Reused
  output directories are checked one component at a time for links, Windows
  reparse points and Unix device changes. Report exports replace a regular
  file with a private temporary file created in the checked directory.
- **Folder selection** resolves an existing local folder as the signed-in
  user, matches the physical disk and strips its mount point. The window
  matches whole path components from the root, including descendants. It
  uses the APFS volume name on macOS and checks `FoundItem::volume_offset`
  against the mounted partition's byte range when the OS supplies it.
  The helper receives no folder path. Matches without a known folder appear
  separately under **Found by content**. **Show all files** reveals other
  folders and **Back to selected folder** restores the filter. Folder
  selection never limits the physical reads. The window keeps settings
  changes and logs in memory during startup-drive searches and skips the
  resume file.
- **SSDs are imaged first.** The plan recommends `--image-to`, because a copy can't be trimmed.
- **A blank check runs before carving.** A few hundred 4 KiB samples of the volume's free
  space show whether it's already all zeros (TRIM, full format, never used). If so, the user is
  told up front. It samples *all* the free space, including what the file-system pass finds
  there: deleted files and files lost in a quick format sit in space the file system calls
  free. (It once left those out, so a quick-formatted card whose 12 lost files were all
  found read "99% blank".) The figure is by area: on a mostly empty card a few lost files
  fit in the rest, so only a self-erasing (TRIM) drive treats "mostly blank" as "erased";
  the CLI's note says how much data is left to search instead.

Measured on Linux 7.2, on loop devices and device-mapper targets (the loop-device checks are
`crates/foundling-sys/tests/protect_root.rs`):

- **A read-only mount is not protection.** `fstrim` trimmed 55.8 MiB from a read-only
  mount. A mount made before `--setro` was trimmed too, because the kernel only *warns*
  about writes to read-only devices that are already open. Read-only *does* stop raw
  `BLKDISCARD`, makes new mounts read-only, and refuses raw writes.
- **`discard_max_bytes = 0` makes the kernel refuse every discard**, so `fstrim` and
  `blkdiscard` fail with "not supported". It is **one-way**: with discard off the kernel
  reports a granularity of 0, and its sysfs handler then rejects any non-zero value (see
  `queue_max_discard_sectors_store`). It resets when the drive is re-attached or the
  computer restarts. That's fine for a recovery source, and Foundling says so.
- **Unbuffered reads matter.** Through the page cache, one bad sector failed every read in
  its cache page: Foundling lost 1 MiB around 9 bad sectors, and ddrescue (buffered) lost
  128 KiB. With `O_DIRECT` and aligned bounce buffers, exactly the 4,608 bad bytes are
  lost. Read-ahead no longer hammers bad areas either. `FileSource` reads every device
  this way.

## Imaging

`foundling image /dev/sdb copy.img` (or `scan … --image-to copy.img`) copies the device
once, the way GNU ddrescue does:

- **Copy:** 1 MiB chunks. A failing chunk is marked `*` and skipped.
- **Scrape:** failed chunks are read sector by sector. Each sector becomes `+` or `-`.
- **Retries:** optional extra passes over bad sectors.

The map is ddrescue's format, saved every 5 s after the image data is flushed. Either tool
can resume the other's work (tested both ways). All-zero chunks aren't written to a new
image, so trimmed or blank areas take no space. A copy is never written to the source's
own disk. An existing file without a map is never overwritten.

## Virtual machine disks and disk image containers

`foundling-container` opens the disk *inside* a container, so a virtual machine's disk, a
lab image or a Mac disk image is searched like any drive. `foundling_container::open`
recognises the container by its content (split raw images, which have no header, by name:
the first piece `.001` or `.000` with a next piece beside it) and returns the guest disk as
a read-only `BlockSource`; `Ok(None)` means a plain raw image or device. The CLI's `scan`,
`recover` and `image`, and the session (plan and job), go through it, so every path that
opens an image file opens these too.

| Format | Read | Refused (with a plain message) |
|---|---|---|
| VHD | fixed, dynamic, differencing (sector bitmaps) | — |
| VHDX | fixed, dynamic, differencing (partially present blocks), 512/4096-byte sectors; a log left by an unclean shutdown is replayed in memory | unknown required regions or metadata |
| VMDK | descriptor + monolithic/split (2 GB) sparse or flat, streamOptimized (compressed grains), zero extents, ESX `COWD` snapshots, snapshot chains | SEsparse, raw device mappings |
| QCOW2 | v2/v3, compressed clusters (DEFLATE, zstd), zero clusters, extended L2, external data file, backing files (any format, raw too); internal snapshots are noted, not read | encrypted |
| QCOW (v1), QED | including compressed QCOW clusters and backing files | encrypted QCOW |
| VDI | 1.1 fixed, dynamic, differencing (the parent is the `.vdi` beside it, or one folder up, with the stored UUID) | 1.0 |
| Parallels | expandable `.hds`; a `.hdd` folder's `DiskDescriptor.xml` with its snapshot chain | split storages |
| E01 / Ex01 / S01 | EnCase 1–7, FTK, SMART, linen; all segments (`.E02`…`.EAA`…) found beside the first; zlib/bzip2, checksummed and pattern-fill chunks | L01/Lx01 (copied files, not a disk), encrypted |
| AFF / AFF4 | `.aff` (raw, zlib, bzip2, LZMA, zero pages), `.afd` folders, `.afm` + raw pieces; AFF4 Standard (stored, zlib/DEFLATE, Snappy, LZ4; map gaps) | encrypted; AFF4 striped over several files |
| DMG | UDRO/UFBI, UDZO (zlib), UDBZ (bzip2), UDCO (ADC), ULFO (LZFSE), ULMO (LZMA) | encrypted, segmented (`.dmgpart`) |
| sparseimage / sparsebundle | v3 band table; bundle bands (missing and short bands are zeros) | chained sparseimage headers, encrypted bundles |
| split raw | `.001`/`.002`… (2–4 digits), up to 1024 pieces | — |
| VHD Set, CHD | — | `.vhds` (open the `.avhdx`), MAME CHD (`chdman extracthd` first) |

- **One map per format.** Each format maps a guest offset to a piece: bytes stored in a
  file, a hole, "the parent's", or a decoded (decompressed) chunk. `Disk` reads the pieces;
  decoded chunks and lazily loaded tables (QCOW2 L2, VMDK grain tables, E01 chunk tables)
  share a byte-budgeted cache, so sequential reads decode each chunk once. Opening reads
  headers and small tables only; large E01/Ex01 images cost a few section descriptors.
- **Holes are known zeros.** `BlockSource::known_zeros` reports unallocated blocks without
  reading them. The blank check counts them as blank, and carving skips 8 MiB steps that are
  holes, so a mostly empty 1 TB virtual disk carves in the time its data takes.
- **Parents and companions are looked for beside the file** (a VDI's parent, found by its
  UUID, one folder up too), by the file name the container stores (folders from the computer that made it are ignored). Each must be a
  plain file (not a link), and the session's caller check runs on it, so the privileged
  helper can't be pointed at someone else's file through a descriptor. A parent whose ID
  doesn't match (VHD UUID, VHDX data-write GUID, VMDK CID) is refused rather than mixed in.
  A missing one is named: "child.vhd needs its parent disk "base.vhd", which isn't in the
  same folder (…)". At most 64 layers.
- **Damage is an unreadable area, never a panic.** Truncated files, bad table entries and
  chunks that won't decompress fail only the reads that need them, as `ReadError::Io`
  (`InvalidData`) at the guest offset, so `read_tolerant`, the read log and "may be damaged"
  work as for a failing drive. Every table, descriptor and chunk has a size limit (kept from
  binal: e.g. 64 MiB per chunk, 16 MiB of XML or metadata, 16 Mi BAT entries).
- **The log** records the format, variant, size, sector size, every file read, each layer of
  the chain, and notes (an unclean shutdown, internal snapshots not read, a short file).

The readers are adapted from binal (MIT; see [THIRD-PARTY.md](THIRD-PARTY.md)), reworked
to read ranges on demand instead of whole files, and to find companions by name.

Tested against real tools (`crates/foundling-container/tests/real_tools.rs`): `qemu-img`
makes every VHD/VHDX/VMDK/QCOW2/QCOW/QED/VDI/Parallels variant, chains (`convert -B`) and
truncated or scribbled copies; `ewfacquire` makes E01/S01 sets; `split` makes pieces. Each
must read back as the card it was made from, byte for byte. Apple images, Ex01, AFF/AFF4,
Windows-made VHD/VHDX differencing disks, a dirty VHDX log and ESX `COWD` come from the
public ewfprobe corpus (MIT), checked against its manifest's digests when
`FOUNDLING_CONTAINER_SAMPLES` names a folder holding it (tests skip otherwise).
`crates/foundling-cli/tests/containers.rs` runs `foundling recover` through each container
and requires the same recovered files as from the raw card.

## NAS disks: Linux software RAID and LVM

Most home NAS boxes (Synology, QNAP, ReadyNAS, Netgear, many DIY ones) keep files on Linux
software RAID (md), often with LVM on top; many Linux computers use LVM. When such a box dies,
people take the disks out and plug them into a PC. `foundling-raid` puts them together again,
read-only, the way the kernel would, and the drive list shows the result as one entry:
"NAS storage · 8 TB · RAID 5, 2 of 3 disks, one missing — still readable".

- **Why a crate of its own.** `foundling-container` opens image *files* by path; this
  combines any `BlockSource`s (drives, partitions, images, its own arrays) the caller has.
  `foundling_raid::assemble(&[Disk])` returns `Set`s: one per md array (unless it's a PV)
  and one per volume group.
- **md.** Superblocks 0.90 (64 KiB-aligned, 64 KiB before the end, either byte order), 1.0
  (8 KiB before the end, 4 KiB-aligned), 1.1 (at 0) and 1.2 (at 4 KiB), on whole disks and on
  partitions (a 0.90/1.0 superblock seen through both the disk and its last partition belongs to
  the partition). A 1.x superblock must say it's where it was found (`super_offset`), so a copy
  inside another array's data isn't taken. Members are grouped by array UUID and placed by role
  (`dev_roles[dev_number]`, or 0.90's `this_disk`); only members with the newest event count are
  used: an out-of-date one (a disk that dropped out earlier) is left out and counted, so the
  window says "1 out-of-date disk left out". Members that disagree (two claim one place, a
  place past the number of disks, different level/layout/chunk) are refused, not guessed.
  Read: linear, RAID 0 (zones for disks of different sizes; both historical multi-zone
  layouts), RAID 1, RAID 4, RAID 5 (left/right symmetric/asymmetric, parity first/last),
  RAID 6 (the same six layouts; P and Q, GF(2⁸) with 0x11d in safe Rust; and layouts 16–20,
  the kernel's `ALGORITHM_*_6`: a RAID 5 layout on the first n−1 disks with Q on the last,
  what md makes of a RAID 5 it takes over as RAID 6), RAID 10 (near, far,
  offset; far-set layout 2). Missing members (one for RAID 1/4/5/10 as long as a copy is
  left, two for RAID 6) and areas a member can't read are rebuilt from parity or read from
  another copy as each chunk is read. Refused with a plain message: multipath, the RAID 6 DDF layouts, a reshape
  whose superblock records a level change too (md changes a level by an instant takeover;
  RAID 5 → RAID 6 is a takeover to layouts 16–20, read as above, then an ordinary reshape to a
  RAID 6 layout), and reshapes of RAID 0/1/10. An array in the middle of any RAID 4/5/6
  reshape within its level (adding disks, removing them, or keeping them while changing the
  chunk size or layout, perhaps with a new data offset) is read from
  both layouts: addresses the reshape has passed (`reshape_position`; going backwards, those
  after it) from the new one, the rest from the old, as the kernel's `raid5.c` decides, each
  member at its own `new_offset`. As `md_p.h` describes the fields, `raid_disks` is already the
  new count and the old one is `raid_disks − delta_disks`, so while shrinking the disks leaving
  keep places past the new count (0.90 included); a reshape to fewer disks always runs
  backwards (the backwards feature bit is for reshapes that keep the count "but go backwards
  anyway"); the array is as big as the smaller layout (`raid5_size`: each member rounded down
  to both chunk sizes, times the fewer data disks). A member being rebuilt is used up to its `recovery_offset`;
  past it, it counts as missing and its bytes come from parity or the other copy, and where
  that leaves too few members the read fails, it never returns zeros. Nothing is ever written: no resync, no superblock
  update.
- **LVM.** The `LABELONE` label in the first four sectors, its metadata areas (CRC-checked,
  read anyway when the check fails, which the debug log records), the newest text metadata (`seqno`) in the
  circular buffer (wrapping past the end), parsed by a bounded parser. Linear and striped
  segments are read directly; `mirror`, `raid0` and `raid1` volumes through their hidden
  images; `raid4`, `raid5` (`_la/_ra/_ls/_rs/_n`), `raid6_n_6` and `raid10` through md's own
  arithmetic (`MdArray`), as dm-raid does; LVM's default `raid6` (`raid6_zr`, and `_nr`,
  `_nc`: the rotating DDF layouts, whose Q counts each disk by its place) through a small
  reader that rebuilds with the shared parity code. The transitional `raid6_la_6`, `_ra_6`,
  `_ls_6`, `_rs_6` and `_0_6` (lvmraid(7): "Same as raid5_ls for N-1 devices with fixed
  Q-Syndrome N") are md's layouts 16–20; LVM fills their Q image in the background and its
  text doesn't say how far it got, so Q is never used (`MdArray::without_q`): one missing image
  is rebuilt from P, a second is too many, and the notes say so. RAID volumes LVM has reshaped
  (`reshape_len`, `data_offset`) are refused: where each image's data starts and how far a
  reshape got are kept only in dm-raid's own superblock in the rmeta image, whose format no
  public document describes (dm-raid.rst names the table parameters, not the superblock). A RAID image whose disk is gone (or that
  LVM replaced by an `error` segment) is rebuilt from the others. Thin volumes are read
  through their pool's metadata (dm-thin's superblock and two-level B-tree, every node's
  CRC-32C, block number and key range checked): a block the tree says was never written reads
  as zeros and is reported as known zeros; where the tree can't be read, those blocks fail to
  read, never zeros. Old-style snapshots read as their origin with the exception store's
  chunks in place; a store whose list of changes is damaged, or that overflowed, is refused
  rather than showing today's data. Cached volumes read the origin with the blocks the cache
  holds (dm-cache metadata, formats 1 and 2); a writethrough cache's origin is complete; when
  a writeback cache's metadata can't be read, and for writecache volumes, the origin alone is
  read and the set's notes say the volume reads as it was last written back (dm-writecache's
  on-disk format isn't documented: writecache.rst describes only its table parameters, so its
  contents can't be read without guessing). VDO volumes are
  named as not supported ("deduplicated and compressed by Linux"). Thin and cache pools aren't
  listed as volumes: what they hold is. PVs may be disks, partitions or md arrays: Synology
  SHR (several md arrays in one volume group) comes out as one set. A missing PV makes only
  what it held unreadable. The dm-thin, dm-cache and dm-snapshot constants were written from
  the kernel's format descriptions and couldn't be checked against images made by `lvm`
  (the project doesn't run it); a wrong one refuses a volume as damaged, never misreads it.
- **One drive per set.** An md array without LVM is read as it is. A volume group with one
  volume is that volume; with several, they are shown as one disk whose GPT (made in memory)
  names each volume as a partition, 1 MiB apart, so the engine finds every file system the
  way it finds partitions, and one search covers them all (`gpt::VolumesDisk`; the gaps are
  known zeros). Swap-only arrays (Synology's md1) aren't listed.
- **In the app** (`foundling-session/src/assembled.rs`). A set's drive id is
  `foundling-assembled:<md-uuid or pv-uuid>` (from the drives connected) or
  `…@<folder>` (from disk images); opening it finds the disks again and puts them together,
  so the privileged helper can open it from the id alone. The listing reads each drive's
  partition tables and superblocks only when the set of drives changes (NAS disks spin up
  when read). Without the rights to read drives, Linux's udev database (`ID_FS_TYPE`
  `linux_raid_member`/`LVM2_member`, `ID_FS_UUID`) still lets the list show "NAS storage · 3
  disks found"; the details follow once the search has permission. Member disks stay in the
  list, marked "one of the disks of NAS storage" (or "…: connect its other disks too" when the
  set can't be read). The job protects *every* member disk (TRIM blocked, automount off,
  unmounted, read-only) and refuses if any holds the running system; nothing is saved onto any
  of them. Opening a disk image that is a member puts it together with the other images in its
  folder (plain files, at most 64, each passing the caller's read check) and adds the storage as
  one more entry, picked; too few images say how many are missing.
- **Firmware RAID** (`imsm.rs`, `ddf.rs`, `fwraid.rs`). PC motherboards' Intel RAID (IMSM/RST:
  the MPB "Intel Raid ISM Cfg Sig." in the second-to-last sector, checksummed) and SNIA DDF
  (some Dell, LSI/Broadcom, Adaptec controllers: anchor in the last block, primary/secondary
  headers, CRC-checked records). Disks are grouped by IMSM family or DDF configuration GUID;
  the newest generation/sequence wins and older disks are left out and counted, as for md.
  Volumes are read through `MdArray`: IMSM RAID 0, 1, 5 (left-asymmetric) and 10 (two near
  copies); DDF RAID 0, 1, 4, 5 (every rotating-parity qualifier), 1E (adjacent and offset
  mirroring), concatenation, and RAID 1/5 parts striped, concatenated or mirrored together
  (RAID 10, 50). DDF RAID 6 with qualifier 1 or 2 (rotating parity 0 / N with data restart,
  DDF 1.2 section 4.2.19–20) goes through the rotating reader LVM's RAID 6 uses: they are md's
  layouts 8 and 9 exactly, Q counting each extent by its place (`Kᵢ = GFILOG(i)`); qualifier 3
  is "vendor specific" since the 1.2 errata (the 2.0 draft's equations put data on Q) and 0 is
  undefined, so both are refused. RAID 5E (hot space at the end of each extent) is RAID 5 of
  the same qualifier kept to the VD's size (`VD_Size`, "the user addressable space"); RAID 5EE
  (a hot spare strip in every stripe, after P for qualifier 0, before it for 2 and 3, as
  equations 37–54 and the errata's corrected Figure 17 say) goes through the rotating reader
  with the spare strip left out of the parity. Once a 5E/5EE's controller sees a disk fail it
  re-stripes the data into the hot space and doesn't record how far it got, so a member
  marked failed, missing or rebuilding refuses the VD; a disk that is simply not here is
  rebuilt from parity. 5E/5EE as a part of a bigger VD is refused (each part's share would
  take in its hot space). Spanned VDs (secondary level 3) and striping over parts whose strip
  sizes differ (`spanned.rs`, section 4.3.1 and 4.3.4) take one strip of each part that still
  has one, in part order, each part's strip its own size; every part must be here, since how
  many strips a missing one has isn't known. Each volume is a set (`imsm-<family>-<n>`, `ddf-<VD GUID>`, `Set::firmware`),
  listed as "RAID storage" (`Storage::Raid`); a member disk is never also an md member or PV
  of its own. IMSM tells disks apart only by the drive's serial number
  (`assemble_with_serials`; the session and the command line pass the system's serials);
  without it a disk is placed by its size or as the one left over, and a RAID 0/5/10 volume
  whose disks can't be told apart is refused. Disks marked failed or being rebuilt are read
  as missing (an IMSM rebuild's checkpoint isn't used: Intel publishes no description of its
  metadata, and the unit the checkpoint counts in is defined only by other projects' code, so a
  wrong reading would pass unrebuilt bytes off as data); a volume mid-migration ("morphing")
  and one still initialising with a disk missing are refused with a plain reason.
- **Btrfs over several disks** (`foundling_btrfs::multi`). Btrfs can be its own RAID (RAID0/1/10,
  RAID1C3/4, RAID5/6). Every disk and partition's superblock is read; devices are grouped by file
  system UUID and placed by device id, keeping those of the newest generation (an out-of-date
  one is left out and counted). With two or more here, they're put one after another in a
  `MultiDevice`: the devices that are here first, then a place for each missing one, sized as the
  chunk tree's device items say. The volume finds them there again by their superblocks, so a
  stripe on any device reads. A missing device's place reads what RAID5/6 parity can rebuild (P
  as XOR, Q through `foundling_raid::parity`, the same GF(2⁸) code md uses; parity the device
  held is computed again from the stripe's data), and so does an unreadable area of a device
  that's here; everything else there fails to read. A copy on a missing device is read from a
  mirror; data that only a missing device held carries `DataOutOfRange`. The set is listed as
  "Linux storage (Btrfs)" (`Storage::Btrfs`) with its RAID level while the profile still covers
  what's missing, and "partly readable" when it doesn't. `foundling_engine::storage::assemble`
  runs md/LVM and then this, for the session and the command line alike.
- **The command line** (`crates/foundling-cli/src/nas.rs`). `foundling scan`/`recover` of one
  member disk finds the other disks (the drives connected, or the disk images in the same
  folder) and searches the storage they make; a folder of disk images can be named instead
  ("Put together from the disk images: NAS storage: RAID 5, 2 of 3 disks, 1 missing (still
  readable)"). Every member drive is protected like the source, and recovering onto any of them
  is refused. Storage that can't be put together says why, and the disk named is then searched
  on its own.
- **A disk unplugged mid-search.** Each member drive is read through its own `Resilient`
  source (the one a single drive uses): when one goes away the search waits ("carrying on waits
  for the drive"), and once every member is in the drive list again, the one that went away is
  opened again (same serial and size) and protected again, and the search carries on where it
  was.
- **The kernel's own assembly.** Foundling never assembles or activates anything through the
  system (no `mdadm`, `lvm`, `dmsetup`). If the system already runs the array or volume group
  (`/dev/md127`, `/dev/mapper/vg-lv`), Foundling still reads the member disks itself: the list
  never offered md or device-mapper devices, and protecting each member disk unmounts whatever
  is mounted on top (the protection follows `holders/`), so nothing writes through the running
  array while it's read. That keeps every guard (TRIM block, health, same-disk checks) on the
  physical disks, works the same on Windows and macOS, and doesn't depend on whether the
  system's tools are installed (Ubuntu desktops have no `mdadm`).
- **Tests.** The testkit writes members (`raid.rs`: every superblock version; layouts written
  as fill orders, not formulas, and Q with a bit-by-bit GF multiply) and PVs (`lvm.rs`: label,
  metadata area, text, striped/linear data), `thin.rs`, `cow.rs`, `dmcache.rs` and `dmraid.rs`
  (dm-thin metadata with B-trees of any depth, snapshot stores, dm-cache metadata, dm-raid
  images including the rotating RAID 6 layouts) and Btrfs over several devices
  (`btrfs.rs`: every device written, RAID5/6 parity computed bit by bit) independently of the
  readers. Every version ×
  level × layout (RAID 5/6 layouts 0–3, RAID 10 near, far and offset) × 64/512 KiB chunk reads
  back byte for byte; every member that may be missing
  (every pair for RAID 6) gives the same bytes; bad sectors on a member are rebuilt; stale,
  conflicting and mixed members; SHR with each disk missing; FAT32 (and, in
  `crates/foundling-session/tests/linux_nas.rs`, Btrfs) on LVM on a degraded RAID 5
  with a deleted file, found by the engine and, through the session, from NAS disk images in a
  folder (`crates/foundling-session/tests/nas.rs`). Every LVM RAID type reads back with each
  image (each pair for RAID 6) missing; a damaged thin tree node fails exactly the blocks it
  covers; FAT32 on a thin volume with a deleted file is found by the engine. Btrfs RAID5 with
  each device missing, RAID6 with every pair missing, RAID5 metadata rebuilt, RAID0/1 across
  devices, an out-of-date device and a lone device (`crates/foundling-btrfs/tests/multi.rs`),
  and Btrfs RAID5 disk images with one missing through the session (`linux_nas.rs`); the
  command line puts NAS disk images together from one image or the folder
  (`crates/foundling-cli/tests/nas.rs`); a member disk unplugged and back mid-read carries on
  (`foundling-session`'s `control` tests). IMSM and DDF members (`testkit/src/fwraid.rs`;
  DDF data laid out with the specification's own equations) read back for every level with
  each disk missing, stale, failed and rebuilding disks, refused migrations, hostile metadata
  with checksums made right again, and FAT32 on an IMSM RAID 5 with a disk missing, a
  deleted file found by the engine; DDF RAID 6 with every pair of disks missing, RAID 5E and
  5EE with each disk missing, spanned and mixed-strip VDs, and the refusals (the testkit's
  RAID 6 uses DDF's own GFILOG/GFLOG tables and Eq. 71, checked against the specification's
  worked examples); md arrays mid-reshape are written stripe by stripe as the
  kernel leaves them (`raid.rs`, `reshape_members`: growing, shrinking in place and with a
  new offset, chunk and layout changes, RAID 6 from layout 18 to 2 and back), read at every
  stripe boundary both layouts share and with each member missing; md RAID 6 layouts 16–20
  with every pair missing, and a RAID 5 turned RAID 6 whose Q disk is part-filled; LVM's
  `_6` layouts with each image missing; and members being rebuilt with junk
  past their `recovery_offset`. Real `mdadm`/`lvm` images aren't used: the project
  doesn't run those tools.
- **Not yet:** self-assembled sets in the list before permission on Windows and macOS (they
  appear when Foundling runs as administrator, or from disk images); DDF RAID 6 with
  qualifier 0 or 3 (left to each vendor by the specification); md reshapes of RAID 10 and
  reshapes recording a level change; an IMSM rebuild's progress (the disk being rebuilt is
  read as missing: the format isn't published); IMSM RAID 0/5/10 from disk images whose disks
  can't be placed without serial numbers; LVM RAID volumes LVM has reshaped
  (`reshape_len`/`data_offset`: the data offset and progress live in dm-raid's undocumented
  rmeta superblock); the changes a dm-writecache holds (its format isn't documented; such
  volumes read as last written back); VDO.

## How exFAT recovery works

- **Deleted files.** Deletion clears bit 7 of each entry type in the set.
  Foundling restores the bit, recomputes the set checksum and checks the
  NameHash with the volume's own up-case table. `NoFatChain` files are exact.
  For FAT-chained files the chain is followed if it survives; otherwise the
  data is assumed contiguous, and that assumption is recorded as evidence.
- **Two deleted records, one place.** When deleted records claim the same
  clusters, the newer one owns them. On a tie in time (a camera's burst,
  a clock that counts seconds) the record whose FAT chain still runs
  through them wins: Windows leaves a deleted file's chain in place, so it
  shows who wrote there last. A record with no chain of its own gives way,
  and is reported overwritten. The engine then checks the winner's content
  (see "Deleted files checked by content" below).
- **Quick format.** Every free cluster that the tree walk didn't reach is
  checked for checksum-valid entry sets. Directory entries found there claim
  their own folder's clusters. Unclaimed clusters become the roots of
  "Lost folders". Names whose entries sat in the old root are gone (the new
  root overwrote them). Everything deeper survives.
- **Damaged boot region.** The backup region is used when the main one fails.
  The search accepts a boot-sector hit only where a FAT media signature sits
  at the expected offset, which tells a volume start apart from a backup
  region 12 sectors in.

Once a camera reuses a formatted card, first-fit allocation lands on the
old folder clusters, so the old names are gone. Carving then finds the files
by content (see below). Run
`cargo run -p foundling-testkit --example make-card -- card.img --reuse` to see it.

## How FAT recovery works

FAT12, FAT16 and FAT32 share one reader. FAT32 is the BPB layout whose
16-bit FAT size is zero; otherwise fewer than 4085 clusters means FAT12, as
in the specification and every driver.

- **Deleted files.** Deletion writes `0xE5` over the first byte of the short
  (8.3) entry and of each long-name entry, and zeroes the FAT chain. The
  rest survives: name, size, first cluster, timestamps.
  - The long name is read back from the deleted parts in on-disk order (their
    sequence numbers are gone), as long as they share one checksum and end in
    a proper terminator. The short name's lost first byte is the one value
    that makes the stored checksum match. It must also fit the long name's
    first letter and extension, so a stale long name is never borrowed by
    another file's short entry.
  - With no long name, the first letter is unknown. `_` stands in, recorded as
    `FirstCharacterUnknown` evidence (`_HOTO.JPG`). Lowercase flags survive,
    so `notes.txt` comes back as `_otes.txt`.
  - With the chain gone, the data is assumed contiguous from the first
    cluster (`ContiguityAssumed`). Clusters the FAT shows in use are skipped
    because the file was most likely written
    around them (`SkippedClustersInUse`). This happens only once every live
    file is known, and only when the cluster's owner isn't newer than the
    deleted file. A newer owner, or a first cluster that's taken, means the
    data was overwritten, so the cluster counts against the file instead.
- **Deleted folders.** A deleted folder's first cluster still starts with `.`
  (pointing at itself) and `..`, followed by its deleted contents, which are
  walked like any folder. If the folder hasn't ended in that cluster, the
  next free clusters that look like directory entries continue it.
- **Windows deletes on FAT32.** Windows (and some cameras) also clear the
  high 16 bits of a deleted entry's first cluster. On a volume whose cluster numbers
  go past 65 535, a deleted entry whose high bits are 0 may have lost them,
  so every cluster with the same low 16 bits is a candidate (up to 4 096 on
  the largest volumes, usually 2–4).
  - A deleted **folder** is easy: its `.` entry names its own cluster in
    full and `..` names the folder above, so only the right candidate fits.
  - A deleted **file** is scored at each candidate: free (+1); the run (up to
    its first 65 536 clusters) fits in free space (+1); the content starts as the extension says
    (`FF D8 FF` for JPEG, `ftyp`/`moov`/`mdat` for MP4/MOV, `%PDF`, `PK` for
    ZIP/DOCX, PNG, TIFF RAWs and more: +3, or −2 if it plainly doesn't);
    never written, all zeros (−4 in place of the free, run and content
    points); much nearer the folder's clusters and the siblings' known
    starts than any other candidate (+1). The entry as it stands gets +1 only on volumes where some deleted entry kept non-zero
    high bits, which shows the deleting system didn't clear them.
  - The best candidate is used. It counts as found (`StartLocationRestored`)
    only when it beats every other by at least 2 (and, unless it's what the
    entry already says, scores at least 2). Otherwise the file is kept at the
    best guess with `StartLocationUncertain`, and is never better than
    "damaged": its data may be someone else's.
  - The testkit's `DeleteStyle::Windows` deletes this way; mtools doesn't,
    so the real-tool test zeroes the high bits after `mdel`.
- **Folders that grew in steps.** A folder gets its next cluster when it
  fills, wherever free space is: usually just past the files written into it
  since. After a delete or format nothing links the parts. A run of entry
  clusters with no `.`/`..` is joined to a folder that hasn't ended
  (`FolderPartsJoined`) only on strong evidence:
  - a long name that starts at the end of the folder and finishes at the
    start of the run, with matching checksums. A live name must have every
    sequence number right. A deleted one needs parts on both sides, one
    checksum, a terminator in the right place and a short name that fits; or
  - every cluster between the folder's end and the run is the data of files
    listed in the folder or the run (or a subfolder's first cluster), *and*
    the run's files were created no earlier than the folder's.

  The join must also be the only one possible both ways. This happens during
  the lost-folder scan, so it needs that scan (on by default). Runs that
  nothing ties back stay "Lost folders", split at end markers.
- **Fragmented deleted files.** With the chain gone, nothing in FAT says
  where a second fragment went. The FAT reader's part is to say what it
  knows: every deleted file carries `ContiguityAssumed`, its size, and
  extents in file order whose first extent starts at the first cluster (the
  first run). Rebuilding the rest is carving's job: its bifragment JPEG
  carver, its movie repair, and the engine's content check of deleted files
  ("Deleted files checked by content", below) work from these.
- **Lost folders (quick format, or a folder whose own entry is gone).**
  Every free cluster the walk didn't reach is checked for a folder head (`.`
  pointing at that cluster, then `..`) or a cluster made only of valid
  entries. A head plus its continuation is one folder, joined with later
  parts as above. Folder entries found there claim their subfolders' heads.
  Unclaimed heads become "Lost folders", and so do runs of entry clusters
  that nothing could tie back. On FAT12/16 the old root (a fixed area) is
  overwritten by a format; on FAT32 it's cluster 2. Either way the root-level
  names are gone and everything deeper survives.
- **One owner per cluster** works as on exFAT: in-use records beat deleted
  ones, newer beats older.
- **Another deleted file's start ends an assumed run.** A run assumed
  contiguous that reaches a cluster another deleted record names as its
  start, and that begins the way that file's type does (`FF D8 FF`,
  `ftyp`…), was written around that file: two deleted files whose pieces
  interleave. From there on the clusters aren't this file's to claim. They
  count as lost to it, and the other file keeps its start whichever is
  newer. Logged as a count ("assumed runs cut at another deleted file's
  start"), with names only at debug.
- **Damaged boot sector.** FAT32 keeps a backup at sector 6. It's used when
  the main one fails, and the boot-sector search tries a hit as a backup 6
  sectors in. A hit is accepted only where the FAT starts with the media
  byte. Hits just inside another volume are dropped. Unreadable parts of the
  active FAT are filled in from the other copy.
- **Deleted files checked by content** (`foundling_engine::mend`, run by
  `scan` on the listing). A deleted file is called full only if its
  content checks out whenever its data was placed by assumption
  (`ContiguityAssumed`, a restored start) or it shares clusters with another
  deleted file. Each such file whose type the carver can judge (JPEG, PNG,
  MP4/MOV/M4A/HEIC, MKV/WebM, AVI/WAV/WebP, PDF, ZIP/Office/ODF, DOC/XLS/PPT,
  MP3, FLAC, PSD, SQLite, GIF, MNG, JPEG 2000, ICNS, WMV/WMA, Ogg, AIFF,
  WavPack, MIDI, RealMedia, DSF/DFF, SWF, DPX:
  `foundling_carve::format_for_name`) is read once
  and checked as that type with the carver's own validators: JPEG through
  EOI with every Huffman code, MP4 box sizes, sample tables and H.264/HEVC
  samples, PNG through IEND with CRCs, ZIP member CRCs, and so on. Text,
  e-mail and camera RAW aren't judged this way, because their checks are
  about telling them from noise, not about completeness.
  1. One that doesn't check out is laid out again from its first cluster
     through free space that now also skips the files that *did* check out,
     and the first cluster of every other deleted file (its record names
     that much, and nothing more). Another file's *assumed* clusters don't
     block the search. Two deleted files whose pieces interleave come apart
     this way once one of them is known.
  2. Then a photo's further pieces are looked for with carving's gap
     search (see "How carving works": two pieces, then up to six, here on
     the volume's real cluster grid), and then a movie's from its own
     sample tables. Photos go first: their seam is exact, a movie's may be
     a cluster out, which could take the start of a photo's next piece.
  3. Each file found starts the round again, so what it frees is used. At
     most 8 rounds, within `GapLimits`.

  A successful join keeps the name and folder. Its extents and
  `Reassembled { fragments }` replace `ContiguityAssumed`. The parsed
  length has to equal the file size. An earlier end records
  `UnexplainedTail` on the original, which can still be saved. A failed
  decode or a measurable good prefix gives a damaged or partial result.
  A successful structure check adds `StructureValid`. Only a check of
  the content adds `ContentDecoded`. Unknown formats still get the
  placement checks, including `ContestedPlacement` for overlaps.
- **Known gaps.**
  - A deleted FAT entry can lose all links after its first cluster.
    A bounded search may rejoin photos and movies, but progressive JPEGs,
    arbitrary interleaving and unsupported formats can remain incomplete.
    The file can still be saved for inspection when the evidence is weak.
  - A Windows-deleted file whose candidates look alike (same type, all free,
    no folder nearby to tell them apart) stays uncertain. Without content
    checks (plain text, unknown types) a file deleted by Windows on a full
    card is often uncertain.
  - A folder part is joined only on the evidence above. Parts of folders
    written in turn with another folder, with no long name across the step,
    stay lost folders (their files and names still come back). Without the
    lost-folder scan, only the first part of a grown folder is found.
  - A long name split across two folder parts that couldn't be joined loses
    its first part.

## Intake: ask before scanning

`foundling_engine::triage` holds the questions *and* the decision table, so
the CLI and the GUI ask the same things in the same words. The answers
(media kind, what happened, how long a format took, whether the media was
used afterwards, symptoms of a failing drive), plus what the OS reports
about the device, produce a `Plan`:

| Situation | Plan |
|---|---|
| Deleted, nothing saved since | Filesystem pass only; good chances |
| Deleted, used since | + carving recommended |
| Quick format, not used since | Filesystem + lost-folder scan; carving recommended (root-level names are gone) |
| Quick format, then used | **Carving required**: the old folder records are overwritten |
| Full / low-level format | Carving required; low chances, said up front |
| "Wants to format" / RAW | Don't click Format; deep volume search + carving |
| Clicking, grinding, beeping | **Stop**: nothing is read; advice to see a lab |
| Not detected | Stop: check cable, port, reader |
| Slow / read errors | Image first, then scan the image |
| Internal SSD (TRIM) | Low chances, said before scanning |
| Phone's internal storage | Can't be scanned as a disk; check cloud and "Recently deleted" |

In the app, the first question has a link "The files were on a phone or tablet"
that opens the phone advice (the GUI's four questions don't ask for the kind of
media: the drive list shows it).

Flags (`--what`, `--media`, `--format-took`, `--used-since`, `--symptom`)
answer the questions in advance for scripts. `--carve` / `--no-carve`
override the carving decision.

## How carving works

- **Search space.** Start with free clusters and exclude live files and
  reliable deleted claims. The stream skips those extents. Weak or damaged
  deleted entries remain searchable so a stale record cannot conceal a
  shorter file or a different file inside it. `NamedFiles` suppresses a
  second structural result only for the same format and exact byte map.
  Content checks on the CLI and in the session use the same exclusions.
- **Failed reads.** `Reader` remembers and merges the physical ranges that
  tolerant reads had to fill with zeros, including after page eviction.
  More than 65,536 disjoint failures mark the entire reader suspect.
  Intersecting the file's extents in logical order gives the first missing
  byte. A checksum that happens to accept substituted zeros cannot clear it.
- **Nested files and reversed runs.** `nested.rs` looks at aligned starts
  inside a failed candidate. It validates the inner object, rounds its end
  to a sector and checks the outer file again across the gap. The main
  search still visits the inner header. Valid containers keep embedded
  streams. A second case looks for a final run immediately before the header,
  between stretches of filled sectors. The joined result must finish in the
  last sector before the header. The search is bounded by a 64 MiB window,
  a 16 MiB head, three levels and the attempt budget. AVI joins also need
  an index. Uncompressed pixels and raw audio alone cannot justify a cut.
- **Three runs in one stretch (`layout.rs`).** The general two-run
  search cannot undo two changes of direction or two alternating writes.
  For a failed header the carver looks for the edges of a region up to
  32 MiB wide. A source edge or 16 blocks of the same byte can delimit
  it. Initial silence in PCM gets more room. A failed decode reserves
  its header block, since its apparent end marker may be in another file.
  Previously validated files and unreadable ranges exclude a region.
  Candidate maps use the header grid, normally 512 bytes. The defaults
  allow eight layouts, two cuts per layout and 64 MiB of candidate input.
  Looking for boundaries and testing maps also spend the scan's shared
  budget for nested and reordered files.

  For logical pieces A, B and C, the physical orders ACB, BAC and CBA
  need three separate reads. Header positions, sector padding and repeated
  allocation widths suggest cuts. The other permutations reduce to one
  or two runs. For alternating writes, two or three aligned headers give
  the first widths. A recorded length and a padded end can determine the
  stride. Otherwise the search tries strides near one third of the
  region. Each writer repeats its own width in the second round. The
  parser's end determines its last width. All participating files must
  pass, the last must finish in the last sector, and a complete neighbour
  vetoes the join. The main scan reports each file at its own header.

  Checks run on read-only views of the proposed extents. Archives with
  content checks must pass them. A WIM join needs stored SHA-1 digests
  covering both cuts in uncompressed resources. Those hashes leave other
  bytes unchecked. JPEGs need a decode and an exact Huffman walk. If more
  than one compact ordering decodes, only their common prefix is trusted.
  Other ambiguous layouts are dropped. AVI needs the closing index in the
  last piece. A PDF trailer or AVI index needs support from another
  writer in the same sequence.

  A TIFF directory offset can constrain the gaps even if the intervening
  bytes have no known signature. For contiguous uncompressed single-row
  strips, columns must agree much better across both cuts than with
  adjacent blocks. For 16-bit stereo PCM, both sample transitions must
  fit the local signal and be substantially smoother than the alternatives.
  AU's size alone can run into fill. A complete-looking AU is reconsidered
  only when it starts inside the region and extends well into that fill.
  Signal checks can reject a join but never give content verification.
  The [public benchmark](recovery-benchmarks.md) lists the remaining misses.
- **Conflicting recording sizes.** For canonical PCM WAV with a RIFF
  size that includes its own eight-byte header, require the data chunk's
  length to agree with the file end and find EOF or padding there. For
  fixed-packet ASF, a stale size inside the last packet is tolerated only
  with matching file IDs and packet counts, a complete data object and
  consistent packet framing. Neither exception verifies sample content.
- **PDF boundaries.** Each trailer must point at a cross-reference table
  or stream within the document. For linearized files the declared length
  locates the first complete revision. A later revision must introduce a
  new cross-reference section whose `/Prev` points back to the earlier
  one. A second independent document can use the same `startxref` offset.
- **Preallocated recordings.** During content searches, `video_slack` also
  checks the unused ends of plain live MP4/MOV, AVI and ASF recordings.
  This path requires a valid active container, stays within its file map
  and searches 512-byte boundaries up to 256 MiB per recording and 1 GiB
  per volume. A separate box with plausible video samples (`mdat`) is
  offered as damaged for reference-based repair. This does not search
  arbitrary live files or bytes beyond a recording's allocated file size.
- **Headers at 512-byte alignment.** This catches any old cluster grid
  after a reformat. Headers inside a verified file (thumbnails, RAW
  previews) are skipped.
- **Which formats to ask (`foundling_carve::Dispatch`).** Each format lists
  the first bytes its header test can accept (`Format::first_bytes`), and a
  256-entry table maps a block's first byte to the formats that could start
  there, in `formats::all()` order, so the first match still wins as
  before. Formats without a fixed first byte (text, e-mail, `.mts` with its
  time stamp in front) are in every list. A block costs one lookup and a
  few header tests however many formats there are; `any_header` and
  `binary_header` (used inside formats) go through the same table. When
  multi-threading is enabled (`CarveOptions::threads`; `None` defaults to
  `available_parallelism().clamp(1, 8)`), each 8 MiB chunk (`CHUNK`) with at
  least 2,048 candidate blocks fans out its block header matching across worker
  threads via `std::thread::scope` while deterministic validation/carving still
  runs in sorted offset order.
  The test `first_bytes_cover_matches` checks every format against real files'
  heads.
- **Structure-based length, never "search for a footer".** JPEG segments plus
  entropy data; PNG chunks; ISO-BMFF box chain (MP4/MOV/3GP/M4A/HEIC/AVIF/CR3);
  TIFF IFD reach (CR2/NEF/ARW/DNG/PEF/SRW/DCR/3FR/MOS/ERF/MEF/TIFF, and
  ORF/RW2 with their own magic numbers); RAF offset table; X3F directory at
  the end, found by its `SECd` mark and its pointer back; MRW sensor size
  from `PRD`; RIFF chunk chain (WAV/AVI with AVIX/WebP); GIF blocks to the
  trailer; BMP size from the info header (rows padded to 4 bytes) or the
  RLE stream to its end-of-bitmap code; JP2/JPX/JPEG XL box chain and the
  JPEG 2000 codestream's tile-parts to `EOC`; MNG/JNG chunks to
  `MEND`/`IEND`; ICO directory and ICNS element sizes; DPX and PNM sizes
  from their headers; SWF tags to the End tag at the recorded length
  (inflating `CWS`); ASF objects adding up to the File Properties size;
  Ogg pages until every stream has ended; AIFF/CAF/DSDIFF chunk chains; DSF
  and Sun AU header sizes; Monkey's Audio descriptor sizes; WavPack blocks
  up to the total sample count; MIDI `MTrk` chunks; RealMedia chunks; PDF `%%EOF` with a matching `startxref`;
  ZIP EOCD with a central directory exactly where it claims
  (DOCX/XLSX/PPTX/ODF/EPUB/JAR/APK); EBML element chain (MKV/MKA/WebM,
  including live recordings with unknown sizes); MP3 frame chain after an
  optional ID3v2 tag, plus a trailing APE/ID3v1 tag; FLAC metadata blocks
  and frames (every subframe and Rice residual is parsed for the frame's
  exact end); the last sector a compound file's FAT uses (DOC/XLS/PPT/MSG);
  PSD sections and the merged image's row table; SQLite page count from the
  header. Archives and documents: gzip members inflated to their trailer;
  tar headers to the two zero blocks (and the rest of the 10 KiB record);
  7z's end header where its signature header says; RAR 1.5–5 header chains
  to the end-of-archive header (RAR 1.3, and archives written without one,
  to where the headers stop); CAB, PST/OST, OneNote, WordPerfect 6 and
  ISO 9660 (volume size × block size) lengths from their headers; xz,
  bzip2 and `.lzma` decoded to their exact end (xz streams and bzip2
  streams joined end to end followed); when they can't be decoded here,
  xz's first footer whose CRC, index and blocks fit, and bzip2's end
  marker, found bit by bit; DjVu's IFF form; RTF braces to the close of the first group;
  Mobipocket's end-of-file record; KDBX 4 blocks to the empty one; HTML to
  `</html>`, vCard/iCalendar to their last `END:` line. Batch 3: FIT,
  CHM, WOFF/WOFF2, StuffIt, FL Studio, 3DS, ICC, RPM (signature `SIZE`)
  and EMF/WMF lengths from their headers; TrueType/OpenType tables;
  XCF structures and every tile decoded; PE sections, certificates and
  symbols; ELF section and program headers; Mach-O segments and
  `__LINKEDIT` data; DER outer lengths; PEM blocks to `-----END`; PuTTY
  line counts; XML tags to the root's close; JSON parsed to its last
  value; PostScript to `%%EOF`; DXF to `EOF`; STL to `endsolid`; `.emlx`
  message length and property list; Blender blocks to `ENDB`; `ar`, ARJ,
  LHA, Zstandard, LZ4, lzop and PAR2 chains; WIM resource headers and
  lookup table; FITS header cards and data sizes; MATLAB elements; DICOM,
  pcap and pcapng element and record chains; bencoded torrents; LZ4
  blocks in `.jsonlz4`; iNES sizes.
- **Verification.** JPEG full strict decode (zune-jpeg), PNG chunk CRCs, ZIP
  member inflate + CRC-32, MP4 sample-table offsets inside `mdat` and, for
  H.264/HEVC, every sample a clean chain of length-prefixed NAL units (up to
  1 GiB of samples); Matroska blocks only on tracks the file lists and
  SeekHead entries that point at what they name; MP3 runs of 16 frames with
  the same version and sample rate (4 after an ID3 tag) and the `Xing`
  frame count; FLAC header CRC-8 and frame CRC-16 for every frame up to
  STREAMINFO's sample count (`Verified`); compound-file FAT sectors marked
  as such, and every stream's chain exactly as long as the stream; PSD
  `8BIM` resource chain and every RLE row unpacking to one row
  (`Verified`), or deflated data inflating to the exact size; SQLite b-tree
  pages reachable from the schema with valid headers, cell pointers and
  child/overflow/freelist pages inside the file; GIF LZW data decoded (code
  lengths only) to exactly each frame's pixel count (`Verified`); Ogg page
  CRCs and page numbers (`Verified`); SWF `CWS` inflated to exactly its
  length (`Verified`); JPEG 2000 packet data never holding `FF` above `8F`
  (bar SOP/EPH); ICO/ICNS PNG images through their CRCs; ASF data packets
  all starting alike and the packet count; RealMedia `PROP` offsets
  matching where `DATA` and `INDX` are; gzip CRC-32 and length
  (`Verified`); stored 7z, RAR and CAB data through their CRCs or
  checksums (`Verified`); LZMA, LZMA2 and bzip2 decoded by the carver's
  own decoders (`foundling_carve::decomp`: streaming, a 64 MiB window at
  most, a 4 GiB work limit per file, no output kept), so xz blocks through
  their CRC-32/CRC-64/SHA-256 checks, sizes, index and footer, bzip2
  blocks through their CRCs and the combined CRC, `.lzma` files to their
  recorded size or end marker, 7z folders coded with LZMA, LZMA2,
  bzip2, Deflate, Deflate64 or PPMd (under any chain of the branch filters
  and delta, or BCJ2) through every file's CRC, 7z's encoded header through its CRC (then read like a plain one,
  so such archives are named), and ZIP members compressed with Deflate64, bzip2,
  LZMA, Zstandard, xz or PPMd through their CRC-32 (`Verified`);
  every PST B-tree page and block CRC (`Verified`); 7z start and end
  header CRCs, RAR header CRCs, tar header checksums, and, for what the
  decoders can't do (7z with AES, xz filters it doesn't know, files
  past the work limit or using a dictionary over 64 MiB),
  xz header/index/footer/block-header CRCs and bzip2's combined CRC
  against its blocks' (`StructureOk`). Batch 3
  (`Verified`): FIT's CRC-16, every font table's checksum (a stale one
  makes it `StructureOk`: working fonts carry them), WOFF tables inflated
  and checked, XCF tiles decoded (zlib with its Adler-32), the ICC
  profile ID (MD5), the PE header checksum, RPM's MD5, PAR2 packets' MD5,
  OpenPGP armour's CRC-24, lzop block checksums, stored ARJ/LHA files'
  CRCs. Then (`Verified`): **RAR** 1.3/1.4 (`RE~^`), 1.5–4.x and 5,
  self-extracting ones found by their signature after the program, walked
  header by header (every header's CRC checked; the end from the
  end-of-archive header or, in old archives without one, where the headers
  stop, the end uncertain if a block boundary lies there), and every
  member decoded through `decomp::rar` (RAR 1.3/1.5 and 2.x by the `rars`
  crate's Unpack15/Unpack20, 2.9–4.x (LZ, PPMd, the RAR VM's standard
  filters) and 5 by the vendored compcol's decoders), solid groups through
  one decoder in order, to its CRC-32, RAR 5's BLAKE2sp
  (`decomp/blake2sp.rs`, from RFC 7693) or RAR 1.3's 16-bit checksum;
  nothing decoded is kept, the window and a member held whole are at most
  64 MiB, 4 GiB decoded per archive. Encrypted members or headers, members
  split across volumes, RAR 5's algorithm version 1, 2.9's unpack versions
  36/40 and anything over those limits can't be checked: `StructureOk` at
  best (encrypted headers: end uncertain, a guessed length). A header CRC
  or member checksum that fails, or data that doesn't decode, makes it
  damaged from there (from the member's data start, 512-aligned, as for
  7z). **WOFF2**: its one Brotli stream (RFC 7932, compcol's decoder behind
  `decomp::brotli`, which caps the window at 16 MiB (large-window Brotli
  isn't RFC 7932: unsupported), applies the work limit and finds exactly
  where the stream ends, its last byte's spare bits zero) must decode to
  exactly what its table directory adds up to (transformed lengths where a
  table is transformed), end exactly at `totalCompressedSize` (then at most
  three zero bytes), and every `head` must carry 0x5F0F3CF5. That makes
  it `StructureOk`, not verified: no checksum covers the content, and a
  changed byte in Huffman-coded data often still decodes to exactly the
  recorded sizes (as measured on CAB). Decoding that fails makes it damaged
  about there. Transformed `glyf`/`loca`/`hmtx` are measured, not rebuilt; the
  metadata and private blocks are only checked for another file's start.
  **Cabinets** (`.cab`) are decoded folder by folder, block by block
  (`decomp/cab.rs`): MSZIP by Foundling's own inflate with the 32 KiB
  history carried across blocks, LZX and Quantum by the vendored compcol
  decoders (bounded output, a window of at most 2 MiB, 4 GiB decoded per
  cabinet). Each block must decode to exactly its recorded size, every LZX
  or Quantum block but the last must be one 32 KiB frame, and every file
  must fit within its folder. A block that fails is where the cabinet is
  damaged (for LZX and Quantum, counted from the block before: a frame
  that ends early shows only in the next). A cabinet is `Verified` only by
  its block checksums: without them, clean decoding leaves it
  `StructureOk`, since these codes carry no check of their own and many
  changed bytes still decode to the right sizes (measured: about a third
  of single-byte changes in MSZIP, most in LZX). Folders continued from
  another cabinet, and blocks split into the next one, are checked by
  their checksums only.
- **Streams with no end marker** (MPEG-TS `.m2t`, AVCHD `.mts`, MPEG-PS
  `.mpg`/`.vob`, FLV, AAC/ADTS, AMR, DV): packets or frames chain until
  they stop; a minimum run (64 TS packets, 4 packs, 8 tags, 16 frames…)
  keeps noise out. A run that stops is whole unless it runs off the end, or
  another file starts at a block boundary inside its last unit or right
  after it (`stops_at_other_file`), or (`.mts`) it isn't whole 6144-byte
  aligned units, or (FLV) `onMetaData` records a larger size. An MPEG-PS
  that reaches its end code is whole.
- **Content that can be any bytes** (BMP pixels, AIFF/AU/CAF/DSD samples,
  MRW/X3F sensor data, DPX/PNM pixels, APE frames, MIDI tracks, RealMedia
  data, JPEG XL codestreams): another file's header at a block boundary
  inside it (`foreign_header`) is where it was overwritten. A JPEG XL or
  JPEG 2000 codestream also mustn't hold a whole zero block
  (`zero_block`). A header followed by noise of the right length still
  passes for these, as for WAV. Compressed data that isn't decoded
  (DjVu, and the RAR, CAB, xz, bzip2 and 7z data the decoders can't do) and encrypted data (KDBX) is judged the same way
  (`damage_in`), counting zero blocks only in LZMA and encrypted data:
  real bzip2 output can hold them. Where decoding fails, an xz or 7z file
  is damaged from where it stopped (or from a blank block or another
  file's header earlier in that stream), as gzip is; a check that doesn't
  match makes it damaged from that block's or stream's start; bzip2, from
  the end of the last block whose CRC matched. A frame-sync header
  (bare MP3, AAC, DV, MPEG), whose test also matches random bytes, counts
  as another file only if one can be carved there.
- **No recorded end.** A RAW whose sensor strip has an offset but no byte
  count (some RW2), an X3F without its directory, a CAF whose `data` size
  is -1 and a Sun AU whose size is all ones are reported damaged from where
  the uncertain part starts, with a length up to the next blank block or
  file header (`open_end`), never as whole. So are Access databases (pages
  with no count; followed while their pages look like Access pages), KeePass 1 and KDBX 3.1, WordPerfect 5, Outlook Express
  folders, and Mobipocket books without their end record. ELF programs
  without section headers end where their program headers say. Chains that record no end (DICOM,
  `.a`, PAR2, pcap/pcapng, MATLAB, FITS with extensions) are whole when
  they stop cleanly, like streams, and damaged when they run to the end of
  what can be read or another binary file starts inside their last unit.
  A PE image followed by a known installer payload (NSIS, Inno Setup,
  7-Zip, ZIP, RAR, CAB) is damaged from the image's end, with a guessed
  length, rather than whole without its payload.
- **What the directory says.** A compound file is a `.doc` with a
  `WordDocument` stream, `.xls` with `Workbook`/`Book`, `.ppt` with
  `PowerPoint Document`, an Outlook `.msg` with `__substg1.0_` streams and
  `__properties_version1.0`, Visio `.vsd` with `VisioDocument`, Publisher
  `.pub` with `Contents` and a `Quill` storage, Works `.wps` with
  `MatOST` and `.xlr` with `WksSSWorkBook`, StarOffice `.sdw`/`.sdc`/
  `.sdd`/`.sda` and Quattro Pro `.qpw` by their main streams. Other
  compound files (thumbnail caches, installers) aren't reported. A ZIP is
  a `.vsdx`, `.odg`, `.pages`/`.numbers`/`.key`, `.kra`, `.ora`, `.xd`,
  `.sketch`, `.xps`, `.xrns` or `.sh3d` by its members or `mimetype`. A
  gzip file is a `.blend`, `.als`, `.prproj`, `.gnucash`, `.kmy` or
  `.schematic` by what it holds; a RIFF file an `.ani`, `.qcp` or `.cdr`
  by its form.
- **Signatures past the first 32 bytes.** An ISO 9660 image is found by
  its volume descriptor 32 KiB in and carved from 32 KiB before it
  (`Format::lead`). tar and Mobipocket headers start with a name, so their
  header test is loose (`Format::weak_header`): `ustar` and the checksum,
  or `BOOKMOBI`, are checked at once when carving, and a loose match never
  counts as another file starting. A DICOM file's `DICM` sits 128 bytes
  into its block (after a preamble that is often zeros) and an EMF's
  ` EMF` 40 bytes in: such formats say where with `Format::sig_at`, are
  asked at every block after the others, and count as another file
  starting inside one. A PE's `MZ` test is loose too (`weak_header`).
- **E-mail and text, conservatively.** An `.eml` needs at least four RFC 5322
  header fields, including `From`, one of `Date`/`Message-ID`/`Received`,
  and one of `To`/`Subject`; an `.mbox` starts with a `From ` line before
  them. A multipart message must reach its closing boundary. Plain text and
  CSV (`formats::text`) start at a block whose first 32 bytes are text with
  16 letters and that isn't the middle of a longer run; run to the first
  NUL, stray control character or invalid UTF-8 (or another file's header
  at a block start, or 64 MiB); and must be at least 128 bytes, mostly
  words (60% letters/digits/spaces, a space or line break per 40 bytes,
  three words, few `{}<>;`, no line over 20,000 characters, not starting
  with `<`, `{` or `[`). Three or more lines with the same number of
  commas, semicolons or tabs make a `.csv`. At most 5,000 text files per
  search. A text that stops at (or just after) a block boundary, followed
  by data that doesn't read like words, is reported damaged there. RTF
  (`{\rtf`), HTML (`<!DOCTYPE html`/`<html`), vCard and iCalendar
  (`BEGIN:VCARD`/`BEGIN:VCALENDAR`) are their own formats: they run as
  text does, must close what they open, and don't start in the middle of
  a run of text; HTML, vCard and iCalendar are capped at 2,000 a search
  and don't stop plain text. So, from batch 3, are XML (`<?xml`, `<svg`,
  `<gpx`, `<kml`, `<plist`: tags must nest, whole when the root closes),
  JSON (`{"` or a list: parsed strictly), PEM keys and certificates,
  PuTTY keys, PostScript, DXF, ASCII STL and Apple Mail `.emlx`; each
  ends where its structure closes, and text after it isn't counted.
- **Damage detection.** For JPEG: a broken restart-marker sequence, another
  file's header at a block boundary, or zero runs (TRIM) give the exact
  point where the photo goes bad. A movie without `moov` is flagged
  unplayable unless its `moov` turns up elsewhere (below). A damaged MP3,
  text or e-mail also hides the block starts inside its intact part, so it
  isn't found again at every block.
- **Every Huffman code, not just a decode.** A general decoder pads short
  data and ignores leftovers, so a photo spliced with another one encoded
  the same way still "decodes". For baseline JPEGs a syntax-only pass checks
  that each restart interval holds exactly the right number of MCUs and ends
  on its marker, and that the scan ends exactly at EOI. A photo that fails
  is `DecodeFailed`, not `Verified`.
- **Photos in two pieces (bifragment gap carving, Garfinkel 2007).** When a
  baseline JPEG goes bad part-way, it was probably split there
  (`foundling_carve::reassemble_jpeg`):
  1. The split is a block boundary at or before the first bad byte (from the
     structure walk, or from the Huffman pass), after the last good restart
     marker but one. Up to 8 are tried (2 without restart markers).
  2. Candidates for the second piece are block starts up to 16 MiB after the
     first piece (in the search space, so live files are already skipped) or
     8 MiB before it. One linear pass notes every marker. A candidate must
     run, with restart markers in sequence and nothing a JPEG scan can't
     hold, to an EOI; its first marker must be the one the first piece
     expects next, and the number of markers to the EOI exactly the number
     still missing. Without restart markers, only the first clean block
     before each EOI is tried.
  3. A candidate that passes is joined and checked in full: structure to
     EOI, a decode, and the Huffman pass. Only then is it accepted, as two
     extents with `Reassembled { fragments: 2 }`, which the results screen
     and the CLI put in plain words. Whatever sat between the pieces is
     carved on its own; the second piece isn't reported again.
  4. Limits: at most 8 full checks per photo and a budget of 4 Mi candidate
     checks per run (`GapLimits`, counted in `GapStats`), so a card full of
     noise or broken photos stays fast.

  Not yet: progressive JPEGs, a split inside the headers (e.g. a large
  EXIF block), and pieces only pixel content could tell apart (two
  same-size photos with identical tables whose markers line up exactly).
- **Baseline JPEGs without restart markers.** A fallback separates
  detection of a break from selection of a continuation. It checks for
  uniform fill before the decoder's first error, collects up to 128 runs
  on the cluster grid, then ranks clean starts by distance and tail length.
  It tries two pieces or one intervening middle run, including suffixes of
  a longer clean run. The whole entropy stream must account for every MCU
  and end at EOI. A different valid reconstruction defeats the join. The
  search defaults to a 4 KiB grid, 16 seam checks, 64 MiB of candidate bytes
  and eight further full checks. A missing piece can still defeat it.
- **Photos with restart markers in three or more pieces.** When no
  two-piece join checks out, `reassemble_jpeg` can follow restart intervals
  one seam at a time through `GapLimits::max_pieces` (six by default).

  1. The same pass that looks for a last piece also notes candidates whose
     run of in-sequence restart markers stops short of an EOI: middle
     pieces, maybe.
  2. The seam: decoding resumes at the restart marker before the split
     (the decoder's state resets there, so nothing before it is decoded
     again) and runs into the candidate. The interval holding the seam
     must hold exactly the right number of MCUs, end on the expected
     marker and be padded as the encoder pads; so must the next. This
     quick check costs two intervals (up to 4096 per photo). A candidate
     that passes is decoded as far as it fits; where it stops is the next
     split, and the next piece is looked for from there, the same way.
  3. Where pieces can start: on a 4 KiB cluster grid
     (`GapLimits::min_cluster`; FAT32 and exFAT cards and NTFS all use 4 KiB
     or more, and the deleted-file path passes the real cluster size), never
     inside another found file or this photo's other pieces, and only where
     the data was cut: the restart interval holding the piece's first byte
     must *not* decode as one exact interval of the photo. Inside a photo,
     a lookalike from the same camera above all, it does; at a real seam,
     the other file's data before it breaks it. (Restart marker numbers
     alone aren't enough: in a burst written in equal turns, a neighbour's
     markers often run on in step.)
  4. Proof: the whole photo checks out as for two pieces. The search then
     goes on, within budget, for a second join that checks out too. If
     there is one with different bytes, the photo is damaged from the first
     byte where the two differ; likewise if moving any seam a block either
     way still checks out with different bytes. Never whole on a guess.
  5. Limits: at most `max_seams` (16) middle pieces followed per photo,
     three per piece, each costing one more pass of at most `max_gap +
     max_tail` forward (and `max_gap_back` back when nothing is found forward); every candidate counts against the run's budget.

  The approach is Garfinkel's bifragment gap carving (DFRWS 2007) repeated
  greedily, seam by seam, as Cohen's mapping-function carving (2007)
  generalises it, judged only by the format's own decoder and the file
  system's cluster grid. It doesn't use Pal, Sencar and Memon's sequential
  hypothesis testing or parallel unique path (SHT is patented, US
  8,407,192), nor any pixel-content scoring. All of these are published,
  well-known methods implemented from the papers' ideas, not their code.
- **Movies in pieces** (`foundling_carve::repair_movie`). Tried when an
  MP4/MOV/3GP is damaged or has no `moov`, with H.264/HEVC video (whose
  samples can be told from garbage):
  1. The index: the `moov` in the first piece (fast start), or one found at
     a block start plus the `mdat` end's remainder, up to `max_gap` after
     or `max_gap_back` before the first piece. A found `moov` counts only if
     its samples tile this `mdat` exactly.
  2. The split: a block boundary at or before the first NAL length field
     that's wrong in the first piece, after the last one that checked out.
  3. The rest: a found `moov` fixes where the second piece starts. With the
     `moov` in the first piece, block starts within reach are tried, and
     the first sample after the split must be a clean NAL chain there.
  4. Proof: every remaining sample checks out and the joined file carves as
     a whole, consistent movie. Joins and candidates count against the same
     `GapLimits` as the JPEG search.
  5. The seam: length fields are often tens of kilobytes apart, so the
     split is only known to lie between two of them. Every block boundary
     there is tried with the same second piece; if more than one fits, the
     movie is reported damaged from the lowest (it plays, perhaps with one
     frame wrong). Only when a length field sits right on each side is the
     join exact.

  6. Three or more pieces: when no two-piece join checks out, a piece
     whose first sample checks out but that goes bad again is a middle
     piece; where it goes bad is the next split, and the next piece is
     found the same way (or placed where a `moov` found elsewhere says the
     last piece starts). Up to `max_pieces`, following at most `max_seams`
     middle pieces (three per split), each holding at least one whole
     sample that checks out, never inside another found file. Every seam
     gets the honesty of 5.

  Not yet: movies without H.264/HEVC video, and a `moov` that isn't right
  after `mdat`. A lost `moov` isn't rebuilt while carving (without the
  codec settings it holds, a rebuilt file wouldn't play reliably): such a
  movie is reported "unplayable", and the person can repair it with a
  reference video (see "Repairing a video whose index is lost" below).

  The results screen, the CLI and the evidence (`Reassembled { fragments
  }`) give the number of pieces; the results screen says "stored in N
  pieces" from three on. Pieces after the first aren't carved again, and
  the files found so far are passed to each search so that no piece is
  taken from another file.
- **Naming.** EXIF DateTimeOriginal + camera model, QuickTime creation time,
  PDF CreationDate/Title, Office `dcterms:created`, ID3/Vorbis/iTunes
  artist and title (`Artist - Title`), Matroska DateUTC and Title, the
  compound file SummaryInformation title and creation time, an Outlook
  message's subject and sent time, PSD XMP CreateDate and `dc:title`, an
  e-mail's Date and (decoded) Subject, a SQLite file's table names, a
  text file's first line, a gzip member's original name and time, the
  folder an archive's members share (tar, 7z, RAR, CAB) and the newest
  member's time, an ISO's volume label and date, RTF `\title` and
  `\creatim`, a Mobipocket title, a vCard's `FN`, a calendar's name and an
  HTML `<title>`; a FIT file's kind and time, a font's full name and date,
  an EMF's picture name, a colour profile's description, a DICOM study's
  description and date, a certificate's common name, a PuTTY comment, an
  SVG `<title>`, a GPX track's name and time, PostScript `%%Title`, an
  `.emlx` subject and date, an RPM's package, a WIM image's name, a
  torrent's name, a FITS `OBJECT` and `DATE-OBS`.
- **Where they go.** "Found by content" folders by category: Photos, RAW
  photos, Videos, Audio, Documents, Archives, Email (`.eml`/`.mbox`/`.msg`,
  `.pst`/`.ost`, `.dbx`, `.emlx`), Databases (`.sqlite`, `.mdb`/`.accdb`)
  and Other files (fonts, programs, keys, activity files, projects, XML
  and JSON). On the results screen e-mail counts as a document, databases
  and other files as other files.
- **Programs and keys are capped.** System drives hold thousands of
  programs and certificates, which people seldom want back: at most 1000
  PE, ELF and Mach-O files each, and 2000 PEM, DER and PuTTY files each,
  per search (`Format::max_per_run`); XML and JSON 2000 each.
- **Adding a format.**
  1. `crates/foundling-carve/src/formats/<name>.rs`: a type implementing
     `Format` with `name`, `first_bytes` (every first byte `matches` can
     accept), a cheap `matches` on 32 bytes, and `carve`, which finds the
     length from the structure and returns an honest `Check`. Say why a
     candidate is turned down with `why::not`. Use `foreign_header`,
     `zero_block`, `damage_in`, `stops_at_other_file` and `open_end` from
     `formats` for damage and unknown ends. A signature that isn't at the
     start needs `lead`, one further into the block than its start
     `sig_at`; a header test that only sees a name, `weak_header`. A weak header needs strong checks in `carve`,
     a place late in `all()`, and if it could flood, `max_per_run`.
  2. One line each: `mod`/`pub use` and its place in `formats::all()`.
  3. Its extensions: `foundling_session::items::kind_of` (results tab),
     `foundling_fat::signature::matches` (where a deleted FAT file
     starts), and `foundling_carve::format_for_name` only if its structure
     says plainly where the file ends.
  4. A builder in `foundling_testkit::carving` (media) or
     `foundling_testkit::documents` (documents, archives, mail, databases)
     or `foundling_testkit::other` (the rest), and a line in the fixture
     list of `crates/foundling-carve/tests/media.rs`, `tests/documents.rs`
     or `tests/other.rs`, which then checks the
     exact length, cut-off and overwritten copies, header-plus-noise
     decoys, and that no other format finds anything in it.
  5. Credit any parser it follows in `docs/THIRD-PARTY.md`.

- **bzip2 files and PNGs in pieces** (`bzpieces.rs`, `pngpieces.rs`).
  Their own CRCs are the judge, as restart intervals are for JPEG. A
  bzip2 block that fails was cut inside: the next block's marker is looked
  for, bit by bit, within `max_gap` after the piece or `max_gap_back`
  before it, and must start a block that decodes with a matching CRC on its
  own (or be the end marker). The broken block is then the first piece's
  bytes from its start to a split and a next piece's bytes up to that
  marker, splits and piece starts on the cluster grid (`min_cluster`): a
  quick check decodes the joined block's symbols, which must end exactly at
  the marker and use every selector listed, then a full decode must match
  its CRC. A PNG chunk that fails was cut inside too: its length, read from
  the first piece, says how many bytes are missing, and the join must
  match the chunk's CRC and be followed by a sound chunk header (or, split
  right at a chunk boundary, the next piece starts with a whole chunk whose
  CRC matches). Both go on to the end (bzip2's combined CRC, PNG's `IEND`),
  up to `max_pieces` pieces; the same join shifted by a cluster that also
  checks out with different bytes means nothing is joined. Every byte is
  then covered by a CRC, as in a file found whole. Not attempted: a bzip2
  piece that holds no block boundary (less than one block's compressed
  data), PNG chunks over 4 MiB.

  A general search for arbitrary breaks inside Deflate streams is still
  impractical here. Member checksums come at the end. The nested and
  reversed cases above can propose specific boundaries to try, but a good
  start alone cannot identify the missing middle of a ZIP member.

- **Recovery tiers.** A successful structural walk alone yields
  `Unverified` for a carved file. The stronger `Verified` check can earn
  `Full` only with a known end and no observed missing reads.
  A carved file that breaks off has no record of its
  intended length, so it's reported as *damaged* rather than with an
  invented percentage. A stream with no end marker (MP3 without a frame
  count, ADTS, AMR, DV, MPEG-TS, MPEG-PS without its end code, FLV without
  its recorded size, FLAC and WavPack without a sample count, Matroska
  recorded live, pcap, `ar`, DICOM, FITS, MATLAB, PAR2, plain text and
  e-mail) is whole only when nothing could have cut it where it stops: data
  is only cut on a block boundary, so the last unit must lie inside one
  block and the stream must not stop on a boundary (DV also checks every
  DIF block of its last frame). Otherwise it is "end uncertain"
  (`Carved::end_uncertain`, `Evidence::EndUncertain`, shown as "may be
  damaged"): it may have gone on in a piece stored elsewhere. Programs
  (ELF, Mach-O) end where their section and program headers say; the rest
  of the last cluster is slack, and only a payload or another file right at
  that end (or an installer payload at the next block) makes them damaged.

[Fuzzing](fuzzing.md) describes the saved crash cases. Parallel chunk candidate
scanning (`Dispatch::scan_chunk_candidates`), EXIF thumbnail salvage when a JPEG's
main body is overwritten (`jpeg::salvage_exif_thumbnail`, emitting strictly
verified `<= 4096 px` `jpeg-exif-thumb` entries titled `"EXIF thumbnail"`), and
SHA-256 content deduplication (`foundling_engine::dedup::deduplicate` /
`recover --dedup`) are implemented; non-video file repair and headerless
fragment carving outside the bounded recording checks remain future work.

## Repairing a video whose index is lost

The most common "my video won't play": the camera or phone stopped while
recording (flat battery, full card, a crash), so the `mdat` with the
pictures and sound was written but the `moov` index never was. Carving
reports such a movie unplayable; the file system pass finds it whole but
the session's quick look at its top-level boxes (`items::lacks_index`)
sees no `moov`, so it is shown as "may be damaged" and offered for repair
(`FoundItem::repairable`, also set for MP4/MOV videos found damaged). A
Motion JPEG AVI that lost its `idx1` is repaired too (below).

The person picks a **reference**: a video that plays, recorded on the same
camera or phone with the same settings. `foundling_carve::rebuild` (the
idea of untrunc, written anew; none of its code is used) learns from it
and rebuilds the index:

1. **Learn from the reference.** Its `moov` gives each track's boxes as
   they are (`stsd` with the `avcC`/`hvcC`/`av1C` parameter sets or the
   sound's `esds`/PCM format, `hdlr`, media header, `dinf`), the timescales
   and the usual sample durations, whether pictures are reordered (`ctts`),
   and the layout: which tracks' chunks lie between two video chunks, in
   what order, how many samples each held and how many bytes that takes
   (`learn::Pattern`). The video may be H.264, HEVC, AV1, ProRes or Motion
   JPEG (A, B or plain; `rebuild::codec`). Its samples show which NAL unit types,
   `nal_ref_idc`/temporal ids, slice types and first NAL types the camera
   uses, whether pictures have more than one slice, how H.264's `frame_num`
   counts (AV1: which OBU and frame types, and its sequence headers;
   ProRes: the frame size and format; Motion JPEG: the image size and
   whether a picture is one image or two fields), and how AAC frames start
   and end. Splitting the reference's own samples by picture must give back
   exactly its sample sizes, or the reference is refused (it can't be
   learned from reliably).
2. **Walk the broken `mdat`** (`rebuild::walk`). Video is the anchor, and
   the first picture kept is a keyframe (a recording starts with one):
   - **H.264 and HEVC**: a picture is a chain of length-prefixed NAL units
     starting with an access unit delimiter, parameter sets, SEI or a
     slice with `first_mb_in_slice` 0 (HEVC:
     `first_slice_segment_in_pic_flag`), and every unit must be of a kind
     the reference uses, name a known parameter set, and (H.264) carry the
     next `frame_num`. An in-band SPS/PPS that differs from the reference's
     means other settings: refused (`Mismatch`), or the walk stops there.
   - **AV1** (`rebuild::av1`): a picture is a temporal unit, OBUs with size
     fields up to and including the one frame it shows. Each OBU must be of
     a type the reference uses; a sequence header must be one of the
     reference's (another one is other settings); and each frame header is
     read up to `refresh_frame_flags`, so the frame shown must have the
     next order hint (counting from the last key frame), as H.264's
     `frame_num` must count up. A header that shows an existing frame must
     be exactly as long as its fields. When the reference's temporal units
     end with an OBU without its size field (the AV1 ISO binding allows
     it), such a unit ends at the one place within three times the
     reference's largest where what may follow starts and checks out: the
     next temporal unit (its OBUs, a known sequence header, the next order
     hint, frame headers written as the reference writes them, a key frame
     only where the reference's fixed key-frame interval puts one, and
     something starting after it too), or, after a chunk's last picture,
     the layout's next stretch; its own later OBUs and the later frames of
     that stretch don't count as other places. More than one place is a
     guess and stops the walk. The end of the data counts only when the
     `mdat`'s written size ends it: otherwise the last such unit could be
     cut short and isn't kept.
   - **ProRes** (`rebuild::prores`): a frame gives its own size and `icpf`;
     its frame header's picture size and format must be the reference's,
     and each picture's slice table must add up to the picture's size and
     the pictures to the frame's.
   - **Motion JPEG** (`rebuild::mjpeg`, `jpeg`, `mjpa`, `AVDJ`, `dmb1`): a
     picture is one JPEG image (two for fields), from SOI to EOI, of the
     reference's size, checked by the carver's JPEG verifier (every
     segment and Huffman code in place, and the image decoded). When the
     reference's fields are padded past their EOI, as their APP1 `mjpg`
     header says (format A), each field's image must be the header's field
     size and its pad bytes, up to the padded size, are counted with it
     (not looked at: the format doesn't say what they are; at most twice
     the reference's longest padding, or 4 KiB if that is more).
   - **Motion-JPEG B** (`mjpb`; Apple's "Motion JPEG Format", 1996, and the
     QuickTime File Format's video sample data): no markers; each field
     starts with a 48-byte header whose offsets lead to the quantization
     and Huffman tables, the frame and scan headers and the unstuffed
     data. Every offset must lie inside the field, the tables must read
     whole, the image must be the reference's size, and the field is
     checked as the JPEG image those pieces make, built in memory only
     (the copy keeps the field's own bytes).

   After a video chunk (the reference's pictures per chunk, or as many as
   check out), the next video chunk is looked for where the layout puts
   it; the bytes between are split as the layout says, stretch by stretch:
   lengths that can only be one (a stepped-over track's fixed chunk,
   uncompressed sound's fixed frame count) are counted from either end, and
   the ends still open are tried where the next stretch can start (the
   bytes a stepped-over track's chunks start with, an AAC frame start) or
   where AAC can end, until every stretch checks out. So several sound
   tracks, and sound between two stepped-over tracks, are split too:
   - **PCM** (`sowt`, `twos`, `lpcm`, `in24`, `ipcm`, …) by its frame size,
     exactly as many bytes as the reference's chunks when they're fixed;
   - **AAC** by where frames can start and end (`rebuild::aac`): a frame
     starts with the channel element the layout calls for (after data
     stream or fill elements, when the reference's frames start with such
     elements of about the same length), valid `ics_info` and section data adding up to
     `max_sfb` (no Huffman decoding is needed for that), with the window
     shape, M/S mode, gain range and number of bands the reference's frames
     use, is between half the reference's smallest and twice its largest
     frame, and ends with the `END` element and zero padding. Two frames in
     a row also pass for one, so the split with the most frames that the
     count allows is taken (the reference's fixed frames per chunk, or as
     many as its stretches held, or about as long as the pictures last),
     and only if exactly one split has that many;
   - **tracks whose samples can't be checked** (timecode, GoPro's GPMF
     sensor data, anything else) are stepped over: their chunks are found by
     the bytes all of the reference's chunks of that track start with
     (`DEVC` for GPMF) or by a fixed size, and left out of the new index.
   Sound that can't be split (another codec, or AAC frames that don't start
   the way the checks expect) is left out, track by track: the report says
   which sound tracks were rebuilt (`Report::sound_tracks`), and a copy
   with none is silent, and says so.
3. **Stop at the first sample that doesn't check out.** Everything before
   it is kept, the rest dropped; at the end, sound frames are kept only
   where the next frame's start (or the end of the data with the camera's
   own frame count) confirms them; a chunk the camera always fills with as
   many pictures, cut short by bytes that aren't a picture, gets no sound
   after it. Every sample in the new index is bytes of the broken file that
   checked out: nothing is invented.
4. **Write the new index** (`rebuild::moov`): the broken file's own `ftyp`
   (else the reference's), an `mdat` header (64-bit when needed) over the
   kept data, copied in 1 MiB pieces, then a `moov` with version-1 `mvhd`,
   `tkhd` and `mdhd` (creation times unknown: 0, not the reference's), the
   reference's sample descriptions, `stts` with the reference's usual
   durations (or the stream's own timing, below), `stss` from the
   IDR/IRAP/key-frame pictures, `ctts` and an edit list
   from the picture order count when the reference reorders pictures
   (placed by the count's step, so pictures missing at the cut leave their
   place empty), `stsc`, `stsz`, and `co64` when an offset passes 4 GiB.

Memory stays small: the broken file is read through the carver's page
cache and copied in pieces; only the sample tables (capped at 16 million
samples) are held. The `Report` says honestly what happened: the codec,
what became of the sound, the tracks left out, pictures and keyframes,
how long the kept video lasts and about how long the recording was (by
how much of the data was kept), and why the walk stopped (the end, the
recording cut short, data that doesn't check out from a byte on, other
settings), and where its timing comes from (`Report::timing`). A rebuilt
movie is *repaired*, never "whole" or "verified".

**Motion JPEG in AVI** (`rebuild::avi`, written from Microsoft's AVI RIFF
reference and the OpenDML AVI File Format Extensions 1.02). Older compact
cameras, webcams and dashcams record AVI: every chunk of the `movi` list
carries its own header (`00dc` a picture, `01wb` sound), and a camera that
stops early leaves the sizes of the `RIFF` and `movi` lists unfilled and
no index (`idx1`, or OpenDML's `indx`/`ix##`). When the reference is an
AVI, `rebuild` learns its streams from its header (`strh`, `strf`, `strn`,
`vprp`) and, through its index (`idx1` counted from `movi` or from the
file's start, or OpenDML's), its pictures (a whole JPEG image, or two for
fields, of the same size, and how much zero or `FF` padding the camera
leaves after it inside the chunk) and its sound (PCM by its block size; IMA
ADPCM by every block's header: a step index of at most 88 and a zero byte;
other sound, such as MP3, is left out and the copy is silent; other
streams, such as a dashcam's GPS text, are left out and named). The broken
file's own header must describe the same streams (codec, picture size,
frame rate, sound format), else it is other settings. Then its `movi` is
walked chunk by chunk (through `LIST rec ` groups, `JUNK`, stale `ix##`,
`idx1` and `RIFF AVIX` continuations): a picture must be a whole, verified
JPEG filling its chunk but for the reference's padding (a zero-length one
is a dropped picture, as AVI allows), sound whole blocks; the walk stops at
the first chunk that doesn't check out, or where the data ends inside one.
The copy is the reference's header with its counts filled in, the kept
chunks with their data copied as they are (only the 8-byte chunk headers
are written anew, since left-out streams are dropped and the rest
renumbered), and `idx1`. Past 1 GiB it is an OpenDML AVI: `RIFF AVIX`
parts of at most 1 GiB, an `ix##` per stream and part, the `indx` super
index in each stream's header, `dmlh` with the total, and `idx1` for the
first part. Such a file is found by its name or by carving: an AVI whose
`RIFF` size is unfilled (or runs past what can be read) is carved as far as
its header and chunks chain, and reported damaged; the session's quick
look (`items::lacks_index`) sees an AVI with no `idx1` after its `movi`
and no OpenDML index with entries, and offers it for repair.

**Timing.** An index gives every picture its duration; without it, the
pictures' timing must come from somewhere. When the stream carries its
own (`rebuild::timing`: H.264's SPS VUI, or HEVC's SPS VUI or else its
VPS, declares a clock and HRD parameters, and every picture has a picture
timing SEI after a buffering period), each picture's decode time comes
from its `cpb_removal_delay` (HEVC: `au_cpb_removal_delay_minus1 + 1`)
and its display time from its `dpb_output_delay`, so a camera that varied
its frame rate is timed as it recorded. For HEVC the whole SPS is read to
reach its VUI (`rebuild::hevc`, from ITU-T H.265: scaling lists,
short-term reference picture sets including predicted ones, long-term
pictures, then the VUI and HRD parameters with sub-layers and sub-picture
parameters), each loop bounded by the specification's limits. That timing
is used only when the reference's own index times its pictures the same
way (durations within one unit, display offsets up to a common shift),
and only when every picture kept has its SEI and every SEI reads whole (a
buffering period that concatenates streams doesn't count); the report
then says `Timing::Stream`. Otherwise every
picture lasts as long as the reference's usually do (`Timing::Reference`):
a camera that varied its frame rate plays at the reference's, and the
command line says so.

**Front ends.** The engine (`foundling_engine::video`) reads a found file
through its extents (`repair_entry`) or a file on disk (`repair_file` /
`repair_file_into`) and writes a new file, never over an existing one, removing
it if writing fails or is stopped. The session answers `RepairVideo { item,
reference, into }` and standalone `RepairVideoFile { broken, reference, into }`
(reporting `STANDALONE_REPAIR_ITEM`, with `same_physical_disk` enforcement) on
the save thread (one save or repair at a time): the reference must be a file the
person may read (not a device), the copy goes into `Foundling/Recovered <date>`
under `into` like saved files (or straight into `into` for standalone repair),
never onto the drive being recovered, and is handed over to the person;
`RepairProgress`, then `Repaired` (with a `RepairResult`) or `RepairFailed` with
a `Message`; `CancelRepair` stops it. In the window, a video that won't play
says so in its preview, with **Repair…** (or **Repair all videos…** in the
Results toolbar to queue every repairable clip with one reference video, or
**Repair a video file…** from **Other tools** / drag-and-drop for an existing
file on disk): a sheet explains what it does and asks for "a video that plays,
recorded on the same camera or phone with the same settings" (the system's file
window; a typed path without one), shows progress with **Stop**, and ends with
"Repaired: 3 min 12 s of about 3 min 40 s kept", what was left out, where the
copy is (**Open folder**), or why it couldn't be done (**Choose another
video…**). The demo has such a video (`MVI_4886.MP4`), and
`FOUNDLING_DEMO_REPAIR=mismatch` shows the refusal. From the command line:
`foundling repair-video --reference good.mp4 broken.mp4 repaired.mp4` (supports
`--json`; refused onto the broken file's drive unless `--allow-same-drive`).

Not yet: ProRes RAW (`aprn`, `aprh`: there is no public description of
its frame layout; SMPTE RDD 36 covers only ProRes 422/4444), Motion-JPEG
fields whose tables are only in the sample description (`mjqt`/`mjht`),
H.264 timing from the VUI's fixed frame rate alone (that says no more than
the reference does), and HE-AAC with explicit signalling only as far as
its AAC core. Sound after the last picture whose stretch can't be closed
(the camera's last, shorter chunk followed by sound that can't be checked)
is dropped. AV1 whose last OBUs have no size field is closed only with a
camera that fills its chunks with a fixed number of pictures, or with
nothing between them; with uncompressed sound after a chunk of varying
length, the end can't be shown and the walk stops. In AVI: Motion JPEG
only (an AVI of another codec is refused), and sound only as PCM or IMA
ADPCM.

## How NTFS recovery works

Most external hard drives, and many USB drives used with Windows, are NTFS.
Every file has a record in the Master File Table (`$MFT`), and that record
holds almost everything: the names, the parent folder, the times, the size
and the list of clusters (the *runlist*). Small files keep their data in the
record itself.

- **Deleted files.** Deleting a file clears its record's in-use flag, adds
  one to the record's sequence number and frees its clusters in `$Bitmap`.
  The record is otherwise untouched until it's reused, so the runlist is
  exact (`ChainFollowed`) and fragmented files come back whole. Small
  resident files survive even when every free cluster has been reused.
- **The tree comes from the records.** Folder indexes aren't read. Each
  record names its parent by record number *and* sequence number. A
  reference fits a live folder with the same sequence number, or a deleted
  folder with the next one (freeing a record bumps it). Anything else means
  the folder's record was reused, and the files go under `Lost folders/Folder
  N (record R)`, grouped by the folder they were in. Files whose name is gone
  go under `Lost folders/Files with no name`. Parent cycles are cut there too.
- **Torn writes.** Each 512-byte block of a record ends in the update
  sequence number, and its real last two bytes are kept in the update
  sequence array. A block that doesn't match was never written with the rest:
  the attributes it touches are dropped, and the record is marked
  `MetadataChecksumInvalid`. A torn first block drops the record. Resident
  data's extents point into the array for those two bytes, so they're exact.
- **Attribute lists.** Files with many fragments, names or streams spread
  their attributes over extension records. They're followed through
  `$ATTRIBUTE_LIST`, and an extension record only counts if its sequence
  numbers fit. A missing piece breaks the file at that point (`DamagedFrom`).
- **One owner per cluster.** Records in use now beat everything, then
  in-use records beat deleted ones, then newer (the later of created and
  modified) beats older. Deleted files are then classified against the owners
  and `$Bitmap` (`ClustersInUse`, `OverlapsNewerFile`).
- **Quick format.** `mkntfs -Q` and Windows' quick format write a new, small
  `$MFT` over the start of the old one. The old records past it are in free
  space. The orphan scan finds them by their `FILE` signature and update
  sequence, and rebuilds their tree from the record numbers they store. Unlike
  FAT, even top-level names survive, under `Lost folders/Earlier top folder`.
- **Damaged boot sector or MFT.** The backup boot sector is in the volume's
  last sector. It's used when the main one is unusable or points at no MFT.
  The engine finds it from a partition's end, or from a boot-sector search
  hit, which says where its volume starts. Besides the first 64 MiB, the
  quick search also reads the last 1 MiB before the end of the drive and
  before each known volume (outside volumes already found): a lost volume
  usually ends there, so its backup is found without a deep search, for
  512- and 4096-byte sectors alike. `$MFTMirr` stands in for
  damaged first records (0 to 3) of `$MFT`. If both are gone, the MFT is assumed to be
  contiguous from where the boot sector says it starts.
- **Sparse files** restore exactly: their holes are `SparseHole` evidence,
  which `restore_to` writes as zeros.
- **Compressed files** (LZNT1, Explorer's "Compress contents to save disk
  space") are cut into units of 16 clusters. A unit whose clusters are all
  allocated is stored as is, one that is partly a hole holds compressed
  chunks in its first clusters, and one that is all hole is zeros. The reader
  lists the stored layout (extents and `SparseHole`s, read to the end of the
  last unit) plus `Lznt1 { unit }` evidence. Core decodes it:
  `foundling_core::read_at` reads any byte range of any entry, decompressing
  the units it touches, and `restore_to` and the preview crate both go
  through it, so the file system needs no hook at restore time. The decoder
  only writes into a unit-sized buffer (at most 1 MiB), and a chunk that
  makes no sense, or reaches an unreadable sector, makes the rest of its unit
  an unreadable range rather than garbage. Deleted compressed files come back
  like any other, since their runlists survive.
- **Encrypted files** (EFS) are listed with their names and sizes and claim
  their clusters, but carry `Unsupported` evidence ("encrypted by Windows
  (EFS); it can only be opened on the Windows account that encrypted it").
  Restoring refuses them rather than write ciphertext. A compressed
  attribute with settings Windows never writes (clusters over 4 KiB, or a
  nonsensical unit size) is refused the same way.
- **Hard links.** A file is listed once per folder that one of its
  `$FILE_NAME`s points to, with the best name in each. The copies share the
  same extents and verdict, and only the first claims the clusters, so a
  link never "overwrites" itself. Saving them gives one file per folder, as
  on the original drive. A second name in the same folder isn't listed.
- **Hostile input.** Sizes no runlist or volume could hold are clamped, loops
  are bounded by what the source really holds, and random damage to boot
  sectors, records, runlists and attribute lists is fuzzed in the tests.
- **Known gaps.** EFS-encrypted files can't be decrypted (that needs the
  owner's Windows keys). Alternate data streams are ignored (their clusters
  still count). Index slack (`$I30`) isn't read, so a file whose record was
  reused is gone even if a stale index entry names it. The orphan scan skips
  NT4-era records that don't store their own number. Without a readable
  bitmap, it also looks inside live files. A lost volume that ends somewhere
  other than the drive's end or the next volume's start (more than 1 MiB
  before it), with its main boot sector and partition entry both gone, still
  needs a deep search. When ntfs-3g deletes a file whose name had moved to an
  extension record, it strips the name (Windows doesn't), so the data comes
  back as `Record N`.

## How Windows' earlier copies are read (Volume Shadow Copies)

System Restore, Windows Backup and "Previous Versions" ask Windows to keep
earlier copies of an NTFS volume (most often the system drive). Windows
doesn't copy the volume: before a 16 KiB block that was in use when a copy
was made is first overwritten, it saves the old block into that copy's
*store*, a file in "System Volume Information" (copy-on-write). The stores
are found through a header at byte 0x1E00 of the volume and a catalog.
`foundling-vss` reads them, from libyal's public description of the format
(*Volume Shadow Snapshot (VSS) format*; no code from it is used, and it was
read as documentation only):

- **Catalog.** The header (VSS identifier, version 1 or 2, record type 1)
  names the catalog's first 16 KiB block. Its blocks hold 128-byte entries:
  type 2 gives a copy's volume size, store identifier and creation time;
  type 3 the same store's block list, header and bitmaps. Stores are put in
  the order they were made.
- **A copy is a view, not a copy.** `Shadows::view` is a read-only
  `BlockSource` with the live volume's size. Each block is looked up in the
  copy's own store, then in each newer store, newest last; a block none
  holds is unchanged since and read from the volume. Forwarders (read on in
  the next store at another block), overlays (single 512-byte sectors) and
  "not used" descriptors follow the description; the first descriptor for a
  block wins. A block the newest store's bitmap marks as not in use when the
  copy was made reads as zeros, as libvshadow reads it.
- **What's offered** (`foundling_engine::vss`, run after the live NTFS
  listing). Each copy is opened as an NTFS volume and its MFT listed (no
  free-space scan: that's the live volume's). A file from a copy is offered
  when the live listing doesn't already give it back as it was: its record
  (number, and the sequence number it had while it existed) isn't there, or
  it is with other contents (other size, other bytes on the volume, or, up
  to 1 MiB, other bytes read back; a small file kept inside its record
  moves with the record). A version in several copies is offered once, from
  the newest. "System Volume Information", `pagefile.sys`, `hiberfil.sys` and
  `swapfile.sys` are left out.
- **Extents point to the live volume.** A file's extents in the copy are
  translated piece by piece: saved blocks to where they're saved, the rest
  to where they are. So previews, the "may be damaged" check and restoring
  need nothing new. A file already deleted when the copy was made wasn't
  protected by it: its pieces that weren't saved are checked against the
  live bitmap, and what's in use now counts against it
  (`ClustersInUse`), as for any deleted file; one with nothing left isn't
  offered.
- **In the listing** they go under `Earlier versions/<date and time of the
  copy>/<their folders>/…` with `Evidence::ShadowCopy { taken }`, so a
  restore puts them in their own folder, beside nothing they could clash
  with. The session sends `FoundItem::earlier_version` (the copy's date)
  and shows the file's own folder; the window badges it "Earlier version"
  and says "It's the version from Tue 3 Nov 2026, from an earlier copy
  Windows kept." The file as it is now is a separate item (live files are
  shown when the person asks for them), so they can pick either or both.
- **Bounds.** Only the newest 8 copies are read (each costs a read of the
  whole MFT, and older ones mostly repeat newer ones); the log says how many
  there were. At most 4 Mi block descriptors (64 GiB of saved blocks, about
  100 MiB of memory) are held across them. Every offset must lie inside the
  volume and every chain is followed once per block, for a bounded number
  of blocks. A damaged catalog or newest store means no copies (one info
  line); a damaged older store leaves out it and every older copy, which
  read through it. The live results are never affected. Fuzzed (`vss`).
- **Known gaps.** Copies stored on another volume (a "shadow storage" set
  elsewhere with `vssadmin`; the public description of the format doesn't
  cover where the catalog and stores go then, only that the header names a
  "shadow copy storage volume identifier", and a file's saved blocks would
  then lie on a second volume, which a listing's extents can't point to yet), Windows Server 2003's catalogs (no type 3
  entries) and copies of ReFS or FAT volumes aren't read. Files Windows
  excludes from copies (`FilesNotToSnapshot`) aren't protected by them, and
  a copy only shows what's in its MFT: no orphan scan of it. A saved copy
  of block 0 next to one of the MFT's first block could, in theory, look
  like a volume to the quick search for boot sectors (on Windows the MFT is
  far from block 0, so the search's check of the MFT fails).

## How ext2/3/4 recovery works

ext4 is what Linux computers use, and what an SD card or USB drive
formatted on Linux usually holds; ext2 and ext3 share its layout. Every file
has an inode (type, size, times, and where its data is: an extent tree on
ext4, direct and indirect block pointers on ext2/ext3, or the data itself
for tiny files with `inline_data`); folders are lists of (name, inode)
entries. What deletion leaves behind differs:

| | Inode after delete | Folder entry after delete |
|---|---|---|
| ext2, e2fsprogs (`debugfs rm`) | freed, block map kept | merged into the entry before it, bytes kept |
| Linux ext3/ext4 driver | freed, map emptied, size 0 (inline data kept) | wiped since Linux 5.19; kept by older kernels |

So Foundling looks in four places, in this order:

1. **The freed inode itself.** If it still has a block map (ext2, inline
   data, inodes freed by e2fsprogs, files deleted while open), the file comes
   back from it (`Found::Inode`).
2. **The journal (jbd2).** ext3/ext4 write changed metadata blocks to the
   journal before writing them home. The journal is circular and keeps old
   transactions until it wraps, so copies of the inode-table block from when
   the file was written, and of its folder's blocks from before the delete,
   are often still there (this is what `extundelete` and `ext4magic` use).
   Every block of the log is examined, not only the part replay would use.
   A transaction counts as committed only if its descriptor blocks and commit
   block line up with one sequence number (copies from torn transactions are
   still read, after the committed ones), and with journal checksums (v2/v3, which
   `metadata_csum` brings) each copy's own checksum must match. The newest
   copy of the inode that was live and has a map is used, if its generation
   matches what the freed inode still holds (`Found::Journal { seq }`). Its
   extent index and leaf blocks, or ext3's indirect blocks (which the
   driver also zeroes), are taken from disk if they still make sense, else
   from the journal. Folder copies give the names: an entry in an older
   copy of a folder whose inode is free now is a deleted file. Entries of
   files that still exist (renamed or moved) are left out.
   When several names point at one freed inode (its number was reused), a
   name a folder copy still listed beats one read from a gap, then the
   newest copy wins.
3. **Extent blocks in free space.** A large ext4 file keeps its extents in
   separate blocks, which deletion only frees. With `metadata_csum` each
   block's checksum is seeded with its inode number and generation, which
   the freed inode keeps, so the orphan scan matches lingering leaf blocks
   to freed inodes: one CRC per free block, then a table lookup (raw CRC32C
   is linear in its seed). The size is then rounded up to whole blocks
   (`Found::ExtentBlocks`).
4. **Names without content** are listed, never hidden: `NameOnly`, with
   `Unsupported { reason: "name found, but where its data was is gone" }`,
   so restoring one says why instead of writing an empty file.

- **A deleted name that led its folder block.** Deleting merges an entry
  into the one before it, but the first entry of a block has none: its inode
  number is set to 0 and its name and type stay. In an htree folder that is
  whichever name has the lowest hash in its leaf, so it depends on the
  volume's random hash seed. The name is then tied to a freed inode only by
  where that inode sits: one no name claims, whose nearest named inodes
  below and above are in the same folder (the one below may be the folder
  itself), when that folder has exactly one such name and exactly one such
  inode, of a matching type. Otherwise the inode stays under `Files with no
  name` rather than risk a wrong name. Even then it's an inference, so the
  entry carries `Evidence::NameMatchedByPosition`: the window's card says
  "Name is a guess" instead of "Complete", the details say the name was
  matched by where the file was stored and to check it, the results summary
  counts it apart from the files that kept their names, and the CLI listing
  adds "(name matched by where it was stored: a guess, check it)".
- **Folders and paths.** Folders are read from the root down; then every
  other folder version: deleted folders (from their freed inode or journal
  copy), journal copies of folder blocks no known folder points to (their
  `.` entry says whose they are), and, in the orphan scan, folder blocks in
  free space. A folder whose own name is gone is placed through its `..`
  entry and called `Folder (inode N)`; what can't be placed goes under
  `Lost folders`. htree index blocks are skipped, and the gaps after `..`
  in an htree root are not read as entries. Inline folders are read from the
  inode (and its journal copies).
- **Recoverability** uses the block bitmap (blocks in use now count against
  a deleted file), then newer deleted files beat older ones where their
  blocks overlap (`ClustersInUse`, `OverlapsNewerFile`). Holes and
  unwritten (`fallocate`) extents are `SparseHole`s.
- **Quick format.** `mke2fs` without discard (`-E nodiscard`, or a card
  reader that can't erase) writes new metadata over the old in the same
  places, but with lazy inode-table init it leaves the old inodes in slots
  the new file system doesn't use yet. The orphan scan reads every inode
  slot: old inodes with their maps intact come back as `Orphaned` (except
  those in the inode-table blocks the new file system writes for its own
  first inodes: with 256-byte inodes and 4 KiB blocks, inodes 1–16), and old
  folder blocks still name them, so files in subfolders keep their names
  (under `Lost folders`); the old root folder is overwritten by the new one,
  so top-level names are gone (`Earlier top folder`). With discard (the
  default on SSDs, SD cards in most built-in readers, and image files,
  which `mke2fs` punches), nothing is left.
- **Damaged superblock.** The primary is 1024 bytes in. When it's unusable,
  backups in groups 1, 3, 5, 7, 9, 25, 27 are tried for the usual block and
  group sizes; group descriptors fall back to a backup table block by block.
  Discovery also finds ext volumes without a partition table entry: the
  boot-sector search recognises the superblock magic (0xEF53 at offset 56)
  in primary and backup superblocks and works back to the volume start.
- **Checksums** (`metadata_csum`: superblock, group descriptors, inodes,
  extent blocks; `uninit_bg` CRC16 group descriptors) are verified and
  reported as `MetadataChecksumValid/Invalid`, never a reason to refuse.
- **Encryption.** Files in folders encrypted with Linux/Android file-based
  encryption (fscrypt) are listed (as `Encrypted name (inode N)`) and claim
  their blocks, but carry `Unsupported` ("encrypted by Linux or Android
  (file-based encryption); it can only be opened on the device that
  encrypted it…"). An SD card an Android phone formatted **as internal
  storage** has a GPT `android_expand` partition encrypted with a key that
  never leaves the phone: discovery recognises it and adds a plain note
  instead of a volume.
- **Hard links** are listed once per name; the first claims the blocks.
  **Symlinks**, device nodes, pipes and sockets aren't listed (fast symlinks
  keep their target in `i_block`, which is never read as a block map).
  Inodes the file system keeps for itself (journal, resize, quota, orphan
  file, xattr inodes) are hidden. Files deleted while still open (allocated,
  no links) come back whole from their inode.
- **Known gaps.** External journals (`journal_dev`) aren't read. Without
  `metadata_csum`, lingering extent blocks can't be tied to a file, so on
  ext4 without checksums and without the journal copy a large deleted file
  is name-only. A journal that has wrapped since the delete (heavy use, or
  remounts: Linux starts writing at the journal's start on every mount)
  holds nothing older. The size of a file placed from extent blocks is
  rounded up to whole blocks. Old inode tables a format moved (different
  size or block size) aren't searched for. On ext2 under a modern kernel,
  deletion zeroes the pointers and wipes the name with no journal to fall
  back on, so only carving helps. Fast-commit blocks are skipped.
- **Testing.** `crates/foundling-ext/tests/kernel.rs` reads images that the
  real Linux 7.0 ext4 driver wrote and deleted from, inside a throwaway QEMU
  machine (the script that rebuilds them is
  `crates/foundling-ext/tests/data/make-kernel-images.sh`; nothing is
  mounted on the host). `tests/tools.rs` drives e2fsprogs at test time
  through `foundling_testkit::ext`: `debugfs rm` for ext2-style deletes,
  and an emulation of the kernel's delete (blocks logged as a committed
  jbd2 transaction with `jo`/`jw`/`jc`, the journal replayed with `jr`,
  then `rm` and `sif` to empty the inode). It doesn't wipe the folder
  entry; the kernel images cover that. `ExtImage::set_hash_seed` pins the
  folder-name hash seed where a test needs one htree layout (a deleted
  name leading its leaf block).
- **Prior art.** binal (MIT OR Apache-2.0), a binary analyser with a
  conservative ext inventory, was reviewed for its feature list; no code was
  taken from it. The approach to journal recovery follows `extundelete` and
  `ext4magic`.

## How Linux Btrfs and XFS recovery works

Both crates are read-only, `#![forbid(unsafe_code)]`, written from the
published on-disk documentation (the kernel's Btrfs documentation, "On-disk
format", and the XFS Algorithms & Data Structures book), and check every
number they read. Each plugs into the engine like ext (`FsKind::Btrfs`,
`FsKind::Xfs`), so they are found in partitions, on whole drives, inside
LUKS, on md and LVM storage put together by `foundling-raid`, in disk image
containers, and by the boot-sector search when the partition table is gone
(a Btrfs superblock 64 KiB into a volume, an XFS one in its first sector).
A search hit inside a volume already found (XFS keeps a superblock copy in
every allocation group, Btrfs one at 64 MiB) is dropped. The session and the
window name both "Linux drives" ("Using the Linux drive's own records
(Btrfs)."), through `FsFamily::of`.

### Btrfs (`foundling-btrfs`)

Btrfs is copy-on-write: a change writes new copies of every tree block on
the way to the root, and a new superblock. Old blocks stay in the metadata
area until it is reused.

- **Superblock and chunks.** Every copy (64 KiB, 64 MiB, 256 GiB) whose
  checksum, magic and own offset check out is read; the primary is used,
  else the first copy that checks out (64 MiB before 256 GiB). The system chunks in the superblock lead to the
  chunk tree (older chunk roots from the backup slots if it's damaged).
  Logical addresses map for single, DUP, RAID0, RAID1, RAID1C3/4, RAID10,
  RAID5 and RAID6 (data pieces dealt over each full stripe, parity rotating
  one stripe further each full stripe). A file system over several drives
  is put together from the drives found (see "Btrfs over several disks"
  above). A stripe on a drive that isn't here is never guessed: those bytes
  are missing (or rebuilt from RAID5/6 parity), the volume's notes say how
  many drives the file system spans and how many are here, and a file with
  data on a missing drive carries `DataOutOfRange` and is never called whole.
- **Tree blocks** are believed only when their checksum (crc32c, xxhash64,
  sha256 or blake2b-256, as the superblock says), fsid (or metadata UUID),
  chunk-tree UUID, own address and, when reached from a parent, generation
  and level agree; otherwise the next mirror copy is tried.
- **Live files** come from the current root tree's file-system trees: the
  top level, every subvolume and every snapshot (each a folder where its
  `ROOT_REF` puts it). `EXTENT_DATA` gives inline data (read from the leaf),
  regular extents, holes and preallocated ranges (`SparseHole`).
- **Deleted files.** Older trees come from the four backup roots of every
  superblock copy and the root items those older root trees list, and with
  the orphan scan from every block of the metadata chunks that checks out
  (what `btrfs-find-root` looks for). An inode found there but not in the
  current tree (or there with another creation generation: the number was
  reused) is deleted. Its name and folder come from the older `INODE_REF`
  and `DIR_INDEX` items, its data from the older `EXTENT_DATA` items within
  its lifetime, newest leaf first. Deleted subvolumes come back as deleted
  folders.
- **Verdict.** A deleted file is `Full` only when none of its extents
  overlaps space the current extent tree holds (the very same extent, still
  held by a snapshot or a clone, doesn't count) and every checksum found for
  it matches the disk now. The checksums come from the oldest checksum tree
  (or leftover checksum leaf) at or after the extent's generation, so they
  are the ones written with the file; all of them matching adds
  `StructureValid`, the strongest evidence a file system gives. A sector
  reused or whose checksum fails counts against it (`ClustersInUse`,
  `Partial`). With the extent tree unreadable and no checksums, the file is
  `Damaged`, not `Full`. Mirrors are tried for the copy with the most
  matching checksums.
- **Compression.** zlib, zstd and LZO extents are listed with `Evidence::Pieces`: each
  piece's stored bytes, codec, offset into the decoded extent and length; `foundling-core`
  decodes them in `read_at` and `restore_to` (zlib and zstd with `miniz_oxide` and `ruzstd`,
  LZO with its own LZO1X decoder in `foundling_core::lzo`, written from the kernel's format
  description). An LZO extent is Btrfs's framing: a total length, then per sector a
  length-prefixed LZO1X segment (padding to the next sector when fewer than 4 bytes are
  left), each segment decoding to at most one sector; a damaged segment stops decoding
  there, earlier segments are kept and the rest is reported missing, never invented.
  Carving still sees the stored ranges as taken; encrypted or otherwise encoded extents are
  `Unsupported`.
- **Free space** is everything the current extent tree doesn't hold (every
  copy), outside the first MiB and the superblock copies; with the extent
  tree unreadable, everything but the metadata chunks.

### XFS (`foundling-xfs`)

- **Superblock.** Version 4 and 5; the geometry is checked against itself
  (block, sector and inode sizes, group size and its log). A damaged primary
  falls back to the copy at the start of allocation group 1. v5 superblock,
  AG headers, B+tree blocks, inodes and folder blocks carry CRC-32C; a B+tree
  block is used only when its magic, CRC, UUID, own address and owner agree.
- **Inodes.** Each group's inode B+tree gives the chunks (sparse chunks
  too); every slot of every chunk is read, free or not. With the orphan
  scan, free space is searched for inodes of chunks freed whole: on v5 only
  those whose own number and CRC match where they are found count.
- **Files and folders.** Data forks in local, extent and B+tree form
  (long-form `BMAP`/`BMA3` blocks, owner checked on v5), unwritten extents as
  holes, timestamps in both encodings (bigtime too). Folders in short form
  (in the inode) and in block, leaf and node form: names are read from the
  data blocks (below 32 GiB in the folder), which hold every name whatever
  the form; the leaf, node and free-index blocks only index them.
- **Realtime files** (`rt.rs`, `multi.rs`) are read when the realtime device
  uses realtime groups (Linux 6.13 and later) and is here: its first block
  is a realtime superblock ("Frog", CRC-32C over the block, and the label,
  UUID and metadata UUID of the data device's superblock), and a device is
  used only when all of them match. Storage put together from the disks
  (`foundling_engine::storage`, set key `xfs-<uuid>`, listed as "Linux
  storage (XFS)", `Storage::Xfs`) pairs an XFS data device with that device:
  `foundling_xfs::multi` puts the realtime device after the data device,
  from the next MiB, where the volume finds it again by that superblock.
  A realtime file's extent records hold segmented block numbers (the group
  above `sb_rgblklog` bits), read at group × group size + block in group,
  never across a group's end; an extent past the device is
  `DataOutOfRange`. Each group's free-space bitmap (`/rtgroups/<n>.bitmap`
  in the metadata directory tree; `BMPZ` blocks checked by magic, CRC,
  owner, address and UUID; a set bit is a free extent) decides whether a
  deleted realtime file's blocks were reused, and gives the realtime
  device's free space for the content search (a group whose bitmap can't
  be read counts as free). Realtime files stay `Unsupported`, with a plain
  reason, when the device isn't here or doesn't match; on a classic
  realtime device, which holds nothing but data and no superblock
  ("Real-time Devices"), so no disk can be told to be it without guessing;
  for a realtime section inside the data device (`sb_rtstart`, zoned
  storage); and for a group size that isn't a power of two when group 0's
  bitmap can't be read (the book doesn't give the feature bits' values,
  so a zoned device with zone gaps, whose numbers map straight to the
  device, can't otherwise be ruled out; realtime groups are recognised by
  their structure, never by a feature bit). Only data and realtime devices
  on plain disks or partitions are paired, not ones inside LVM or md sets.
  The book leaves the realtime superblock's CRC coverage unstated: the
  whole block is assumed, as for every other v5 block, so a different
  choice in the kernel would refuse a real device, never misread it.
  (XFS Algorithms & Data Structures, 3rd ed.: "Real-time Devices",
  "Realtime Groups", "Superblocks", "Metadata Directory Tree", "Free Space
  Bitmap Inode", "Data Types".)
- **Deleted names.** A removed entry becomes part of an unused region:
  `0xffff` and a length over the first four bytes of its 8-byte inode
  number, a tag at the region's end. Unused regions are searched, 8 bytes at
  a time, for entries whose name, file type and tag fit. The low 32 bits of
  the inode number survive; on a volume whose inode numbers fit in 32 bits
  that is the whole number. On a larger one the free inode with those low
  bits is used only when it's the only one, marked `NameMatchedByPosition`
  (a guess). A short-form folder that shrinks leaves the bytes past its new
  end as they were, so a removed last entry survives there; entries in the
  middle are overwritten as the rest move down. A name whose inode is in use
  again is a rename or a reused inode, never listed as deleted.
- **Deleted data.** Linux frees the inode and empties its extent list but
  leaves the mode, size and dates (as the emulation assumes; some kernels
  also leave the extent records, which are then used: `ChainFollowed`, and
  blocks now in use count as reused). With no extents left, the file is
  listed with its name, size and dates as `NameOnly` and
  `Unsupported { NAME_ONLY_REASON }`, the way ext lists names whose data is
  gone; the content search (carving) finds the data, without the name.
  There is no automatic matching of a carved file to such a name (ext has
  none either): a match by size alone would be a guess. Freed inodes that
  still hold extents but have no name are listed under
  `Lost folders/Files without a folder`. A v5 inode whose CRC fails is
  `MetadataChecksumInvalid` and never `Full`.
- **Free space** is the by-block free-space B+tree of each group; a group
  whose tree can't be read counts as free (except its headers).

### Testing Btrfs and XFS

The project doesn't run `mkfs.btrfs`, `mkfs.xfs` or their check tools, so
both are tested against the testkit's writers, written from the same
documentation by a different author without reading the readers
(`foundling_testkit::btrfs`: copy-on-write commits with backup roots, every
profile on one device and RAID0/1 across two, subvolumes, snapshots, all
four checksum types, zlib/zstd/LZO extents, reuse of freed space;
`foundling_testkit::xfs`: v4 and v5, every fork and folder format, deletion
as described above with and without the extent records left). Each crate
has `tests/recovery.rs` (live and deleted files byte for byte, verdicts,
evidence) and `tests/hostile.rs` (random damage, forged checksums,
truncation); `crates/foundling-engine/tests/linux.rs` covers discovery (in
a partition, no table, wiped table) and
`crates/foundling-session/tests/linux_nas.rs` a Synology-style Btrfs on LVM
on RAID 5 and an XFS data drive through the session.

## How Mac drive recovery works (HFS+ and APFS)

Macs used HFS+ ("Mac OS Extended") until 2017 and APFS since; external
drives, Time Machine disks and older Macs still carry HFS+. Discovery finds
both through a GUID partition table (the type GUID doesn't matter: every
partition is probed), without one, and by search: `H+`/`HX` at the start of
a sector is an HFS+ header (the volume starts 1024 bytes earlier, or it's
the alternate header 1024 bytes before the volume's end), and `NXSB` 32
bytes into a sector is an APFS container. A Mac volume found by search
inside another one is dropped (APFS keeps copies of its superblock in its
checkpoint area). A Core Storage partition (an older Mac's FileVault, or a
Fusion Drive) gets a plain note: it can't be read. The session names them
"APFS" and "Mac OS Extended"; the window's plan says "the Mac drive's own
records (APFS)" in the person's language (`FsFamily`).

### HFS+ and HFSX (`foundling-hfs`)

- **The catalog.** Every file and folder is a record in one B-tree keyed by
  parent folder and name; folders also have a *thread* record keyed by
  their own id. Every node of the catalog, extents overflow and attributes
  trees is read. Nodes on the leaf chain (or marked in use) hold the live
  records.
- **Deleted files.** Deleting removes the records and frees the blocks in
  the allocation bitmap; nothing is erased. Records linger in:
  - *node slack*: deleting a record moves the ones after it down, so the
    end of a node keeps what was there. A record that was last in its node
    survives whole (one in the middle is overwritten by its neighbour);
  - *the journal*: every changed node is logged to a circular buffer first,
    so older copies of catalog (and extents overflow, and attributes) nodes
    stay there until it wraps around. It's searched 512 bytes at a time for
    anything shaped like a leaf node, and is usually the richest source;
  - *free nodes*: older Macs left freed nodes as they were. Current macOS
    erases them (the volume's "unused node fix" attribute, which
    `fsck_hfs` checks), and so does the testkit;
  - with the orphan scan, free blocks are searched for leaf nodes too (an
    older catalog after the volume was erased).

  Every leftover is checked field by field (key length against name length,
  well-formed UTF-16, plausible dates, forks inside the volume, sane ids). A
  leftover whose id is still live is an older copy and is ignored; for the
  others, the copy changed last wins. Folder threads give deleted folders
  back even when their folder record is gone. Extents past the eighth are
  looked up in the extents overflow records, live or left over; if they're
  missing the file is `DamagedFrom` there.
- **Journal replay.** A drive pulled out without ejecting can have
  transactions that were never written home. They're replayed the way macOS
  does at mount (block list headers with xnu's checksum, in the byte order
  the journal's magic gives), as an overlay for reading metadata only;
  nothing is written. Without it, the newest files would look deleted.
- **Recoverability.** Blocks have one rightful owner: live files, then
  newer deleted files. A deleted file is classified against the owners
  (`OverlapsNewerFile`) and the bitmap (`ClustersInUse`).
- **Damaged header.** The alternate volume header, 1024 bytes before the
  volume's end, is used when the main one is unusable (found from the
  partition's end or a search hit on the alternate itself).
- **Names** are stored decomposed (NFD: `e` + combining accent, `か` +
  dakuten) and shown composed (NFC), from Unicode 3.2 tables adapted from
  binal (see "Prior art"). A `/` in a catalog name is a `:` typed on the
  Mac, and is shown as one. HFSX (case-sensitive) works the same way.
- **Hard links.** A link (`hlnk`/`hfs+`) shows the data of `iNode<n>` in the
  hidden `HFS+ Private Data` folder, in every folder it was linked from;
  only the first claims the blocks. Deleted links to a live inode come back
  whole. A folder hard link (Time Machine) lists its `dir_<n>` folder's
  contents under each link.
- **Resource forks** are listed beside their file as `name (resource fork)`.
- **Compressed files** (decmpfs, `ditto --hfsCompression`, App Store apps):
  the `com.apple.decmpfs` attribute says the type. `foundling-core` decodes
  types 1 (stored as is), 3 and 4 (zlib), 7 and 8 (LZVN, its own decoder) and 9 (a `0xCC`
  byte then the data, as macOS 26 stores it), inline or in the resource
  fork, through [`Evidence::Decmpfs`] like NTFS compression. LZFSE (11, 12)
  and LZBITMAP (13, 14) are listed but `Unsupported` ("compressed by macOS
  with LZFSE, which Foundling can't decompress yet"): the only Rust LZFSE
  crate has hundreds of `unsafe` blocks, too much to run on hostile input.
- **Known gaps.** A record deleted from the middle of a node, whose node
  copies the journal no longer holds, is gone (its thread may survive,
  giving only a name). Files a recent Mac deleted long ago are usually gone
  for that reason: in go-hfsplus's macOS-made images, thousands of deleted
  files left no record anywhere. HFS wrappers (classic Mac OS) and the Apple Partition Map aren't parsed (the
  search still finds the volume inside).

### APFS (`foundling-apfs`)

APFS is copy-on-write: a change writes new copies of the tree nodes it
touches and a new checkpoint, and leaves the old copies in free space.

- **Checkpoints.** The container superblock's checkpoint area keeps several
  older superblocks. The newest one with a valid Fletcher-64 checksum is
  used; a damaged one falls back to an older one (and says so).
- **Volumes.** One container holds several volumes (Macintosh HD, Data,
  Preboot…); each is a top-level folder named after it. Volumes encrypted
  with software FileVault are flagged (`locked`) and can be unlocked via
  `ApfsContainer::unlock_volume` / `--key` / `FOUNDLING_KEY`: `keybag.rs`
  decrypts the container `nx_keylocker` and volume keybag with their UUIDs,
  derives the KEK with PBKDF2-HMAC-SHA256 from a Mac password or
  24-character Personal Recovery Key, unwraps KEK → VEK via RFC 3394,
  decrypts OMAP and B-tree metadata nodes with `decrypt_xts_block`, and
  wraps registered file data extents in `ApfsViewSource` for transparent
  AES-128-XTS decryption on read. Hardware T2/Secure Enclave volumes without
  software unlock records stay locked and are reported honestly.
- **The file-system tree** gives inodes, directory records, file extents,
  extended attributes (inline and as streams), dates (nanoseconds since
  1970), hard links (listed once per name, only the first claims blocks),
  sparse files (`SparseHole`), clones (shared extents never count as reused
  against each other), resource forks (`com.apple.ResourceFork`, listed as
  `name (resource fork)`) and decmpfs compression as on HFS+.
- **Deleted files.** Records missing from the current tree are gathered from
  the older checkpoints, every version the object maps still name,
  snapshots, and (with the orphan scan) tree nodes found in free space by
  their object type and checksum. The newest copy of each record wins;
  inodes not in the current tree are deleted files and folders, under their
  old folders or "Lost folders". The space manager's bitmap, live files and
  newer deleted files decide what's been reused; blocks a snapshot or a live
  clone still holds are intact.
- **Snapshots** (Time Machine's local snapshots) are offered as earlier
  versions: files a snapshot holds in another version than now are listed
  under `<volume>/Earlier versions/<snapshot>`.
- **Known gaps.** Fusion drives, hardware T2/Secure Enclave FileVault
  volumes without software unlock records, GUI FileVault/VeraCrypt prompts,
  and sealed system volumes' integrity data aren't read. Once free space is
  reused, older checkpoints and leftover nodes are gone too, like on any
  file system.

### Testing Mac drives

- **HFS+.** Blank volumes formatted by the real `mkfs.hfsplus` are kept,
  deflated, in `crates/foundling-testkit/fixtures/` (journaled, plain, and
  HFSX; the HFSX one repaired once by `fsck.hfsplus`, since `mkfs.hfsplus`
  540.1 leaves its root without the folder-count flag), and
  `HfsImage::mkfs` makes fresh ones. The testkit's HFS+ writer
  (`foundling_testkit::hfs`, from TN1150 and xnu's journal layout, sharing
  no code with the reader) adds folders, contiguous and fragmented files
  (with extents overflow records), resource forks, compressed files (zlib
  and LZVN, inline and in the resource fork), hard links (with macOS 10.5
  link chains) and deletes them as macOS does, logging each transaction to
  the journal; `unplug` leaves transactions unreplayed. Every image is
  checked by the real `fsck.hfsplus` (`-f -y` on a copy that must come out
  unchanged for journaled volumes, since `-n` reports every journaled
  volume as needing a header repair; `-n` otherwise). The writer erases
  freed nodes because `fsck.hfsplus` insists, as on current macOS.
- **macOS-made HFS+.** go-hfsplus's images (MIT; journaled HFS+ and HFSX on
  GPT, and a "dirty" one with transactions never written home, on an Apple
  Partition Map), with golden listings made on the Mac: every file must be
  listed live with the right size, modification time and SHA-256, LZFSE
  files excepted. Set `FOUNDLING_HFS_SAMPLES` to the unpacked images
  (`crates/foundling-engine/tests/mac_samples.rs`,
  `crates/foundling-hfs/tests/samples.rs`); otherwise those tests skip.
- **APFS.** No APFS tools exist on Linux, so the testkit's APFS writer
  (`foundling_testkit::apfs`) builds containers from Apple's "Apple File
  System Reference" (Fletcher-64 checksums, object maps, space manager,
  several checkpoints, snapshots, clones, FileVault-flagged volumes). The
  reader is cross-checked against dfVFS's macOS-made `apfs.raw` and
  `apfs_encrypted.dmg` (Apache-2.0) when `FOUNDLING_APFS_SAMPLES` points at
  them (`crates/foundling-apfs/tests/samples.rs`).
- **End to end.** `crates/foundling-cli/tests/mac.rs` runs the real binary
  on an HFS+ and an APFS drive (GPT) and checks the deleted files' bytes,
  paths and modification times; `crates/foundling-engine/tests/mac.rs`
  covers discovery (GPT, no table, wiped table, main header gone).
- **Prior art.** binal (MIT OR Apache-2.0) was reviewed. Taken from it, with
  notices in the files: the HFS+ FastUnicodeCompare fold table for the
  testkit writer's key order (itself from go-hfsplus, MIT, and Unicode 3.2
  data, Unicode License V3) and the Unicode 3.2 decomposition and combining
  class tables the reader composes names with; and the knowledge that
  decmpfs type 9 starts with a `0xCC` byte. The APFS reader and writer were
  written from Apple's reference; binal's APFS code was only read.

## Encrypted drives: BitLocker, LUKS, and VeraCrypt/TrueCrypt

Windows 11 turns BitLocker on for most new laptops, and many Linux installs
use LUKS. Without the key the whole volume reads as noise: no file system,
nothing to find by content. `foundling-crypt` unlocks it, given the key,
into an ordinary read-only `BlockSource`, and everything else (NTFS, FAT,
exFAT, ext4 reading, the orphan scan, search by content) runs on that.

- **Found as locked.** Discovery probes for an encryption header before any
  file system (a BitLocker To Go header also passes for FAT32), at partition
  starts, offset 0 and search hits (`-FVE-FS-`, `LUKS\xba\xbe`). It goes in
  `Discovery::locked` as a `LockedVolume` with a plain reason ("locked with
  BitLocker… without its key everything on it looks like random noise"),
  never as a failed volume. Search hits inside it are dropped, and a deep
  search skips it.
- **The key.** `Command::Unlock { volume, key }` / `Command::SkipUnlock` answer
  `Event::Locked`; the job waits (Stop still works) and replies `Unlocked`
  (with the file systems inside), `UnlockFailed { message, retry }` or
  `LeftLocked`. A volume nobody unlocks is never searched by content: it's
  noise, and the job says so. A BitLocker volume with its protection
  suspended (a *clear key*) opens without asking. The plan already says
  "Foundling will ask for its recovery key" when it sees the header.
- **Secrets.** The key travels as `foundling_api::Secret`, whose `Debug` is
  `<secret>` (so the run log's `→ Unlock { … }` line can't show it) and
  which is wiped on drop. Nothing logs it, not even its length; error
  messages never quote it; the helper doesn't echo an unparseable `unlock`
  line. Everything derived from it (stretched keys, VMK, FVEK, LUKS master
  key, AES key schedules via the `aes` crate's `zeroize` feature) is wiped
  when dropped. The CLI never takes it as an argument: `--key` asks without
  echo (`rpassword`), reads one line when piped, or `FOUNDLING_KEY` is used.
- **BitLocker** (Windows 7 and later, and To Go on FAT drives). The header
  names three copies of the FVE metadata; the first whose signature, size
  and CRC-32 check out is used, so one or two damaged copies don't matter. If none
  passes its CRC-32 (some Windows 7 volumes were written that way), the first that parses
  is used; the AES-CCM tags on the keys still catch damage.
  The VMK is opened with the recovery key (48 digits, each group of 6 a
  multiple of 11 — checked before trying, so typos are named by group;
  SHA-256 then 2²⁰ salted SHA-256 rounds) or the password (UTF-16, double
  SHA-256, the same stretch) or a clear key, all AES-CCM; then the FVEK.
  Ciphers: AES-XTS 128/256, AES-CBC 128/256 with or without the Elephant
  diffuser. The decrypted view is laid out like cryptsetup's dm table: the
  first sectors come from the relocated volume header, the three 64 KiB
  metadata areas and the header backup read as zeros, the rest decrypts in
  place with IVs from the physical position.
- **LUKS1 and LUKS2.** PBKDF2 (SHA-1/256/512) and Argon2i/Argon2id keyslots
  (memory and time capped, so a hostile header can't hang or exhaust the
  machine), the anti-forensic merge, and the digest check that tells a wrong
  password from a right one. LUKS2 falls back to its second header when the
  first fails its checksum. Ciphers: `aes-xts-plain64`, `aes-xts-plain`,
  `aes-cbc-essiv:sha256`, `aes-cbc-plain64`, `aes-cbc-plain`; 512- to
  4096-byte sectors (IVs count 512-byte sectors, as dm-crypt does for LUKS).
- **VeraCrypt and TrueCrypt (`foundling_crypt::veracrypt`).** Because their
  headers carry no plaintext magic, callers invoke them explicitly via
  `--veracrypt` (plus optional `--pim <N>`, capped at `MAX_PIM = 10_000`).
  `unlock_veracrypt` tries the primary header (offset 0), hidden primary header
  (64 KiB), backup header (last 128 KiB), and hidden backup header (last 64 KiB),
  trying VeraCrypt PBKDF2-HMAC-SHA512 / SHA256 (`500_000` default or
  `15_000 + pim * 1000` iterations) and — when `pim` is not specified — TrueCrypt
  PBKDF2-HMAC-SHA512 (`1_000` iterations), verifying both CRC-32 checksums and
  decrypting 512-byte sectors with AES-256-XTS.
- **Not supported, and said so:** BitLocker from Windows Vista; a volume
  Windows was part-way through encrypting or decrypting (the header's state
  isn't "encrypted": which parts are encrypted isn't knowable from the
  metadata alone, so nothing is guessed — let Windows finish or turn
  BitLocker off); "encrypt on write" volumes; TPM-only, startup-key (USB
  `.BEK`) and smart-card protectors (the recovery key still works);
  unfinished LUKS2 re-encryption, LUKS2 integrity, tokens without a
  passphrase slot, and non-AES ciphers (Serpent, Twofish); LVM inside LUKS.
  On a volume encrypted "used space only", deleted files from before the
  encryption are still plaintext in never-encrypted free space; decrypting
  that space turns them to noise, so they aren't found.
- **Tests.** Real Windows-made volumes from cryptsetup's test suite (19
  images: XTS-128/256, CBC-128/256, Elephant-128/256, To Go with CBC and
  XTS, 4096-byte sectors, clear key, Unicode password, two recovery keys,
  smart-card and startup-key volumes opened by recovery key, the `first-recovery` and
  `new-entry` variants, partial and encrypt-on-write refused). They are 100–128 MiB of mostly zeros, so only their
  non-zero runs are kept (412 KiB in all, GPL-2.0-or-later, see
  `crates/foundling-crypt/tests/data/bitlk/README.md`). For every image with
  a reference, the SHA-256 of the whole decrypted view equals the one
  cryptsetup's dm-crypt mapping gives, and the file system UUID matches.
  LUKS volumes are made at test time by the real `cryptsetup`, root-free:
  `cryptsetup reencrypt --encrypt --disable-locks` encrypts a testkit image
  in place offline (so cryptsetup's own code writes the ciphertext), and
  `cryptsetup convert --type luks1` makes LUKS1. End to end, deleted files on
  NTFS inside LUKS2 and inside a real BitLocker volume (testkit NTFS written
  with that volume's own keys), and on FAT32 inside LUKS1, come back byte
  for byte through `foundling recover`, and the key never appears in its
  output.

## Update check

`foundling-update` tells the window whether a newer Foundling is out. The
window uses it through `foundling-gui`'s `update-check` feature (off by
default; `src/update.rs`: once a day at most, a few seconds after startup,
a calm notice in the title bar, a setting in About). Its whole API:

| Item | What |
|---|---|
| `available() -> bool` | Whether a check can do anything in this build (`https` feature on and `UPDATE_URL` set). If not, show no update setting at all. |
| `check_in_background(enabled, done)` | Runs the check on its own thread and calls `done(Outcome)` there; returns at once. Forward the outcome to the UI thread (`slint::invoke_from_event_loop`). |
| `check(enabled) -> Outcome` | The same, blocking (at most about 5 s). |
| `Outcome` | `Available(Update { version, url, notes })`, `UpToDate`, `Skipped(TurnedOff / NotBuiltIn / NoUrl)`, `Failed(Error)`. Only `Available` should ever be shown; `Failed` is for the log. |
| `parse_manifest`, `newer` | The parsing and comparison, public for tests and tools. |
| `UPDATE_URL`, `CURRENT_VERSION`, `OPT_OUT_ENV`, `TIMEOUT`, `MAX_MANIFEST_BYTES` | The constants. |

The rules it enforces:

- **Off switches.** `enabled` is the person's setting (the window owns it and
  decides the default; asking once is kinder than assuming).
  `FOUNDLING_NO_UPDATE_CHECK=1` turns it off regardless. Built without the
  `https` feature (the default) there is no network code at all: the Flatpak
  and distribution packages leave it out, since their package manager updates
  Foundling; the Windows and macOS downloads turn it on.
- **Nothing identifying is sent.** A plain GET of a fixed URL: no query
  string, no cookies, `User-Agent: Foundling` without even the version. The
  comparison happens locally.
- **Never in the way.** Own thread, 5 s overall timeout, a 16 KiB limit on the
  response, panics caught, HTTPS only (redirects too, at most 3). It never
  downloads or runs anything: `Update::url` is a page to open in the browser.
- **Careful with what comes back.** The manifest is
  `{"version": "0.2.0", "url": "https://…", "notes": "…"}` (unknown fields
  ignored). Versions compare by semver precedence (build metadata ignored, a
  leading `v` allowed); pre-releases are offered only to people already on a
  pre-release; the link must be `https://` with no spaces or control
  characters; notes are cut to 2000 characters with control characters
  removed.

`UPDATE_URL` is `None`, so checks are disabled even in HTTPS builds. The
release workflow stages `foundling-latest.json` with each set of downloads.
[packaging.md](packaging.md#update-check) has the steps to
turn the check on. The HTTP client is `ureq` with rustls (ring) and Mozilla's
root certificates (`webpki-roots`), so there is no OpenSSL and nothing from
the system's certificate store; to use the system store instead, switch
ureq's `platform-verifier` feature on.

## Testing

- [Public recovery benchmarks](recovery-benchmarks.md) use an offline CLI
  runner and pinned image hashes. Independent checks cover sector layouts,
  byte identity, NIST file tags and the claims made about recovered files.
- `foundling-testkit` writes exFAT, FAT12/16/32 and NTFS (including LZNT1
  compressed files, from its own compressor) straight from the
  specification, sharing no code with the readers. The real `fsck.exfat` and
  `fsck.fat -n` validate its images, and `mtools` reads the FAT ones back.
  For NTFS, `ntfsinfo` opens its volumes, `ntfscat` reads every file layout
  (compressed ones included) by record number and `ntfsundelete` recovers its deleted files.
- The readers are cross-checked against volumes made by the real tools:
  `mkfs.exfat`, and for FAT `mkfs.fat` plus `mtools` (`mcopy -m`, `mdel`,
  `mdeltree`, then `mkfs.fat` again as a quick format). Recovered names, bytes
  and modification dates must match exactly. For NTFS, `mkntfs` formats and
  `ntfs-3g` (FUSE, no root needed) creates, fragments, compresses (in a folder
  marked with `setfattr -n system.ntfs_attrib_be -v 0x00000800`), hard-links
  and deletes;
  `ntfscat` and `ntfsundelete` must agree with what's restored, and `mkntfs`
  again is the quick format. These tests skip themselves when the tools (or
  `/dev/fuse`) are missing. For ext2/3/4, see "How ext2/3/4 recovery works":
  kernel-made images in the repository plus `mke2fs`/`debugfs` at test time,
  with `e2fsck -fn` validating every image. For HFS+ and APFS, see "Testing
  Mac drives".
- Failure injection: `foundling_block::sim::FaultySource` simulates bad sectors.
  For real kernel `EIO`, a device-mapper table with an `error` segment over a loop device
  works well.
- Protection is tested against real loop devices as root (`crates/foundling-sys/tests/protect_root.rs`,
  enabled with `FOUNDLING_ROOT_TESTS=1` and `FOUNDLING_STATE_DIR`; see the file's docs). Each run
  leaves one loop device with discard off until reboot.
- [Parser regressions](fuzzing.md) replay saved crashes from the original
  fuzzing runs. The separate cargo-fuzz harness is absent from this tree.
- Planned: golden images from real
  cameras and operating systems (Windows, macOS, Linux and camera firmware
  differ in what they leave behind on delete).

> If doctests fail with no message, your system temp directory is mounted
> `noexec`. Run them with `TMPDIR=$PWD/target/tmp cargo test`.

## Command line (`foundling-cli`)

`foundling-cli` exposes the engine directly for scripts, SSH/rescue environments, and automation
(`crates/foundling-cli/src/`):

- **Subcommands:** `devices`, `health` (S.M.A.R.T.), `info` (non-scanning inspection of
  partitions, containers, volumes, and encryption), `scan`, `recover`, `image`, `repair-video`,
  `unprotect`, `completions` (bash, zsh, fish, PowerShell), and `man` (`foundling.1`). All 8
  operational subcommands support `--json` (`completions` and `man` output raw shell/roff text).
- **Workflows & filters:** `scan` writes reusable manifests (`--save-scan`) and resumable carving
  checkpoints (`--checkpoint` / `--resume`); `recover` consumes manifests (`--from-scan`), skips
  duplicate content via SHA-256 (`--dedup`), previews actions (`--dry-run`), and accepts
  `--include-overwritten`. Both share `filter.rs` (`--all`, `--only`, `--exclude`, `--match`,
  `--exclude-path`, `--min-size`, `--max-size`, `--since`, `--until`, `--only-intact`) and
  global logging controls (`-v`/`-q`/`--log-file`). When information
  logging is enabled, a single input source also reports `source_bytes_read`
  at close. This counts successful logical reads, including retries that
  succeeded. The meter forwards errors, sector size and known-zero ranges.
- **Safety & sleep prevention:** `guard.rs` enforces drive protection, startup-drive refusal
  (`--anyway --allow-mounted` for `scan`/`recover`; `--allow-mounted` for `image`), and
  same-physical-disk output refusal (`same_device` / `same_physical_disk`). Long-running
  subcommands (`scan`, `recover`, `image`, `repair-video`) hold `foundling_sys::awake::KeepAwake`
  while active.

## Nightly policy

The toolchain is pinned in `rust-toolchain.toml` and bumped on purpose,
never automatically. Unstable features are used where they make the code
clearer, from an approved list:

| Feature | Where | Why |
|---|---|---|
| `gen_blocks` | `foundling-exfat::dir::entry_sets_with` (wrapped by `entry_sets`) | Scanners that yield lazily read like loops |
| `portable_simd` | (planned) carving signature search | Fast header scans |
| `try_blocks` | (as needed) | Tidy fallible parsing |

Avoid `specialization` (unsound) and incomplete features such as
`generic_const_exprs`.

## Unsafe policy

`unsafe_code = "forbid"` for the whole workspace, except `foundling-gui`, which uses `deny`:
the Rust that Slint generates from `.slint` files carries `#[allow(unsafe_code)]`, which
`forbid` rejects. Foundling's own GUI code still can't use `unsafe`. `foundling-sys` may opt out
for platform calls with no safe wrapper (ioctls, IOKit, `DeviceIoControl`).
Each `unsafe` block must be small, documented, and wrapped behind a safe API.
So far none has been needed. Source protection and OS integrations use the system's own tools
(`blockdev`, `udevadm`, `diskutil`, PowerShell, `fsutil`, `caffeinate`, `systemd-inhibit`,
`ioreg`, …) rather than ioctls or FFI, and `libc` is used only for the `O_DIRECT` and `EINVAL`
constants.

The macOS and Windows drive-protection and OS-integration backends (eject, PowerShell
notifications/sound/a11y/phones, macOS eject and `ioreg` phones) compile and pass clippy and
parser tests for their targets, but haven't been run on real external hardware yet.
