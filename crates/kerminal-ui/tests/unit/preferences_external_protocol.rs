//! External protocol actions are only available when there are fresh, supported states available.
//!
//! @author kongweiguang

use kerminal_application::platform::ExternalProtocolStatus;

use super::{ExternalProtocolAction, external_protocol_action};

/// The registration process requires that the service’s status, support status, and current state be confirmed before proceeding.
#[test]
fn offers_register_only_for_confirmed_unregistered_state() {
    assert_eq!(
        external_protocol_action(
            true,
            Some(ExternalProtocolStatus {
                supported: true,
                registered: false,
            }),
            false,
            false,
        ),
        Some(ExternalProtocolAction::Register)
    );
    assert_eq!(
        external_protocol_action(
            true,
            Some(ExternalProtocolStatus {
                supported: true,
                registered: true,
            }),
            false,
            false,
        ),
        Some(ExternalProtocolAction::Unregister)
    );
}

/// Do not submit system changes again when the system is not assembled, does not support operations, is in operation, or is pending read-back.
#[test]
fn blocks_actions_until_status_is_read_back() {
    let ready = Some(ExternalProtocolStatus {
        supported: true,
        registered: false,
    });
    assert_eq!(external_protocol_action(false, ready, false, false), None);
    assert_eq!(external_protocol_action(true, None, false, false), None);
    assert_eq!(
        external_protocol_action(
            true,
            Some(ExternalProtocolStatus {
                supported: false,
                registered: false,
            }),
            false,
            false,
        ),
        None
    );
    assert_eq!(external_protocol_action(true, ready, true, false), None);
    assert_eq!(external_protocol_action(true, ready, false, true), None);
}
