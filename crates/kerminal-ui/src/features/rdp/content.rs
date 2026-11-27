//! 内置远程桌面标签的状态边界与窗口实体所有权。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Instant};

use gpui_kit::{AnyView, App, AppContext as _, Entity, Window};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    connections::{
        management::HostManagementService,
        rdp_session::{RdpSessionService, RdpSystemClipboardPort},
    },
};
use kerminal_domain::identity::HostId;
use serde::{Deserialize, Serialize};

use crate::plugins::content::{
    ContentCloseFuture, ContentFactory, ContentInstance, ContentInstanceIdentity, ContentKind,
    ContentSavedState, ContentScope,
};

use super::view::RdpSessionView;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_content.rs"]
mod tests;

/// 贡献身份与工作区快照共用，不能随显示文案变化。
pub const RDP_SESSION_CONTENT_ID: &str = "rdpSession";

/// 只保存显示偏好和主机身份，连接请求与所有秘密均属于瞬时状态。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RdpScaleMode {
    #[default]
    Fit,
    Native,
}

/// 恢复数据不包含密码、帧缓存或自动连接意图。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RdpSavedState {
    pub host_id: HostId,
    #[serde(default)]
    pub scale_mode: RdpScaleMode,
    #[serde(default)]
    pub capture_keyboard: bool,
    #[serde(default)]
    pub toolbar_hidden: bool,
    #[serde(default, skip_serializing)]
    pub auto_connect: bool,
}

/// 工厂仅持有应用端口；连接与焦点在所属窗口的独立实体中管理。
pub struct RdpContentFactory {
    sessions: Arc<RdpSessionService>,
    hosts: Option<HostManagementService>,
    executor: ApplicationTaskExecutor,
    system_clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
}

impl RdpContentFactory {
    /// 使用组合根提供的共享执行器与服务，避免界面自行创建运行时。
    pub fn new(
        sessions: Arc<RdpSessionService>,
        hosts: Option<HostManagementService>,
        executor: ApplicationTaskExecutor,
    ) -> Self {
        Self {
            sessions,
            hosts,
            executor,
            system_clipboard: None,
        }
    }

    /// 可选端口保留无原生剪贴板的测试宿主，同时在装配时共享平台能力。
    pub fn with_rdp_clipboard(
        mut self,
        clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
    ) -> Self {
        self.system_clipboard = clipboard;
        self
    }

    /// 宿主身份只用于通知状态变化，直接工厂调用无需伪造身份。
    fn mount(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        identity: Option<ContentInstanceIdentity>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        if !matches!(scope, ContentScope::Tab(_)) {
            return Err(AppError::invalid("RDP 会话需要工作区标签"));
        }
        let state = state.ok_or_else(|| AppError::invalid("RDP 会话缺少主机身份"))?;
        if state.version != 1 {
            return Err(AppError::unsupported("RDP 会话状态版本不受支持"));
        }
        let saved: RdpSavedState = serde_json::from_value(state.value.clone())
            .map_err(|_| AppError::invalid("RDP 会话状态无效"))?;
        let view = cx.new(|cx| {
            let mut view = RdpSessionView::new(
                saved,
                identity,
                self.sessions.clone(),
                self.hosts.clone(),
                self.executor.clone(),
                window,
                cx,
            );
            view.system_clipboard = self.system_clipboard.clone();
            view
        });
        Ok(Box::new(RdpContentInstance { view }))
    }
}

impl ContentFactory for RdpContentFactory {
    /// 工作区通过稳定贡献身份匹配工厂。
    fn content_id(&self) -> &str {
        RDP_SESSION_CONTENT_ID
    }

    /// 远程桌面拥有标签生命周期，不作为可共享中央页面打开。
    fn supports(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Tab
    }

    /// 建立视图时只解释非秘密状态；恢复不会主动建立网络连接。
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(scope, state, None, window, cx)
    }

    /// 真实标签保留宿主代次，使迟到的偏好通知不能写入重建后的标签。
    fn create_with_identity(
        &self,
        identity: &ContentInstanceIdentity,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(identity.scope(), state, Some(identity.clone()), window, cx)
    }
}

/// 内容宿主保留同一实体直到关闭结果确认。
pub struct RdpContentInstance {
    view: Entity<RdpSessionView>,
}

impl ContentInstance for RdpContentInstance {
    /// 稳定实体使帧缓存与焦点跨重绘保留。
    fn view(&self) -> AnyView {
        self.view.clone().into()
    }

    /// 序列化只使用允许持久化的字段，瞬时连接标记不会进入工作区。
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState> {
        let value = serde_json::to_value(self.view.read(cx).saved_state())
            .map_err(|_| AppError::invalid("RDP 会话状态无法保存"))?;
        Ok(ContentSavedState { version: 1, value })
    }

    /// 仅新建标签携带的瞬时意图触发连接；恢复标签保持 Idle。
    fn activate(&mut self, _window: &mut Window, cx: &mut App) -> AppResult<()> {
        self.view.update(cx, |view, cx| view.activate(cx));
        Ok(())
    }

    /// 独立窗口自行报告活动状态，主窗口切换标签不能暂停仍可见的桌面。
    fn visibility_changed(&mut self, visible: bool, active: bool, cx: &mut App) -> AppResult<()> {
        self.view.update(cx, |view, cx| {
            if view.is_detached() {
                Ok(())
            } else {
                view.visibility_changed(visible, active, cx)
            }
        })
    }

    /// 独立窗口拥有焦点时，主标签导航不能把焦点错误绑定到另一个窗口。
    fn focus(&mut self, window: &mut Window, cx: &mut App) -> AppResult<()> {
        if !self.view.read(cx).is_detached() {
            let focus = self.view.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
        }
        Ok(())
    }

    /// 宿主关闭先回收独立窗口及其纹理，所有会话关闭仍共享原截止时间。
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ContentCloseFuture> {
        self.view.update(cx, |view, cx| {
            view.close_detached_window(cx)?;
            view.begin_close(deadline, cx)
        })
    }
}
