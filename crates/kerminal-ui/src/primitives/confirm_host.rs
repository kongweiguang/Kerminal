//! 统一危险操作确认协调器，复用原生 `AlertDialog` 并强制代次防重入与对象明确文案。
//!
//! 遵循 `design.md`：
//! - 确认按钮须写清具体对象与结果（如“删除主机”“覆盖工作区”），禁止模糊“确定/是”；
//! - 同一时刻防止连击叠加多个重复确认框；
//! - 回调通过单调令牌 CAS 与 `WeakEntity` 守卫避免旧确认框误关或误操作新对象。
//!
//! @author kongweiguang

use std::rc::Rc;

use gpui_kit::{
    App, SharedString, WeakEntity, Window,
    component::{WindowExt as _, button::ButtonVariant, dialog::DialogId},
};

type ConfirmSlotAccessor<T> = Rc<dyn Fn(&mut T) -> &mut ConfirmHost>;
type ConfirmActionCallback<T> = Rc<dyn Fn(&mut T, &mut Window, &mut App)>;

/// 确认弹框的弱引用回调集合，收敛参数数量并支持省略取消回调。
///
/// @author kongweiguang
pub(crate) struct ConfirmCallbacks<T: 'static> {
    host: WeakEntity<T>,
    host_slot: ConfirmSlotAccessor<T>,
    on_confirm: ConfirmActionCallback<T>,
    on_cancel: Option<ConfirmActionCallback<T>>,
}

impl<T: 'static> ConfirmCallbacks<T> {
    /// 绑定宿主 `WeakEntity`、状态槽访问器与主确认回调。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        host: WeakEntity<T>,
        host_slot: impl Fn(&mut T) -> &mut ConfirmHost + 'static,
        on_confirm: impl Fn(&mut T, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            host,
            host_slot: Rc::new(host_slot),
            on_confirm: Rc::new(on_confirm),
            on_cancel: None,
        }
    }

    /// 可选注册用户取消时的业务清理回调。
    ///
    /// @author kongweiguang
    pub(crate) fn on_cancel(
        mut self,
        handler: impl Fn(&mut T, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_cancel = Some(Rc::new(handler));
        self
    }
}

/// 危险或需显式决策操作的确认请求描述符。
///
/// 字段保持私有并通过链式构造器装配，避免跨模块直接依赖内部字段布局。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct ConfirmRequest {
    object_key: SharedString,
    title: SharedString,
    description: SharedString,
    confirm_label: SharedString,
    cancel_label: SharedString,
    destructive: bool,
    generation: u64,
}

