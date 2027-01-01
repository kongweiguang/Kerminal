//! Regression tests for SFTP write-pipeline ACK, window, and trusted-checkpoint rules.
//!
//! @author kongweiguang

#[path = "../src/files/transfer/pipeline.rs"]
mod pipeline;

use pipeline::{SftpWriteAckPipeline, WritePipelineError};

/// The confirmed offset only advances once flush has collected all ACKs and sync has completed.
#[test]
fn checkpoint_advances_only_after_all_acks_and_sync() {
    let mut pipeline = SftpWriteAckPipeline::new(100, 2, 4).expect("valid policy");
    let first = pipeline.reserve_write(4).expect("first packet fits");
    let second = pipeline.reserve_write(4).expect("second packet fits");

    pipeline.acknowledge(first).expect("first ACK matches");
    assert_eq!(pipeline.confirmed_offset(), 100);
    assert_eq!(
        pipeline.confirm_synced(),
        Err(WritePipelineError::AcknowledgementsPending),
    );

    pipeline
        .acknowledge(second)
        .expect("flush confirms second packet");
    assert_eq!(pipeline.confirmed_offset(), 100);
    assert_eq!(pipeline.confirm_synced(), Ok(108));
    assert_eq!(pipeline.confirmed_offset(), 108);
    assert_eq!(pipeline.in_flight_bytes(), 0);
}

/// The window budget includes both unacknowledged bytes and acknowledged-but-not-yet-persisted bytes.
#[test]
fn request_window_is_bounded_until_sync() {
    let mut pipeline = SftpWriteAckPipeline::new(0, 2, 4).expect("valid policy");
    let first = pipeline.reserve_write(4).expect("first packet fits");
    pipeline
        .reserve_write(4)
        .expect("second packet fills window");
    assert_eq!(pipeline.in_flight_bytes(), pipeline.window_bytes());
    assert_eq!(
        pipeline.reserve_write(1),
        Err(WritePipelineError::WindowFull),
    );

    pipeline.acknowledge(first).expect("first ACK matches");
    assert_eq!(pipeline.in_flight_bytes(), pipeline.window_bytes());
    assert_eq!(
        pipeline.reserve_write(1),
        Err(WritePipelineError::WindowFull),
    );
}

/// Out-of-order or duplicate ACKs are rejected; later data must not skip past missing write requests into the checkpoint.
#[test]
fn acknowledgements_must_match_fifo_write_order() {
    let mut pipeline = SftpWriteAckPipeline::new(0, 2, 4).expect("valid policy");
    let first = pipeline.reserve_write(2).expect("first packet fits");
    let second = pipeline.reserve_write(2).expect("second packet fits");
    assert_eq!(
        pipeline.acknowledge(second),
        Err(WritePipelineError::AcknowledgementOutOfOrder),
    );
    pipeline.acknowledge(first).expect("first ACK matches");
    assert_eq!(
        pipeline.acknowledge(first),
        Err(WritePipelineError::AcknowledgementOutOfOrder),
    );
}

/// After failure, a rebuilt pipeline may only continue from the last confirmed offset; leftover partial lengths take no part in inference.
#[test]
fn failed_pipeline_keeps_last_confirmed_checkpoint() {
    let mut pipeline = SftpWriteAckPipeline::new(512, 2, 4).expect("valid policy");
    let first = pipeline.reserve_write(4).expect("packet fits");
    pipeline.acknowledge(first).expect("server ACK received");
    pipeline.confirm_synced().expect("durable checkpoint");
    let _unconfirmed = pipeline.reserve_write(4).expect("next packet fits");

    assert_eq!(pipeline.confirmed_offset(), 516);
    assert_eq!(pipeline.in_flight_bytes(), 4);
    let retry = SftpWriteAckPipeline::new(pipeline.confirmed_offset(), 2, 4)
        .expect("retry starts at trusted offset");
    assert_eq!(retry.confirmed_offset(), 516);
}

/// Invalid network policies, empty writes, and over-packet requests are all rejected before sending.
#[test]
fn invalid_window_and_write_sizes_are_rejected() {
    assert_eq!(
        SftpWriteAckPipeline::new(0, 0, 4).err(),
        Some(WritePipelineError::InvalidPolicy),
    );
    let mut pipeline = SftpWriteAckPipeline::new(0, 1, 4).expect("valid policy");
    assert_eq!(
        pipeline.reserve_write(0),
        Err(WritePipelineError::EmptyWrite),
    );
    assert_eq!(
        pipeline.reserve_write(5),
        Err(WritePipelineError::PacketTooLarge),
    );
}
