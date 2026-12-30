<!-- @author kongweiguang -->

# Vendored source

This directory starts from the published `zed-xim` `0.3.0` crate (Zed fork of `xim-rs`, required by `gpui_platform_linux 0.3.0`).

- Upstream repository: <https://github.com/zed-industries/xim-rs> (fork of <https://github.com/Riey/xim-rs>)
- Crate version: `zed-xim 0.3.0`
- Package license: MIT; the upstream `LICENSE` file is retained unchanged.

The local patches keep the public API and `no_std` + `alloc` compatibility while:

- Handling `xim_ctext::compound_text_to_utf8` errors without panicking in `ResetIcReply`, `Commit`, and `PreeditDraw`, logging a warning and skipping undecodable text.
- Propagating `ResetIcReply` handler errors and centralizing synchronous completion for `Commit` and `ForwardEvent`. Synchronous events always attempt `Request::SyncReply`, double errors are logged without replacing the handler error, `Both` dispatches non-empty text, and empty `Both` text warns and still completes synchronously.
- Adding panic-free 20-byte `client_message_frames` framing and the `XIM_MOREDATA` atom. The x11rb and Xlib transports send multi-frame client messages, the x11rb server advertises transport size 20 in its XCONNECT reply, and Xlib reads its fixed five-long client message data without an unwrap.

An empty `[workspace]` table keeps this vendored crate's locked builds independent of the enclosing workspace.
