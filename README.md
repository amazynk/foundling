<div align="center">

<img src="packaging/icons/foundling-256.png" alt="" width="112" height="112">

<h1>Foundling</h1>

<p>
  Free, open-source file recovery for macOS, Windows and Linux.
  <br>
  Look for deleted photos, PDFs and videos in Downloads, on a memory card or in a disk image.
  <br>
  Search and preview on a laptop with one drive. Save copies to a different physical drive.
</p>

<p>
  <a href="#install">Install</a> ·
  <a href="docs/usage.md">User guide</a> ·
  <a href="docs/features.md">Formats and limits</a> ·
  <a href="docs/recovery-benchmarks.md">Recovery tests</a> ·
  <a href="https://amazynk.com/discord/?source=foundling">Discord</a>
</p>

</div>

> **Just lost files? Stop using the drive.** Cancel any prompt to format or
> repair it. Save recovered files to a different physical drive. If a hard
> drive clicks or grinds, turn it off and contact a recovery lab.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/06-results-dark.png">
  <img src="docs/screenshots/06-results-light.png" alt="Foundling search results with a photo selected. A grey band marks the missing part of the photo.">
</picture>

## Install

Get the package for your system from [GitHub Releases](https://github.com/amazynk/foundling/releases).
If the missing file was on this computer, check the Trash or Recycle Bin and your
backups first. Downloading or installing on the affected drive can overwrite
deleted data. The safest option is to shut down and scan from another system.
See [searching a laptop with one drive](docs/usage.md#deleted-files-on-this-computer)
before continuing.

- **macOS** — Open the universal `.dmg` and drag **Foundling** to **Applications**.
- **Windows** — The x64 installer is unsigned. Check its SHA-256 hash against
  `SHA256SUMS` on the release page before running it.
- **Linux** — Install the `.flatpak` system-wide so Foundling can protect physical drives.

## Recover files

1. Tell Foundling what happened. For deleted files, choose **Downloads** or
   another folder, select a drive, or use **Open a disk image…** to scan a copy.
2. Check the location and review the plan. On **This computer**, close other
   apps before choosing **Search now**. The system can still overwrite deleted files.
3. Preview the results and select the files you want to keep. After a deeper
   search, check **Found by content** for files that lost their folder.
4. Choose **Save…**, pick a folder on another physical drive and select **Save files**.
   Open the copies and check them before reusing the original drive.

[Searching a laptop with one drive](docs/usage.md#deleted-files-on-this-computer)
only requires a second drive when you save. Folder selection and startup-drive
search are available in the desktop app starting with version 0.2.0.

The [user guide](docs/usage.md) also covers [command-line recovery](docs/usage.md#command-line),
resumable disk images and video repair.

## How it works

Foundling looks for deleted files and folders without writing to the drive.
Even after a quick format, it can search by content and sometimes piece
fragmented files back together. It marks unreadable areas in previews and
blocks saves to the source drive.

In [tests on public NIST disk images](docs/recovery-benchmarks.md), Foundling
recovered exact copies in **119 of 163 cases**, including **28 of 30** files
split into three pieces. These layouts helped us tune the search, so the
results don’t predict your chances of recovery.

## Privacy and support

Scans and previews stay on your computer. Foundling has no accounts,
telemetry or automatic uploads. To [share with Zynk](docs/usage.md#share-saved-copies),
choose saved copies in Foundling and confirm sharing in the Zynk desktop app.

For help, email [help@amazynk.com](mailto:help@amazynk.com). Keep personal
files, logs, serial numbers and unlock keys out of public posts.
[Report security issues privately](SECURITY.md).

## Project links

[Contributing](CONTRIBUTING.md) · [Build and test](HACKING.md) ·
[Architecture](docs/architecture.md) · [Packaging](docs/packaging.md) ·
[Command reference](packaging/linux/foundling.1) · [Changelog](CHANGELOG.md)

Made by [amazynk](https://amazynk.com/) and released under the
[MIT License](LICENSE). See [third-party notices](docs/THIRD-PARTY.md),
[dependency licenses](THIRD-PARTY-LICENSES.md) and [vendored changes](vendor/README.md).
