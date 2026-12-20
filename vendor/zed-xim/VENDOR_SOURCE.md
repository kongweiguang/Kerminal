<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `zed-xim` `0.4.0-zed` crate (Zed fork of `xim-rs`).

- Upstream repository: <https://github.com/Riey/xim-rs>
- Registry package checksum from the frozen workspace lockfile: `0c0b46ed118eba34d9ba53d94ddc0b665e0e06a2cf874cfa2dd5dec278148642`
- Package license: MIT; the upstream `LICENSE` file is retained unchanged.

The local patches keep the public API and `no_std` + `alloc` compatibility while:

- Handling `xim_ctext::compound_text_to_utf8` errors without panicking in
  `ResetIcReply`, `Commit`, and `PreeditDraw`, logging a warning and skipping
  undecodable text.
- Propagating `ResetIcReply` handler errors and centralizing synchronous
  completion for `Commit` and `ForwardEvent`. Synchronous events always attempt
  `Request::SyncReply`, double errors are logged without replacing the handler
  error, `Both` dispatches non-empty text, and empty `Both` text warns and still
  completes synchronously.
- Adding panic-free 20-byte `client_message_frames` framing and the
  `XIM_MOREDATA` atom. The x11rb and Xlib transports send multi-frame client
  messages, the x11rb server advertises transport size 20 in its XCONNECT reply,
  and Xlib reads its fixed five-long client message data without an unwrap.

An empty `[workspace]` table keeps this vendored crate's locked builds
independent of the enclosing workspace.
