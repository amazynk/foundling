# Fuzzing

Foundling reads bytes nobody vouches for: damaged drives, half-overwritten
files, disk images from anywhere. Parsers of on-disk data were fuzzed
with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).
The targets lived in `fuzz/`, a crate of its own outside the workspace (it
needs nightly sanitizer builds that `cargo test --workspace` must not), and
every crash they found is kept as an ordinary test, so the regular suite
guards the fix without cargo-fuzz.

## Available checks

The public source includes the crash inputs and regression tests. Run
`cargo test --locked -p foundling-carve --test fuzzed` to replay the saved
carving cases. The full workspace suite includes regressions in other crates.

The separate `fuzz/` workspace is absent. CI reports that fact and replays
the regressions. It also checks format, Clippy and the build when the
workspace is present. The following sections document the original harness
and require those additional sources.

## Running

```sh
cargo install cargo-fuzz          # once
cd fuzz
cargo run --bin seeds             # rewrite seeds/ (only after changing the samples)
export TMPDIR=$PWD/../target/tmp  # if /tmp is mounted noexec
cargo fuzz run carve_full corpus/carve_full seeds/carve_full -- \
    -dict=foundling.dict -max_total_time=600 -rss_limit_mb=2048 -timeout=10
```

Put the working corpus (`corpus/<target>/`, not committed) first: libFuzzer
writes what it finds into the first folder. `seeds/<target>/` is committed
and small. To keep going past the first crash and collect several, add
`-fork=1 -ignore_crashes=1`. Crash inputs land in `artifacts/<target>/`.

The time boxes used: 600 seconds for each carving target (`carve_pieces`
and `rebuild` too), 300 for each of
the others, 600 for each of `md`, `lvm`, `lvm_thin` and `raid_rebuild`, and 600 more for
`ext`, `hfs` and `apfs`, which run only a few inputs a second (whole volumes are
scanned and restored for each), 600 for `btrfs` and `xfs` (run together, offline), 600 for `vss` (about 110 inputs a second;
nothing found in 66,000 runs), and 600 for `decompress`, `ppmd`, `lzo`, `fwraid` and `btrfs_multi` (and 600 more for `fwraid`, `md`, `lvm_thin` and `raid_rebuild` after DDF RAID 6/5E/5EE, spanned VDs and the other md reshapes); one or
two targets at a time, each re-run clean after its fixes. CI does not run live fuzzing.

## Targets

All targets are thin: each calls one function in `fuzz/src/lib.rs`, which
also holds the invariants checked beyond "no panic, no hang, no huge
allocation".

