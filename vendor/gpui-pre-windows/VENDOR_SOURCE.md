<!-- @author kongweiguang -->

# Vendored source

`gpui-pre-windows` 0.3.14 is copied from the resolved Cargo registry source at
`gpui-pre-windows-0.3.14`. Its package metadata identifies the upstream Zed
snapshot as commit `f126950f9d3b62666f97437ae5d4ccac2272c4db`:

- Upstream: https://github.com/zed-industries/zed
- Crate version: `gpui-pre-windows 0.3.14`
- Upstream source commit: `f126950f9d3b62666f97437ae5d4ccac2272c4db`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.14

Upstream 0.3.14 already includes `CreateTargetForHwnd(hwnd, false)` in
`src/directx_renderer.rs` and `#[cfg(feature = "test-support")]` on
`render_to_image` in `src/window.rs`; both local patches have been dropped.
The remaining local patches are:

1. **Windows IME composition ownership & reentrancy hardening**
   (`src/ime_composition.rs`, `src/events.rs`, `src/window.rs`, `src/platform.rs`, `src/util.rs`, `src/gpui_windows.rs`, `tests/ime_composition_lifecycle.rs`):
   - Pins the `PlatformInputHandler` and `FocusId` captured at
     `WM_IME_STARTCOMPOSITION`, isolates `CPS_CANCEL` synchronous reentrancy via
     `cancelling_ime`, handles idle-state `WM_IME_CHAR` and `WM_IME_COMPOSITION`,
     syncs `ImmAssociateContextEx` immediately in `text_input_state_changed`,
     defers `unmark_text` with a weak window reference and
     `should_run_deferred_unmark` when cancelling during `Window::draw`, verifies
     GPUI windows via `GCLP_WNDPROC` (`is_gpui_window`), and restores Win32
     keyboard focus on clicks inside an active window.

2. **Per-window visibility control** (`src/window.rs`):
   - Implements `supports_visibility_control` and `set_window_visibility` using
     `SetWindowPos(SWP_HIDEWINDOW / SWP_SHOWWINDOW)` and
     `ShowWindowAsync(SW_RESTORE)` so hiding preserves normal/maximized placement.

3. **Windows OLE outbound file drag**
   (`src/external_drag.rs`, `src/external_drag/stream.rs`, `src/events.rs`, `src/window.rs`, `tests/unit/external_drag_stream.rs`):
   - Implements OLE `DoDragDrop` with `Files` and `DeferredFiles` virtual
     streams, internal source-window re-entry and `file_drop_accepted` feedback,
     and Escape cancellation intercepted both in `handle_keydown_msg` (for
     0.3.14's direct `translate_accelerator` dispatch) and `handle_msg`.

4. **Coalesced window resize & draw gating**
   (`src/events.rs`, `src/directx_renderer.rs`, `src/window.rs`, `tests/unit/window_resize.rs`):
   - Adds `PendingWindowResize`, defers DXGI swap-chain resize until pre-draw,
     commits `DirectXRenderer` dimensions only after resize succeeds, handles
     device-lost recovery, and adds `PlatformWindow::frame_waker` gated by
     `closing` and `DrawCoordinator::is_drawing`.

5. **Custom-caption system menu** (`src/events.rs`, `src/window.rs`, `src/platform.rs`):
   - Queues `WM_GPUI_TRACK_SYSTEM_MENU` for right-clicks on `WindowControlArea::Drag`
     `HTCAPTION` regions and unmodified `Alt+Space` (bypassed in
     `WindowsPlatformInner::translate_accelerator`), plus `PlatformWindow::show_window_menu`.

6. **Direct3D 11 3-pass Gaussian `BackdropFilter`**
   (`src/directx_renderer.rs`, `src/shaders.hlsl`, `build.rs`):
   - Implements snapshot -> horizontal Gaussian -> vertical Gaussian -> rounded
     saturation composite using 0.3.14's `clip_to_mask` vertex clipping.
   - Disables 0.3.14's early `OpaqueQuadPipeline` pre-pass via `GlobalParams::cull_opaque_quads`
     on frames that contain backdrop filters so opaque foreground quads after a
     filter are not blurred into the backdrop or culled, and restores both the
     main `RenderTargetView` and `DepthStencilView` after offscreen passes.
   - Compiles the `"backdrop_filter"` shader module in `build.rs`.
