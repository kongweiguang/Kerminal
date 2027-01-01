//! 共享 GPUI 原语层：收敛异步请求代次、模态焦点边界、声明式设置表单、万级虚拟集合与危险操作确认。
//!
//! 仅沉淀跨功能高频复用的最小机制与视觉壳，严格消费 `ThemeTokens`、`UiMetrics` 与 `gpui_kit`
//! 原生组件；不包含业务状态、网络/磁盘 I/O 或硬编码色值。
//!
//! @author kongweiguang

pub(crate) mod async_slot;
pub(crate) mod confirm_host;
pub(crate) mod form_builder;
pub(crate) mod modal_boundary;
pub(crate) mod virtual_collection;

pub(crate) use async_slot::{AsyncSlot, RequestGate, RequestTicket};
#[allow(
    unused_imports,
    reason = "共享原语统一重导出入口，供 features 与 root 分批消费"
)]
pub(crate) use confirm_host::{ConfirmCallbacks, ConfirmHost, ConfirmRequest};
#[allow(
    unused_imports,
    reason = "共享原语统一重导出入口，供 features 与 root 分批消费"
)]
pub(crate) use form_builder::{
    FormBuilder, FormFieldSpec, SETTINGS_CONTENT_MAX_WIDTH, SettingRow, SettingSection,
    settings_page_container,
};
#[allow(
    unused_imports,
    reason = "共享原语统一重导出入口，供 features 与 root 分批消费"
)]
pub(crate) use modal_boundary::{ModalBoundary, ModalBoundaryState};
#[allow(
    unused_imports,
    reason = "共享原语统一重导出入口，供 features 与 root 分批消费"
)]
pub(crate) use virtual_collection::{
    VirtualCollectionEmptyCopy, VirtualCollectionEvent, VirtualCollectionModel,
    VirtualCollectionView,
};
