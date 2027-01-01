//! 异步请求代次门禁与可取消状态槽，消除各功能模块手写 `*_generation` 与过期回调覆写风险。
//!
//! 设计约束：
//! - 每次新请求都会单调递增代次并取消上一个 `CancellationToken`；
//! - 刷新期间保留上一次可读结果（`value`），避免出现加载占位挤动布局；
//! - 迟到响应必须通过代次 CAS 校验，过期成功、失败或取消均会被静默丢弃。
//!
//! @author kongweiguang

use gpui_kit::SharedString;
use tokio_util::sync::CancellationToken;

/// 单次异步请求签发的票据，携带请求发起时的代次与取消令牌。
///
/// 异步回调回到 UI 线程后必须将该票据交回 `RequestGate` 或 `AsyncSlot` 校验，
/// 避免仅检查 `token.is_cancelled()` 漏掉“已过取消检查但已被新请求取代”的窗口。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct RequestTicket {
    generation: u64,
    token: CancellationToken,
}

impl RequestTicket {
    /// 读取本票据绑定的单调代次。
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// 借用供后台异步任务监听的取消令牌。
    ///
    /// @author kongweiguang
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    /// 克隆取消令牌以传入 `tokio` 或 `ApplicationTaskExecutor` 异步任务。
    ///
    /// @author kongweiguang
    pub(crate) fn clone_token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// 判断本票据是否已被新请求或显式取消终止。
    ///
    /// @author kongweiguang
    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// 判断本票据是否仍与指定门禁当前代次一致。
    ///
    /// @author kongweiguang
    pub(crate) fn is_current(&self, gate: &RequestGate) -> bool {
        gate.matches(self.generation) && !self.token.is_cancelled()
    }
}

/// 仅管理请求代次 CAS 与 `CancellationToken` 的轻量门禁，适用于不存储单一快照值的写操作或命令流。
///
/// 析构时自动取消在途令牌，防止宿主实体销毁后后台请求继续做无意义工作。
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(crate) struct RequestGate {
    generation: u64,
    active_token: Option<CancellationToken>,
}

impl RequestGate {
    /// 创建尚未发起过请求的空闲门禁。
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 发起新请求：立即取消旧令牌并推进代次（跳过 `0` 哨兵值，防止与默认未初始化代次碰撞）。
    ///
    /// @author kongweiguang
    pub(crate) fn begin(&mut self) -> RequestTicket {
        if let Some(previous) = self.active_token.take() {
            previous.cancel();
        }
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
        let token = CancellationToken::new();
        self.active_token = Some(token.clone());
        RequestTicket {
            generation: self.generation,
            token,
        }
    }

    /// 显式取消在途请求并推进代次，确保即使在取消前已拿到结果的回调也会被拒绝。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel(&mut self) {
        if let Some(previous) = self.active_token.take() {
            previous.cancel();
        }
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
    }

    /// 校验给定代次是否为当前活跃代次；未初始化代次 `0` 永远返回 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn matches(&self, generation: u64) -> bool {
        generation != 0 && self.generation == generation
    }

    /// 校验票据是否仍为活跃未消费状态；已完成或已释放的票据拒绝重复提交。
    ///
    /// @author kongweiguang
    pub(crate) fn accepts(&self, ticket: &RequestTicket) -> bool {
        self.active_token.is_some() && ticket.is_current(self)
    }

    /// 在票据有效时释放当前活跃令牌，防止完成后继续长期持有令牌引用。
    ///
    /// @author kongweiguang
    fn release_if_current(&mut self, ticket: &RequestTicket) -> bool {
        if !self.accepts(ticket) {
            return false;
        }
        self.active_token = None;
        true
    }

    /// 读取当前最新代次。
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// 是否存在尚未结束且未取消的活跃请求令牌。
    ///
    /// @author kongweiguang
    pub(crate) fn has_active(&self) -> bool {
        self.active_token
            .as_ref()
            .is_some_and(|token| !token.is_cancelled())
    }
}

impl Drop for RequestGate {
    /// 宿主实体或状态槽释放时立即触发取消，确保后台任务尽早退出。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(token) = self.active_token.take() {
            token.cancel();
        }
    }
}

/// 携带代次门禁、忙碌状态、错误消息与上一份可读结果的通用异步状态槽。
///
/// 遵循 `design.md` 的防抖动契约：`begin()` 刷新时绝不清空已有 `value`，
/// 调用方通过 `is_initial_loading()` 仅在首次无数据时渲染占位，刷新阶段使用局部图标即可。
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct AsyncSlot<T> {
    gate: RequestGate,
    value: Option<T>,
    busy: bool,
    error: Option<SharedString>,
    last_succeeded_generation: Option<u64>,
}

