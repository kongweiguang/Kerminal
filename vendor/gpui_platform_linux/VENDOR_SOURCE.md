<!-- @author kongweiguang -->

# Vendored source

`gpui_platform_linux 0.3.0` is copied from the resolved Cargo registry source at
`gpui_platform_linux-0.3.0`. Its package metadata identifies the upstream
`zed-industries/gpui` release commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`:

- Upstream: https://github.com/zed-industries/gpui
- Crate version: `gpui_platform_linux 0.3.0`
- Upstream source commit: `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`
- Source path: `crates/gpui_platform_linux`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.0

- **Wayland IME focus ownership & `Done(serial)` routing**
  (`src/linux/wayland/ime.rs`, `src/linux/wayland/client.rs`, `src/linux/wayland/window.rs`):
  Binds `zwp_text_input_v3` `Done(serial)` batches to the focus epoch recorded
  when `commit` was sent, preserving `gpui_platform_linux 0.3.0`'s preedit
  cursor `Range<usize>` in `ImeInput::SetMarkedText`.
- **MIME-accurate Wayland clipboard** (`src/linux/wayland/clipboard.rs`, `tests/wayland_clipboard.rs`):
  Advertises only present formats and streams original encoded image bytes
  without re-encoding.
- **Reversible XDG toplevel visibility** (`src/linux/wayland/visibility.rs`, `src/linux/wayland/window.rs`, `tests/wayland_visibility.rs`):
  Unmaps with a null-buffer commit, replays role metadata after remap, and
  restores previously visible child toplevels after the parent's first frame.
- **X11 visual selection, auto-repeat, smooth scroll, XIM preedit & visibility**
  (`src/linux/x11/client.rs`, `src/linux/x11/window.rs`, `src/linux/x11/xim_handler.rs`):
  Prefers a 24-bit opaque visual when `_NET_WM_CM_S<screen>` confirms no
  compositor is present; requests XKB detectable auto-repeat; seeds missing
  smooth-scroll baselines from `XIQueryDevice`; applies incremental XIM preedit
  draws and clears stale composing state on reset/disconnect; implements
  `supports_visibility_control` / `set_window_visibility` via `map_window` /
  `unmap_window`.

> Note: Upgraded and rebased in a Windows environment; Linux (Wayland/X11)
> native compilation, unit tests, and desktop interaction have not yet been
> verified on a Linux host.
