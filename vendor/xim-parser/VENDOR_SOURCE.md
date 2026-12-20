<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `xim-parser` `0.2.2` crate.

- Upstream repository: <https://github.com/Riey/xim-rs>
- Registry package checksum from the frozen workspace lockfile: `5dcee45f89572d5a65180af3a84e7ddb24f5ea690a6d3aa9de231281544dd7b7`
- Package license: MIT; the registry crate does not include a standalone `LICENSE` file.

The local patch fixes the inverted `syncronous` flag checks in
`CommitData::read` for `Chars` (`ty == 3`) and `Keysym` (`ty == 5`), matching
the XIM wire specification and `CommitData::write`. An empty `[workspace]`
table keeps this vendored crate's locked builds independent of the enclosing
workspace.
