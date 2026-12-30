<!-- @author kongweiguang -->

# Vendored source

`gpui 0.3.0` is copied from the resolved Cargo registry source at `gpui-0.3.0`.
Its package metadata identifies the upstream `zed-industries/gpui` release commit
`531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`:

- Upstream: https://github.com/zed-industries/gpui
- Crate version: `gpui 0.3.0`
- Upstream source commit: `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`
- Source path: `crates/gpui`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.0

1. **Shared `PlatformInputHandler` & window visibility / utility hooks**
   (`src/platform.rs`, `src/window.rs`):
   - Makes `PlatformInputHandler` `Clone` over `Rc<RefCell<Box<dyn InputHandler>>>`
     with non-panicking reentrancy guards across all callbacks (reusing upstream
     `focus_id()`), so IME composition pins share state safely with the current
     input slot.
   - Adds `Platform::on_quit_requested` / `Application::on_quit_requested` so
     macOS external quit requests (`applicationShouldTerminate:`) route through
     Kerminal's quit gate.
   - Adds `PlatformWindow::supports_visibility_control` and
     `PlatformWindow::set_window_visibility`, with forwarding methods on `Window`.
   - Exposes `Window::background_appearance(&self)` forwarding to
     `PlatformWindow::background_appearance()`.
   - Makes `Window::request_animation_frame` fall back to `window.refresh()` when
     called outside a rendered view.
   - Exposes `#[cfg(feature = "test-support")] Window::debug_selector_bounds`.

2. **Tooltip lifecycle & occlusion invalidation**
   (`src/elements/div.rs`, `src/window.rs`, `Cargo.toml`, `tests/unit/tooltip_mouse_down.rs`):
   - Cancels a pending delayed show (`WaitingForShow`) on any `MouseDownEvent`,
     tracks current-frame `tooltip_source_hitbox_id` alongside upstream 0.3.0's
     `tooltip_source_bounds`, and validates both bounds and the current hover
     hit-test stack before showing or retaining a tooltip.
   - Tracks `ManagedTooltipSourceFrame` for visible elements with hover listeners
     across `prepaint_index`, `reuse_prepaint`, and `transact`, exposing
     `Window::managed_tooltip_trigger` and `Window::managed_tooltip_source_is_live`.
   - Integration tests live in `tests/unit/tooltip_mouse_down.rs` behind
     `test-support`:
     `cargo test -p gpui --test tooltip_mouse_down --no-default-features --features test-support`.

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
   - Integrates with GPUI's `Layer` queue and `BoundsTree` by treating
     `BackdropFilter` as a layer order barrier alongside `NativeView` and using
     expanded `±3σ` sampling bounds for draw ordering.

6. **Cross-platform `KeyBinding::load_with_os`** (`src/keymap/binding.rs`):
   - Exposes `KeyBinding::load_with_os(...)` delegating to upstream `load_internal`
     so Kerminal can validate and compile keybindings for any target
     `OperatingSystem` without requiring a live `App` handle.

7. **Linux glyph ink bounds** (`src/text_system.rs`):
   - Exposes `#[cfg(target_os = "linux")] TextSystem::glyph_ink_bounds` backed by
     the existing `raster_bounds` cache so Linux terminal glyph metrics read real
     rasterized ink boxes without leaking `pending_glyph_images`.
