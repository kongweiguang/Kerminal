//! SFTP writes an acknowledgment record; only after all pending requests are confirmed and synchronization is completed, can a trusted checkpoint be established.
//!
//! @author kongweiguang

use std::collections::VecDeque;

/// It represents the serial number of the write request submitted to the SFTP client. Acknowledge messages must be processed in the order of the requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteTicket(u64);

/// The pipeline capacity or server confirmation order does not meet the required conditions for a reliable process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePipelineError {
    InvalidPolicy,
    EmptyWrite,
    PacketTooLarge,
    WindowFull,
    SequenceExhausted,
    UnexpectedAcknowledgement,
    AcknowledgementOutOfOrder,
    AcknowledgementsPending,
    NothingToSync,
    OffsetOverflow,
}

#[derive(Debug, Clone, Copy)]
struct PendingWrite {
    ticket: WriteTicket,
    bytes: u32,
}

/// The single transfer pipeline limits the requested size and the number of unacknowledged bytes. Checkpoints do not infer what the server may have already received.
#[derive(Debug)]
pub struct SftpWriteAckPipeline {
    confirmed_offset: u64,
    next_sequence: u64,
    packet_bytes: u32,
    window_bytes: u64,
    pending_bytes: u64,
    acknowledged_since_sync: u64,
    pending: VecDeque<PendingWrite>,
}

impl SftpWriteAckPipeline {
    /// Create a new pipeline based on the verified configuration and the last valid offset. Checkpoints will not be automatically generated based on the length of partial files.
    pub fn new(
        confirmed_offset: u64,
        pipeline_depth: usize,
        packet_bytes: u32,
    ) -> Result<Self, WritePipelineError> {
        if pipeline_depth == 0 || packet_bytes == 0 {
            return Err(WritePipelineError::InvalidPolicy);
        }
        let window_bytes = (pipeline_depth as u64)
            .checked_mul(packet_bytes as u64)
            .ok_or(WritePipelineError::InvalidPolicy)?;
        Ok(Self {
            confirmed_offset,
            next_sequence: 1,
            packet_bytes,
            window_bytes,
            pending_bytes: 0,
            acknowledged_since_sync: 0,
            pending: VecDeque::new(),
        })
    }

    /// A bounded write request slot is reserved for this purpose. The caller will only wait for the ACK of the ticket after actually writing the corresponding packet.
    pub fn reserve_write(&mut self, bytes: u32) -> Result<WriteTicket, WritePipelineError> {
        if bytes == 0 {
            return Err(WritePipelineError::EmptyWrite);
        }
        if bytes > self.packet_bytes {
            return Err(WritePipelineError::PacketTooLarge);
        }
        let in_flight = self
            .pending_bytes
            .checked_add(self.acknowledged_since_sync)
            .ok_or(WritePipelineError::WindowFull)?;
        if in_flight
            .checked_add(bytes as u64)
            .is_none_or(|next| next > self.window_bytes)
        {
            return Err(WritePipelineError::WindowFull);
        }
        let next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(WritePipelineError::SequenceExhausted)?;
        let ticket = WriteTicket(self.next_sequence);
        self.next_sequence = next_sequence;
        self.pending_bytes += bytes as u64;
        self.pending.push_back(PendingWrite { ticket, bytes });
        Ok(ticket)
    }

    /// Pair each SFTP status acknowledgment with the earliest unacknowledged write request. This ensures that duplicate or disordered acknowledgments are avoided.
    pub fn acknowledge(&mut self, ticket: WriteTicket) -> Result<(), WritePipelineError> {
        let Some(front) = self.pending.front().copied() else {
            return Err(WritePipelineError::UnexpectedAcknowledgement);
        };
        if front.ticket != ticket {
            return Err(WritePipelineError::AcknowledgementOutOfOrder);
        }
        self.pending.pop_front();
        self.pending_bytes -= front.bytes as u64;
        self.acknowledged_since_sync = self
            .acknowledged_since_sync
            .checked_add(front.bytes as u64)
            .ok_or(WritePipelineError::WindowFull)?;
        Ok(())
    }

    /// After the SFTP flush confirms that all write requests have been processed, and fsync is successful, the atomic progress checkpoint offset is updated accordingly.
    pub fn confirm_synced(&mut self) -> Result<u64, WritePipelineError> {
        if !self.pending.is_empty() {
            return Err(WritePipelineError::AcknowledgementsPending);
        }
        if self.acknowledged_since_sync == 0 {
            return Err(WritePipelineError::NothingToSync);
        }
        self.confirmed_offset = self
            .confirmed_offset
            .checked_add(self.acknowledged_since_sync)
            .ok_or(WritePipelineError::OffsetOverflow)?;
        self.acknowledged_since_sync = 0;
        Ok(self.confirmed_offset)
    }

    /// Returns the offset where both ACK and sync operations are completed. This parameter can only be used for publishing progress/checkpoints.
    pub const fn confirmed_offset(&self) -> u64 {
        self.confirmed_offset
    }

    /// Returns the total number of bytes that have not yet been acknowledged or synchronized. This value reflects the actual memory window available for processing these bytes.
    pub const fn in_flight_bytes(&self) -> u64 {
        self.pending_bytes + self.acknowledged_since_sync
    }

    /// Returns the maximum amount of bytes that can be transmitted during the transmission process, as specified by the network parameters.
    pub const fn window_bytes(&self) -> u64 {
        self.window_bytes
    }
}
