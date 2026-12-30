<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `zed-xim-ctext` `0.3.0` crate (used by `gpui_platform_linux 0.3.0` via `zed-xim 0.3.0`).

- Upstream repository: <https://github.com/zed-industries/xim-rs> (fork of <https://github.com/Riey/xim-rs>)
- Crate version: `zed-xim-ctext 0.3.0`
- Package license: MIT; no standalone LICENSE file is shipped in the registry tarball, so attribution is retained in `Cargo.toml` and `README.md`.

The local patch replaces the decoder with a panic-free, multi-segment X11 Compound Text state machine. It supports UTF-8, ASCII, GB2312, JIS X 0208, KS X 1001, and common ISO-8859 GR sets, while rejecting extended, truncated, malformed, and unsupported sequences without panicking or silently inserting replacement characters. The public API and UTF-8 encoder remain unchanged. An empty `[workspace]` table keeps this vendored crate's locked builds independent of the enclosing workspace.

When no ESC is present, failed bare UTF-8 decoding falls back to the initial ASCII/Latin-1 Compound Text state. GL `0x20` is always treated as ASCII space, and the 3-byte `ESC $ A`, `ESC $ B`, and `ESC $ @` G0 designations are accepted alongside the existing 4-byte forms.

For ISO-8859-9, the decoder uses `encoding_rs::WINDOWS_1254` because `encoding_rs` does not export `ISO_8859_9`; the two mappings are identical for the accepted GR range `0xA0..=0xFF`.
