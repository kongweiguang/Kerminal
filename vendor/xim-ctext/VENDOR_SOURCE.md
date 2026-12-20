<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `xim-ctext` 0.3.0 crate.

- Upstream repository: <https://github.com/Riey/xim-rs>
- Registry package checksum from the frozen workspace lockfile: `2ac61a7062c40f3c37b6e82eeeef835d5cc7824b632a72784a89b3963c33284c`
- Package license: MIT; no standalone LICENSE file is shipped in the registry tarball, so attribution is retained in `Cargo.toml` and `README.md`.

The local patch replaces the single-prefix decoder with a panic-free,
multi-segment X11 Compound Text state machine. It supports UTF-8, ASCII,
GB2312, JIS X 0208, KS X 1001, and common ISO-8859 GR sets, while rejecting
extended, truncated, malformed, and unsupported sequences without panicking or
silently inserting replacement characters. The public API and UTF-8 encoder
remain unchanged. An empty `[workspace]` table keeps this vendored crate's
locked builds independent of the enclosing workspace.

When no ESC is present, failed bare UTF-8 decoding falls back to the initial
ASCII/Latin-1 Compound Text state. GL `0x20` is always treated as ASCII space,
and the 3-byte `ESC $ A`, `ESC $ B`, and `ESC $ @` G0 designations are accepted
alongside the existing 4-byte forms.

For ISO-8859-9, the decoder uses `encoding_rs::WINDOWS_1254` because
`encoding_rs` does not export `ISO_8859_9`; the two mappings are identical for
the accepted GR range `0xA0..=0xFF`.
