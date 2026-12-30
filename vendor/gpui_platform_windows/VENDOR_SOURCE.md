<!-- @author kongweiguang -->

# Vendored source

`gpui_platform_windows 0.3.0` is copied from the resolved Cargo registry source
at `gpui_platform_windows-0.3.0`. Its package metadata identifies the upstream
`zed-industries/gpui` release commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`:

- Upstream: https://github.com/zed-industries/gpui
- Crate version: `gpui_platform_windows 0.3.0`
- Upstream source commit: `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`
- Source path: `crates/gpui_platform_windows`
- License: Apache-2.0; see `LICENSE-APACHE`

Note: In GPUI `0.3.0`, the D3D11 renderer was split into `gpui_renderer_d3d11`.
The 3-pass Gaussian `BackdropFilter` and swap-chain resize-commit patches now
live in `../gpui_renderer_d3d11/`.

## Local patches retained on 0.3.0

1. **Windows IME composition ownership & reentrancy hardening**
   (`src/ime_composition.rs`, `src/events.rs`, `src/window.rs`, `src/platform.rs`, `src/util.rs`, `src/gpui_platform_windows.rs`, `tests/ime_composition_lifecycle.rs`):
   - Pins the `PlatformInputHandler` and `FocusId` captured at
     `WM_IME_STARTCOMPOSITION`, isolates `CPS_CANCEL` synchronous reentrancy via
     `cancelling_ime`, handles idle-state `WM_IME_CHAR` and `WM_IME_COMPOSITION`,
     syncs `ImmAssociateContextEx` immediately in `text_input_state_changed`,
     defers `unmark_text` with a weak window reference and
     `should_run_deferred_unmark` when cancelling during `Window::draw`, verifies
     GPUI windows via `GCLP_WNDPROC` (`is_gpui_window`), and restores Win32
     keyboard focus on clicks inside an active window.

2. **Per-window visibility control & backdrop cleanup** (`src/window.rs`, `src/platform.rs`):
   - Implements `supports_visibility_control` and `set_window_visibility` using
     `SetWindowPos(SWP_HIDEWINDOW / SWP_SHOWWINDOW)` and
     `ShowWindowAsync(SW_RESTORE)` so hiding preserves normal/maximized placement.
   - Clears stale SWCA / `DWMWA_SYSTEMBACKDROP_TYPE` attributes when switching
     `WindowBackgroundAppearance`, and tracks `appearance_override` so newly
     opened windows inherit the active dark/light DWM titlebar mode.

3. **Windows OLE outbound file drag**
   (`src/external_drag.rs`, `src/external_drag/stream.rs`, `src/events.rs`, `src/window.rs`, `tests/unit/external_drag_stream.rs`):
   - Implements OLE `DoDragDrop` with `Files` and `DeferredFiles` virtual
     streams, internal source-window re-entry and `file_drop_accepted` feedback,
     and Escape cancellation intercepted in both `handle_keydown_msg` and
     `handle_msg`.

4. **Coalesced window resize & draw gating**
   (`src/events.rs`, `src/graphics.rs`, `src/window.rs`, `tests/unit/window_resize.rs`):
   - Adds `PendingWindowResize`, defers DXGI swap-chain resize until pre-draw via
     `D3D11Renderer::resize_checked`, handles device-lost recovery, and adds
     `PlatformWindow::frame_waker` gated by `closing` and
     `DrawCoordinator::is_drawing`.

5. **Custom-caption system menu** (`src/events.rs`, `src/window.rs`, `src/platform.rs`):
   - Queues `WM_GPUI_TRACK_SYSTEM_MENU` for right-clicks on `WindowControlArea::Drag`
     `HTCAPTION` regions and unmodified `Alt+Space` (bypassed in
     `WindowsPlatformInner::translate_accelerator`), plus
     `PlatformWindow::show_window_menu`.
