//! RDP 实体在原生窗口之间迁移时的焦点与图像所有权。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::{AppError, AppResult};

use super::RdpSessionView;
use crate::plugins::content::ContentInstanceIdentity;

/// 请求携带宿主实例代次，防止旧窗口操作重建后的同名标签。
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.rdp.toggleDetached", no_json, no_register)]
pub(crate) struct ToggleRdpDetached {
    pub(crate) identity: ContentInstanceIdentity,
}

impl RdpSessionView {
    /// 工具栏只发送意图，窗口所有权仍由工作区宿主决定。
    pub(in crate::features::rdp) fn request_detached(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(identity) = &self.content_identity {
            window.dispatch_action(
                Box::new(ToggleRdpDetached {
                    identity: identity.clone(),
                }),
                cx,
            );
        }
    }

    /// 内容宿主需要区分主窗口通知和独立窗口的实际可见性。
    pub(crate) fn is_detached(&self) -> bool {
        self.detached
    }

    /// 先在旧窗口移除每张图像，避免跨窗口把图像遗留在旧 sprite atlas。
    pub(crate) fn prepare_window_transfer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        if self.owner_window != window.window_handle() {
            return Err(AppError::conflict("RDP 窗口所有权已变化"));
        }
        self.release_capture()?;
        cx.notify();
        self.retire_all();
        for image in self.retired_images.drain(..) {
            let _ = window.drop_image(image);
        }
        self.canvas_bounds = None;
        Ok(())
    }

    /// 新窗口重建图像和失焦订阅，CPU 瓦片确保首帧不依赖远端再次刷新。
    pub(crate) fn rebind_window(
        &mut self,
        window: &mut Window,
        detached: bool,
        cx: &mut Context<Self>,
    ) {
        self.owner_window = window.window_handle();
        self.detached = detached;
        self.hidden_toolbar_hovered = false;
        self.scale_factor = window.scale_factor();
        self.pending_tiles.extend(self.latest_tiles.clone());
        self.flush_tiles();
        self._blur = cx.on_blur(&self.focus, window, |view, window, cx| {
            if let Err(error) = view.release_capture() {
                view.detail = Some(error.public_message().to_owned());
            }
            view.state_changed(window, cx);
            cx.notify();
        });
        cx.notify();
    }

    /// 只有内容宿主关闭实例时才关闭独立窗口，断线重试仍保留窗口和原实体。
    pub(in crate::features::rdp) fn close_detached_window(
        &mut self,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        if !self.detached {
            return Ok(());
        }
        self.retire_all();
        let images = std::mem::take(&mut self.retired_images);
        let result = self.owner_window.update(cx, |_, window, _| {
            for image in &images {
                let _ = window.drop_image(image.clone());
            }
            window.remove_window();
        });
        if result.is_err() && cx.windows().contains(&self.owner_window) {
            self.retired_images = images;
            return Err(AppError::conflict("无法关闭 RDP 独立窗口"));
        }
        // 窗口已销毁时 atlas 也已销毁，仍需继续关闭会话而不能留下失联 owner。
        self.detached = false;
        let workspace = self.workspace_window;
        let view = cx.weak_entity();
        cx.defer(move |app| {
            let _ = workspace.update(app, |_, window, app| {
                let _ = view.update(app, |view, cx| {
                    // 关闭失败时实例仍由宿主持有；重试前恢复窗口及失焦订阅。
                    if !view.detached && view.owner_window != window.window_handle() {
                        view.rebind_window(window, false, cx);
                    }
                });
            });
        });
        Ok(())
    }
}
