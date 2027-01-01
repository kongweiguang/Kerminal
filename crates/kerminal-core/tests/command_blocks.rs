//! The command block projection only accepts bounded, single-line UI texts that do not match any existing sensitive command filters.
//!
//! @author kongweiguang

use kerminal_core::model::identity::{PaneId, SessionId, TabId};
use kerminal_core::model::sessions::SessionOwner;
use kerminal_core::sessions::{
    CommandBlockText, CommandBlockTextUnknownReason, MAX_COMMAND_BLOCK_TEXT_BYTES,
    UiInputProjection, UiSessionBinding, UiTerminalCommandSubmissionRequest,
    UiTerminalInputRequest, classify_command_block_text, is_plain_command_enter,
};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyAlternates,
    TerminalKeyEvent,
};

/// Use the Real Domain History filter to define a clear boundary between safe and unknown content, thereby avoiding the need for duplicate filtering logic at the UI level.
///
/// @author kongweiguang
#[test]
fn command_text_is_bounded_and_uses_history_sensitive_filter() {
    assert_eq!(
        classify_command_block_text("  echo safe  "),
        CommandBlockText::Known("echo safe".to_owned())
    );
    let known = classify_command_block_text("echo synthetic-secret");
    assert!(!format!("{known:?}").contains("synthetic-secret"));
    assert_eq!(
        classify_command_block_text("curl -H 'Authorization: Bearer abc'"),
        CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe)
    );
    assert_eq!(
        classify_command_block_text("echo one\necho two"),
        CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe)
    );
    assert_eq!(
        classify_command_block_text(&"x".repeat(MAX_COMMAND_BLOCK_TEXT_BYTES + 1)),
        CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe)
    );
    assert_eq!(
        classify_command_block_text("  \t  "),
        CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe)
    );
}

/// Only a straightforward and unadorned “Enter” key can be used to trigger UI commands. Do not use paste functions or shortcut keys to submit commands.
///
/// @author kongweiguang
#[test]
fn plain_enter_predicate_rejects_ambiguous_input_events() {
    assert!(is_plain_command_enter(&TerminalInputEvent::Key(
        TerminalKeyEvent {
            key: TerminalKey::Enter,
            phase: KeyPhase::Press,
            modifiers: InputModifiers::default(),
        }
    )));
    assert!(is_plain_command_enter(&TerminalInputEvent::Text(
        "\r".to_owned()
    )));
    assert!(!is_plain_command_enter(&TerminalInputEvent::Paste(
        "echo run\n".to_owned()
    )));
    assert!(!is_plain_command_enter(&TerminalInputEvent::Key(
        TerminalKeyEvent {
            key: TerminalKey::Enter,
            phase: KeyPhase::Press,
            modifiers: InputModifiers {
                control: true,
                ..InputModifiers::default()
            },
        }
    )));
    assert!(!is_plain_command_enter(&TerminalInputEvent::KeyWithText {
        event: TerminalKeyEvent {
            key: TerminalKey::Enter,
            phase: KeyPhase::Press,
            modifiers: InputModifiers::default(),
        },
        text: "\r".to_owned(),
        alternates: TerminalKeyAlternates {
            shifted: Some('c'),
            ..TerminalKeyAlternates::default()
        },
    }));
}

/// The debug format should not copy any trusted candidate data or UI input events into the log or diagnostic text.
///
/// @author kongweiguang
#[test]
fn submission_debug_redacts_command_and_input() {
    let secret = "synthetic-secret-marker";
    let submission = UiTerminalCommandSubmissionRequest {
        input: UiTerminalInputRequest {
            binding: UiSessionBinding {
                session_id: SessionId::new(),
                owner: SessionOwner::Ui {
                    tab_id: TabId::new(),
                    pane_id: PaneId::new(),
                },
                session_generation: 1,
            },
            expected_context: None,
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Text(secret.to_owned()),
        },
        command: secret.to_owned(),
    };

    let debug = format!("{submission:?}");
    assert!(!debug.contains(secret));
}
