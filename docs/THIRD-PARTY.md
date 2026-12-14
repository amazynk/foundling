# Third-party code in Foundling

Foundling’s own code is licensed under the MIT License. The third-party code,
assets and test fixtures below retain their own licences. The distributed
packages include these notices and the dependency licences in
`THIRD-PARTY-LICENSES.md`.

## binal (disk image readers and file format parsers)

The format readers in `crates/foundling-container` (VHD, VHDX, VMDK, QCOW2,
QCOW, QED, VDI, Parallels, EWF/E01/Ex01, AFF, AFF4, UDIF/DMG, Apple sparse
images, split raw images) and its ADC decoder and LZFSE framing check are
adapted from binal, which is dual-licensed MIT OR Apache-2.0.

Several carving formats in `crates/foundling-carve/src/formats` follow the
structural checks of binal's media parsers (rewritten for carving from a
stream, without binal's types or `unsafe`), and say so in their headers:
`gif.rs` (`media/gif_content.rs`), `bmp.rs` (`bmp_content.rs`), `jp2.rs`
(`jpeg2000_content.rs`, `jpeg_xl_content.rs`), `icon.rs`
(`icns_content.rs`), `mpegts.rs` (`mpeg_ts_content.rs`), `mpegps.rs`
(`mpeg_ps_content.rs`), `asf.rs` (`asf_content.rs`), `flv.rs`
(`flv_content.rs`), `ogg.rs` (`ogg_content.rs`), `aiff.rs`
(`aiff_content.rs`), `adts.rs` (`aac_content.rs`), `ape.rs`
(`monkeys_audio_content.rs`), `wavpack.rs` (`wavpack_content.rs`),
`midi.rs` (`smf_content.rs`), `dsd.rs` (`dsd_content.rs`), `swf.rs`
(`swf_content.rs`) and `pnm.rs` (`netpbm_content.rs`). So do the
document, archive, mail and database formats: `gzip.rs`
(`compression/gzip_content.rs`), `bzip2.rs` (`compression/bzip2_content.rs`),
`xz.rs` (`compression/xz_content.rs`), `tar.rs` (`archive/tar_content.rs`),
`sevenzip.rs` (`archive/sevenzip_content.rs`, corrected: 7z's "defined"
vectors are packed bits, which binal reads as a byte per item), `rar.rs`
(`archive/rar_content.rs`, `archive/rar4_content.rs`,
`archive/rar13_content.rs`, `archive/rar5_header_metadata.rs`: header
layouts and CRCs, the RAR 1.3 header walk, solid groups, split parts'
packed CRCs, member checks; see also "RAR decoders" below), `cab.rs`
(`archive/cab_content.rs`), `pst.rs` (`mail/outlook_pst.rs`), `dbx.rs`
(`mail/outlook_express_dbx.rs`), `access.rs`
(`database/access_content.rs`), `wordperfect.rs`
(`document/wordperfect_content.rs`), `keepass.rs`
(`credentials/kdbx_header.rs`, `credentials/kdb_header.rs`), `djvu.rs`
(`ebook/djvu.rs`) and `mobi.rs` (`ebook/mobipocket.rs`).

