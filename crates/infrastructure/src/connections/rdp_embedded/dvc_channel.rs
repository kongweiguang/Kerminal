//! DRDYNVC 静态通道包装：保留动态通道能力但不宣告上游未解压的静态通道压缩。
//!
//! @author kongweiguang

use ironrdp_core::impl_as_any;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::{PduResult, gcc::ChannelName};
use ironrdp_svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};

/// IronRDP 的 SVC 接收路径不解压静态通道；动态通道内层的压缩仍交给上游处理。
#[derive(Debug)]
pub(super) struct DvcChannel {
    pub(super) client: DrdynvcClient,
}

impl DvcChannel {
    /// 复用同一个 DRDYNVC 状态机，避免重新实现显示控制或图形通道协议。
    pub(super) fn new(client: DrdynvcClient) -> Self {
        Self { client }
    }
}

impl_as_any!(DvcChannel);

impl SvcProcessor for DvcChannel {
    /// 保持协议通道名，以便服务器照常创建动态通道。
    fn channel_name(&self) -> ChannelName {
        self.client.channel_name()
    }

    /// 禁止向服务端宣告本接收路径无法解压的 SVC 级压缩。
    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    /// 通道启动与回复仍由锁定版本的 IronRDP 状态机负责。
    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.client.start()
    }

    /// 静态分片校验完成后原样交由上游处理动态通道消息。
    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        self.client.process(payload)
    }
}

impl SvcClientProcessor for DvcChannel {}
