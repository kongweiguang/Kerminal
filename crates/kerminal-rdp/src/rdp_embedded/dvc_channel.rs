//! DRDYNVC Static Channel Packaging: Retains the ability to use dynamic channels, but does not declare static channels that have not been decompressed from the upstream side.
//!
//! @author kongweiguang

use ironrdp_core::impl_as_any;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::{PduResult, gcc::ChannelName};
use ironrdp_svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};

/// The SVC receiving path of IronRDP does not decompress static channels; the compression of dynamic channels is still handled by the upstream system.
#[derive(Debug)]
pub(super) struct DvcChannel {
    pub(super) client: DrdynvcClient,
}

impl DvcChannel {
    /// Reuse the same DRDYNVC state machine to avoid having to reinvent the display control or graphics channel protocols.
    pub(super) fn new(client: DrdynvcClient) -> Self {
        Self { client }
    }
}

impl_as_any!(DvcChannel);

impl SvcProcessor for DvcChannel {
    /// Keep the protocol channel name, so that the server can continue to create dynamic channels as usual.
    fn channel_name(&self) -> ChannelName {
        self.client.channel_name()
    }

    /// It is prohibited to indicate to the server that this receiving path cannot be decompressed. This is a SVC-level compression method.
    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    /// The activation and response of the channel are still handled by the IronRDP state machine for the locked version.
    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.client.start()
    }

    /// After the static shard verification is completed, the messages are handed over to the upstream party for processing.
    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        self.client.process(payload)
    }
}

impl SvcClientProcessor for DvcChannel {}
