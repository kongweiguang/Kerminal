//! 后台静默自动更新检测调度：启动延迟首检、运行期 24 小时周期复检与离线候选保护。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::Context;
use kerminal_application::updates::UpdateAvailability;

use super::{CheckOrigin, UpdatePanelState, UpdatesPanel, can_check_for_updates};

/// 应用启动后的静默首检延迟，避开首帧渲染、配置加载与终端会话恢复高峰。
pub const AUTO_UPDATE_CHECK_STARTUP_DELAY: Duration = Duration::from_secs(10);

/// 应用常驻运行期间的后台静默复检间隔（24 小时）。
pub const AUTO_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

impl UpdatesPanel {
    /// 按持久化偏好启停后台静默更新调度；未配置更新源的构建不启动定时器，避免无效空转。
    ///
    /// 当用户关闭开关时立即撤销定时器，并静默取消仍在途的后台自动检查（保留用户手动发起的检查或下载）。
    ///
    /// @author kongweiguang
    pub fn set_auto_check_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let updater_configured = self
            .service
            .as_ref()
            .is_some_and(|service| service.availability() == UpdateAvailability::Configured);
        if self.auto_check_enabled == enabled
            && (!enabled || !updater_configured || self.auto_check_task.is_some())
        {
            return;
        }
        self.auto_check_enabled = enabled;
        self.reschedule_auto_check(cx);
        cx.notify();
    }

    /// 重建单飞定时任务代次，防止开关往返切换后出现并存的旧定时器触发重复请求。
    ///
    /// @author kongweiguang
    fn reschedule_auto_check(&mut self, cx: &mut Context<Self>) {
        self.auto_check_schedule_generation = self.auto_check_schedule_generation.wrapping_add(1);
        self.auto_check_task = None;

        if !self.auto_check_enabled {
            self.cancel_in_flight_automatic_check();
            return;
        }

        let updater_configured = self
            .service
            .as_ref()
            .is_some_and(|service| service.availability() == UpdateAvailability::Configured);
        if !updater_configured {
            return;
        }

        let schedule_generation = self.auto_check_schedule_generation;
        let startup_delay = self.auto_check_startup_delay;
        let interval = self.auto_check_interval;

        self.auto_check_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(startup_delay).await;
            let keep_running = this
                .update(cx, |panel, cx| {
                    if !panel.auto_check_enabled
                        || panel.auto_check_schedule_generation != schedule_generation
                    {
                        return false;
                    }
                    panel.trigger_automatic_check(cx);
                    true
                })
                .unwrap_or(false);
            if !keep_running {
                return;
            }

            loop {
                cx.background_executor().timer(interval).await;
                let keep_running = this
                    .update(cx, |panel, cx| {
                        if !panel.auto_check_enabled
                            || panel.auto_check_schedule_generation != schedule_generation
                        {
                            return false;
                        }
                        panel.trigger_automatic_check(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }

    /// 发起一次静默后台更新检查；下载、安装、终态恢复或已有可见下载错误时跳过，绝不覆盖用户操作上下文。
    ///
    /// @author kongweiguang
    pub(super) fn trigger_automatic_check(&mut self, cx: &mut Context<Self>) {
        if !self.auto_check_enabled || self.is_busy() || self.is_host_terminal() {
            return;
        }
        if !can_check_for_updates(&self.state) {
            return;
        }
        if matches!(&self.state, UpdatePanelState::Available(_)) && self.status_is_error {
            // 用户上次手动下载失败的错误提示仍在展示，后台轮询不能静默抹掉错误现场。
            return;
        }
        self.begin_check(CheckOrigin::Automatic, cx);
    }

    /// 仅在当前活动请求是后台静默检查时发出协作取消，不打断用户手动检查或更新包下载。
    ///
    /// @author kongweiguang
    fn cancel_in_flight_automatic_check(&mut self) {
        if !matches!(&self.state, UpdatePanelState::Checking)
            || self.active_check_origin != Some(CheckOrigin::Automatic)
        {
            return;
        }
        if let Some(cancel) = &self.active_cancel
            && !self.cancel_requested
        {
            cancel.cancel();
            self.cancel_requested = true;
        }
    }
}
