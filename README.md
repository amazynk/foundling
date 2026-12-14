<div align="center">

<a href="https://amazynk.com/foundling/"><img src="packaging/icons/foundling-256.png" alt="Foundling" width="128" height="128"></a>

<h1>Foundling</h1>

<p>
  Look for deleted photos, videos and documents on memory cards and drives.
  <br>
  A free, open-source desktop app and command line for macOS, Windows and Linux.
</p>

<p>
  <a href="https://amazynk.com/foundling/">Website</a> ·
  <a href="#try-the-demo">Demo</a> ·
  <a href="docs/usage.md">User guide</a> ·
  <a href="docs/recovery-benchmarks.md">Recovery tests</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="HACKING.md">Development</a>
</p>

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/06-results-dark.png">
  <img src="docs/screenshots/06-results-light.png" alt="Foundling shows photos found on a demo card. A grey strip marks the missing part of the selected photo.">
</picture>

**0.1.0 is in development.** There are no public installers yet. The
macOS and Windows drive protection and system integrations still need
testing on physical hardware. Start with the demo or a spare disk image.

## If you just lost files

1. **Stop using the drive.** New files can overwrite what you hope to save.
   Cancel any prompt to format or repair it.
2. **If a hard drive clicks or grinds, power it off.** Contact a recovery lab.
3. **Use another physical drive for the copies.** A different folder or
   partition on the original drive can still put your files at risk.

## How it works

Tell Foundling what happened. It suggests a search, reads the source
without writing to it and shows you what it can verify. You can inspect a
partial photo before deciding whether to keep it. A file name or header
alone is no guarantee that the contents survived.

- **Look for old folders and names** on FAT, exFAT, NTFS, ext2/3/4, Btrfs,
  XFS, HFS+ and APFS. When the folders are gone, Foundling can search by
  content and reassemble some files stored in separate pieces.
- **Work on a copy.** Make a resumable disk image or open one you already
  have. Foundling tracks unreadable areas and refuses to save recovered
  files onto the source drive.
- **Choose what to keep.** Preview photos and documents, filter the results,
  save copies or export a report. You can also try repairing a broken MP4
  or MOV using a good clip from the same camera.
- **Use the desktop or a script.** The app supports keyboard navigation,
  screen readers, light and dark themes, and English, German, French,
  Spanish and Dutch. The CLI supports JSON, saved scans and dry runs.

Erased or overwritten bytes cannot be recovered. Phones connected by USB
hide their internal storage. Start with the phone’s Recently Deleted folder.
See [supported formats and limits](docs/features.md) for more on encrypted
volumes, NAS disks and disk images.

## Try the demo

Install [rustup](https://rustup.rs/) and run this from the source directory.
Rustup uses the [pinned toolchain](rust-toolchain.toml). On Linux, install
the [desktop build dependencies](HACKING.md#build) first.

```sh
cargo run --locked -p foundling-gui -- --demo
```

The demo uses a made-up memory card and never scans a real drive.
For a terminal-only example, create and search a test image in the build folder.

```sh
cargo run --locked -p foundling-testkit --example make-card -- target/card.img
cargo run --locked -p foundling-cli -- scan target/card.img
```

[User guide](docs/usage.md) · [Command reference](packaging/linux/foundling.1) ·
[Architecture](docs/architecture.md) · [Packaging](docs/packaging.md) ·
[Changes](CHANGELOG.md)

## Recovery tests

The [public benchmark](docs/recovery-benchmarks.md) checks each saved file
against the original bytes and starting location. It includes both successes
and misses, with instructions for reproducing the measurements. The layouts
are test cases. They cannot predict the outcome for your card.

## Privacy and help

Scans and previews run locally. There is no account, telemetry or automatic
file upload. Automatic update checks are disabled in this build.

After a successful save, **Share with Zynk…** lets you [choose saved
copies](docs/usage.md#share-saved-copies) to open in the Zynk desktop app.
You decide who receives them in Zynk. The **Amazynk** and **Discord**
buttons in the sidebar open the app directory and community respectively.

Ask in the [amazynk community](https://amazynk.com/discord/) or email
[help@amazynk.com](mailto:help@amazynk.com). Keep personal images, file
names, logs, serial numbers and unlock keys out of public reports.
[Report security issues privately](SECURITY.md).

## License

Foundling is licensed under [GPL-3.0-or-later](LICENSE).
See [third-party notices](docs/THIRD-PARTY.md), [vendored changes](vendor/README.md)
and [dependency licenses](THIRD-PARTY-LICENSES.md).

Made by the [amazynk](https://amazynk.com/) team.
