//! Regression test for the frozen default line configuration of the serial target.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::sessions::{
    SerialDataBits, SerialFlowControl, SerialParity, SerialSessionTarget, SerialStopBits,
};

/// Fixes the compatible default when an old connection config does not fill in the line configuration, avoiding the new enum changing existing serial behavior.
///
/// @author kongweiguang
#[test]
fn target_constructor_uses_frozen_9600_8n1_without_flow_control() {
    let target = SerialSessionTarget::new(PathBuf::from("COM1"));

    assert_eq!(target.baud_rate, 9600);
    assert_eq!(target.data_bits, SerialDataBits::Eight);
    assert_eq!(target.stop_bits, SerialStopBits::One);
    assert_eq!(target.parity, SerialParity::None);
    assert_eq!(target.flow_control, SerialFlowControl::None);
}
