# BitLocker test images

Volumes encrypted by Windows, from the cryptsetup project's test suite
(`tests/bitlk-images.tar.xz` and `tests/bitlk-compat-test` in
<https://gitlab.com/cryptsetup/cryptsetup>), remain under [GPL-2.0-or-later](COPYING).
These fixtures are used only by tests. `images.conf` is
cryptsetup's file unchanged: the keys, the file systems' UUIDs and the
SHA-256 of each whole decrypted device.

The images are 100–128 MiB but almost entirely zeros; only the non-zero
512-byte runs are kept, gzipped: `"FSPARSE1"`, the size (u64 LE), then
`(offset u64 LE, length u32 LE, bytes)` per run.
