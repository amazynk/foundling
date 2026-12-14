# Vendored crates

- `i-slint-backend-winit` 1.18.1 (Slint Royalty-free 2.0 in the desktop app,
  GPL-3.0-only for standalone redistribution, see its `LICENSES`): identical to the crates.io release except `frame_throttle.rs`,
  which ignores a reported refresh rate below 1 Hz instead of dividing by zero.
  Windows reports 0 for some virtual and remote displays, which crashed the
  app at start. Remove this and the `[patch.crates-io]` entry in the workspace
  `Cargo.toml` once a Slint release includes a fix.
- `compcol` 0.6.11 (MIT): the LZX, Quantum, Brotli, PPMd and RAR decoders
  that `foundling-carve` uses (and `foundling-testkit`'s Brotli encoder),
  cut down to those modules, with binal's local patches and Foundling's own
  fixes, all listed in `compcol/BINAL_PATCHES.md`. It is a path dependency,
  not a `[patch.crates-io]` entry. See `docs/THIRD-PARTY.md`.
