//! SSH 远端端口转发路由器：统一维护精确端口、动态 pending 与取消未知时的端口隔离。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::connections::SshHostKeyPolicy;
use russh::client::Msg;
use tokio::sync::mpsc;

use super::agent_forward;

const UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE: &str =
    "此前动态转发建立结果未知，请关闭此连接并重新连接后重试";

/// 区分尚未入队和结果未知，防止把取消、超时或无法辨明的回执误当作远端没有创建 listener。
pub(super) enum RemoteForwardRequestFailure {
    Definitive(AppError),
    Unknown(AppError),
}

/// 所有路由变更共用一把锁，避免端口退休与动态 pending 提升之间出现错误接收窗口。
#[derive(Default)]
pub(super) struct ForwardRouter {
    pub(super) state: StdMutex<ForwardRouterState>,
    pub(super) host_key_policy: SshHostKeyPolicy,
    pub(super) agent: Option<Arc<agent_forward::AgentForward>>,
}

/// retired 只接受非零 u16 端口，每个 peer 最多 65535 项；未知取消结果不能因容量策略被提前遗忘。
#[derive(Default)]
pub(super) struct ForwardRouterState {
    senders: HashMap<u16, mpsc::Sender<russh::Channel<Msg>>>,
    retired: HashSet<u16>,
    pending: Option<mpsc::Sender<russh::Channel<Msg>>>,
    pending_blocked: bool,
}

impl ForwardRouter {
    /// 拒绝重复与取消结果未知的端口，防止新 listener 抢占旧 listener 的迟到 channel。
    ///
    /// @author kongweiguang
    pub(super) fn register(
        &self,
        port: u32,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let port = checked_remote_forward_route_port(port)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.senders.contains_key(&port) || state.retired.contains(&port) {
            return Err(AppError::conflict(
                "SSH remote-forward port is already registered",
            ));
        }
        state.senders.insert(port, sender);
        Ok(())
    }

    /// 动态分配端口在服务器答复前不可知，因此只允许一个未完成的动态请求。
    ///
    /// @author kongweiguang
    pub(super) fn register_pending(
        &self,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.pending_blocked {
            return Err(AppError::conflict(UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE));
        }
        if state.pending.is_some() {
            return Err(AppError::conflict(
                "SSH dynamic remote-forward request is already pending",
            ));
        }
        state.pending = Some(sender);
        Ok(())
    }

    /// 在同一临界区迁移 pending；冲突也释放本次 pending，但不能覆盖尚未确认取消的旧端口。
    ///
    /// @author kongweiguang
    pub(super) fn promote_pending(
        &self,
        port: u32,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.pending = None;
        let port = checked_remote_forward_route_port(port)?;
        if state.pending_blocked {
            return Err(AppError::conflict(UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE));
        }
        if state.senders.contains_key(&port) || state.retired.contains(&port) {
            return Err(AppError::conflict(
                "SSH remote-forward port is already registered",
            ));
        }
        state.senders.insert(port, sender);
        Ok(())
    }

    /// 在发送 cancel 前原子屏蔽旧端口；ACK 前的迟到 channel 不能落入无关动态 pending。
    ///
    /// @author kongweiguang
    pub(super) fn retire(&self, port: u32) -> AppResult<()> {
        let port = checked_remote_forward_route_port(port)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.senders.remove(&port);
        state.retired.insert(port);
        Ok(())
    }

    /// 同一 peer 的接收循环已处理成功取消 ACK 后才允许复用；失败与超时保留隔离状态供重试。
    ///
    /// @author kongweiguang
    pub(super) fn confirm_cancel(&self, port: u16) {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retired
            .remove(&port);
    }

    /// 请求已明确失败时只释放本次申请；不能清除先前尚未知晓结果的退休端口或动态阻塞。
    ///
    /// @author kongweiguang
    pub(super) fn remove_request(&self, requested_port: u16) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if requested_port == 0 {
            state.pending = None;
        } else {
            state.senders.remove(&requested_port);
        }
    }

    /// 未知固定结果保留端口隔离，未知动态结果锁住新动态申请；peer owner 继续负责最终断开回收。
    ///
    /// @author kongweiguang
    pub(super) fn retain_unknown_request(&self, requested_port: u16) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if requested_port == 0 {
            state.pending = None;
            state.pending_blocked = true;
        } else {
            state.senders.remove(&requested_port);
            state.retired.insert(requested_port);
        }
    }

    /// lease 关闭时不再接纳 remote-forward channel。
    ///
    /// @author kongweiguang
    pub(super) fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.senders.clear();
        state.retired.clear();
        state.pending = None;
        state.pending_blocked = false;
    }

    /// 优先精确路由，退休端口拒绝回退；其它合法未知端口仍覆盖动态 success→promote 的短暂窗口。
    ///
    /// @author kongweiguang
    pub(super) fn sender(&self, port: u32) -> Option<mpsc::Sender<russh::Channel<Msg>>> {
        let port = checked_remote_forward_route_port(port).ok()?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(sender) = state.senders.get(&port) {
            return Some(sender.clone());
        }
        if state.retired.contains(&port) || state.pending_blocked {
            return None;
        }
        state.pending.clone()
    }
}

/// russh 0.62.5 将明确拒绝与畸形成功回执都映射为 RequestDenied，只有 SendError 能证明未入队。
///
/// @author kongweiguang
pub(super) fn is_definitive_remote_forward_request_failure(error: &russh::Error) -> bool {
    matches!(error, russh::Error::SendError)
}

/// 路由身份限制为有效 TCP 端口，既拒绝异常协议值，也给 peer 内退休集合提供固定上限。
///
/// @author kongweiguang
pub(super) fn checked_remote_forward_route_port(port: u32) -> AppResult<u16> {
    u16::try_from(port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| AppError::invalid("SSH remote-forward route port is invalid"))
}

/// 将 Russh/RFC 的回执转换为 listener 端口；固定请求的空回执表示原请求端口已绑定。
pub(super) fn effective_remote_forward_port(
    requested_port: u16,
    returned_port: u32,
) -> AppResult<u16> {
    let effective_port = if requested_port == 0 {
        returned_port
    } else if returned_port == 0 || returned_port == u32::from(requested_port) {
        u32::from(requested_port)
    } else {
        return Err(AppError::infrastructure(
            "SSH server returned a different remote-forward port",
        ));
    };
    if effective_port == 0 || effective_port > u32::from(u16::MAX) {
        return Err(AppError::infrastructure(
            "SSH server returned an invalid remote-forward port",
        ));
    }
    u16::try_from(effective_port)
        .map_err(|_| AppError::infrastructure("SSH server returned an invalid remote-forward port"))
}
