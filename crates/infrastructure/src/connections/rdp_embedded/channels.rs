//! The built-in RDP dynamic display channel message structure.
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

/// Create a separate dynamic channel processor; it is still necessary to wait for the server's capability announcement before actual transmission can occur.
pub fn display_control_client() -> DisplayControlClient {
    DisplayControlClient::new(|_| Ok(Vec::new()))
}

/// The audio channels required by RDPDR only announce the empty format, and audio playback is not enabled.
pub fn drive_redirection_audio() -> Rdpsnd {
    Rdpsnd::new(Box::new(NoopRdpsndBackend))
}

/// It shares its boundaries with the initial size. At the upstream end, the desktop resolution of 100..=500 will be mapped to device resolutions of 100, 140, or 180.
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

/// The display of the control status is obtained from the same DRDYNVC after packaging. This approach does not create any distinction between items that have not been created yet and those that are already ready for use.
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

/// A clear error message will be displayed when the channel is not ready. The upstream will adapt the layout according to the restrictions announced by the server during encoding.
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
