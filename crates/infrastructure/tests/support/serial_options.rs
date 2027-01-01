//! Testing the contract between the serial port parameters and the official Tokio serial port driver settings.
//!
//! @author kongweiguang

use std::{path::PathBuf, time::Duration};

use kerminal_application::{
    AppResult,
    sessions::{SessionOpenCleanupOwner, SessionTransportControl, SessionTransportFactory},
};
use kerminal_domain::sessions::{
    SerialDataBits, SerialFlowControl, SerialParity, SerialSessionTarget, SerialStopBits,
    SessionExitStatus, SessionTarget, TerminalSize,
};
use tokio::{
    sync::{Mutex, Semaphore},
    task::JoinHandle,
};
use tokio_serial::{DataBits, FlowControl, Parity, StopBits};
use tokio_util::sync::CancellationToken;

use super::{
    SerialControlRegistry, SerialControlState, SerialOpenCleanupOwner, SerialRuntimeConfig,
    SerialSessionTransportControl, SerialSessionTransportFactory, SerialSettings,
};

/// It has been confirmed that the 5N2 software flow control parameters, after being normalized based on the UI/old configuration settings, will not be downgraded by the driver adapter.
#[test]
fn maps_each_serial_setting_without_fallback() {
    let target = SerialSessionTarget {
        device: PathBuf::from("COM7"),
        baud_rate: 115_200,
        data_bits: SerialDataBits::Five,
        stop_bits: SerialStopBits::Two,
        parity: SerialParity::Odd,
        flow_control: SerialFlowControl::Software,
    };

    let settings = SerialSettings::from_target(&target).expect("valid serial settings");

    assert_eq!(settings.baud_rate, 115_200);
    assert_eq!(settings.data_bits, DataBits::Five);
    assert_eq!(settings.stop_bits, StopBits::Two);
    assert_eq!(settings.parity, Parity::Odd);
    assert_eq!(settings.flow_control, FlowControl::Software);
}

/// Reject rates that exceed the range specified for frozen versions, to avoid relying on drivers for implicit corrections.
#[test]
fn rejects_baud_rate_outside_legacy_range() {
    let mut target = SerialSessionTarget::new(PathBuf::from("COM7"));
    target.baud_rate = 4_000_001;

    assert!(SerialSettings::from_target(&target).is_err());
}

/// When the deadline is reached, the JoinHandle remains retained. Unpublished isolation registries are used in the testing process. In the future, these resources can be reclaimed by the same device’s owner.
///
/// @author kongweiguang
#[tokio::test]
async fn close_timeout_retains_serial_owner_for_retry() {
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let gate = std::sync::Arc::new(Semaphore::new(0));
    let worker_gate = std::sync::Arc::clone(&gate);
    let task: JoinHandle<AppResult<SessionExitStatus>> = tokio::spawn(async move {
        task_cancellation.cancelled().await;
        let _permit = worker_gate.acquire().await.expect("test gate remains open");
        Ok(SessionExitStatus {
            code: None,
            signal: Some("serial session closed".to_owned()),
            success: true,
        })
    });
    let control = SerialSessionTransportControl {
        registry: SerialControlRegistry::default(),
        id: uuid::Uuid::new_v4(),
        cancellation,
        state: Mutex::new(SerialControlState {
            task: Some(task),
            finished: None,
        }),
    };

    assert!(
        control
            .close_until(tokio::time::Instant::now() + Duration::from_millis(20))
            .await
            .is_err()
    );
    assert!(control.state.lock().await.task.is_some());

    gate.add_permits(1);
    control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(1))
        .await
        .expect("retry closes after the worker releases its permit");
    assert!(control.state.lock().await.task.is_none());
}

/// When the blocking device’s open operation is not completed, cancel the error and carry over the owner information. After the deadline times out, it is still possible to reclose the device and continue working on the same task.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_blocking_open_retains_cleanup_owner_until_worker_finishes() {
    let (release, wait) = std::sync::mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        let _ = wait.recv();
        Err(tokio_serial::Error::new(
            tokio_serial::ErrorKind::Unknown,
            "simulated open failure",
        ))
    });
    let owner = SerialOpenCleanupOwner::new(task);

    assert!(
        owner
            .close_until(tokio::time::Instant::now() + Duration::from_millis(20))
            .await
            .is_err()
    );
    assert!(owner.state.lock().await.task.is_some());

    release.send(()).expect("release blocking open");
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(1))
        .await
        .expect("retry joins worker after the device operation ends");
    assert!(owner.state.lock().await.task.is_none());
}

/// Cancel before the device is opened. Do not create a cleanup owner to avoid unnecessarily occupying the session slot.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_serial_open_before_spawn_has_no_cleanup_owner() {
    let factory = SerialSessionTransportFactory::new(SerialRuntimeConfig::default())
        .expect("valid runtime config");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let target = SessionTarget::Serial(SerialSessionTarget::new(PathBuf::from("COM7")));

    let error = factory
        .open(
            &target,
            TerminalSize::new(80, 24, 0, 0).expect("valid terminal size"),
            cancellation,
        )
        .await
        .err()
        .expect("pre-cancelled open must fail");
    let (_, cleanup) = error.into_parts();

    assert!(cleanup.is_none());
}
