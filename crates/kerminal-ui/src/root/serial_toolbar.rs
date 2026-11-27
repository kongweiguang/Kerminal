//! 串口工具条按会话代次绑定真实设备句柄，界面只投影已确认状态。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement as _, ParentElement as _,
    Styled as _, Subscription, Window, component::button::Button, div, prelude::FluentBuilder as _,
};
use kerminal_application::sessions::{SerialDebugControl, SerialDebugSnapshot, UiSessionBinding};
use kerminal_domain::identity::SessionId;

use super::RootView;
use crate::features::serial_toolbar::{SerialDebugToolbar, SerialToolbarEvent};

/// 控件和异步工作始终属于同一个设备实例；关闭或重连时整条记录随 binding 失效。
pub(super) struct BoundSerialToolbar {
    binding: UiSessionBinding,
    control: Arc<dyn SerialDebugControl>,
    toolbar: Entity<SerialDebugToolbar>,
    visible: bool,
    pending: bool,
    _subscription: Subscription,
}

impl RootView {
    /// 首次挂载只接受 session ID 和 generation 都匹配的注册句柄，绝不根据串口名称查找。
    ///
    /// @author kongweiguang
    pub(super) fn render_serial_debug_toolbar(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let stale = self
            .serial_toolbars
            .get(&binding.session_id)
            .is_some_and(|entry| entry.binding != *binding);
        if stale {
            self.serial_toolbars.remove(&binding.session_id);
        }
        if !self.serial_toolbars.contains_key(&binding.session_id) {
            let control = self
                .services
                .serial_debug
                .as_ref()?
                .for_session(&binding.session_id, binding.session_generation)?;
            let snapshot = control.snapshot().ok()?;
            let toolbar = cx.new(|cx| {
                let mut toolbar = SerialDebugToolbar::new(window, cx);
                toolbar.set_snapshot(snapshot.display, snapshot.dtr, snapshot.rts, false, cx);
                toolbar
            });
            let callback_binding = binding.clone();
            let subscription =
                cx.subscribe(&toolbar, move |root, _, event: &SerialToolbarEvent, cx| {
                    root.handle_serial_debug_event(&callback_binding, event.clone(), cx);
                });
            self.serial_toolbars.insert(
                binding.session_id.clone(),
                BoundSerialToolbar {
                    binding: binding.clone(),
                    control,
                    toolbar,
                    visible: false,
                    pending: false,
                    _subscription: subscription,
                },
            );
        }
        let entry = self.serial_toolbars.get(&binding.session_id)?;
        let visible = entry.visible;
        let toolbar = entry.toolbar.clone();
        let session_id = binding.session_id.clone();
        let expected_binding = binding.clone();
        let toggle = Button::new(format!("serial-debug-toggle-{}", session_id.as_str()))
            .compact()
            .outline()
            .label(if visible {
                crate::locale::text("收起串口调试", "Hide serial controls")
            } else {
                crate::locale::text("串口调试", "Serial controls")
            })
            .on_click(cx.listener(move |root, _, _, cx| {
                if let Some(entry) = root
                    .serial_toolbars
                    .get_mut(&session_id)
                    .filter(|entry| entry.binding == expected_binding)
                {
                    entry.visible = !entry.visible;
                    root.refresh_transient_terminal(cx);
                }
            }));
        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(div().flex().justify_end().child(toggle))
                .when(visible, |row| row.child(toolbar))
                .into_any_element(),
        )
    }

    /// 发送、线路与显示操作共享单次请求门禁；回执只回投到同一实例并读回真实状态。
    ///
    /// @author kongweiguang
    fn handle_serial_debug_event(
        &mut self,
        binding: &UiSessionBinding,
        event: SerialToolbarEvent,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(binding)
            || self
                .services
                .serial_debug
                .as_ref()
                .and_then(|registry| {
                    registry.for_session(&binding.session_id, binding.session_generation)
                })
                .is_none()
        {
            return;
        }
        let Some(entry) = self
            .serial_toolbars
            .get_mut(&binding.session_id)
            .filter(|entry| entry.binding == *binding && !entry.pending)
        else {
            return;
        };
        entry.pending = true;
        let control = entry.control.clone();
        let toolbar = entry.toolbar.clone();
        if let Ok(snapshot) = control.snapshot() {
            set_toolbar_snapshot(&toolbar, snapshot, true, cx);
        }
        let executor = self.services.executor.clone();
        let binding = binding.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "串口调试操作已取消",
                        ));
                    }
                    let action = match event {
                        SerialToolbarEvent::UpdateDisplayOptions(options) => {
                            control.update_display(options)
                        }
                        SerialToolbarEvent::SendHex(text) => {
                            control.send_hex(&text).await.map(|_| ())
                        }
                        SerialToolbarEvent::ToggleLineControl(lines) => {
                            control.set_line_control(lines).await.map(|_| ())
                        }
                    };
                    Ok((action, control.snapshot()))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root.terminal_view_bindings.get(&binding.session_id) != Some(&binding) {
                    return;
                }
                let Some(entry) = root
                    .serial_toolbars
                    .get_mut(&binding.session_id)
                    .filter(|entry| entry.binding == binding)
                else {
                    return;
                };
                entry.pending = false;
                match result {
                    Ok((action, snapshot)) => {
                        match snapshot {
                            Ok(snapshot) => set_toolbar_snapshot(&toolbar, snapshot, false, cx),
                            Err(error) => {
                                root.status = Some(error.public_message().to_owned().into())
                            }
                        }
                        if let Err(error) = action {
                            root.status = Some(error.public_message().to_owned().into());
                        }
                    }
                    Err(error) => {
                        if let Ok(snapshot) = entry.control.snapshot() {
                            set_toolbar_snapshot(&toolbar, snapshot, false, cx);
                        }
                        root.status = Some(error.public_message().to_owned().into());
                    }
                }
                root.refresh_transient_terminal(cx);
            });
        })
        .detach();
    }

    /// 输入绑定失效时释放视图和订阅，迟到的设备回执不能更新新会话。
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_serial_toolbar(&mut self, session_id: &SessionId) {
        self.serial_toolbars.remove(session_id);
    }
}

/// 只显示设备确认过的投影；忙状态统一禁用重复提交。
///
/// @author kongweiguang
fn set_toolbar_snapshot(
    toolbar: &Entity<SerialDebugToolbar>,
    snapshot: SerialDebugSnapshot,
    pending: bool,
    cx: &mut Context<RootView>,
) {
    toolbar.update(cx, |toolbar, cx| {
        toolbar.set_snapshot(snapshot.display, snapshot.dtr, snapshot.rts, pending, cx)
    });
}
