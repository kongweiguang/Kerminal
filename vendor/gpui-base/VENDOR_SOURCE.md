<!-- @author kongweiguang -->

# Vendored source

`gpui-base 0.11.0` and `gpui-component 0.11.0` are copied from the resolved Cargo registry source.
Their package metadata identifies the upstream repository snapshot and source directories:

- Upstream: https://github.com/longbridge/gpui-kit
- Crate versions: `gpui-base 0.11.0`, `gpui-component 0.11.0`
- Upstream source commit: `e97fe438129c5e4ccab504f2e6fafd9a4e396bba`
- Source paths: `crates/base`, `crates/component`
- License: Apache-2.0; see `LICENSE-APACHE`

## Removed local patches (superseded by upstream `0.11.0` or unused)

1. `gpui-base/src/root.rs`: FocusTrap Tab cycle limit fix (fixed upstream in `0.11.0`).
2. `gpui-base/src/resizable/panel.rs`: stale `resizing_panel_ix` fix (fixed upstream in `0.11.0`).
3. `gpui-base/src/resizable/{mod.rs,panel.rs}`: `preserve_panel_size_on_container_resize` & `preferred_panel_size` (replaced upstream by `ResizablePanel::fixed()`).
4. `gpui-base/src/{global_state.rs,popover.rs}` & `gpui-component/src/{combobox.rs,select.rs,menu/context_menu.rs}`: window-scoped `DeferredPopoverRegistration` (unused).
5. `gpui-base/src/positioner.rs` (`Positioner::center`) & `gpui-component/src/dialog/dialog.rs` (`Dialog::centered`) (native `Dialog::centered()` / `AlertDialog::centered()` in `0.11.0`).
6. `gpui-component/src/button/button.rs`: `Button::focus_handle` (native `Button::track_focus(&FocusHandle)` in `0.11.0`).
7. `gpui-component/src/menu/context_menu.rs`: nested context menu bubbling fix (fixed upstream in `0.11.0`).
8. `gpui-component/src/theme/color.rs`: `parse_hex` non-ASCII panic fix (fixed upstream in `0.11.0`).
9. `gpui-component/src/menu/popup_menu.rs`: hardcoded `.debug_selector(|| "rr-popup-menu".into())` (use upstream `"popup-menu"`).

## Retained minimal local patches

### `vendor/gpui-base`

1. **`src/input/base/state.rs`**:
   - `InputBaseState::is_composing(&self) -> bool` — `Upstream PR: longbridge/gpui-kit#4222`.
   - `EntityInputHandler::unmark_text`: calls `cx.notify()` when `ime_marked_range` is cleared — `Upstream PR: longbridge/gpui-kit#4230 (merged, awaiting release)`.
2. **`src/resizable/resize_handle.rs` & `src/resizable/panel.rs`**:
   - Capture-phase left-click `prevent_default()` focus guard on top hitbox + apply pointer position on first drag-threshold frame — `Upstream PR: longbridge/gpui-kit#4227 (approved)`.
3. **`src/tooltip.rs` & `tests/tooltip_source_lifecycle.rs`**:
   - Managed tooltip trigger source lifecycle guard (`TooltipSourceGuard`, relies on `gpui-pre`'s `managed_tooltip_trigger` / `managed_tooltip_source_is_live`; documented in `../gpui-pre/VENDOR_SOURCE.md`).
   - Explicit integration target `tooltip_source_lifecycle` declared in `Cargo.toml` (requires `test-support` feature).
4. **`src/positioner.rs`, `src/popup.rs`, `src/popover.rs`**:
   - Opt-in `auto_flip`, `trigger_width(min, max)`, `available_height(min_space, max_h)`, `trigger_on_mouse_down(bool)` adapted for `0.11.0` RTL `LayoutDirection`.
5. **`src/test_support.rs`**:
   - `ElementSnapshot::tracked_focus_id()` and `ElementSnapshot::supports_click()`.

### `vendor/gpui-component`

1. **`src/input/input.rs`**:
   - Forward non-disabled left-click on padding to `InputState` focus with `prevent_default()` — `Upstream PR: longbridge/gpui-kit#4223 (approved)`.
   - Opt-in `Input::hover_style(StyleRefinement)`.
2. **`src/select.rs`**:
   - Opt-in `Select::hover_style(StyleRefinement)`.
3. **`src/theme/color.rs`**:
   - `Hsla::to_hex` channel rounding via `.clamp(0., 1.).round() as u8` — `Upstream PR: longbridge/gpui-kit#4224 (approved)`.
4. **`src/switch.rs`**:
   - `Switch::label_side(Side)` — `Upstream PR: longbridge/gpui-kit#4225`.
   - Opt-in `Switch::track_size(width, height)`.
5. **`src/button/button.rs`**:
   - `ButtonCustomVariant::hover_foreground(Hsla)` — `Upstream PR: longbridge/gpui-kit#4226`.
6. **`src/menu/popup_menu.rs` & `src/menu/menu_item.rs`**:
   - `PopupMenuItem::danger()` — `Upstream PR: longbridge/gpui-kit#4228`.
   - Long label truncation with `text_ellipsis()` — `Upstream PR: longbridge/gpui-kit#4231 (approved)`.
   - Menu styling/surface hooks: `surface_style`, `items_style`, `item_style`, `item_checked_style`, `separator_style`, `item_hover_style`, `render_surface`, and `MenuItemElement::interactive_style`.
7. **`src/popover.rs` & `src/menu/dropdown_menu.rs`**:
   - Forward `auto_flip`, `trigger_width`, `available_height`, `trigger_on_mouse_down`, `offset`, flipped arrow targeting, and opaque `dropdown_popup` animation.
8. **`src/dialog/{dialog.rs,alert_dialog.rs,entrance.rs}`**:
   - Opt-in `backdrop_blur` and `surface_backdrop_filter` (using `Window::paint_backdrop_filter` from `gpui-pre`), preserving `0.11.0` native `centered()` and exit animations.
