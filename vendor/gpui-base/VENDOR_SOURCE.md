<!-- @author kongweiguang -->

# Vendored source

`gpui-base 1.2.0` and `gpui-component 1.2.0` are copied from the resolved Cargo
registry source (`gpui-kit 1.2.0` release line). Their package metadata
identifies the upstream repository snapshot and source directories:

- Upstream: https://github.com/longbridge/gpui-kit
- Crate versions: `gpui-base 1.2.0`, `gpui-component 1.2.0`
- Upstream source commit: `418ca9386eed10fc33e1d2bf778fb987180366b5`
- Source paths: `crates/base`, `crates/component`
- License: Apache-2.0; see `LICENSE-APACHE`

## Removed local patches (merged upstream in `1.2.0`)

All 9 upstreamed `gpui-kit` PRs have been dropped during the `1.2.0` rebase:

1. `gpui-base/src/input/base/state.rs`: `InputBaseState::is_composing(&self) -> bool` (`longbridge/gpui-kit#4222`).
2. `gpui-component/src/input/input.rs`: forward non-disabled left-click on frame padding to `InputState` focus (`longbridge/gpui-kit#4223`).
3. `gpui-component/src/theme/color.rs`: `Hsla::to_hex` channel rounding (`longbridge/gpui-kit#4224`).
4. `gpui-component/src/switch.rs`: `Switch::label_side(Side)` (`longbridge/gpui-kit#4225`).
5. `gpui-component/src/button/button.rs`: `ButtonCustomVariant::hover_foreground(Hsla)` (`longbridge/gpui-kit#4226`).
6. `gpui-base/src/resizable/{resize_handle.rs,panel.rs}`: capture-phase left-click `prevent_default()` focus guard & first-frame drag (`longbridge/gpui-kit#4227`).
7. `gpui-component/src/menu/{popup_menu.rs,menu_item.rs}`: `PopupMenuItem::danger()` (`longbridge/gpui-kit#4228`).
8. `gpui-base/src/input/base/state.rs`: `EntityInputHandler::unmark_text` calls `cx.notify()` when `ime_marked_range` is cleared (`longbridge/gpui-kit#4230`).
9. `gpui-component/src/menu/popup_menu.rs`: long label truncation with `text_ellipsis()` (`longbridge/gpui-kit#4231`).

## Eliminated local patches (replaced with native `1.2.0` primitives in `kerminal-ui`)

1. `gpui-base/src/popover.rs` & `gpui-component/src/popover.rs`: `Popover::trigger_on_mouse_down(bool)` — replaced by `kerminal_ui::ui_popup::ControlledPopup` composed directly on native `gpui_base::Popup`.
2. `gpui-component/src/root.rs`: `WindowStateHost::style` `window.background_appearance()` override — replaced by `WindowBackgroundRootPlugin` registered via `gpui_base::Root::register_plugin` in `kerminal_ui::init`.

## Retained minimal local patches

### `vendor/gpui-base`

1. **`src/input/base/state.rs` & `src/input/editor/indent.rs`**:
   - Opt-in `tab_indent(bool)` / `set_tab_indent(bool, cx)` (default `true`) so
     fixed-height form `Textarea` fields can let inline `Tab` / `Shift-Tab`
     propagate for focus navigation without disabling block indent shortcuts.
2. **`src/tooltip.rs` & `tests/tooltip_source_lifecycle.rs`**:
   - Managed tooltip trigger source lifecycle guard (`TooltipSourceGuard`, relies
     on `gpui`'s `managed_tooltip_trigger` / `managed_tooltip_source_is_live`;
     explicit integration target `tooltip_source_lifecycle` declared in
     `Cargo.toml`).
3. **`src/positioner.rs`, `src/popup.rs`, `src/popover.rs`**:
   - Opt-in `auto_flip`, `trigger_width(min, max)`, and
     `available_height(min_space, max_h)` layered cleanly alongside `1.2.0`
     `boundary` and `extend_beyond_window`.
4. **`src/test_support.rs`**:
   - `ElementSnapshot::tracked_focus_id()` and `ElementSnapshot::supports_click()`.

### `vendor/gpui-component`

1. **`src/input/input.rs`**: Opt-in `Input::hover_style(StyleRefinement)`.
2. **`src/select.rs`**: Opt-in `Select::hover_style(StyleRefinement)`.
3. **`src/switch.rs`**: Opt-in `Switch::track_size(width, height)` converted to
   `1.2.0`'s rem-based track/thumb layout.
4. **`src/menu/popup_menu.rs` & `src/menu/menu_item.rs`**:
   - Menu styling/surface hooks: `surface_style`, `items_style`, `item_style`,
     `item_checked_style`, `separator_style`, `item_hover_style`,
     `render_surface`, and `MenuItemElement::interactive_style` (preserving
     upstream `danger` styling).
5. **`src/popover.rs` & `src/menu/dropdown_menu.rs`**:
   - Forward `auto_flip`, `trigger_width`, `available_height`, `offset`,
     flipped arrow targeting, and opaque `dropdown_popup` animation.
6. **`src/dialog/{dialog.rs,alert_dialog.rs,entrance.rs}`**:
   - Opt-in `backdrop_blur` and `surface_backdrop_filter` using
     `Window::paint_backdrop_filter` from `gpui`.
7. **`src/title_bar.rs`**:
   - On macOS, skip the 80px traffic-light left padding while
     `window.is_fullscreen()` is true while preserving `fullscreen_inset`.
