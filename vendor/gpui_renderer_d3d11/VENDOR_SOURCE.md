<!-- @author kongweiguang -->

# Vendored source

`gpui_renderer_d3d11 0.3.0` is copied from the resolved Cargo registry source
at `gpui_renderer_d3d11-0.3.0`. Its package metadata identifies the upstream
`zed-industries/gpui` release commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`:

- Upstream: https://github.com/zed-industries/gpui
- Crate version: `gpui_renderer_d3d11 0.3.0`
- Upstream source commit: `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`
- Source path: `crates/gpui_renderer_d3d11`
- License: Apache-2.0; see `LICENSE-APACHE`

## Local patches retained on 0.3.0

1. **Direct3D 11 3-pass Gaussian `BackdropFilter`**
   (`src/directx_renderer.rs`, `src/shaders.hlsl`, `build.rs`):
   - Implements snapshot -> horizontal Gaussian -> vertical Gaussian -> rounded
     saturation composite using GPUI's `clip_to_mask` vertex clipping.
   - Disables the early `OpaqueQuadPipeline` pre-pass via
     `GlobalParams::cull_opaque_quads` on frames containing backdrop filters so
     opaque foreground quads after a filter are not blurred into the backdrop or
     culled, and restores both the main `RenderTargetView` and `DepthStencilView`
     after offscreen passes.
   - Compiles and embeds the `"backdrop_filter"` shader module in `build.rs` and
     `shader_resources::shader_bytes`.

2. **Atomic swap-chain resize reporting** (`src/directx_renderer.rs`):
   - Exposes `pub fn resize_checked(&mut self, new_size: Size<DevicePixels>) -> Result<()>`
     and commits `self.width` / `self.height` only after swap-chain buffer resize
     and render-target recreation succeed (clearing `backdrop_filter_resources`
     before `ResizeBuffers` and setting `invalidate_devices` on error), allowing
     `gpui_platform_windows`'s `PendingWindowResize` to retain failed resize
     requests across device-lost recovery.