impl ConfirmRequest {
    /// 创建一个默认危险样式（`ButtonVariant::Danger`）的确认请求。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            object_key: SharedString::default(),
            title: title.into(),
            description: description.into(),
            confirm_label: confirm_label.into(),
            cancel_label: crate::locale::text("取消", "Cancel"),
            destructive: true,
            generation: 0,
        }
    }

    /// 绑定目标对象身份键，用于去重与排查重复触发。
    ///
    /// @author kongweiguang
    pub(crate) fn object_key(mut self, key: impl Into<SharedString>) -> Self {
        self.object_key = key.into();
        self
    }

    /// 覆盖取消按钮文案。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_label(mut self, label: impl Into<SharedString>) -> Self {
        self.cancel_label = label.into();
        self
    }

    /// 控制主确认按钮是否使用危险语义色（默认 `true`）。
    ///
    /// @author kongweiguang
    pub(crate) fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    /// 绑定业务侧数据代次，方便调用方在确认回调中再次核验快照未陈旧。
    ///
    /// @author kongweiguang
    pub(crate) fn generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    /// 读取目标对象身份键。
    ///
    /// @author kongweiguang
    pub(crate) fn key(&self) -> &SharedString {
        &self.object_key
    }

    /// 读取绑定的业务代次。
    ///
    /// @author kongweiguang
    pub(crate) fn request_generation(&self) -> u64 {
        self.generation
    }

    /// 根据危险语义解析主确认按钮变体。
    ///
    /// @author kongweiguang
    pub(crate) fn ok_variant(&self) -> ButtonVariant {
        if self.destructive {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveConfirm {
    dialog_id: Option<DialogId>,
    token: u64,
    object_key: SharedString,
}

/// 单窗口内唯一的危险操作确认协调器，杜绝多弹层堆积与过期回调串扰。
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(crate) struct ConfirmHost {
    next_token: u64,
    active: Option<ActiveConfirm>,
}

impl ConfirmHost {
    /// 创建空闲的确认协调器。
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 是否已有未关闭的确认弹框。
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.active.is_some()
    }

    /// 读取当前确认框绑定的对象键。
    ///
    /// @author kongweiguang
    pub(crate) fn active_key(&self) -> Option<&SharedString> {
        self.active.as_ref().map(|entry| &entry.object_key)
    }

    /// 读取当前确认框的内部单调令牌。
    ///
    /// @author kongweiguang
    pub(crate) fn active_token(&self) -> Option<u64> {
        self.active.as_ref().map(|entry| entry.token)
    }

    /// 登记一次新的确认请求；若当前已有活跃确认框则拒绝重入并返回 `None`。
    ///
    /// @author kongweiguang
    pub(crate) fn begin_request(&mut self, object_key: SharedString) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        let next = self.next_token.wrapping_add(1);
        let token = if next == 0 { 1 } else { next };
        self.next_token = token;
        self.active = Some(ActiveConfirm {
            dialog_id: None,
            token,
            object_key,
        });
        Some(token)
    }

    /// 关联已打开的原生 `DialogId`（仅当令牌仍匹配当前活跃框时写入）。
    ///
    /// @author kongweiguang
    fn attach_dialog_id(&mut self, token: u64, dialog_id: DialogId) {
        if let Some(entry) = self.active.as_mut()
            && entry.token == token
        {
            entry.dialog_id = Some(dialog_id);
        }
    }

    /// 按令牌 CAS 释放活跃状态；过期或重复关闭返回 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn complete_token(&mut self, token: u64) -> bool {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|entry| entry.token == token);
        if matches {
            self.active = None;
        }
        matches
    }

    /// 判断给定令牌是否仍对应当前活跃确认框。
    ///
    /// @author kongweiguang
    pub(crate) fn matches_token(&self, token: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|entry| entry.token == token)
    }

    /// 打开原生 `AlertDialog` 并绑定宿主 `WeakEntity` 守卫，保证宿主销毁后回调安全退出。
    ///
    /// 若已有打开中的确认框则返回 `None`（防连击堆叠）。
    ///
    /// @author kongweiguang
    pub(crate) fn present<T: 'static>(
        &mut self,
        request: ConfirmRequest,
        callbacks: ConfirmCallbacks<T>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<u64> {
        let token = self.begin_request(request.object_key.clone())?;
        let ok_variant = request.ok_variant();
        let title = request.title;
        let description = request.description;
        let confirm_label = request.confirm_label;
        let cancel_label = request.cancel_label;

        let ok_host = callbacks.host.clone();
        let ok_slot = Rc::clone(&callbacks.host_slot);
        let on_confirm = Rc::clone(&callbacks.on_confirm);
        let cancel_host = callbacks.host.clone();
        let cancel_slot = Rc::clone(&callbacks.host_slot);
        let on_cancel = callbacks.on_cancel;
        let close_host = callbacks.host;
        let close_slot = callbacks.host_slot;

        let dialog_id = window.open_alert_dialog(cx, move |alert, _, _| {
            let ok_host = ok_host.clone();
            let ok_slot = Rc::clone(&ok_slot);
            let on_confirm = Rc::clone(&on_confirm);
            let cancel_host = cancel_host.clone();
            let cancel_slot = Rc::clone(&cancel_slot);
            let on_cancel = on_cancel.clone();
            let close_host = close_host.clone();
            let close_slot = Rc::clone(&close_slot);

            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text(confirm_label.clone())
                .ok_variant(ok_variant)
                .cancel_text(cancel_label.clone())
                .on_ok(move |_, window, app| {
                    let _ = ok_host.update(app, |owner, cx| {
                        if ok_slot(owner).complete_token(token) {
                            on_confirm(owner, window, cx);
                        }
                    });
                    true
                })
                .on_cancel(move |_, window, app| {
                    let _ = cancel_host.update(app, |owner, cx| {
                        if cancel_slot(owner).complete_token(token)
                            && let Some(on_cancel) = on_cancel.as_ref()
                        {
                            on_cancel(owner, window, cx);
                        }
                    });
                    true
                })
                .on_close(move |_, _, app| {
                    let _ = close_host.update(app, |owner, _| {
                        close_slot(owner).complete_token(token);
                    });
                })
        });

        self.attach_dialog_id(token, dialog_id);
        Some(token)
    }

    /// 主动关闭当前由本协调器打开的确认弹框（仅按保存的 `DialogId` 关闭，不误关上层其他弹窗）。
    ///
    /// 调用方应统一通过本方法关闭由 `ConfirmHost` 托管的确认框；直接调用 `window.close_dialog`
    /// 不会触发 `AlertDialog::on_close`，若外部强关则需配合 [`Self::reset_active`] 复位状态。
    ///
    /// @author kongweiguang
    pub(crate) fn dismiss_if_active(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let Some(entry) = self.active.take() else {
            return false;
        };
        if let Some(dialog_id) = entry.dialog_id {
            window.close_dialog_by_id(dialog_id, cx);
        }
        true
    }

    /// 复位本地活跃记录以恢复外部强关（绕过 `dismiss_if_active`/`on_close`）导致的锁定状态。
    ///
    /// 仅当宿主已确认底层对话框不再存在时调用；返回的旧令牌可用于日志或审计排查。
    ///
    /// @author kongweiguang
    pub(crate) fn reset_active(&mut self) -> Option<u64> {
        self.active.take().map(|entry| entry.token)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_confirm_host.rs"]
mod tests;
