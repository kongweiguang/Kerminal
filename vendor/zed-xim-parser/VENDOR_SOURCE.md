<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `zed-xim-parser` `0.3.0` crate (used by `gpui_platform_linux 0.3.0` via `zed-xim 0.3.0`).

- Upstream repository: <https://github.com/zed-industries/xim-rs> (fork of <https://github.com/Riey/xim-rs>)
- Crate version: `zed-xim-parser 0.3.0`
- Package license: MIT; the registry crate does not include a standalone `LICENSE` file.

The local patch fixes the inverted `syncronous` flag checks in `CommitData::read` for `Chars` (`ty == 3`) and `Keysym` (`ty == 5`), matching the XIM wire specification and `CommitData::write`. An empty `[workspace]` table keeps this vendored crate's locked builds independent of the enclosing workspace.
