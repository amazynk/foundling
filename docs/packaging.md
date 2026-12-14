# Packaging and releasing Foundling

How to build each download, what the release workflow does, and what the
maintainers must supply for a release. Where the files go
and why the helper's location matters is in
[packaging/README.md](../packaging/README.md).

| Download | Built by | Definition |
|---|---|---|
| Linux tarball (`/usr` layout, for distribution packagers) | `packaging/linux/install.sh` | `packaging/linux/` |
| Linux Debian/Ubuntu `.deb` | `packaging/linux/build-deb.sh` | `packaging/linux/build-deb.sh` |
| Linux Fedora/RHEL `.rpm` | `rpmbuild` | `packaging/linux/foundling.spec` |
| Linux portable AppImage | `packaging/linux/build-appimage.sh` | `packaging/linux/build-appimage.sh` |
| Linux Flatpak | `flatpak-builder` | `packaging/flatpak/com.amazynk.Foundling.yml` |
| Windows installer (`…-windows-x64-setup.exe`) & WinGet | Inno Setup 6.3+ | `packaging/windows/{foundling.iss,build.ps1,sign.ps1,winget/}` |
| macOS disk image (`Foundling.app` in `.dmg`) & Homebrew Cask | `hdiutil` | `packaging/macos/{build-app.sh,Info.plist,foundling.rb.in}` |

## Preparing downloads

[CI](../.github/workflows/ci.yml) checks the code on Linux, macOS and Windows.
Start [Release](../.github/workflows/release.yml) manually for a rehearsal.
The workflow builds the Linux tarball, Flatpak, universal macOS DMG and
Windows x64 installer. A manual run only prepares artifacts, even when
run on a tag. Pushing a matching `v<version>` tag prepares a **draft** for
review. Publication is a separate action.

The Mac and Windows packaging scripts and Linux release job remap build
paths in Rust diagnostics. This keeps the builder’s home directory and
checkout path out of compiled source locations. Custom caches outside the
home directory can require additional mappings.

The `downloads` artifact contains the four packages, `foundling-latest.json`
and `SHA256SUMS`. The `package-manifests` artifact contains a Homebrew cask
and three WinGet manifests. Both use SHA-256 digests of the final downloads.
Run the same step locally with Python 3.11 or newer and the four finished
files in an otherwise empty directory.

```sh
uv run --no-project python packaging/release.py target/downloads target/manifests
(cd target/downloads && shasum -a 256 -c SHA256SUMS)
```

Regenerate these files after signing, stapling or rebuilding a package. Check the installer names, URLs and hashes before submitting the
packages. The workflow never submits to package managers. Debian, RPM and
AppImage builds are separate.

## What the maintainers must supply

1. **Project identity.** Keep the app ID `com.amazynk.Foundling` and the
   Windows Inno Setup `AppId` stable. The project page is
   `https://amazynk.com/foundling/`. Package sources, issues and release
   links use `https://github.com/amazynk/foundling`. Verify both destinations
   and the raw AppStream screenshot URLs before publishing. Flathub verifies
   ownership through a file on amazynk.com.
2. **Apple** (macOS):
   - an Apple Developer Program membership (paid, yearly);
   - a **Developer ID Application** certificate, exported with its private
     key as a `.p12` file with a password;
   - the **team ID** (10 characters, in the developer account);
   - **notarization credentials**, preferably an App Store Connect API key
     (Users and Access → Integrations → Keys, role "Developer"): its key ID,
     issuer ID and the `AuthKey_<id>.p8` file. Or an Apple ID with an
     app-specific password.
3. **Windows**: an Authenticode **code-signing certificate** (OV or EV) whose
   subject name is the publisher you want UAC to show. Since June 2023 a
   publicly trusted code-signing key must live in hardware (a USB token or a
   cloud HSM), so a plain `.pfx` in a CI secret is no longer how new
   certificates come. Practical options:
   - a cloud signing service: Azure Trusted Signing, DigiCert KeyLocker,
     SSL.com eSigner, or **SignPath Foundation** (free code signing for open
     source projects that qualify);
   - or a token/HSM whose provider is installed on a self-hosted Windows
     runner, used through its certificate thumbprint.

   `sign.ps1` handles the thumbprint case and `.pfx` files (fine for a
   self-signed test certificate). A service with its own client (Azure
   Trusted Signing's GitHub action, SignPath's action) replaces the two
   `sign.ps1` calls in `build.ps1`; keep the order: programs first, then
   the installer.