The third batch's formats were written from the formats' public
specifications, with binal's parsers as the reference for their checks
(named in each file's header): `font.rs` (`media/font_content.rs`),
`metafile.rs` (`media/wmf_emf_content.rs`), `icc.rs`
(`media/icc_profile.rs`), `dicom.rs` (`scientific/dicom_content.rs`),
`exe.rs` (`executable/pe`, `executable/elf`, `executable/macho`),
`keys.rs` (`security/certificate_content.rs`, `openssh_private_key.rs`,
`putty_ppk.rs`, `openpgp_packets.rs`), `postscript.rs`
(`media/eps_content.rs`), `chm.rs` (`ebook/chm.rs`), `emlx.rs`
(`mail/emlx.rs`; Foundling also accepts a space-padded length line and no
line break before the property list), `ar.rs` (`archive/ar.rs`), `rpm.rs`
(`archive/rpm_content.rs`), `wim.rs` (`archive/wim_content.rs`),
`oldarc.rs` (`archive/arj_content.rs`, `lha_content.rs`,
`stuffit_content.rs`, `stuffit5_content.rs`), `compress.rs`
(`compression/zstd_content.rs`, `lz4_frame_content.rs`,
`lzop_content.rs`), `misc.rs` (`network/pcap_content.rs`,
`pcapng_content.rs`, `scientific/fits.rs`,
`serialization/matlab_mat_v5.rs`) and `xcf.rs` (`media/xcf_content.rs`).

Not adapted from anything: the LZMA, LZMA2, bzip2, Deflate, Deflate64 and
MSZIP decoders, the PPMd variant H and I decoders, BCJ2, the branch
converters (x86, ARM, ARM-Thumb, ARM64, PowerPC, SPARC, IA-64, RISC-V) and
the delta filter in `crates/foundling-carve/src/decomp`, and the matching
test encoders in `crates/foundling-testkit/src/compress.rs`, were written
from the published descriptions (the LZMA SDK's `lzma-specification.txt`,
which is in the public domain, the `.xz` file format specification, bzip2's
documented format, RFC 1951, PKWARE's APPNOTE, Shkarin's PPMd papers and
7-Zip's method notes); no code of the LZMA SDK, XZ Utils, bzip2 or binal
was copied. binal itself decodes these with
crates, not its own code.

Cabinet folders: `crates/foundling-carve/src/decomp/cab.rs` drives
compcol's LZX and Quantum decoders the way binal's
`archive/cab_content.rs` does (MIT OR Apache-2.0): the LZX stream framed
with compcol's 5-byte header and word-aligned with `align_cab_frame` after
each whole 32 KiB frame, a `0xFF` frame trailer handed to the Quantum
decoder after each data block, and the validity rules for a Quantum
folder's `typeCompress` (level 1–7, window 10–21, reserved bits clear).
The rest (decoding block by block with a bounded look-ahead into the next
block, exact sizes per block, MSZIP with history carried across blocks in
`decomp/inflate.rs`) is Foundling's own, from [MS-MCI] and the cabinet
SDK's format descriptions. The testkit's LZX and MSZIP compressors
(`crates/foundling-testkit/src/cabpack.rs`) were written from Microsoft's
[MS-PATCH] and LZX format documents only, apart from compcol's decoder.

Foundling uses binal under the MIT licence:

```
MIT License

Copyright (c) 2026 the binal authors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## compcol (LZX, Quantum, Brotli, PPMd and RAR decoders)

`vendor/compcol` is a subset of compcol
(<https://github.com/KarpelesLab/compcol>, version 0.6.11, MIT licence,
Copyright (c) 2026 Karpeles Lab Inc.), as binal vendors it with its local
patches (`vendor/compcol/BINAL_PATCHES.md`: the LZX decoder keeps a partial
32 KiB E8 frame between input slices and can be told where a CAB data
block ends). Only the modules Foundling uses are kept (`lzx`, `quantum`,
`brotli`, `ppmd` for RAR 3, `rar3` with `rar_filters`, `rar5`, and the crate's traits, errors and helpers); `src/lib.rs` and
`Cargo.toml` were cut down to them. Foundling fixed five things in the LZX
decoder (listed in `BINAL_PATCHES.md`: a match ending a 32 KiB frame, the
E8 translation's position and its use in uncompressed blocks, the padding
before an uncompressed block, and a short code read near the end of the
input) and
one in the Brotli decoder (a short distance code that names a dictionary
word was pushed into the distance ring); the rest of the code is unchanged. It
is `#![forbid(unsafe_code)]` and `no_std`. `foundling-carve` uses it as a
path dependency, through small adapters in `crates/foundling-carve/src/decomp`
that bound its output and window and report where its input ended.

Provenance, as compcol's own notes give it: its RAR decoders were written
without RARLAB's unRAR source (whose licence forbids reuse); its RAR 1.5
and RAR 3 decoders (only RAR 3's is kept here; Foundling decodes RAR 1.5
with rars, below) consulted LGPL-licensed code for the algorithms'
structure, its PPMd (which RAR 3 uses) is a safe-Rust port of the LZMA
SDK's public-domain `Ppmd7.c`, and its Quantum tables mirror libmspack's (LGPL-2.1-or-later).
Brotli's
static dictionary (`brotli/dictionary.bin`) is the one RFC 7932 publishes
(IETF Trust; code components under the simplified BSD licence).

```
MIT License

Copyright (c) 2026 Karpeles Lab Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## compcol's Brotli (WOFF2 fonts)

Brotli streams (WOFF2 fonts' tables) are decoded by the vendored compcol's
Brotli decoder (`vendor/compcol/src/brotli`, MIT,
<https://github.com/KarpelesLab/compcol> 0.6.11), behind an adapter in
`crates/foundling-carve/src/decomp/brotli.rs`; the testkit builds its WOFF2
test fonts with compcol's Brotli encoder. compcol's static dictionary
(`dictionary.bin`) was compared with RFC 7932's Appendix A and is the same
122,784 bytes (CRC-32 0x5136cb04).

## RFC 7932 (Brotli)

The Brotli tests (`crates/foundling-carve/tests/brotli.rs`) carry tables
taken from RFC 7932 (the dictionary's NDBITS of Appendix A, the word
transforms of Appendix B, the Ferment function of section 8) and streams
built from its sections. RFC 7932 is Copyright (c) 2016 IETF Trust and the
persons identified as the document authors (Jyrki Alakuijala, Zoltan
Szabadka); code components extracted from it are available under the
Simplified BSD License, as described in the Trust Legal Provisions
(<https://trustee.ietf.org/license-info>):

```
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

- Redistributions of source code must retain the above copyright notice,
  this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright notice,
  this list of conditions and the following disclaimer in the documentation
  and/or other materials provided with the distribution.
- Neither the name of Internet Society, IETF or IETF Trust, nor the names of
  specific contributors, may be used to endorse or promote products derived
  from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.
```

## RAR decoders

`crates/foundling-carve/src/decomp/rar.rs` adapts these decoders to the
carver's bounded, nothing-kept decoding; `formats/rar.rs` uses it to check
RAR members by their content.

- **compcol**'s `rar3` (RAR 2.9 to 4.x: LZ, PPMd, and the RAR VM's standard
  filters, recognised by their bytecode and run natively, in
  `rar_filters.rs` and `rar3/filters.rs`) and `rar5` decoders, used as they
  are from `vendor/compcol` (MIT, <https://github.com/KarpelesLab/compcol>
  0.6.11, binal's local patches in `vendor/compcol/BINAL_PATCHES.md` touch
  only LZX). Per their own notes they were written without RARLAB's unRAR
  source, whose licence forbids reusing it to rebuild the compression
  algorithm: `rar5` from libarchive's RAR 5 reader (BSD) as a description,
  no code copied; `rar3` with libarchive's reader (BSD) and the
  algorithmic structure of The Unarchiver's `XADRARHandle.m` and unarr's
  `uncompress-rar.c` (both LGPL) as references,
  no code copied. Its `rar1` decoder can't decode (it lacks RAR 1.x's
  static tables) and its `rar2` decoder keeps no solid history and holds
  any member whole, so neither is used.
- **rars** 0.10.0 (Apache-2.0, <https://github.com/bitplane/rars>), a
  crates.io dependency without its default features (no encoders, crypto
  or threads), for RAR 1.3's and 1.5's Unpack15 and RAR 2.x's Unpack20
  decoders, called through their public `codec` API. Which bytes RAR 1.5
  to 2.9 leave out of a header's CRC (an old-style comment inside the main
  or a file header), and that old authenticity blocks carry CRCs that
  don't match, follow its `rar15_40.rs`; RAR 1.3's 16-bit rolling member
  checksum follows its `rar13.rs`. The test kit
  (`crates/foundling-testkit/src/rar.rs`) uses its archive writer (with its
  `write` and `encryption` features) to build test archives of every RAR
  generation. Several BLAKE2sp test vectors in
  `decomp/blake2sp.rs` come from its tests.
- BLAKE2sp (`decomp/blake2sp.rs`) was written from RFC 7693 and the BLAKE2
  paper's description of the parallel tree, not from any code.

## HFS+ Unicode 3.2 tables (`foundling-hfs`, `foundling-testkit`)

- `crates/foundling-hfs/src/nfc.rs` holds the Unicode 3.2 NFC composition
  table (Unicode License V3), adapted from binal's
  `src/formats/filesystem/hfsplus_unicode_3_2.rs` (MIT OR Apache-2.0).
- `crates/foundling-testkit/src/hfs_fold.rs` holds the HFS+ `FastUnicodeCompare`
  case-folding table, adapted from binal's
  `src/formats/filesystem/hfsplus_unicode.rs` (MIT OR Apache-2.0) and
  `netztronaut/go-hfsplus` (MIT) / Unicode 3.2 (Unicode License V3).

## Atkinson Hyperlegible font (`foundling-gui`)

`crates/foundling-gui/fonts/AtkinsonHyperlegible-Regular.ttf` and
`AtkinsonHyperlegible-Bold.ttf` are embedded in the desktop app
(`crates/foundling-gui/ui/theme.slint`). Copyright 2020 Braille Institute of
America, Inc., licensed under the SIL Open Font License 1.1
(`crates/foundling-gui/fonts/OFL.txt`).

## Slint

Foundling uses Slint 1.18.1 by SixtyFPS GmbH under the Slint Royalty-free
Desktop, Mobile, and Web Applications License 2.0. **Help → About Foundling**
displays the `AboutSlint` widget. The full terms are included in
`vendor/i-slint-backend-winit/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md`.

The vendored `i-slint-backend-winit` retains Slint’s licences, including
GPL-3.0-only for standalone redistribution. The patch in `frame_throttle.rs`
ignores display refresh rates below 1 Hz. See `vendor/README.md`.

## Desktop links and application icons

The desktop handoff follows the Zynk integration in Haul. The Zynk,
Specular, Pagebara and Baler icons are from Haul. The Dozed and Discord
icons are from Pagebara. Haul supplies its own app icon.
The Discord mark identifies the Discord community link. Product names
and marks belong to their respective owners.

Haul and Pagebara provide the following licence.

```
MIT License

Copyright (c) 2026 The Haul authors
Copyright (c) 2026 The Pagebara authors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Test data (not shipped)

Some container tests read the public ewfprobe test corpus
(<https://github.com/abrignoni/ewfprobe>, `tests/fixtures`, MIT licence,
Copyright (c) 2026 Alexis Brignoni) from the folder named by
`FOUNDLING_CONTAINER_SAMPLES`. None of it is in this repository.

Some HFS+ tests (`crates/foundling-hfs/tests/samples.rs`,
`crates/foundling-engine/tests/mac_samples.rs`) read sample volumes from
`netztronaut/go-hfsplus` (`testdata/images`, MIT licence) when
`FOUNDLING_HFS_SAMPLES` is set. None of them are in this repository.

The carving test `sample_cabinets_are_whole` checks every cabinet in the
folder named by `FOUNDLING_CAB_SAMPLES`, if it is set (for example
libmspack's test cabinet `mszip_lzx_qtm.cab`, used as data only). None of
them are in this repository.

The BitLocker tests read volumes encrypted by Windows from cryptsetup's test
suite (<https://gitlab.com/cryptsetup/cryptsetup>, GPL-2.0-or-later). These
are in this repository, reduced to their non-zero runs, in
`crates/foundling-crypt/tests/data/bitlk` with cryptsetup's `images.conf`;
its `README.md` says where they come from.
