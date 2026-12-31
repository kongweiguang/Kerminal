# @author kongweiguang

# Vendored upstream patches

## `alacritty_terminal` 0.26.0

- Upstream source revision: <https://github.com/alacritty/alacritty/tree/94e7c8874e526b1e67b349d9ba30ddf81669119e/alacritty_terminal> (recorded in `.cargo_vcs_info.json`).
- Crate: `alacritty_terminal` 0.26.0, Apache-2.0; upstream license files are kept in `vendor/alacritty_terminal/`.
- Local changes are limited to coordinate metadata. Full-screen upward grid rotation increments a monotonic scroll origin, including rows discarded after scrollback reaches its capacity. Non-translational grid operations advance a coordinate epoch so consumers reject snapshots that cannot be mapped safely.
- The patch does not change VT parsing, terminal rendering, input encoding, in-range cell movement, or scrollback capacity. Direct `Grid::scroll_up` calls above the region height are clamped once so storage movement and the reported origin agree; normal `Term` callers already apply this bound.
- Regression command for the upstream unit tests added with this patch: `cargo test --manifest-path vendor/alacritty_terminal/Cargo.toml coordinate_watermarks --lib --offline`.

## `gpui-base` 1.2.0

- Upstream source revision: <https://github.com/longbridge/gpui-kit/tree/418ca9386eed10fc33e1d2bf778fb987180366b5/crates/base>.
- Crate: `gpui-base` 1.2.0, Apache-2.0; upstream license files are kept in `vendor/gpui-base/`.
- Merged upstream and dropped during `1.2.0` upgrade: `InputBaseState::is_composing` (`#4222`), `Resizable` capture-phase focus guard & first-frame drag (`#4227`), and `EntityInputHandler::unmark_text` `cx.notify()` (`#4230`).
- Eliminated in app code after `1.2.0` upgrade: `Popover::trigger_on_mouse_down(bool)` (migrated controlled input/draggable-button popups in `kerminal-ui` onto native `gpui_base::Popup` via `ui_popup::ControlledPopup`).
- Retained minimal local patches:
  - `InputBaseState::tab_indent` (default `true`) and multi-line builder/setter `tab_indent(bool)` / `set_tab_indent(bool, cx)` in `src/input/base/state.rs` and `src/input/editor/indent.rs`, so fixed-height form `Textarea` fields let inline `Tab` / `Shift-Tab` propagate for focus navigation while preserving explicit block-indent shortcuts (`Cmd/Ctrl + ]` / `[`).
  - `TooltipSourceGuard` in `src/tooltip.rs` (backed by `gpui`'s `managed_tooltip_trigger` / `managed_tooltip_source_is_live`), with integration test `tests/tooltip_source_lifecycle.rs`.
  - Opt-in `auto_flip`, `trigger_width(min, max)`, and `available_height(min_space, max_h)` in `src/positioner.rs`, `src/popup.rs`, and `src/popover.rs` (layered alongside `1.2.0`'s `boundary` and `extend_beyond_window`).
  - `ElementSnapshot::tracked_focus_id()` and `ElementSnapshot::supports_click()` in `src/test_support.rs`.
- Regression command: `cargo test --locked -p kerminal-ui --lib -- textarea_fixed_height` (covered via workspace `kerminal-ui` suites; `vendor/gpui-base` is excluded from the workspace).

## `gpui-component` 1.2.0

- Upstream source revision: <https://github.com/longbridge/gpui-kit/tree/418ca9386eed10fc33e1d2bf778fb987180366b5/crates/component>.
- Crate: `gpui-component` 1.2.0, Apache-2.0; upstream license files are kept in `vendor/gpui-component/`.
- Merged upstream and dropped during `1.2.0` upgrade: `Input` frame-padding left-click focus (`#4223`), `Hsla::to_hex` channel rounding (`#4224`), `Switch::label_side` (`#4225`), `ButtonCustomVariant::hover_foreground` (`#4226`), `PopupMenuItem::danger()` (`#4228`), and `PopupMenu` long-label `text_ellipsis()` (`#4231`).
- Eliminated in app code after `1.2.0` upgrade: `Popover::trigger_on_mouse_down(bool)` (replaced by `ui_popup::ControlledPopup` on native `gpui_base::Popup`) and `src/root.rs` `background_appearance()` patch (replaced by `WindowBackgroundRootPlugin` registered via `gpui_base::Root::register_plugin` in `kerminal_ui::init`).
- Retained minimal local patches:
  - Menu presentation hooks in `src/menu/popup_menu.rs` and `src/menu/menu_item.rs`: `PopupMenu::surface_style`, `items_style`, `item_style`, `item_checked_style`, `separator_style`, `item_hover_style`, `render_surface`, and `MenuItemElement::interactive_style` (preserving upstream `danger` highlight styling).
  - Opt-in `Input::hover_style`, `Select::hover_style`, and `Switch::track_size(width, height)`.
  - `Popover` / `DropdownMenu` forwarding for `auto_flip`, `trigger_width`, `available_height`, `offset`, flipped arrow targeting, and opaque `dropdown_popup` animation.
  - `Dialog` / `AlertDialog` opt-in `backdrop_blur` and `surface_backdrop_filter` using `Window::paint_backdrop_filter`.
  - macOS `TitleBar` in `src/title_bar.rs` skipping the 80px traffic-light left padding when `window.is_fullscreen()` is true while preserving `fullscreen_inset`.

## `gpui` 0.3.0

- Upstream source revision: <https://github.com/zed-industries/gpui/tree/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui>.
- Crate: `gpui` 0.3.0, Apache-2.0; upstream license files are kept in `vendor/gpui/`.
- Retained minimal local patches (see `vendor/gpui/VENDOR_SOURCE.md` for full file list):
  - Shared `Clone` `PlatformInputHandler` with non-panicking reentrancy guards; `Platform::on_quit_requested` / `Application::on_quit_requested`; `PlatformWindow::supports_visibility_control` / `set_window_visibility`; `Window::background_appearance()`; `Window::request_animation_frame` fallback outside a rendered view; `#[cfg(feature = "test-support")] Window::debug_selector_bounds`.
  - Tooltip lifecycle & occlusion invalidation (`WaitingForShow` cancellation on `MouseDownEvent`, `tooltip_source_hitbox_id` alongside upstream `tooltip_source_bounds`, `ManagedTooltipSourceFrame`), with unit tests in `tests/unit/tooltip_mouse_down.rs`.
  - Outbound external file drag (`ExternalDragPayload::DeferredFiles`, `DispatchEventResult::file_drop_accepted`, `FileDragPaths::on_finished`).
  - `is_printable_key` excluding `"tab"` and `"enter"`.
  - Windows `BackdropFilter` scene primitive & layer barrier (`Window::paint_backdrop_filter` / `paint_backdrop_blur`, no-op off Windows).
  - Cross-platform `KeyBinding::load_with_os`.
  - Linux `TextSystem::glyph_ink_bounds`.

## `gpui_platform_windows` 0.3.0 & `gpui_renderer_d3d11` 0.3.0

- Upstream source revision: <https://github.com/zed-industries/gpui/tree/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_windows> and `crates/gpui_renderer_d3d11`.
- Retained minimal local patches:
  - `gpui_platform_windows`: Windows IME composition ownership & reentrancy hardening (`src/ime_composition.rs`, `tests/ime_composition_lifecycle.rs`); per-window visibility control & SWCA/DWMWA backdrop cleanup + `appearance_override`; Windows OLE outbound file drag (`src/external_drag.rs`, `src/external_drag/stream.rs`, `tests/unit/external_drag_stream.rs`); coalesced `PendingWindowResize` & `frame_waker` (`tests/unit/window_resize.rs`); custom-caption system menu (`WM_GPUI_TRACK_SYSTEM_MENU`, `Alt+Space`, `show_window_menu`).
  - `gpui_renderer_d3d11`: Direct3D 11 3-pass Gaussian `BackdropFilter` (`src/directx_renderer.rs`, `src/shaders.hlsl`, `build.rs`) and atomic `D3D11Renderer::resize_checked` that commits dimensions only after swap-chain rebuild succeeds and marks `invalidate_devices` on error.
- Focused platform regression command: `cargo test --locked -p gpui_platform_windows --lib` (runs all 61 unit tests including `ime_composition_lifecycle_tests`, `events::window_resize_tests`, `external_drag::*`, `dialog::tests`, and `native_alt_space_bypass_*`).

## `gpui_platform_macos` 0.3.0

- Upstream source revision: <https://github.com/zed-industries/gpui/tree/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_macos>.
- Retained minimal local patches:
  - `MacPlatform::quit` stops the AppKit run loop (`-[NSApplication stop:]` + synthetic `ApplicationDefined` event) instead of `-[NSApplication terminate:]`, and `GPUIApplicationDelegate::applicationShouldTerminate:` routes external termination through `Platform::on_quit_requested`.
  - `MacWindow::activate` and `MacWindow::set_window_visibility(true)` call `deminiaturize:` when minimized; `supports_visibility_control` / `set_window_visibility` use `orderOut:` / `makeKeyAndOrderFront:`.
  - `create_menu_item` passes `&*submenu` (`NSMenu`) rather than `&*item` (`NSMenuItem`) to `-[NSApplication setServicesMenu:]`.
  - Startup `application:openURLs:` queue (`src/open_url_events.rs`) and focus-pinned AppKit IME routing (`src/ime_composition.rs`).

## `gpui_platform_linux` 0.3.0 & `zed-xim` / `zed-xim-ctext` / `zed-xim-parser` 0.3.0

- Upstream source revisions: <https://github.com/zed-industries/gpui/tree/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_linux> and <https://github.com/zed-industries/xim-rs/tree/79288e8e39c58620da46eb2be632b304e81b05bb>.
- Retained minimal local patches:
  - `gpui_platform_linux`: X11 opaque 24-bit visual preference when `_NET_WM_CM_S<screen>` confirms no compositor, XKB detectable auto-repeat, smooth-scroll valuator baseline seeding, XIM incremental preedit/teardown, Wayland IME `Done(serial)` focus-epoch routing (preserving 0.3.0's preedit cursor `Range<usize>`), MIME-accurate Wayland clipboard, and reversible X11/Wayland visibility control.
  - `zed-xim-parser 0.3.0`: fix inverted `syncronous` flag checks in `CommitData::read` for `Chars` (`ty == 3`) and `Keysym` (`ty == 5`).
  - `zed-xim-ctext 0.3.0`: panic-free multi-segment Compound Text decoder supporting UTF-8, ASCII, GB2312, JIS X 0208, KS X 1001, and ISO-8859 GR sets.
  - `zed-xim 0.3.0`: panic-free `compound_text_to_utf8` error handling, centralized `SyncReply` completion, and 20-byte `XIM_MOREDATA` multi-frame client messages (`Cargo.toml` adds standalone `[patch.crates-io]` for local sibling `zed-xim-ctext`/`zed-xim-parser` testing).
- Focused XIM regression commands: `cargo test --manifest-path vendor/zed-xim-parser/Cargo.toml --lib`, `cargo test --manifest-path vendor/zed-xim-ctext/Cargo.toml --lib`, and `cargo test --manifest-path vendor/zed-xim/Cargo.toml --lib --features client`.
