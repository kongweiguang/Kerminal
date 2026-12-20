<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `zed-xim` `0.4.0-zed` crate (Zed fork of `xim-rs`).

- Upstream repository: <https://github.com/Riey/xim-rs>
- Registry package checksum from the frozen workspace lockfile: `0c0b46ed118eba34d9ba53d94ddc0b665e0e06a2cf874cfa2dd5dec278148642`
- Package license: MIT; the upstream `LICENSE` file is retained unchanged.

The local patch handles `xim_ctext::compound_text_to_utf8` errors without
panicking in `ResetIcReply`, `Commit`, and `PreeditDraw`: it logs a warning and
skips undecodable text. It also preserves `Request::SyncReply` for synchronous
`Commit` events, including decode/handler errors and the `Keysym`/`Both`
variants. An empty `[workspace]` table keeps this vendored crate's locked
builds independent of the enclosing workspace.
