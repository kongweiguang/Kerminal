//! 文件列表请求和通告的通道就绪与 ACK 门禁。
//!
//! @author kongweiguang

use std::time::Instant;

use ironrdp_session::ActiveStage;
use kerminal_application::{AppError, AppResult, connections::rdp_session::RdpSessionPhase};

use super::super::cliprdr::TextClipboardBackend;
use super::{ClipboardFileManager, EventHub, backend, clipboard, report};

impl ClipboardFileManager {
    /// 待通道就绪时才登记文件格式请求，确保原始帧门禁与上游 FIFO 同步。
    pub(super) fn request_remote_ready(
        &mut self,
        stage: &mut ActiveStage,
    ) -> AppResult<Option<Vec<u8>>> {
        let Some((generation, format)) = self.pending_remote else {
            return Ok(None);
        };
        let channel = clipboard(stage)?;
        if !channel.is_ready() {
            return Ok(None);
        }
        let backend = channel
            .downcast_backend_mut::<TextClipboardBackend>()
            .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
        if !backend.mark_file_requested(generation, format)? {
            self.pending_remote = None;
            return Ok(None);
        }
        let messages = channel.initiate_paste(format).map_err(|error| {
            AppError::infrastructure_with_source("请求远端 RDP 文件列表失败", error)
        })?;
        self.pending_remote = None;
        stage
            .process_svc_processor_messages(messages)
            .map(Some)
            .map_err(|error| {
                AppError::infrastructure_with_source("编码 RDP 文件列表请求失败", error)
            })
    }

    /// 只在通道就绪且扫描成功时发送 IronRDP 内建文件列表通告。
    pub(super) fn announce_ready(
        &mut self,
        stage: &mut ActiveStage,
        events: &EventHub,
        phase: RdpSessionPhase,
    ) -> AppResult<Option<Vec<u8>>> {
        let Some(mut pending) = self.pending_local.take() else {
            return Ok(None);
        };
        if pending.entries.is_none()
            || !clipboard(stage)?.is_ready()
            || !backend(stage)?.can_advertise_file()
        {
            self.pending_local = Some(pending);
            return Ok(None);
        }
        if pending.target.is_some() && Instant::now() >= pending.deadline {
            self.pending_drop = false;
            report(events, phase, "RDP 文件拖放等待确认超时")?;
            return Ok(None);
        }
        let entries = pending
            .entries
            .take()
            .ok_or_else(|| AppError::infrastructure("RDP 文件列表不可用"))?;
        let descriptors = entries
            .iter()
            .map(|entry| entry.descriptor.clone())
            .collect();
        let channel = clipboard(stage)?;
        let messages = match channel.initiate_file_copy(descriptors) {
            Ok(messages) => messages,
            Err(_) => {
                self.pending_drop = false;
                report(events, phase, "远端不支持 RDP 文件剪贴板")?;
                return Ok(None);
            }
        };
        channel
            .downcast_backend_mut::<TextClipboardBackend>()
            .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
            .mark_file_advertised(pending.generation, pending.target)?;
        self.local = Some((pending.generation, entries));
        stage
            .process_svc_processor_messages(messages)
            .map(Some)
            .map_err(|error| {
                AppError::infrastructure_with_source("编码 RDP 文件剪贴板通告失败", error)
            })
    }
}
