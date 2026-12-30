<!-- @author kongweiguang -->

# Vendored source

`gpui_platform_macos 0.3.0` is copied from the resolved Cargo registry source at
`gpui_platform_macos-0.3.0`. Its package metadata identifies the upstream
`zed-industries/gpui` release commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`:

- Upstream: https://github.com/zed-industries/gpui
- Crate version: `gpui_platform_macos 0.3.0`
- Upstream source commit: `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`
- Source path: `crates/gpui_platform_macos`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.0

1. **Graceful macOS run-loop quit & external quit gate** (`src/platform.rs`, `Cargo.toml`):
   - `MacPlatform::quit` stops the AppKit run loop (`-[NSApplication stop:]` +
     synthetic `ApplicationDefined` event, enabling `objc2-app-kit/NSGraphicsContext`)
     instead of invoking `-[NSApplication terminate:]`, and `MacPlatform::run` runs
     the GPUI quit callback once after `-[NSApplication run]` returns (re-storing it
     if `AppCell` was temporarily borrowed during `will_terminate`).
   - `GPUIApplicationDelegate::applicationShouldTerminate:` forwards external
     macOS termination (e.g. Dock Quit) through `Platform::on_quit_requested`.
2. **Services menu fix** (`src/platform.rs`):
   - `create_menu_item` passes `&*submenu` (`NSMenu`) rather than `&*item`
     (`NSMenuItem`) to `-[NSApplication setServicesMenu:]`.
3. **Startup URL event queue** (`src/open_url_events.rs`, `src/platform.rs`, `tests/open_url_events.rs`):
   - Queues early `application:openURLs:` batches arriving before callback
     registration and delivers them in order outside the platform state lock.
4. **Focus-pinned AppKit IME & per-window visibility / deminiaturize**
   (`src/ime_composition.rs`, `src/window.rs`, `src/window/native_views.rs`, `tests/ime_composition.rs`):
   - Pins AppKit marked-text routing to focus epochs and guards synchronous
     `discardMarkedText` cancellation outside the `MacWindowState` lock.
   - Implements `supports_visibility_control` / `set_window_visibility` via
     `NSWindow::orderOut(None)` / `makeKeyAndOrderFront(None)` and calls
     `deminiaturize:` when activating/restoring a minimized window.

> 说明：本次 `0.3.0` 升级与补丁 rebase 在 Windows 环境下完成，macOS 原生编译、单测、
> 托盘隐藏/恢复、首次启动 URL 激活及 IME 原生交互尚未在 macOS 宿主实测验收。