4. **Flathub**: a submission pull request to `flathub/flathub` (see
   "Flathub" below), and the review of the permissions described there.
5. **Optional update checks.** Automatic checks stay disabled until a feed
   is explicitly configured. See [Update check](#update-check).
6. **GitHub Actions secrets.** Give the Foundling repository access to the
   Apple secrets below. An organization secret can be scoped to selected
   repositories. A secret stored directly on another repository is local to it.
   The disk image needs the application identity only.

| Secret | What |
|---|---|
| `APPLE_CERT_P12_BASE64` | Developer ID Application certificate with its key, encoded with `base64 -i cert.p12` |
| `APPLE_CERT_PASSWORD` | Password protecting the certificate export |
| `APPLE_SIGN_APP_IDENTITY` | Developer ID Application identity. `APPLE_SIGNING_IDENTITY` also works. |
| `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` | Apple ID, team and app-specific password for notarization |
| `APPLE_API_KEY_ID`, `APPLE_API_ISSUER`, `APPLE_API_KEY_P8_BASE64` | Optional alternative to the Apple ID credentials. Supply the full set. |
| `FOUNDLING_WIN_CERT_THUMBPRINT` | SHA-1 thumbprint of a certificate in the runner's store (token/HSM) |
| `FOUNDLING_WIN_CERT_PFX_BASE64`, `FOUNDLING_WIN_CERT_PASSWORD` | or: a `.pfx`, base64, and its password |

   and optionally the repository *variable* `FOUNDLING_WIN_TIMESTAMP_URL`
   (default `http://timestamp.digicert.com`; use your certificate vendor's).

For a signed Mac rehearsal, run the **Release** workflow on the trusted
default branch with **Build only the signed, notarized Mac disk image**
selected. It builds and verifies the universal app and uploads a private
workflow artifact. This setting requires valid signing credentials and
skips the other platforms. A manual run never creates a GitHub release.

The macOS job compiles before the Apple secrets are made available.
`ci-package.sh` imports the certificate into a temporary keychain, removes
the export, and deletes the keychain on exit. A tag build fails if signing
or notarization is unavailable. A full manual rehearsal with no Apple secrets
can still build an ad hoc test image. Partial credentials fail either run.
For a local build, `build-app.sh` still accepts the `FOUNDLING_*` variables
listed at the top of that script.

## Icons

`packaging/icons/com.amazynk.Foundling.svg` is the source for every size.
It shows a white memory card with gold contacts and a sunset over a mountain
lake. The window and sidebar use the SVG directly. Linux also installs PNG
fallbacks at 48, 128 and 256 pixels. The macOS build makes its `.icns` from
the 1024-pixel PNG. Windows uses a single `.ico` with seven sizes.

The exports are checked in so builds need no separate SVG renderer.
To refresh them, use resvg and ImageMagick 7. Render once at 2048 pixels
and downsample each size from that image to keep the angled edges smooth.

```sh
(
  set -eu
  cd packaging/icons
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  resvg -w 2048 com.amazynk.Foundling.svg "$tmp/master.png"
  for s in 16 24 32 48 64 128 256 1024; do
    magick "$tmp/master.png" -filter Lanczos -resize "${s}x${s}" \
      -depth 8 -strip "PNG32:$tmp/$s.png"
  done
  for s in 48 128 256 1024; do
    cp "$tmp/$s.png" "foundling-$s.png"
  done
  magick "$tmp/16.png" "$tmp/24.png" "$tmp/32.png" "$tmp/48.png" \
    "$tmp/64.png" "$tmp/128.png" "$tmp/256.png" foundling.ico
)
```

The app uses them itself too:

- **The window's icon** is the SVG (`icon:` on `AppWindow` in
  `crates/foundling-gui/ui/app.slint`), drawn at the size the system asks for.
- **The app id.** On Linux the window says it is `com.amazynk.Foundling`
  (`slint::set_xdg_app_id`, before any window exists), so Wayland and X11
  desktops match it with `com.amazynk.Foundling.desktop` and show its icon
  and name in the dock and the window switcher.
- **Inside `foundling-gui.exe`** (installed as `foundling.exe`) are `foundling.ico` and an application
  manifest (run as the person, `asInvoker`; per-monitor DPI awareness v2; UTF-8
  as the code page; long paths; Windows 8.1 to 11). `crates/foundling-gui/build.rs`
  writes them as a `.res` file in plain Rust (`build/winres.rs`, byte for
  byte what `llvm-rc` makes from the same `.rc`), only when building for
  Windows. MSVC's linker takes it directly; with the GNU toolchain it is
  converted by `windres` if that is installed (otherwise a build warning).
  The installer's shortcuts use `foundling.ico` as well.

## Linux

### Native packages

```sh
cargo build --release --locked -p foundling-gui -p foundling-helper -p foundling-cli
DESTDIR="$PWD/target/stage" PREFIX=/usr packaging/linux/install.sh
```

The staged tree is what a `.deb`, `.rpm` or AUR package contains (including
`foundling.1` under `/usr/share/man/man1/` and bash/zsh/fish shell completions); the
release workflow packs it as `foundling-<version>-linux-x86_64.tar.gz`
with numeric owner and group 0 for every entry. The Linux job checks
these IDs before uploading. It builds on Ubuntu 22.04 and targets glibc
2.35 or newer. Verify the archive before extracting it as administrator.
The helper and its parent directories must be root-owned and writable
only by the administrator.

Ready-to-use recipes for Linux package formats live alongside `install.sh`:

- **Debian / Ubuntu `.deb`** (`packaging/linux/build-deb.sh`): stages through
  `install.sh`, gzips `foundling.1`, moves zsh completion to
  `vendor-completions`, writes `DEBIAN/{control,postinst,postrm}`, and builds
  `target/package/foundling_<version>_<arch>.deb` with `dpkg-deb --build
  --root-owner-group` (supports `--check` for dry validation).
- **Fedora / RHEL `.rpm`** (`packaging/linux/foundling.spec`): `rpmbuild`
  spec calling `install.sh` with `LIBEXECDIR=%{_libexecdir}` and packaging the
  desktop entry, metainfo, polkit policy, icons, manpage, and completions.
- **Portable AppImage** (`packaging/linux/build-appimage.sh`): packs
  `foundling-gui` and `foundling` with `appimagetool`. Because AppImages run
  from a user-owned `nosuid` FUSE mount, a bundled helper cannot elevate via
  `pkexec`; disk images and NAS folders work unprivileged, while raw block
  devices need a native package (`.deb`/`.rpm`/`install.sh`).

Distribution packages should build `foundling-update` **without** its
`https` feature (the default): the package manager does the updating.

### Flatpak

```sh
# Once per Cargo.lock change: list every crate for the offline build.
# Use the pinned generator and verify its SHA-256 as in .github/workflows/release.yml.
python3 flatpak-cargo-generator.py Cargo.lock -o packaging/flatpak/cargo-sources.json

flatpak install flathub org.freedesktop.Platform//25.08 org.freedesktop.Sdk//25.08
flatpak-builder --user --force-clean --repo=target/flatpak-repo target/flatpak-build \
    packaging/flatpak/com.amazynk.Foundling.yml
flatpak build-bundle target/flatpak-repo target/Foundling.flatpak com.amazynk.Foundling
sudo flatpak install --system target/Foundling.flatpak
```

`cargo-sources.json` is generated, not committed (it's in `.gitignore`); on
Flathub it lives in the app's Flathub repository next to the manifest.

#### The helper and the sandbox: the trade-off

Reading a whole drive needs root, and nothing inside a Flatpak sandbox can
become root: there is no `pkexec` in the runtime, setuid is disabled, and
the sandbox can't open raw block devices with root's rights or mark them
read-only. The options were:

1. **Helper inside the sandbox.** Impossible, for the reasons above.
2. **Flatpak for the window, a native package for the helper.** Works, but
   then people install two things, and the native package already contains
   the whole app.
3. **Ship the helper in the Flatpak and run it on the host.** Chosen.

How option 3 works:

- Rust's bundled linker and musl build a self-contained helper for the host.
  The build checks that the helper needs no dynamic loader or shared libraries.
- The app runs `pkexec /app/libexec/foundling/foundling-helper --stdio` as
  everywhere on Linux. The runtime has no `/usr/bin/pkexec`, so
  `foundling_sys::system_tool` falls back to `$PATH` (it does that for
  processes that aren't root) and finds `/app/bin/pkexec`, which is
  `packaging/flatpak/host-pkexec.sh`.
- That script accepts only Foundling's own helper, finds where `/app` is on
  the host (`app-path` in `/.flatpak-info`), checks **on the host** that the
  helper and every folder above it are owned by root and writable by nobody
  else, then runs `flatpak-spawn --host pkexec <host path> --stdio`. The
  helper's stdin/stdout are passed through as file descriptors, and pkexec's
  exit codes come back unchanged, so "the person said no" still reads as
  declined.

The honest costs:

- **It is not a sandbox.** `--talk-name=org.freedesktop.Flatpak` lets the
  app run anything on the host as the person, and Foundling also asks for
  `--filesystem=host`, `--device=all`, `--talk-name=com.canonical.Unity.LauncherEntry`
  (launcher progress), and `--socket=pulseaudio` (sound cues). Flathub accepts these with a
  justification (a disk-recovery tool is the textbook case), but expect
  questions in review, and the store will show the app as "unsafe". The
  Flatpak buys easy install and updates on every distribution, not
  isolation.
- **System-wide installs only.** A per-user install lives in the person's
  home folder, where any program they run could replace the helper and get
  root the next time they type their password. `host-pkexec.sh` refuses
  that case with a message saying to install with `--system` (in the
  app's log). The app then offers to search without full protection, as
  when permission isn't given, reading only what the person's own rights
  allow.
- **Generic password prompt.** The polkit policy with Foundling's wording
  can't be installed from a Flatpak, so polkit shows its default
  "Authentication is needed to run … as the super user".
- **The host must have** polkit with an authentication agent (every
  desktop does), and util-linux and udev (the helper's tools). polkit has
  to accept a request from a process started by `flatpak-spawn`, which
  isn't in the login session itself; current polkit falls back to the
  user's graphical session. **Check this on GNOME and KDE before
  submitting.**
- **It depends on the `$PATH` fallback** in `foundling_sys::system_tool`.
  A cleaner, later change: `foundling-ipc` notices `/.flatpak-info` and
  calls `flatpak-spawn --host pkexec` itself, with the path translation and
  ownership check from `host-pkexec.sh` in Rust.
- **Nightly compiler.** Flatpak Builder downloads and verifies the pinned
  Cargo, rustc and standard library archives before the offline build. They
  stay in the build directory. When updating `rust-toolchain.toml`, refresh
  the eight URLs and SHA-256 values from the same Rust nightly channel manifest.
  Both x86_64 and aarch64 need the GNU and musl standard libraries.

The command line is in the Flatpak too, as `/app/bin/foundling`, next to
the app (so `foundling --gui` finds it): `flatpak run
--command=foundling com.amazynk.Foundling --help`. It runs inside the
sandbox without root, so it reads disk images and the drives the person
may read, but can't protect a drive; for that, use the native package.
The menu entry and `flatpak run com.amazynk.Foundling` start the app
(`command: foundling-gui`).

#### Flathub

1. Use the existing app ID `com.amazynk.Foundling` throughout the submission.
2. In the manifest, replace the `type: dir` source with a `type: git`
   source pinned to the release tag and its full commit hash.
3. Fork `github.com/flathub/flathub`, branch from `new-pr`, add the
   manifest and `cargo-sources.json`, open the pull request, and explain the
   permissions (link this section).
4. Check locally first with `flatpak run --command=flatpak-builder-lint
   org.flatpak.Builder manifest packaging/flatpak/<id>.yml` and `… appstream
   <metainfo>`. Screenshots in the metainfo must be reachable `https://`
   URLs; they point at `docs/screenshots` on the default branch.
5. After acceptance, verify the app ID through amazynk.com in the
   Flathub developer portal.

## Windows

**Inno Setup, not WiX.** Both make a per-machine install into Program
Files with a Start menu entry and an uninstaller. Inno Setup is one readable
script, builds an x64 or ARM64 installer from the same file, and runs
Foundling after setup *as the person* (`runasoriginaluser`), not as
administrator. WiX makes MSI files, which matter for company deployment
(Group Policy, Intune); if that's ever needed, an MSI can be added later
without changing the install layout.

```powershell
# Needs: Rust (MSVC), Visual Studio Build Tools (C++), Inno Setup 6.3+.
powershell -File packaging\windows\build.ps1 -Arch x64     # or -Arch arm64
```

WinGet 1.6 templates live in `packaging/windows/winget/*.yaml.in`.
Generate the three YAML files with `packaging/release.py` and run
`winget validate --manifest target/manifests/winget` before submission.

`build.ps1` builds the three programs with the C runtime linked statically
(no Visual C++ redistributable needed), signs them (`sign.ps1`), runs
`iscc`, and signs the installer. Result:
`target\installer\Foundling-<version>-windows-x64-setup.exe`, installing:

```
C:\Program Files\Foundling\foundling.exe          the app (cargo's foundling-gui.exe); Start menu: Foundling (AppUserModelID: com.amazynk.Foundling)
C:\Program Files\Foundling\foundling.com          the command line (cargo's foundling.exe); on PATH
C:\Program Files\Foundling\foundling-helper.exe   started through UAC; found next to the app
C:\Program Files\Foundling\foundling.ico, LICENSE.txt, THIRD-PARTY-LICENSES.md
```

Only administrators can change Program Files, which is what makes it safe
to start the helper elevated. Uninstalling leaves `%ProgramData%\Foundling`
(records for undoing drive protection after a crash) on purpose.

Typing `foundling` in a console runs `foundling.com` (`PATHEXT` puts `.COM`
before `.EXE`), and double-clicking `foundling.exe` opens the window with
no console: see [packaging/README.md](../packaging/README.md#foundlingcom-and-foundlingexe).

Unsigned, UAC shows the helper as "Unknown publisher" (exactly what people
are taught to refuse) and SmartScreen warns about the installer. Even
signed, a new certificate builds SmartScreen reputation over the first
downloads.

## macOS

```sh
packaging/macos/build-app.sh                        # universal (Apple silicon + Intel)
ARCHS=aarch64-apple-darwin packaging/macos/build-app.sh   # quicker, one architecture
```

It builds both architectures and joins them with `lipo`, assembles
`target/macos/Foundling.app` (including `Contents/PkgInfo`, `Resources/LICENSE`,
`Resources/THIRD-PARTY-LICENSES.md`, `Resources/foundling.1` and
`Foundling.icns` generated from `foundling-1024.png`
with `sips` and `iconutil`), signs, notarizes, and makes
`target/macos/Foundling-<version>-macos.dmg` with an Applications link to drag
onto. The Homebrew template is `packaging/macos/foundling.rb.in`.
Use the cask generated from the final DMG in `target/manifests/macos/`.

Signing and notarization, when `FOUNDLING_MAC_SIGN_IDENTITY` and notary
credentials are set (environment variables listed in the script; the same
names as the CI secrets):

1. `codesign --options runtime --timestamp` the helper and the CLI, then the
   bundle (inside out, no `--deep`). The hardened runtime needs no
   entitlements for Foundling.
2. Zip the app, `xcrun notarytool submit --wait`, fail unless the status is
   `Accepted` (printing Apple's log), `xcrun stapler staple` the app.
3. Make the disk image, sign it, notarize and staple it too, then check both
   with `spctl`.

Without an identity everything is ad-hoc signed: it runs on the Mac that
built it, and Gatekeeper refuses it elsewhere.

**The helper's location.** It sits in `Contents/MacOS/` next to the app and
is started as root through `osascript … with administrator privileges`.
That is only as safe as the folder: in `/Applications`, macOS 13 and later
also stop other programs from changing a signed app ("App Management"), but
an app run from Downloads or `~/Applications` could have its helper swapped
by anything running as the person. Two later improvements: have
`foundling-ipc` refuse a helper that the person (rather than root or an
administrator) could change, or move to a launchd helper registered with
`SMAppService`, which macOS itself verifies.

## Update check

`crates/foundling-update` answers "is a newer Foundling out?". The API, the
privacy rules and the manifest format are in its crate docs and in
[architecture.md](architecture.md#update-check). To turn it on:

1. Publish the manifest. The release workflow already attaches
   `foundling-latest.json` to every release, and GitHub serves the newest
   *published* release's copy at
   `https://github.com/amazynk/foundling/releases/latest/download/foundling-latest.json`
   (a redirect to GitHub's download host, followed over HTTPS). Verify the
   redirect and response before enabling checks.
2. Set `UPDATE_URL` in `crates/foundling-update/src/lib.rs` to that URL.
   This requires a separate decision. Its current value is `None`.
3. Build the **Windows and macOS** downloads with `foundling-gui`'s
   `update-check` feature (it switches on `foundling-update/https`).
   `build.ps1` and `build-app.sh` already pass
   `--features foundling-gui/update-check`. Leave it off for the Flatpak
   and distribution packages (the default), whose package manager updates
   Foundling.

Until the URL is set every check returns `Skipped`, no build touches the
network, and the window shows no update setting.

What the window does with it (`crates/foundling-gui/src/update.rs`): a few
seconds after startup, at most once a day, it checks on a background thread.
If a newer version is out, a small notice appears in the title bar
("Foundling 0.2.0 is out · See what's new") that opens the release page in
the browser and can be closed (not shown again for that version). It is
never a dialog and never downloads anything. **About** has the setting to
turn it off (on by default in builds that have it), and
`FOUNDLING_NO_UPDATE_CHECK=1` turns it off for everyone on a machine. The
setting, the time of the last check and what it found are kept in
`settings.txt` in the config folder (`$XDG_CONFIG_HOME/foundling`,
`~/Library/Application Support/Foundling`, or `%LOCALAPPDATA%\Foundling`,
with fallback reading from the log folder). With the feature on, the build
needs only a C compiler for `ring` (rustls' cryptography), no extra system
libraries.

## File associations ("Open With")

- **macOS:** `CFBundleDocumentTypes` and `CFBundleLocalizations` in
  `packaging/macos/Info.plist`.
- **Linux:** disk-image `MimeType=`, `Exec=foundling-gui -- %f`, and the
  `Try Demo Mode` Quick Action (`Actions=Demo;`) in
  `packaging/linux/com.amazynk.Foundling.desktop`.
- **Windows:** `ChangesAssociations=yes` and the optional `openwith`
  `OpenWithList` task in `packaging/windows/foundling.iss`.

## Release checklist

- [ ] Match the workspace version, RPM spec, AppStream release entry,
      changelog and product page. Replace the development date with the
      actual release date and mark AppStream stable for a stable release.
- [ ] Run the [developer checks](../HACKING.md#checks) on the pinned toolchain.
      Review dependency advisories and regenerate `THIRD-PARTY-LICENSES.md`
      with `uv run --no-project python packaging/third-party.py`.
- [ ] Check the public source snapshot for local notes, credentials,
      drive images, logs and generated files. Confirm a clean build from
      the same source that will accompany the downloads.
- [ ] Rehearse the workflow manually. Check that all four files, the update
      manifest, hashes and package manager definitions agree.
- [ ] Test installation, upgrade and removal on each target. Check the
      permission prompt, a declined request, a demo recovery and a save to
      another drive. Verify helper ownership along its entire path.
      Use disposable test media for physical drive checks.
- [ ] Verify Apple Developer ID signatures, notarization and stapling.
      Verify Authenticode on the Windows installer and installed executables.
      Local ad hoc signatures are for testing only.
- [ ] Review platform limitations and known issues in the draft. Check the
      website, source, support links and AppStream images from a signed-out
      browser. Only enable download links after the assets are public.

The macOS and Windows physical drive integrations still need hardware tests.
The Linux Flatpak helper also needs a system-wide install test. Build and
parser checks alone cannot establish those results.
