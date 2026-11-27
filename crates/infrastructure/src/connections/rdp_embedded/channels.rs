//! 内置 RDP 动态显示通道的消息构造。
//!
//! @author kongweiguang

use ironrdp_displaycontrol::{client::DisplayControlClient, pdu::DisplayControlMonitorLayout};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult, connections::rdp_session::normalize_rdp_dimensions,
};

use super::dvc_channel::DvcChannel;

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

/// 显示控制状态从包装后的同一 DRDYNVC 获取，不改变未创建与未就绪的区别。
pub(super) fn display_control_ready(stage: &mut ActiveStage) -> Option<bool> {
    let channel = stage.get_svc_processor::<DvcChannel>()?;
    if let Some(display) = channel.client.get_dvc::<DisplayControlClient>() {
        Some(display.processor().ready())
    } else {
        channel
            .client
            .has_registered_dvc::<DisplayControlClient>()
            .then_some(false)
    }
}

/// 通道未就绪时明确报错；上游会在编码时按服务端通告限制适配布局。
pub fn encode_display_control_resize(
    stage: &mut ActiveStage,
    width: u16,
    height: u16,
    scale_percent: u16,
) -> AppResult<Vec<u8>> {
    let layout = display_control_layout(width, height, scale_percent)?;
    let channel = stage
        .get_svc_processor::<DvcChannel>()
        .ok_or_else(|| AppError::capability_not_supported("RDP display control not ready"))?;
    let display = channel
        .client
        .get_dvc::<DisplayControlClient>()
        .ok_or_else(|| AppError::capability_not_supported("RDP display control not ready"))?;
    if channel
        .client
        .tunnel_for_channel(display.channel_id())
        .is_some()
    {
        return Err(AppError::capability_not_supported(
            "RDP display control tunnel",
        ));
    }
    let messages = display
        .processor()
        .encode_monitor_layout(display.channel_id(), &layout)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 显示布局失败", error))?;
    stage
        .process_svc_messages_by_name(&DrdynvcClient::NAME, messages)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 显示布局失败", error))
}
