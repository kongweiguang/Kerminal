//! Shared GPUI primitives layer: consolidates async request generations, modal focus boundaries, declarative settings forms, large-scale virtual collections and dangerous-operation confirmation.
//!
//! Contains only the minimal cross-feature mechanisms and visual shells with high reuse, strictly consuming `ThemeTokens`, `UiMetrics` and `gpui_kit`
//! native components; no business state, network/disk I/O or hardcoded color values.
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