| Target | What it reads | Invariants |
|---|---|---|
| `carve_full` | The whole carve loop (`foundling_carve::carve`, default options) over the input; an odd first byte cuts holes in the search space | every extent inside the input and inside the search space; extents add up to the length; `intact` ≤ length; the same result twice |
| `carve_formats` | The first byte picks a format; the rest is carved at offset 0 (after its `matches`, as the carver does), plus `check_file` and `format_for_name` | length ≤ input; `intact` ≤ length; the same result twice; a whole file cut right after its end is still whole with the same length (a chain with no recorded end may instead say "damaged from its end": it may go on); a format that records its end doesn't call a file one byte short of it whole |
| `carve_headed` | Like `carve_formats`, but after a real file's first bytes (the testkit's sample of that format), so the fuzzer starts past the signature | the same |
| `carve_pieces` | The carve loop over a noisy disk holding a photo (restart markers), a movie, a bzip2 file or a PNG (8 KiB chunks) in 3 to 6 pieces, cluster-aligned, in an order and with gaps the input picks, then patched by the input (`pieces_disk`): the search for files in many pieces | extents add up, stay on the disk and never overlap; the same result twice; when no patch changed the file, anything called whole is the file, byte for byte |
| `rebuild` | Rebuilding a lost movie index (`foundling_carve::rebuild`): a reference and a broken movie, either raw (split where the input says) or a built-in pair from the testkit's thirteen cameras (phone, DSLR, action camera, phone with PCM sound, Motion JPEG, interlaced ProRes, AV1, two sound tracks between other tracks, H.264 with a varying frame rate, HEVC timed in its SEI, interlaced Motion-JPEG B, interlaced Motion-JPEG A with padded fields, AV1 whose temporal units end with an OBU without its size field) or, with bit 5 of the first byte, its four AVI cameras (compact camera with PCM, dashcam with IMA ADPCM, GPS text, padded and dropped pictures, OpenDML-indexed with `rec ` lists, MP3 sound left out), the broken one cut short, from another camera, and patched in either file (`rebuild_pair`) | the copy is as long as it says and its boxes (an AVI: its RIFF parts) chain to its end; every sample of the new index lies in its `mdat` and is the broken movie's bytes (an AVI: in the broken AVI's order; nothing invented); sample bytes ≤ bytes kept ≤ media bytes, kept time ≤ estimated time, keyframes ≤ pictures; the same inputs give the same result |
| `decompress` | The carver's own LZMA (`.lzma` and raw, with properties from the input), LZMA2, bzip2, Deflate and Deflate64 decoders, BCJ2 (the input split into its four streams), every branch filter and delta, and Brotli (`foundling_carve::decomp`); the first byte picks one (modulo 9). A first byte of `0xE0`–`0xE7` is a RAR member (1.5, 2.0, 2.9 or 5: an unpacked size, then the packed data), `0xF0` and up a cabinet folder (`typeCompress`, then up to 64 blocks of length, recorded size and bytes: MSZIP, LZX or Quantum) | input used ≤ input, output ≤ the 1 MiB work limit (1 MiB window); the same result twice; a stream that ended cleanly ends the same way cut right after its end, and isn't whole one byte short; a filter's output is as long as its input and doesn't depend on how the input is handed to it; a cabinet folder decodes to at most its recorded sizes, the same twice, exactly to them when it decodes cleanly, and isn't whole recorded a byte larger (MSZIP: nor one byte short) |
| `ppmd` | The PPMd decoders: variant H as 7z uses it (order, memory and size from the input) and variant I rev. 1 as ZIP method 98 does | input used and output made within bounds (2 MiB of model memory at most); the same result twice; a stream that ended cleanly ends the same way cut right after its end; a variant H stream isn't whole one byte short |
| `lzo` | Btrfs's LZO decoder (`foundling_core::lzo`); the first byte picks: a raw LZO1X stream, Btrfs's LZO framing (sector size 4, 8, 16 or 64 KiB from the first byte), or data compressed by the testkit's own LZO1X compressor (raw and framed), decoded, and in one mode patched first | output within the limit; the same result twice; a raw stream that decodes does so with its exact size as the limit, fails with one byte less and fails cut one byte short; framed output with a smaller limit is a prefix of the whole; the compressor's streams decode to the data, byte for byte |
| `part` | MBR and GPT on a raw disk or patched sample, 512 or 4096-byte sectors | no panic |
| `fat`, `exfat`, `ntfs`, `ext`, `hfs`, `apfs` | Probe, open, scan, read and restore entries, allocation queries | free space inside the source; NTFS and APFS extents inside the volume |
| `btrfs` | A 24 MiB Btrfs volume (`samples::BTRFS`: subvolume, snapshot, fragmented, inline, zstd and deleted files over two transactions; with bit 3 of the first byte, `BTRFS_ALT`: xxHash64 checksums, RAID1 metadata, zlib and LZO), patched or raw: probe, open, scan (with the metadata-area search), read and restore every entry (decompressing pieces), allocation queries | free space and every extent inside the source |
| `btrfs_multi` | A Btrfs file system over three 24 MiB devices (RAID5 data and metadata, files kept and deleted); the first byte picks which device the rest of the input patches or replaces and which one (or none) is left out; put together by `foundling_btrfs::multi`, read in four places, opened, scanned (with the metadata-area search), every entry read | no panic; free space and every extent inside the put-together source |
| `xfs` | A 16 MiB XFS volume with 1 KiB blocks (`samples::XFS`, v5; with bit 3, `XFS_V4`): short-form, block and leaf folders, a B+tree file, files deleted with and without their extent records; with bit 4, `XFS_RT`: a 2 MiB realtime device in 4 realtime groups placed after the data device (live, fragmented and deleted realtime files); probe, `multi::identify`, `rt::rtsb_uuid`, `realtime()`, open, scan (with the free-space inode search), read and restore, allocation queries | free space and every extent inside the source |
| `vss` | Windows' shadow copies on a 4 MiB NTFS volume with two copies (`samples::VSS`): header, catalog, every store; each copy read whole through its view and piece by piece, then listed as NTFS | pieces cover exactly the range asked for and map inside the volume; no copy reaches past the volume's end; at most 8 copies |
| `container` | VHD, VHDX, VMDK, QCOW2, VDI, DMG, E01, split raw… (written to a temp file and opened by path; the first byte picks the extension) | reads inside the guest disk succeed or fail, never panic; a read past the end fails |
| `image_map` | ddrescue map files (what imaging resumes from) | the runs tile the device; writing the map back and parsing it again gives the same runs |
| `md` | md superblocks (0.90 and 1.x parsers on the raw input), and a sample array (RAID 5 1.2, RAID 6 0.90, RAID 10 1.0, RAID 1 1.1, RAID 0, RAID 6 right-symmetric, RAID 6 layout 18 (a RAID 5 with Q on the last disk), a RAID 5 shrinking from 4 disks to 3 and a RAID 6 reshaping from layout 18 to 2 with a bigger chunk, both caught halfway; the high bits of the first byte pick it) whose members, concatenated, are patched or replaced by the input, cut back into members, put together and read | no panic; reads past the end fail |
| `lvm` | LVM text metadata (the parser on the raw input), and two PVs (a striped, a linear and a thin volume) patched or replaced by the input, put together and read | no panic; reads past the end fail |
| `lvm_thin` | What LVM's other volumes keep their metadata in, each a testkit sample patched or replaced by the input (the first byte picks one): a dm-thin pool's metadata (two thin volumes, one a snapshot of the other, in trees four entries a node), a dm-snapshot exception store over several areas, dm-cache metadata (formats 1 and 2), and RAID 6 in the three rotating layouts (`raid6_zr`, LVM's default, `_nr`, `_nc`), `raid6_ls_6` (read without Q) and DDF RAID 5EE (qualifier 3), with the images the input names left out and patched | no panic; every byte the reader says it knows is zero reads as zero; with nothing patched (and no more images gone than the layout spares: two, or one without Q and for RAID 5EE) every volume reads back byte for byte |
| `raid_rebuild` | A RAID 5, 6 (also layout 18, Q on the last disk), 10 or 1 sample with the members the input names left out and its data areas patched | no panic; with nothing patched and no more members gone than the level allows, the array is put together and reads back byte for byte |
| `fwraid` | Firmware RAID metadata: Intel IMSM (MPB parser on the raw input) and SNIA DDF (header parser on the raw input), then a sample (IMSM RAID 5, RAID 10, two volumes on four disks; DDF RAID 5, RAID 1E, RAID 10 as mirrors striped together, RAID 6 (rotating parity N), RAID 5EE, a spanned VD over a RAID 0 and a mirror with different strip sizes; the high bits of the first byte pick it) whose disks' last 64 KiB, joined, are patched or replaced by the input, put back at the disks' ends, put together with the disks' serial numbers and read | no panic; reads past the end fail; with nothing changed, the first volume is put together and reads back byte for byte |
| `crypt` | BitLocker (incl. To Go) and LUKS headers; only the clear-key path of a suspended BitLocker volume is tried | no panic; no key material is involved and nothing is logged |

The file-system targets take either a raw image (first byte even) or a
list of patches over a small well-formed image from the testkit (first
byte odd; see `image_from`), so the fuzzer starts deep inside real
structures instead of guessing a superblock.

## Turning a crash into a test

- Carving: `cargo run --bin reproduce -- <target> artifacts/<target>/crash-… ../crates/foundling-carve/tests/fuzzed`
  writes the plain file; rename it `<format>-<what it shows>.bin`
  (`full-…` for `carve_full`, and for `carve_pieces`, whose file is the
  disk it built). `crates/foundling-carve/tests/fuzzed.rs`
  replays every file there with the same invariants.
- File systems, partitions, containers: a small test next to the crate's
  others (`tests/hostile.rs` or the unit tests) that builds the input.

## What it found

Each entry: where, the cause, the fix, and the test that keeps it fixed.

**Crashes and overflows**

- *Carving, `Reader::bytes`*: allocated the buffer before checking the
  range, so a bogus 4 GiB length read from the data cost 4 GiB. Bounds are
  checked first (unit test in `stream.rs`).
- *LZOP*: a header the input cuts off underflowed (`avail - 9`); refused
  now (`fuzzed/lzop-header-cut-short.bin`).
- *Monkey's Audio (APE)*: an APEv2 tag header whose size is smaller than
  its own footer underflowed; the frame count (64 bits from the file) plus
  the header sizes overflowed. Checked arithmetic
  (`fuzzed/full-ape-tag-smaller-than-its-footer.bin`,
  `fuzzed/full-ape-frame-count-overflows.bin`).
- *DSD (DFF/DSF)*: chunk and data sizes near 2^64 overflowed; capped and
  checked (`fuzzed/dsd-chunk-size-overflows.bin`).
- *RTF*: decoding the title stepped into the middle of a UTF-8 character
  after an escape, and cutting a long group at 2000 bytes could too; both
  now stay on character boundaries (`fuzzed/rtf-*.bin`).
- *Partitions*: a protective MBR on a disk smaller than one 4 KiB sector
  underflowed looking for the backup GPT header; GPT sector numbers near
  2^64 overflowed into byte offsets. Such entries are skipped
  (`protective_mbr_on_a_tiny_disk`, `gpt_entries_past_any_disk_are_skipped`
  in `foundling-part`).
- *Listing summaries*: a deleted ext inode whose size field is damaged
  (near 2^64) overflowed the byte totals (`Listing::stats`, and the same
  sums in restoring, saving and the app's selection). They saturate now
  (`stats_survive_huge_sizes` in `foundling-core`). Found only by the
  longer `ext` run.
- *VMDK*: sector numbers from the header and descriptor (descriptor
  offset, extent offsets and sizes, grain directory) overflowed when
  turned into bytes. Checked, and a disk over 2^63 bytes is refused
  (`fuzzed_inputs_never_panic` in `foundling-container`).

**Wrong answers (invariants)**

- *ext2/3/4 and HFS+*: a volume cut short (a truncated image) listed free
  space past the end of its source, which carving then searched. Free
  ranges stop at the source's end (`free_space_stays_inside_a_truncated_source`
  in both crates' tests).
- *Any format*: a walk that stopped at a header the input cuts off could
  report damage starting past the file's own length (RAR). `Carved::new`
  moves it to the end (`fuzzed/rar-intact-past-end.bin`).
- *Blender*: an end block the input cuts off still made a whole file
  (`fuzzed/blend-end-block-cut-short.bin`).
- *Matroska/WebM*: in a live recording (segment and clusters of unknown
  size) a last block cut off by the end of the input still made a whole
  file (`fuzzed/ebml-live-recording-last-block-cut.bin`).
- *MPEG program stream*: an end code that is the input's last four bytes
  was taken for a stream cut short
  (`fuzzed/mpeg-ps-end-code-last.bin`).
- *PostScript, XML (and, by the same reading, HTML, DXF and STL)*: the
  length floor (64 bytes) was checked on the text run, not on the file, so
  a closing `%%EOF` or tag in the first line made a tiny "whole" file that
  was rejected once the input ended right after it
  (`fuzzed/postscript-eof-in-first-line.bin`,
  `fuzzed/xml-closed-under-the-minimum.bin`).

**In the harness itself**

- The "one byte short isn't whole" check never ran: it asked
  `format_for_name` with a bare extension instead of a file name. Fixed;
  it found the Blender and Matroska bugs above.
- A packet capture that runs to the very end of the input is honestly
  "damaged from its end" (it may go on), while the same capture followed
  by anything else is whole. The invariant allows that for chains with no
  recorded end (`fuzzed/pcap-stream-runs-to-the-end.bin`).

**Programs (found by checking real files, not by the fuzzer)**

- *ELF and Mach-O* with data appended after the image (a self-extracting
  archive's payload, such as `/usr/bin/arj`'s) were reported whole without
  it. Now, when the rest of the program's last block holds anything but
  zeros, or the next block starts an installer payload, the file is
  damaged from the image's end with a guessed length, like PE installers
  (`programs_with_appended_data_are_not_whole_without_it` in
  `tests/other.rs`).
- The ELF "carved one byte short" (`/usr/bin/shotcut`) wasn't an
  off-by-one in the walk: that file ends with one NUL byte past every
  section and segment. Trailing zeros inside the last block are now kept
  when the input itself ends there (checking a file on its own); on a
  disk, where zeros fill the rest of the block anyway, the end stays at
  the structure's end. Of 6,666 ELF files in `/usr/bin` and
  `/usr/lib/x86_64-linux-gnu`, all but the self-extracting `arj` now carve
  at exactly their size.

**Rebuilding a lost movie index (`rebuild`)**

- About 580 seconds, about 15,700 inputs (27 a second: each builds and
  walks two small movies), coverage 4,200 edges: no crash, hang, huge
  allocation or broken invariant. The run stopped just short of its 600
  seconds because its working corpus folder was removed from outside.
  Before fuzzing, the harness's own invariants made the rebuild reject NAL
  unit types the specifications leave unspecified (H.264 0 and 24–31, HEVC
  48–63), as the carver's sample check does.

**NAS disks (`md`, `lvm`, `raid_rebuild`)**

- 600 s each, no crash, hang or wrong answer: `md` 471,783 runs, `raid_rebuild` 645,488
  runs (every array with nothing patched and few enough members gone read back byte for
  byte), `lvm` 212,020 runs. A first `lvm` run managed only 21 inputs a second: a damaged
  volume read whole with `read_tolerant` retries every sector, so whole reads are now only
  done for sources up to 512 KiB. Found while writing the targets, not by them: sizes from
  the metadata near 2⁶⁴ could overflow where a segment's bytes are added to its offset, and a
  volume close to 2⁶⁴ bytes would overflow placing the next volume 1 MiB further on; offsets
  saturate now and a volume over 2⁶⁰ bytes is refused
  (`sizes_near_the_limit_are_refused_not_overflowed` in `foundling-raid`).
- LVM thin, snapshot, cache and RAID 6 volumes (`lvm_thin`, and `lvm` again since its reader
  changed): 600 s each, run side by side offline: `lvm_thin` 76,519 runs, `lvm` 44,925 runs,
  no crash, hang or wrong answer. Bounds written in rather than found: lookups go at most
  eight tree levels down and stay inside the key range their parent gave them (a node that
  points back at itself fails, quickly), whole-tree walks visit each block once, snapshot
  chunks are capped at 512 KiB and exceptions at 8 million, cache maps at 4 million blocks,
  and volumes built on volumes at eight deep and 4096 per build.

**Firmware RAID, and md again after reading rebuilt members and reshapes (`fwraid`, `md`, `raid_rebuild`)**

- 600 s each, run side by side offline (`CARGO_NET_OFFLINE=true`, `-rss_limit_mb=2048
  -timeout=10`): `fwraid` 8,701 runs (about 14 a second: each input puts three or four
  1–1.2 MiB disks together and reads every volume; coverage 2,597 edges, peak 357 MB),
  `md` 144,870 runs, `raid_rebuild` 173,978 runs (every unpatched array with few enough
  members gone read back byte for byte). No crash, hang, huge allocation or broken
  invariant. A first attempt, run while the machine was overloaded (load average about 70),
  stopped `md` and `raid_rebuild` on 10-second timeouts whose inputs then ran in about 10 ms
  each; those were the load, not the code, and the runs above were made again from
  scratch. The first `fwraid` attempt stopped at once on its own sample: a "RAID 1" over four
  IMSM disks, which Intel's format reads as RAID 10. The sample was wrong (IMSM mirrors have
  two disks), not the reader. Before fuzzing, `tests/fwraid.rs` had already put hostile IMSM
  and DDF metadata through the readers: random bytes with the checksum or CRC made right
  again, absurd counts, lengths and offsets, truncated disks.

**DDF RAID 6, 5E/5EE and spanned VDs; md shrinking and same-count reshapes, RAID 6 layouts 16–20; LVM's `_6` layouts (`fwraid`, `md`, `lvm_thin`, `raid_rebuild`)**

- New samples: `fwraid` DDF RAID 6 (qualifier 2), RAID 5EE (qualifier 0) and a spanned VD
  (a RAID 0 of 4 KiB strips and a mirror of 2 KiB strips); `md` RAID 6 layout 18, a RAID 5
  shrinking from 4 disks to 3 and a RAID 6 reshaping from layout 18 to 2 with a bigger chunk,
  both caught halfway; `raid_rebuild` the layout-18 array; `lvm_thin` `raid6_ls_6` (read
  without Q) and a DDF RAID 5EE through the rotating reader. Seeds regenerated (`cargo run
  --bin seeds`).
- 601 s each, the four run side by side offline (`CARGO_NET_OFFLINE=true`, `-dict=foundling.dict
  -rss_limit_mb=2048 -timeout=10`), from empty corpora and `seeds/`: `fwraid` 7,634 runs (about
  12 a second; coverage 3,065 edges, peak 353 MB), `md` 80,421 runs (2,137 edges, 479 MB),
  `lvm_thin` 65,194 runs (1,989 edges, 421 MB), `raid_rebuild` 141,205 runs (1,675 edges,
  434 MB). No crash, hang, huge allocation or broken invariant (every unpatched sample with
  few enough members gone read back byte for byte). Found while writing the tests, not by
  the fuzzer: the testkit's DDF Galois multiply first looked GFLOG up by trying every power,
  which made writing a 2 MiB RAID 6 take minutes; it uses the two tables now.

**XFS realtime groups (`xfs`)**

- The `XFS_RT` sample added (bit 4 of the first byte). A first 600 s run, offline with
  `-dict=foundling.dict -rss_limit_mb=2048 -timeout=10`, stopped after about 1,100 inputs on
  raw bytes: a shift overflow in `Superblock::parse` (`1 << inopb_log`, and the inode and
  block size logs), there before the realtime work; the shifts are checked now
  (`absurd_size_logs_in_the_superblock` in `tests/hostile.rs`). The clean re-run: 601 s,
  6,208 runs (about 10 a second, the 18 MiB sample being slower than the old one), 5,428
  edges, 10,054 features, peak 433 MB; no crash, hang, huge allocation or broken invariant.

**Btrfs and XFS (`btrfs`, `xfs`)**

- 600 s each, run side by side offline (`CARGO_NET_OFFLINE=true`,
  `-rss_limit_mb=2048 -timeout=10`), from the seeds in `seeds/btrfs` and
  `seeds/xfs`: `btrfs` 29,256 runs (about 50 a second; coverage 5,501 edges,
  peak 489 MB), `xfs` 27,591 runs (about 46 a second; 3,702 edges, peak
  411 MB). No crash, hang, huge allocation or broken invariant. Before
  fuzzing, the crates' own `tests/hostile.rs` (random bytes over current
  tree blocks, inode chunks, folder and AG blocks; Btrfs blocks damaged and
  then given a correct CRC-32C again, so the item parsers see the damage;
  truncation) had passed too. Found while writing them, not by the fuzzer:
  the Btrfs scan first copied every leaf of a tree before reading its items,
  which on a large volume would hold the whole metadata in memory at once;
  items are now taken as each leaf is read. Extent lengths in the extent
  tree are capped at Btrfs's 128 MiB, so a damaged one can't make the
  free-space map walk for ever.

**Btrfs over several devices (`btrfs_multi`)**

- 600 s offline (`CARGO_NET_OFFLINE=true`, `-rss_limit_mb=2048 -timeout=10`), on a machine
  loaded by other builds (load about 40 on 16 cores): 7,362 runs (about 12 a second: each
  input puts three devices together and scans the whole file system, rebuilding a missing
  device from parity), coverage 4,864 edges, 7,990 features, peak 656 MB. No crash, hang,
  huge allocation or broken invariant. An earlier run stopped on a "timeout": the input (a
  device replaced by blank bytes, so every read of it is rebuilt) took 1.1 s alone; it was
  the machine's load, not a loop. An earlier 600 s run, before a missing device's parity was
  computed again and before the engine saw every device as one volume, gave 2,616 runs and
  nothing either.

**LZMA, LZMA2 and bzip2 decoders (`decompress`, and `carve_formats` over
the new paths)**

- `decompress`: 600 s offline (`CARGO_NET_OFFLINE=true`,
  `-rss_limit_mb=2048 -timeout=10`), 324,786 runs (about 540 a second),
  coverage 1,417 edges, 4,608 features, peak RSS 531 MB: no crash, hang,
  huge allocation or broken invariant. Seeds: each decoder's stream from
  the testkit's encoders, and each filter (`seeds/decompress/`).
- `carve_formats`, re-run for 600 s after xz, bzip2 and 7z began decoding
  and `.lzma` and ZIP methods 12/14 were added (seeds regenerated; the
  new samples are appended so the older ones keep their numbers):
  1,127,120 runs, nothing found.
- Found while writing the decoders, not by the fuzzer (each kept as a
  test in `crates/foundling-carve/tests/decompress.rs`): an LZMA end
  marker before the size the header records was taken for a clean end;
  it is damage now, as the LZMA specification says. Nothing needed a
  regression file in `tests/fuzzed/`.

**Btrfs LZO (`lzo`)**

- `lzo`: 600 s offline (`CARGO_NET_OFFLINE=true`, `-max_len=8192
  -rss_limit_mb=2048 -timeout=10`), from `seeds/lzo` (raw and framed
  streams from the testkit's LZO1X compressor, literal-only streams, data
  for the round trip): 6,626 runs, coverage 439 edges, 1,688 features,
  peak RSS 391 MB, on a machine loaded with other builds and fuzzers
  (about 10 runs a second; an earlier interrupted run and a 40 s trial
  added about 13,000 more). No crash, hang, huge allocation or broken
  invariant. Re-run twice more for 600 s each: the first reached 8,902
  runs (about 62 a second, 452 edges, 1,747 features, peak 405 MB) and
  then stopped on a 10-second "timeout"; the second, with `-fork=1
  -ignore_timeouts=1` to carry on past those, managed only 634 runs while
  the workspace's test suite ran beside it (load about 69 on 16 cores),
  with two more. All three inputs took 24 to 157 ms each when run alone:
  the machine's load, not the decoder. Nothing else was found. A long run
  on an idle machine is still to do.
- Found while writing it, not by the fuzzer: the round-trip mode spent
  most of its time in the testkit's compressor (a hash map of vectors per
  3-byte prefix); it now uses fixed hash-chain arrays and at most 16
  candidates, and the harness compresses at most 8 KiB.

