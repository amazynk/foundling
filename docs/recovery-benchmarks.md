# Public recovery benchmarks

Run on 14 December 2026 on macOS arm64 with the pinned Rust toolchain,
a debug CLI build and ordinary public test images. The first round
compared `4b48b64` with `216d887`. The second reran the carving tests on
`216d887` and the [three-run search](architecture.md#how-carving-works).
The short hashes identify earlier development builds that predate the public
source snapshot. The deleted-file and held-out results below are from the first round.
These tests measure exact copies on specific layouts. They cannot estimate
a person's chances of getting a photo back.

## Recovery by content

For each of the [30 NIST CFReDS images](https://cfreds-archive.nist.gov/FileCarving/index.html),
the runner reads the [published sector layout](https://cfreds-archive.nist.gov/FileCarving/ImageLayouts.htm)
in file order and checks the result against the SHA-256 of the
[original file](https://cfreds-archive.nist.gov/FileCarving/TestFiles/index.html).
A recovered copy counts only at the correct starting offset in the correct
image, with an exact hash. Each instance can earn credit once. Several
layouts use the same originals. Cases used during development are included.

| Physical layout | Eligible | `4b48b64` | `216d887` | Three-run search |
|---|---:|---:|---:|---:|
| Contiguous | 76 | 56 | 64 | 69 |
| Two runs | 57 | 2 | 21 | 22 |
| Three runs | 30 | 0 | 0 | 28 |
| **Total exact** | **163** | **58** | **85** | **119** |

All 85 matches from `216d887` were retained. The new joins added 28
matches. Checks for conflicting WAV and WMA sizes accounted for five
more, and a longer backward search recovered a two-run PNG.

### What the three-run cases test

The old general search could make one jump around a complete file or
back to an earlier allocation. It could not undo two changes in physical
order or follow two rounds of interleaved writes. The standalone JPEG
tests below put gaps between pieces. In these layouts the pieces touch
and many cuts lie off the 4 KiB cluster grid.

| Three-run instances | Before | After | Full | Unverified | Damaged |
|---|---:|---:|---:|---:|---:|
| L2, out of order | 0/14 | 13/14 | 5 | 7 | 1 |
| L5, alternating | 0/16 | 15/16 | 7 | 8 | 0 |
| **Total exact** | **0/30** | **28/30** | **12** | **15** | **1** |

For each of the 28 exact copies, the three source ranges also matched
the reference layout byte for byte. The two misses were different
layouts of the same unsupported PCX image. A TIFF interleaved with
that image was recovered using its directory offset and row alignment.

The L2 JPEG `09260002.jpg` illustrates why hash matches and the app's
confidence are separate. Moving the first cut one sector either way still
gave a complete decode and a valid Huffman stream. The preferred layout
matched the reference, but the app marked the file damaged from byte
19,456, where the alternatives diverged. Foundling has no original hashes
during recovery. These layouts guided development. They do not measure
performance on unrelated cards or arbitrary fragment sizes.

**Moving the cuts.** With the recovery code fixed, we took two public
JPEGs and the spreadsheet `D3.xlsx` and varied the first two lengths.
Each pair was tested in all three physical orders that require three
runs. The final piece held the remaining bytes. This is a separate
sensitivity check on the same file families. It adds no credit to the
NIST score.

| First and second lengths in 512-byte sectors | `216d887` | Three-run search |
|---|---:|---:|
| 8 and 8 | 0/9 | 9/9 |
| 10 and 11 | 0/9 | 9/9 |
| 8 and 13 | 0/9 | 1/9 |
| 17 and 6 | 0/9 | 2/9 |
| **Total exact** | **0/36** | **21/36** |

All 21 results marked `full` matched. Four other outputs were damaged
and eleven had no result at the original offset. Large differences
between the first two allocations remain difficult for the bounded search.

### All eligible instances

| NIST group | `4b48b64` | `216d887` | Three-run search | Eligible |
|---|---:|---:|---:|---:|
| L0, single run | 23 | 25 | 27 | 30 |
| L1, adjacent pieces | 23 | 25 | 27 | 30 |
| L2, reordered pieces | 0 | 6 | 20 | 30 |
| L4, nested | 11 | 27 | 28 | 35 |
| L5, alternating | 1 | 2 | 17 | 38 |

| File family | `4b48b64` | `216d887` | Three-run search | Eligible |
|---|---:|---:|---:|---:|
| Documents | 10 | 25 | 33 | 40 |
| Video | 15 | 21 | 26 | 32 |
| Graphics | 15 | 17 | 21 | 32 |
| Archives | 16 | 20 | 28 | 40 |
| Audio | 2 | 2 | 11 | 19 |

The 30 L3 missing-fragment cases and one L4 audio layout fail the
original-byte check. The runner excludes them from the denominator and
keeps them in the review of completeness claims. The reference table
normalizes some names. It assigns L1 document sector 13101 to `D1.pdf`,
L4 archive sector 37843 to `arc2.bz2`, corrects L2 video sector 90721 to
90271 and L5 archive sectors 52217 and 52829 to 52047 and 52782.
The original hashes verify those changes. In `originals.csv`, each layout
is a list of `starting-sector+byte-count` pairs using 512-byte sectors.

**Completeness claims.** At known starts, nine of the 64 outputs called
`full` by `4b48b64` differed from the originals. All 46 such outputs in
`216d887` and all 59 in the three-run build matched. Five more `full`
outputs started elsewhere, including embedded photos and thumbnails,
so they remain ungraded. Of the 119 exact copies, 55 were unverified
and five were marked damaged. An intact-only filter can hide good copies.

**Partial media.** At known starts, 19 audio, video or graphic outputs
differed from the originals, including missing-fragment controls. With
FFmpeg 9.1, the first decoded frame matched for six videos and seven
audio files. Five pictures decoded to different pixels and one gave no
frame. This tests only the beginning of a recording. Opening or repairing
a partial copy earns no exact-match credit.

**Controlled JPEG layouts.** Two public baseline JPEGs without restart
markers were placed in ten layouts each. These include continuous data,
forward and backward gaps, a 10 MiB jump, three pieces, another partial
photo, zeros, repeated bytes and seeded random fill. Exact matches rose
from 8/20 to 20/20 in the first round and stayed at 20/20 in the second.
This is a sensitivity check on two files. Its result does not generalize
to arbitrary three-piece photos.

## Deleted files

The [NIST deleted-file tests](https://cfreds-archive.nist.gov/dfr-test-images.html)
use embedded file and block labels. We checked all 35 returned text files
on 12 images. The 14 marked `full` all had consistent tags, seven each on
NTFS and exFAT. Four mixed FAT16 files that previously passed as `full`
were marked unverified. Six other unverified files had consistent tags.
Tags check order and ownership of returned blocks. They cannot establish
whole-file equality or the number of missing files.

## Held-out filesystem images

We set aside four Digital Forensics Tool Testing images until the recovery
code was fixed for the final run. Each input is pinned by SHA-256. Published
MD5 values are used only to compare test payloads. A saved file can
satisfy at most one reference. Paths are scored separately, allowing a
deleted FAT initial to appear as `_`.

| Public image | Exact payloads | Exact with matching path | Misses |
|---|---:|---:|---|
| [6, FAT](https://dftt.sourceforge.net/test6/index.html) | 3/6 | 2 | Three fragmented files |
| [7, NTFS](https://dftt.sourceforge.net/test7/index.html) | 8/9 | 7 | One alternate data stream |
| [11, damaged FAT](https://dftt.sourceforge.net/test11/index.html) | 12/15 | 0 | A WAV, a JPEG and a MOV |
| [12, damaged ext2](https://dftt.sourceforge.net/test12/index.html) | 10/10 | 8 | None |

Images 6 and 7 use deleted-file recovery alone. Images 11 and 12 include
allocated files in the references, so the runner uses `--all --carve`.
The 12 matches on image 11 came from content search. On image 12 the
filesystem reader returned eight live and two deleted files. The combined
33/40 includes those eight live files. Images 11 and 12 came from USB
flash drives. No physical camera card, failed drive or live recorder
was tested.

## Resource use and repeated outputs

The following totals come from local runs with warm caches, diagnostic
logging and other tests running in the background. The scan and recovery
commands each perform a search. Peak memory is the largest resident set
of any one child process in the group. Logical reads count successful
requests to the source after opening it. They include repeated reads and
exclude the runner's own hash checks. Physical disk traffic can differ.

| Image set | Command | Elapsed | Peak MiB | Logical MiB read |
|---|---|---:|---:|---:|
| NIST carving, `216d887` | scan | 38.42 s | 96.3 | 4,306.9 |
| NIST carving, `216d887` | recover | 38.00 s | 98.2 | 4,713.2 |
| NIST carving, three-run | scan | 41.10 s | 114.6 | 4,666.2 |
| NIST carving, three-run | recover | 40.95 s | 103.7 | 5,133.0 |
| NIST deleted files | scan | 1.28 s | 26.6 | 3,745.0 |
| NIST deleted files | recover | 1.28 s | 24.7 | 3,749.1 |
| Held-out images | scan | 0.86 s | 69.4 | 477.0 |
| Held-out images | recover | 0.86 s | 60.7 | 489.2 |

The 30 carving images contained 1,260 MiB. Logical reads grew by about
8% for scanning and 9% for recovery. The three-run build saved 205 outputs
with five repeated payloads within images, all at distinct reference
locations. The earlier run saved 216 outputs with 19 repeated payloads,
15 of them outside the listed starts. Neither other image set produced
duplicate payloads within an image in the first round. These results do
not measure the speed of a release build or a failing storage device.

## Reproduce locally

Use Python 3.11 or newer. The runner works offline. Prepare a directory
of regular files from the sources above. It refuses symlink inputs, missing
fixtures, wrong hashes and existing output directories. It never mounts
an image or needs administrator privileges.

- For `carve` and `dfr`, decompress the selected `.dd.bz2` files in the
  [image list](../tools/compare/public/images.csv) to their listed `.dd`
  names. Use the NIST [carving images](https://cfreds-archive.nist.gov/FileCarving/Images/)
  and [deleted-file images](https://cfreds-archive.nist.gov/dfr-images/).
- For `jpeg` and `recut`, use `02010026.jpg` and `09260002.jpg` from the
  [NIST graphics](https://cfreds-archive.nist.gov/FileCarving/TestFiles/Graphic/).
  For `recut` also include `L0_Documents.dd` from the carving images.
- For `dftt`, extract the raw image from each of the four archives linked
  above. Name the files `6.dd`, `7.dd`, `11.dd` and `12.dd`.

From the workspace root, set `images` to the input directory. Choose one
suite at a time and a fresh output directory for each run.

```sh
cargo build -p foundling-cli
uv run --no-project python -B -m unittest discover -s tools/compare
images=/path/to/public-images
suite=carve
uv run --no-project python -B tools/compare/public.py --suite "$suite" \
  --images "$images" --out "target/public-$suite" --binary target/debug/foundling
```

The Rust regressions use original bytes from the public L0 images. They
also try different cuts, flipped bytes, a missing read, a short final
round and ambiguous joins. They skip when the directory is unset.

```sh
FOUNDLING_CFREDS_DIR="$images" cargo test -p foundling-carve --test three_runs
```

Each benchmark run writes `results.json` with per-instance outcomes and metrics,
along with the CLI reports, logs and saved files. Process peak memory is
reported on macOS and Linux. Per-command times exclude the runner's own
hash checks. Per-image elapsed time also includes checking saved outputs.

For the optional first-frame test, put the NIST graphic, audio and video
originals in one directory and put FFmpeg on the command path. The script
checks both input hashes, decodes locally and saves `frames.json`. It
opens no player and sends no audio to the speakers.

```sh
uv run --no-project python -B tools/compare/first_frame.py --run target/public-carve \
  --originals /path/to/originals
```

The separate `score.py` grader for the generated comparison scenarios
now matches names and folders against the intended original when checking
claims. It counts repeated 512-byte blocks with multiplicity and includes
the final short block. Block coverage is only an upper bound, since a file
may contain the right blocks in the wrong order. Historical figures in
[the comparison](comparison.md) have not been recomputed.
