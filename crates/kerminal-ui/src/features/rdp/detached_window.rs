//! Focus and image ownership when RDP entities migrate between native windows.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::{AppError, AppResult};

use super::RdpSessionView;
use crate::plugins::content::ContentInstanceIdentity;

/// The request carries the host instance generation, preventing an old window from operating on a same-named tab rebuilt later.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.rdp.toggleDetached", no_json, no_register)]
pub(crate) struct ToggleRdpDetached {
    pub(crate) identity: ContentInstanceIdentity,
}

impl RdpSessionView {
    /// The toolbar only sends intents; window ownership is still decided by the workspace host.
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

    /// The content host must distinguish main-window notifications from the actual visibility of the detached window.
    pub(crate) fn is_detached(&self) -> bool {
        self.detached
    }

    /// Remove every image in the old window first, so images are never orphaned in the old sprite atlas across windows.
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

    /// The new window rebuilds images and blur subscriptions; CPU tiles keep the first frame independent of another remote refresh.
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

    /// Only close the detached window when the content host closes the instance; disconnect retries keep the window and the original entity.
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
        // When the window is destroyed the atlas is destroyed too; the session must still close without leaving an orphaned owner behind.
        self.detached = false;
        let workspace = self.workspace_window;
        let view = cx.weak_entity();
        cx.defer(move |app| {
            let _ = workspace.update(app, |_, window, app| {
                let _ = view.update(app, |view, cx| {
                    // When closing fails the instance is still owned by the host; restore the window and blur subscription before retrying.
                    if !view.detached && view.owner_window != window.window_handle() {
                        view.rebind_window(window, false, cx);
                    }
                });
            });
        });
        Ok(())
    }
}