**More coders, pieces in bzip2 and PNG, honest ends, video repair
(`decompress`, `carve_pieces`, `ppmd`, `rebuild`)**

- `decompress`, extended to Deflate, Deflate64, BCJ2 and the ARM-Thumb,
  ARM64, PowerPC, SPARC, IA-64 and RISC-V filters (new seeds for each):
  601 s offline (`CARGO_NET_OFFLINE=true`, `-dict=foundling.dict
  -rss_limit_mb=2048 -timeout=10`), 455,146 runs (about 760 a second),
  coverage 1,983 edges, 6,779 features, peak RSS 497 MB: no crash, hang,
  huge allocation or broken invariant.
- `carve_pieces`, extended to a bzip2 file and a PNG with 8 KiB chunks
  (byte 0's two low bits pick the file now; seeds regenerated): the first
  run timed out at once on an unpatched three-piece bzip2 file. The
  seam search tried every split in order, each against every next-piece
  start, and every try decodes a whole block: thousands of them. Fixed:
  all (split, marker, start) triples are ranked first (a block about as
  long as the file's last one, then short tails), and the budget per
  file is 512 quick checks and `GapLimits::max_seam_bytes` decoded (64 MiB
  by default; the target sets 2 MiB, since a failed search spends all of
  it and sanitizer builds run it about fifty times slower). Markers that
  start a run of blocks are tried before those that continue one.
  A second run then timed out on a four-piece bzip2 file of 90 KB
  blocks larger than its pieces (no piece holds a block boundary, so
  every search fails and spends its whole budget): the target's bzip2
  file is now 12 blocks of 8 KB of words, which pieces can be joined
  at, and cheap to decode. The clean run: 608 s offline, 2,931 runs
  (about 5 a second on a machine under heavy load from other builds),
  coverage 7,780 edges, 19,664 features, peak RSS 557 MB: no crash,
  hang, huge allocation or broken invariant.
- `ppmd` (new): two runs of 600 s, 16,640 runs in all (about 14 a
  second: each input sets up a model of up to 2 MiB), coverage 1,689
  edges: nothing found. Seeds: small streams 7-Zip 26.02 wrote
  (`seeds/ppmd/`, also `crates/foundling-carve/tests/ppmd-vectors/`).
- `rebuild` now builds pairs from 9 testkit cameras: phone, DSLR, action
  camera, phone with PCM sound, Motion JPEG, interlaced ProRes, AV1 with
  hidden frames, an action camera with two sound tracks (AAC frames led
  by a fill element, then PCM) between a timecode and a sensor track, and
  an H.264 camera with a varying frame rate and timing in its SEI. Bits
  0–3 of the first byte pick the camera modulo 9, and bit 4 takes the
  broken movie from the next camera (seeds regenerated; only
  `seeds/rebuild` changed). 601 s offline with the same options: 7,694
  inputs (about 12 a second), coverage 8,312 edges and 20,001 features,
  peak memory 523 MB: no crash, hang, huge allocation or broken
  invariant. Before fuzzing, the ffmpeg-made test files
  (`crates/foundling-carve/tests/rebuild_tools.rs`) had exposed false
  AAC frame splits next to PCM sound and garbage taken for AV1 temporal
  units; tighter AAC checks and the AV1 order-hint check fixed both.
- `carve_formats`, re-run because 7z, ZIP, SWF, the programs and the
  chains with no end marker changed (seeds regenerated: only the 7z
  sample whose coder is unknown changed, since PPMd is decoded now): the
  first run found, after 827,068 inputs, a TIFF called whole at 113 bytes
  whose strip data (offset given, length not) starts past that end, and
  which wasn't accepted at all when cut right there. Such a TIFF is
  damaged now, from where its data starts, with a guessed length, for
  every TIFF and not only camera RAW (`tests/fuzzed/tiff-uncounted-data-past-the-end.bin`).
  The clean re-run: 601 s offline, 1,137,900 runs (about 1,900 a
  second), coverage 10,984 edges, 21,533 features, peak RSS 520 MB:
  nothing more.
- The piece-search timeouts got no regression file: they are guarded by
  the budget and by `crates/foundling-carve/tests/bzip2_pieces.rs`.
- RAR, CAB's LZX/Quantum/MSZIP, Brotli and AVI repair (this round; offline,
  `-dict=foundling.dict -rss_limit_mb=2048 -timeout=10`, 600 s each):
  - `decompress` gained Brotli (selector modulo 9), RAR members (first
    bytes from `0xE0`: RAR 1.5, 2.0, 2.9, 5) and cabinet folders (`0xF0`
    and up), with seeds from the testkit (`brotli-*`, `rar15`…`rar50`,
    `cab-mszip`, `cab-lzx`). A first run stopped after 56,644 inputs on a
    "timeout" whose input (a Brotli stream) runs in 20 ms alone: the
    machine was loaded by other builds and fuzzers. The clean re-run:
    601 s, 45,443 runs (about 75 a second), coverage 6,328 edges, 23,653
    features, peak RSS 602 MB: no crash, hang, huge allocation or broken
    invariant.
  - `rebuild` gained the four AVI cameras (bit 5) and four more MP4/MOV
    cameras (HEVC timed in its SEI, Motion-JPEG B, padded Motion-JPEG A,
    AV1 without the last OBU's size field; 13 in all). A first run's
    "timeout" (a patched Motion JPEG pair) runs in 0.9 s alone: load
    again. The clean re-run: 601 s, 6,569 runs (about 10 a second),
    coverage 11,689 edges, 28,511 features, peak RSS 628 MB: nothing
    found.
  - `carve_formats`, re-run because RAR, CAB, WOFF2 and unfinished AVIs
    changed (seeds regenerated: the WOFF2 sample changed, five RAR samples
    were added): 601 s, 1,868,133 runs (about 3,100 a
    second), coverage 12,242 edges, 25,055 features, peak RSS 514 MB:
    nothing found.

## What's left

- The time boxes are short (minutes per target). Longer runs, especially
  of `carve_headed` and the file-system targets, may find more.
- `btrfs` and `xfs` ran only 600 s each (under 30,000 inputs); their
  volumes are scanned whole for every input, so a longer run would reach
  further.
- The file-system targets check no panic and extents inside the volume,
  not that what's listed is right: the crates' own tests do that.
- Encryption: only BitLocker and LUKS header parsing and the clear-key path
  were fuzzed, never a key derivation or a real unlock.
- **Added since the last fuzz runs (no fuzz target yet):** VeraCrypt / TrueCrypt
  header and decryption parsing (`crates/foundling-crypt/src/veracrypt.rs`),
  APFS software FileVault keybag DER/ASN.1 and XTS crypto
  (`crates/foundling-apfs/src/{keybag,crypto}.rs`), `foundling-preview`
  parsers (including `psd.rs`, `heif.rs`, `extra_img.rs`, and document/video
  previews), EXIF thumbnail salvage (`crates/foundling-carve/src/formats/jpeg.rs`),
  and parallel chunk header dispatch (`crates/foundling-carve/src/dispatch.rs`).
