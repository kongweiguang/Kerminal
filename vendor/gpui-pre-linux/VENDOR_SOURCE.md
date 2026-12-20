<!-- @author kongweiguang -->

# Vendored source

`gpui-pre-linux` 0.3.14 is copied from the resolved Cargo registry source at
`gpui-pre-linux-0.3.14`. Its package metadata identifies the upstream Zed
snapshot as commit `f126950f9d3b62666f97437ae5d4ccac2272c4db`:

- Upstream: https://github.com/zed-industries/zed
- Crate version: `gpui-pre-linux 0.3.14`
- Upstream source commit: `f126950f9d3b62666f97437ae5d4ccac2272c4db`
- License: Apache-2.0; see `LICENSE-APACHE`

The local patch covers Linux X11/Wayland IME focus ownership, Wayland
`done(serial)` routing, MIME-accurate Wayland clipboard reads and writes, and
reversible visibility for live XDG toplevels. Wayland clipboard sources only
advertise formats present in the item. Text MIME requests receive text bytes;
image requests receive the original encoded bytes from the matching image
entry (including `image/png`) without re-encoding or per-request image copies.
The calloop writer owns the request fd and shared image item until completion,
peer closure, write failure, or source removal. The visibility path uses a
null-buffer commit to unmap, replays role metadata after remap, waits for
configure/ack before submitting a buffer, and reports visible only after the
first successful frame. Previously visible child toplevels are restored after
the parent frame if they remain registered; XDG popups are left to their close
lifecycle. Delayed activation requests after remap follow the 0.3.14
`Dispatch<XdgActivationTokenV1, PendingActivation>` token user-data flow with
`activation_context()`. Pure state regressions are maintained in
`tests/wayland_visibility.rs` and `tests/wayland_clipboard.rs`, included by the
backend's test modules.

On X11, the connection requests XKB detectable auto-repeat and reports repeated
presses as held keys. Servers without the flag use the legacy synthetic
release/press pairing. The backend retains real releases and carries the repeat
flag through XIM forwarding when the returned event matches. Smooth scroll
valuators seed missing baselines from `XIQueryDevice` without overwriting valid
event-stream samples and fall back to `POINTER_EMULATED` buttons only when no
matching nonzero axis delta was dispatched (using the 0.3.14
`PlatformInput::Scroll` / `ScrollEvent` with `ScrollSource::Pointer`). Window
creation prefers a 24-bit opaque visual when `_NET_WM_CM_S<screen>` confirms no
compositor is present, and `X11Window` implements `supports_visibility_control`
and `set_window_visibility` via `map_window` / `unmap_window`.
The XIM patch applies incremental preedit draws by character index, handles
`PreeditDone`, and clears stale preedit/composing state on reset, disconnect,
and error teardown.

Protocol behavior was checked against `wayland-protocols` `xdg-shell.xml` and
upstream `gpui-pre-linux 0.3.14`. The original crate manifest, source files,
and license are retained.

> Note: Upgraded and rebased in a Windows environment; Linux (Wayland/X11)
> native compilation, unit tests, and desktop interaction have not yet been
> verified on a Linux host.
