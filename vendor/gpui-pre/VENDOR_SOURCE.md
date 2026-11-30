<!-- @author kongweiguang -->

# Vendored source

`gpui-pre` 0.3.14 is copied from the resolved Cargo registry source at
`gpui-pre-0.3.14`. Its package metadata identifies the upstream Zed snapshot as
commit `f126950f9d3b62666f97437ae5d4ccac2272c4db`:

- Upstream: https://github.com/zed-industries/zed
- Crate version: `gpui-pre 0.3.14`
- Upstream source commit: `f126950f9d3b62666f97437ae5d4ccac2272c4db`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.14

Upstream 0.3.14 already carries `PlatformInputHandler::focus_id` / `with_focus`
natively, so the local `focus_id` patch has been dropped. The remaining local
patches are:

1. **Shared `PlatformInputHandler` & window visibility / utility hooks**
   (`src/platform.rs`, `src/window.rs`):
   - Makes `PlatformInputHandler` `Clone` over `Rc<RefCell<Box<dyn InputHandler>>>`
     with non-panicking reentrancy guards across all callbacks (reusing upstream
     `focus_id()`), so Windows IME composition pins share state safely with the
     current input slot.
   - Adds `PlatformWindow::supports_visibility_control` and
     `PlatformWindow::set_window_visibility`, with forwarding methods on `Window`.
     The default backend reports unsupported and returns an explicit error.
   - Makes `Window::request_animation_frame` fall back to `window.refresh()` when
     called outside a rendered view.
   - Exposes `#[cfg(feature = "test-support")] Window::debug_selector_bounds`.

2. **Tooltip lifecycle & occlusion invalidation**
   (`src/elements/div.rs`, `src/window.rs`, `Cargo.toml`, `tests/unit/tooltip_mouse_down.rs`):
   - Cancels a pending delayed show (`WaitingForShow`) on any `MouseDownEvent`,
     keeps source bounds and current-frame `HitboxId` updated across layout passes,
     and validates both bounds and the current hover hit-test stack before showing
     or retaining a tooltip.
   - Tracks `ManagedTooltipSourceFrame` for visible elements with hover listeners
     across `prepaint_index`, `reuse_prepaint`, and `transact`, exposing
     `Window::managed_tooltip_trigger` and `Window::managed_tooltip_source_is_live`.
   - Integration tests live in `tests/unit/tooltip_mouse_down.rs` behind
     `test-support`:
     `cargo test -p gpui-pre --test tooltip_mouse_down --no-default-features --features test-support`.

3. **Outbound external file drag**
   (`src/app.rs`, `src/interactive.rs`, `src/elements/div.rs`, `src/window.rs`, `src/platform/test/window.rs`):
   - Adds Windows `ExternalDragPayload::DeferredFiles`, `DeferredFileDrag`,
     `DeferredFileDragProvider`, `ExternalFileDragOwner`,
     `PreparedExternalFileDrag`, `ExternalFileDescriptor`,
     `ExternalFileDragOutcome`, and `FileDragPaths::on_finished` / `finish`.
   - Tracks `DispatchEventResult::file_drop_accepted` when a drop listener actually
     accepts a drop, and limits `App::end_platform_drag` to clearing `active_drag`
     only when `PlatformOwnedDragState::RestoredInSourceWindow`.

4. **Printable key classification** (`src/platform/keystroke.rs`):
   - Excludes `"tab"` and `"enter"` from `is_printable_key` so Windows control
     keys with empty `key_char` are not misclassified as dead keys or preedit.

5. **Windows `BackdropFilter` scene barrier** (`src/scene.rs`, `src/window.rs`):
   - Adds `BackdropFilter`, `Primitive::BackdropFilter`, `PrimitiveKind::BackdropFilter`,
     `PrimitiveBatch::BackdropFilters`, and `Window::paint_backdrop_filter` /
     `paint_backdrop_blur` (no-op fallback on non-Windows).
   - Integrates with 0.3.14's `Layer` queue and `BoundsTree` by treating
     `BackdropFilter` as a layer order barrier alongside `NativeView` and using
     expanded `±3σ` sampling bounds for draw ordering so sampled content paints
     before the filter and subsequent layer content paints above it.

6. **Cross-platform `KeyBinding::load_with_os`** (`src/keymap/binding.rs`):
   - Exposes `KeyBinding::load_with_os(...)` delegating to upstream `load_internal`
     so Kerminal can validate and compile keybindings for any target
     `OperatingSystem` without requiring a live `App` handle.
