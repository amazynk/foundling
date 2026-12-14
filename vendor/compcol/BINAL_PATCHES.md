# Local patches

This is the MIT-licensed `compcol` 0.6.11 source release, vendored because
the CAB container needs to signal an LZX 32-KiB frame boundary to the codec.
The upstream public streaming API does not expose that state transition.

The local LZX changes are narrowly scoped to framed streaming. The decoder now
retains a partial 32-KiB E8 frame when an input slice ends, instead of draining
and clearing it early; `align_cab_frame` validates that a full frame has been
drained, aligns the LZX word stream, and reports whether it consumed one
look-ahead byte. binal's CAB code calls it only at checked output-frame
boundaries after all CFDATA checksums and lengths have been validated.
Foundling's (`crates/foundling-carve/src/decomp/cab.rs`) calls it at the end
of every data block but the last, once the block's sizes check out; block
checksums are compared separately (`formats/cab.rs`). Beyond binal's LZX
changes above and Foundling's LZX + Brotli fixes below, other codecs are
unchanged.

Upstream: <https://github.com/KarpelesLab/compcol>.

# Foundling's patches

Five fixes to the LZX decoder (`src/lzx/decoder.rs` and `src/lzx/huffman.rs`),
found checking CAB LZX streams against [MS-PATCH]:

- A match that ends exactly on a 32 KiB frame boundary now ends the frame
  (`yield_progress!` before the next main-tree symbol), so the next symbol
  is read only after the CAB frame's word alignment. Before, every frame
  after one ending in a match was misread.
- The E8 call translation counts `current_pointer` from the 0xE8 byte
  itself ([MS-PATCH] 2.2.2), not the byte after it.
- An uncompressed block's header is followed by 1 to 16 bits of padding
  ([MS-PATCH] 2.3.2.1, and the cabinet SDK's LZX description): a header
  that ends on a 16-bit boundary is followed by a whole zero word, which
  was not skipped.
- A Huffman code that is whole in fewer bits than the tree's longest code
  is decoded at once (`src/lzx/huffman.rs`), instead of waiting for bits
  past the end of the folder that never come.
- A frame that fills up inside an uncompressed block has its E8
  translation undone too (it was handed on untranslated).

And one to the Brotli decoder (`src/brotli/mod.rs`): a short distance code
(1 to 15) whose distance turns out to be a static-dictionary reference is
no longer pushed into the distance ring (RFC 7932 §4 pushes only
back-references); the caller now pushes it, as it does the other codes.
