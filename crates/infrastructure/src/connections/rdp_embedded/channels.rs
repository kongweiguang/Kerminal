//! 内置 RDP 动态显示通道的消息构造。
//!
//! @author kongweiguang

use ironrdp_displaycontrol::{client::DisplayControlClient, pdu::DisplayControlMonitorLayout};
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult, connections::rdp_session::normalize_rdp_dimensions,
};

/// 创建独立的动态通道处理器；真正发送前仍需等待服务端能力通告。
pub fn display_control_client() -> DisplayControlClient {
    DisplayControlClient::new(|_| Ok(Vec::new()))
}

/// RDPDR 所需的音频通道只通告空格式，不启用音频播放。
pub fn drive_redirection_audio() -> Rdpsnd {
    Rdpsnd::new(Box::new(NoopRdpsndBackend))
}

/// 与初始尺寸共用边界；上游会把 100..=500 的桌面比例映射到 100、140 或 180 的设备档位。
pub fn display_control_layout(
    width: u16,
    height: u16,
    scale_percent: u16,
) -> AppResult<DisplayControlMonitorLayout> {
    let (width, height, scale_percent) = normalize_rdp_dimensions(width, height, scale_percent);
    DisplayControlMonitorLayout::new_single_primary_monitor(
        u32::from(width),
        u32::from(height),
        Some(u32::from(scale_percent)),
        None,
    )
    .map_err(|error| AppError::infrastructure_with_source("构造 RDP 显示布局失败", error))
}

/// 通道未就绪时明确报错；上游会在编码时按服务端通告限制适配布局。
pub fn encode_display_control_resize(
    stage: &mut ActiveStage,
    width: u16,
    height: u16,
    scale_percent: u16,
) -> AppResult<Vec<u8>> {
    let layout = display_control_layout(width, height, scale_percent)?;
    stage
        .encode_monitor_layout(&layout)
        .ok_or_else(|| AppError::capability_not_supported("RDP display control not ready"))?
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 显示布局失败", error))
}
