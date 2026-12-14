# Packaging Foundling

This file is about *where* things go and why. How to build each download,
the release workflow, and what the maintainers must supply (certificates,
the app id, Flathub) are in [docs/packaging.md](../docs/packaging.md).

| Folder | What |
|---|---|
| `linux/` | `install.sh`, `build-deb.sh`, `foundling.spec`, `build-appimage.sh`, desktop entry, AppStream metainfo, polkit policy, manpage & shell completions |
| `flatpak/` | Flatpak manifest, and the `pkexec` that starts the helper on the host |
| `macos/` | `Info.plist`, `build-app.sh` (app bundle, signing, notarization, disk image), and `foundling.rb.in` Homebrew template |
| `windows/` | Inno Setup script, `build.ps1`, `sign.ps1`, and `winget/` 1.6 templates |
| `icons/` | the app icon (SVG source, 48/128/256 px PNG fallbacks for Linux/Flatpak, 1024 px PNG for macOS, `.ico` for Windows) |

Generate package manager definitions from the final downloads using
[release.py](release.py). See [preparing downloads](../docs/packaging.md#preparing-downloads).
Every package includes the project license and the generated dependency,
font and adapted-code notices from [third-party.py](third-party.py).

Foundling ships as three programs.

| Program | Crate | Runs as | Job |
|---|---|---|---|
| `foundling-gui` | `crates/foundling-gui` | the person | the app window |
| `foundling-helper` | `crates/foundling-helper` | root / administrator, started by the app through the system's password prompt | protects and reads drives |
| `foundling` (command line) | `crates/foundling-cli` | either | the same recovery, in a terminal; the one command people need |

## One command: `foundling`

People only need to know `foundling`. It is the command-line program, and
it opens the window when that is what's wanted:

| Run | What happens |
|---|---|
| `foundling` in a terminal | its short help, and "To use the window instead, run `foundling --gui`." |
| `foundling` without a terminal (file manager, desktop launcher) | the window opens, as with `--gui` |
| `foundling --gui [options…]` | the window opens with those options (e.g. `--demo`); the terminal is free at once |
| `foundling --cli …` | always the command line (for scripts); `--cli` is otherwise ignored |
| `foundling-gui --cli …` | runs `foundling` with the rest, waits, and ends with its exit code |

`--gui` and `--cli` together are refused. Menu entries, the Start menu, the
Flatpak's command and the macOS bundle start the window directly, never
through `foundling`.

Each finds the other with `foundling_sys::programs::find`: next to its own
program file (links resolved), then, for `<prefix>/bin/foundling`, in
`<prefix>/libexec/foundling/` (and back), then `/usr/libexec/foundling/`
(Linux) or `/Applications/Foundling.app` and `~/Applications/Foundling.app`
(macOS). `FOUNDLING_GUI_PATH` and `FOUNDLING_CLI_PATH` name the program to
run instead (development and tests). When the window isn't installed,
`foundling --gui` says where it looked and how to get it, and exits with 1.

The app finds the helper with `foundling_ipc::helper_path()`. It looks, in
order:

1. `$FOUNDLING_HELPER`, if set (development only);
2. next to the app's own program file, after links are resolved;
3. `<prefix>/libexec/foundling/`, when the app is in `<prefix>/bin/`;
4. `/usr/libexec/foundling/` (Linux).

**The helper runs with administrator rights, so it must sit where only an
administrator can change it** (`/usr/libexec`, `/Applications`, `Program
Files`). Otherwise anyone who can replace the file gets those rights the
next time Foundling asks for permission.

## Linux

```sh
cargo build --release -p foundling-gui -p foundling-helper -p foundling-cli
sudo packaging/linux/install.sh
```

For distribution packages (`.deb`, `.rpm`, AUR, …), stage into a folder:

```sh
DESTDIR="$pkgdir" PREFIX=/usr packaging/linux/install.sh
```

`install.sh` honours `DESTDIR`, `PREFIX` (default `/usr`), `LIBEXECDIR`
(default `$PREFIX/libexec`), `TARGET_DIR` (default `target/release`) and
`POLKIT_DIR` (default `/usr/share/polkit-1/actions`, the only place polkit
reads). It installs:

| Path (`PREFIX=/usr`) | What |
|---|---|
| `/usr/libexec/foundling/foundling-gui` | the app |
| `/usr/libexec/foundling/foundling-helper` | the helper |
| `/usr/bin/foundling` | the command line, what people type; `foundling --gui` opens the app |
| `/usr/bin/foundling-gui` → `../libexec/foundling/foundling-gui` | what the menu entry runs (`Exec=foundling-gui -- %f`) |
| `/usr/share/applications/com.amazynk.Foundling.desktop` | menu entry |
| `/usr/share/metainfo/com.amazynk.Foundling.metainfo.xml` | what software centres show |
| `/usr/share/icons/hicolor/scalable/apps/com.amazynk.Foundling.svg` | scalable app icon |
| `/usr/share/icons/hicolor/{48x48,128x128,256x256}/apps/com.amazynk.Foundling.png` | PNG fallback icons |
| `/usr/share/polkit-1/actions/com.amazynk.Foundling.helper.policy` | the wording of the password prompt; its `exec.path` is set to the installed helper |
| `/usr/share/man/man1/foundling.1` | manual page for `foundling` |
| `/usr/share/bash-completion/completions/foundling` | Bash completion |
| `/usr/share/zsh/site-functions/_foundling` | Zsh completion |
| `/usr/share/fish/vendor_completions.d/foundling.fish` | Fish completion |
| `/usr/share/licenses/foundling/LICENSE` | GPL-3.0-or-later |
| `/usr/share/licenses/foundling/THIRD-PARTY-LICENSES.md` | Dependency and font notices |

It prints every path it installed. To uninstall, remove those.

What the system needs at run time:

- **polkit** (`pkexec`): asks for permission and starts the helper. Without the
  policy file it still works, with polkit's generic wording.
- **util-linux** (`umount`, `blockdev`) and **udev** (`udevadm`): used by
  the helper to protect the drive.
- **udisks2** (`udisksctl`), optional: unmounting without administrator rights.
- A graphical session (X11 or Wayland), for Slint.

The Flatpak runs the helper outside the sandbox, because it reads raw
drives as root; how, and what that costs, is in
[docs/packaging.md](../docs/packaging.md#the-helper-and-the-sandbox-the-trade-off).
The Flatpak's command (and its menu entry) is `foundling-gui`, the app; the
command line is beside it as `/app/bin/foundling`, run with
`flatpak run --command=foundling com.amazynk.Foundling …`.

## macOS (`macos/build-app.sh`)

An app bundle, `Foundling.app`:

```
Foundling.app/Contents/
  Info.plist
  PkgInfo
  MacOS/foundling-gui         CFBundleExecutable
  MacOS/foundling-helper      found next to the app
  MacOS/foundling             the command line; `foundling --gui` opens the app beside it
  Resources/Foundling.icns
  Resources/LICENSE
  Resources/THIRD-PARTY-LICENSES.md
  Resources/foundling.1
```

What goes into it (`build-app.sh` does all of this):

- **The command line**: Finder starts `CFBundleExecutable`, the app. For a
  terminal, link the command into PATH, e.g. `ln -s
  /Applications/Foundling.app/Contents/MacOS/foundling /usr/local/bin/foundling`;
  through the link, `foundling --gui` still finds the app.
- **Info.plist**: `CFBundleIdentifier` `com.amazynk.Foundling`,
  `CFBundleExecutable` `foundling-gui`, `CFBundleName`, version strings,
  `LSMinimumSystemVersion`, `NSHighResolutionCapable`.
- **A universal binary**: each program is built for `aarch64-apple-darwin`
  and `x86_64-apple-darwin` and joined with `lipo -create`.
- **Signing and notarization**: inside out, the helper and the command line
  first, then the bundle, with a Developer ID and the hardened runtime; then
  `xcrun notarytool` and `xcrun stapler staple`. Without this, Gatekeeper
  refuses to open it. With no Developer ID set, the build is signed ad hoc and
  not notarized.
- **A disk image** for download (`hdiutil create -format UDZO`), with an
  Applications link to drag onto.
- **Permission**: today the app starts the helper with `osascript … with
  administrator privileges` and the helper connects back over a Unix socket in
  a private folder. A later version could use `SMAppService` (a launchd
  helper), which gives a nicer prompt but needs an XPC protocol.
- **To check on a real Mac**: reading `/dev/rdiskN` as root, saving into
  `~/Desktop`, `~/Documents` and removable drives (privacy prompts may apply
  to the helper), and whether the APFS-volume to physical-disk mapping holds
  for every disk layout.

## Windows (`windows/foundling.iss`)

An installer that puts the three programs in one folder:

```
C:\Program Files\Foundling\
  foundling.exe               the app (cargo's foundling-gui.exe): Start menu, desktop icon
  foundling.com               the command line (cargo's foundling.exe)
  foundling-helper.exe        found next to the app
  foundling.ico               application icon
  LICENSE.txt                 GPL-3.0-or-later
  THIRD-PARTY-LICENSES.md     Dependency and font notices
```

### `foundling.com` and `foundling.exe`

The trick Visual Studio uses for `devenv.com` and `devenv.exe`. Windows
decides at link time whether a program is a console program (it gets a
console, and Command Prompt waits for it) or a GUI program (no console;
double-clicking it shows no black window). One program can't be both, so
there are two, with one name:

- **`foundling.exe` is the app**, `foundling-gui.exe` renamed. It is built
  with `#![windows_subsystem = "windows"]`, so double-clicking it, the Start
  menu and the desktop icon open the window with no console flashing up.
- **`foundling.com` is the command line**, cargo's `foundling.exe` renamed.
  A `.com` file here is an ordinary PE console program: Windows looks at the
  file's header, not its extension, to run it.
- **Typing `foundling`** in Command Prompt or PowerShell runs
  `foundling.com`, because `PATHEXT` lists `.COM` before `.EXE`. Then
  `foundling` alone shows its help, `foundling --gui` starts `foundling.exe`
  next to it (never itself), and `foundling scan …` works as everywhere else.
- The installer adds the install folder to the system `PATH` (a task, on by
  default) and the uninstaller takes it out again.
- **`foundling.exe --cli …`** (the app, asked for the command line) runs
  `foundling.com` and waits. The app has no console of its own, so the
  command line gets a new console window; in a console, use `foundling`.
- Double-clicking `foundling.com` in Explorer opens a console with its help,
  which closes when it ends; people use the shortcuts, which go to the app.

cargo can't give a binary a `.com` name, so the rename happens when
packaging: `foundling.iss` installs the files under their new names
(`DestName`). `build.ps1` signs them under cargo's names first; the
Authenticode signature is inside the file, so it survives the rename. The
installer also deletes the `foundling-gui.exe` that earlier versions put
there. A development build keeps cargo's names (`foundling.exe` is the
command line, `foundling-gui.exe` the app) and the programs find each other
either way.

How it's built (`build.ps1` and `foundling.iss`):

- **A per-machine installer** (Inno Setup 6.3+) that installs into
  `Program Files` (only administrators can change it, see above), adds a
  Start menu shortcut (`AppUserModelID: com.amazynk.Foundling`), an optional
  desktop icon and `openwith` disk-image file-association task, and an
  uninstaller. No service and no driver.
- **Built** with the MSVC toolchain (`x86_64-pc-windows-msvc`, and
  `aarch64-pc-windows-msvc` for ARM laptops), with the C runtime linked
  statically (`-C target-feature=+crt-static`), so no Visual C++ runtime is
  needed.
- **Code signing** (Authenticode, `sign.ps1`) for the three programs and the
  installer. Unsigned, the permission prompt (UAC) shows a yellow "Unknown
  publisher" warning, which is exactly what people are taught to refuse.
- **An application manifest** for the app (`crates/foundling-gui/build/winres.rs`):
  `asInvoker`, per-monitor DPI awareness, and the compatibility GUIDs for
  Windows 8.1 to 11. The helper is started with `Start-Process -Verb RunAs`,
  so it needs no `requireAdministrator` manifest.
- **What it relies on**: Windows PowerShell 5.1 and the Storage module
  (`Get-Disk`, `Get-Partition`, `Get-Volume`), `whoami`, `icacls`, `fsutil`,
  `net`, `tasklist` and `reg`, all built into Windows 10 and 11. Undo records go to
  `%ProgramData%\Foundling`.
- **The app must not open a console window**: `foundling-gui` needs
  `#![windows_subsystem = "windows"]` (and the command line is the separate
  `foundling.com`, above). The helper is a console program
  started hidden, and every tool Foundling runs is started with
  `CREATE_NO_WINDOW`.
- **To check on a real PC**: listing drives, reading `\\.\PhysicalDriveN`
  while the disk is offline, a standard user getting an administrator to
  approve the prompt (the helper then works for the standard user, via
  `--for-sid`), and saving into OneDrive-synced folders.