impl<T> Default for AsyncSlot<T> {
    /// 无需 `T: Default` 即可构造空状态槽，减少泛型约束传染。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

impl<T> AsyncSlot<T> {
    /// 创建尚未加载数据的空闲槽。
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self {
            gate: RequestGate::new(),
            value: None,
            busy: false,
            error: None,
            last_succeeded_generation: None,
        }
    }

    /// 以已有初始快照创建状态槽，适用于从本地索引或缓存预热的视图。
    ///
    /// @author kongweiguang
    pub(crate) fn with_value(value: T) -> Self {
        Self {
            gate: RequestGate::new(),
            value: Some(value),
            busy: false,
            error: None,
            last_succeeded_generation: None,
        }
    }

    /// 启动一次新加载或刷新：取消旧请求、清除上一轮错误并保留旧 `value` 可读。
    ///
    /// @author kongweiguang
    pub(crate) fn begin(&mut self) -> RequestTicket {
        self.busy = true;
        self.error = None;
        self.gate.begin()
    }

    /// 提交成功结果；若票据已过期则丢弃并返回 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn finish_ok(&mut self, ticket: &RequestTicket, value: T) -> bool {
        if !self.gate.release_if_current(ticket) {
            return false;
        }
        self.value = Some(value);
        self.busy = false;
        self.error = None;
        self.last_succeeded_generation = Some(ticket.generation);
        true
    }

    /// 提交失败结果并保留上一份可读结果；若票据已过期则丢弃并返回 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn finish_err(
        &mut self,
        ticket: &RequestTicket,
        error: impl Into<SharedString>,
    ) -> bool {
        if !self.gate.release_if_current(ticket) {
            return false;
        }
        self.busy = false;
        self.error = Some(error.into());
        true
    }

    /// 确认当前请求已取消，不把正常取消渲染为错误提示，并保留已有可读结果。
    ///
    /// 仅校验代次一致（允许调用方直接取消 `ticket.clone_token()` 后回写 `finish_cancelled`），
    /// 避免令牌已置位取消时误判为过期导致 `busy` 永久卡住；新请求或 `cancel()` 已推进代次时仍会被拒绝。
    ///
    /// @author kongweiguang
    pub(crate) fn finish_cancelled(&mut self, ticket: &RequestTicket) -> bool {
        if self.gate.active_token.is_none() || !self.gate.matches(ticket.generation()) {
            return false;
        }
        self.gate.active_token = None;
        self.busy = false;
        true
    }

    /// 主动取消当前在途请求并退出忙碌态，保留已有可读结果。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel(&mut self) {
        self.gate.cancel();
        self.busy = false;
    }

    /// 彻底清空数据、错误并取消在途请求，适用于目标对象切换或会话注销。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.gate.cancel();
        self.value = None;
        self.busy = false;
        self.error = None;
        self.last_succeeded_generation = None;
    }

    /// 在本地直接更新当前值（不推进在途请求代次），用于同步编辑或乐观投影。
    ///
    /// @author kongweiguang
    pub(crate) fn set_value_local(&mut self, value: T) {
        self.value = Some(value);
    }

    /// 仅更新或清除错误提示，适用于外部校验回写。
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>) {
        self.error = error;
    }

    /// 读取当前保留的数据快照。
    ///
    /// @author kongweiguang
    pub(crate) fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// 可变借用当前数据快照，用于局部原地更新避免整份克隆。
    ///
    /// @author kongweiguang
    pub(crate) fn value_mut(&mut self) -> Option<&mut T> {
        self.value.as_mut()
    }

    /// 是否存在尚未落定的异步请求。
    ///
    /// @author kongweiguang
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// 首次尚无任何可读数据时的加载态；仅该状态允许展示占位。
    ///
    /// @author kongweiguang
    pub(crate) fn is_initial_loading(&self) -> bool {
        self.busy && self.value.is_none()
    }

    /// 已有可读数据时的后台刷新态；界面应保持原内容并使用局部忙指示。
    ///
    /// @author kongweiguang
    pub(crate) fn is_refreshing(&self) -> bool {
        self.busy && self.value.is_some()
    }

    /// 读取最近一次已接纳请求的错误信息。
    ///
    /// @author kongweiguang
    pub(crate) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// 是否至少成功提交过一次结果。
    ///
    /// @author kongweiguang
    pub(crate) fn has_succeeded(&self) -> bool {
        self.last_succeeded_generation.is_some()
    }

    /// 读取内部门禁的当前代次。
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.gate.generation()
    }

    /// 校验给定代次是否仍与当前状态槽一致。
    ///
    /// @author kongweiguang
    pub(crate) fn matches(&self, generation: u64) -> bool {
        self.gate.matches(generation)
    }

    /// 只读借用底层请求门禁。
    ///
    /// @author kongweiguang
    pub(crate) fn gate(&self) -> &RequestGate {
        &self.gate
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_async_slot.rs"]
mod tests;
