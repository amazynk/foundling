# Developing Foundling

## Build

Install [rustup](https://rustup.rs/) and the native compiler and linker for
your system. Rustup reads the nightly pin and required components from
[rust-toolchain.toml](rust-toolchain.toml). Keep the lockfile in source control.

On Debian or Ubuntu, install the Slint build dependencies.

```sh
sudo apt-get install build-essential pkg-config libfontconfig1-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libwayland-dev libx11-xcb-dev
```

On macOS use the Xcode command line tools. On Windows use the MSVC toolchain
and Visual Studio Build Tools with the C++ workload and Windows SDK.

```sh
cargo build --locked -p foundling-gui -p foundling-helper -p foundling-cli
cargo run --locked -p foundling-gui -- --demo
```

The [user guide](docs/usage.md) includes a terminal example using a
generated card. Demo mode and disk images work without a privileged helper.

## Where to start

| Area | Crates |
|---|---|
| Read-only sources and read status | `foundling-block`, `foundling-core` |
| Partitions, file systems and snapshots | `foundling-part`, `-fat`, `-exfat`, `-ntfs`, `-ext`, `-btrfs`, `-xfs`, `-hfs`, `-apfs`, `-vss` |
| Encryption, image containers and multi-drive volumes | `foundling-crypt`, `-container`, `-raid` |
| Search by content, video repair and previews | `foundling-carve`, `-preview` |
| Recovery, imaging and jobs | `foundling-engine`, `-image`, `-session` |
| Messages, elevation and OS integration | `foundling-api`, `-ipc`, `-helper`, `-sys` |
| Desktop, CLI and optional update check | `foundling-gui`, `-cli`, `-update` |
| Independent synthetic fixtures | `foundling-testkit` |

Read the relevant [architecture section](docs/architecture.md) and the
[invariants](docs/architecture.md#invariants). In particular, preserve read
status through every layer. Never treat zero-filled missing sectors as real
data. Derive confidence from evidence and keep the physical destination
check in both the desktop and CLI paths.

The window sends commands and receives events. Only the helper needs
elevation for protected drives. Keep OS calls in `foundling-sys` and follow
the [unsafe policy](docs/architecture.md#unsafe-policy). Keep user-facing
messages in `foundling-api` and the [translations](docs/translations.md)
in sync.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p foundling-update --all-targets --features https -- -D warnings
cargo test --locked --workspace
cargo test --locked -p foundling-update --features https
uv run --no-project python -B -m unittest discover -s tools/compare
uv run --no-project python -B -m unittest discover -s packaging
```

Use Python 3.11 or newer for the packaging tools. For a focused recovery
test, run `cargo test -p foundling-ntfs --test recovery`. On systems where
the temporary directory is mounted `noexec`, create `target/tmp` and set
`TMPDIR="$PWD/target/tmp"` before running doctests.

External-tool tests skip when prerequisites are missing. Use `-- --nocapture`
to see the skip messages. Linux with exfatprogs, dosfstools, mtools, ntfs-3g,
e2fsprogs, cryptsetup, gdisk, qemu-utils and FFmpeg covers more paths.
Root-only protection tests are opt-in and can leave a loop device with
discard disabled until reboot. Read the [test notes](docs/architecture.md#testing)
before using an isolated test machine.

- [Public benchmarks](docs/recovery-benchmarks.md) describe the fixtures,
  hashes, regression tests and how to interpret a match.
- [Fuzzing](docs/fuzzing.md) lists the saved crash cases and the separate
  harness. Plan coverage for any new on-disk parser before adding it.
- [Desktop screenshots](crates/foundling-gui/tools/screenshots.sh) use a
  demo card. Run the script on Linux with Xvfb or use its headless test
  backend. Set `FOUNDLING_SHOTS_DIR` to render outside the source tree.
- [Packaging](docs/packaging.md) covers distribution. After updating
  dependencies run `cargo audit` and regenerate the packaged notices with
  `uv run --no-project python packaging/third-party.py`.
