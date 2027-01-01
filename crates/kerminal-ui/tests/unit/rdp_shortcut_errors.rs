//! Release boundaries for RDP combos when queueing fails or modifiers are already held.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::connections::rdp_session::RdpScancodeKind;

struct FailShortcutRelease {
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
    attempts: AtomicUsize,
}

impl RdpSessionHandle for FailShortcutRelease {
    /// A fixed identity keeps the test verifying input recovery for the same session only.
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }

    /// The third send simulates a queue error on the letter release; subsequent releases are allowed to succeed.
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 2 {
            return Err(AppError::infrastructure("test input queue failure"));
        }
        self.commands.lock().expect("commands").push(command);
        Ok(())
    }

    /// Input-recovery tests do not depend on the event stream.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }

    /// This test creates no actual protocol resources.
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// When the letter release fails, the Windows key is still released and the unreleased letter is left for focus-loss cleanup.
#[gpui_kit::test]
fn rdp_shortcut_failed_release_is_retained_for_cleanup(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.session = Some(Arc::new(FailShortcutRelease {
                commands: commands.clone(),
                attempts: AtomicUsize::new(0),
            }));
            crate::features::rdp::toolbar_controls::send_windows_shortcut(view, 0x20, cx);
            assert!(view.detail.is_some());
            assert!(
                view.pressed_keys
                    .values()
                    .any(|&(code, kind)| { code == 0x20 && kind == RdpScancodeKind::Normal })
            );
            view.release_capture().expect("retry key release");
            assert!(view.pressed_keys.is_empty());
        });
    });
    assert_eq!(
        *commands.lock().unwrap(),
        vec![
            RdpInputCommand::KeyScancode {
                scancode: 0x5b,
                kind: RdpScancodeKind::Extended,
                pressed: true
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x20,
                kind: RdpScancodeKind::Normal,
                pressed: true
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x5b,
                kind: RdpScancodeKind::Extended,
                pressed: false
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x20,
                kind: RdpScancodeKind::Normal,
                pressed: false
            },
            RdpInputCommand::ReleaseAllModifiers,
        ]
    );
}

/// An already-held Windows modifier is managed by the original input path; menus must not release it early.
#[gpui_kit::test]
fn rdp_shortcut_preserves_existing_windows_modifier(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            let _ = view.keyboard.encode_modifiers_changed(gpui_kit::Modifiers {
                platform: true,
                ..Default::default()
            });
            crate::features::rdp::toolbar_controls::send_windows_shortcut(view, 0x26, cx);
        });
    });
    assert_eq!(
        *commands.lock().unwrap(),
        vec![
            RdpInputCommand::KeyScancode {
                scancode: 0x26,
                kind: RdpScancodeKind::Normal,
                pressed: true
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x26,
                kind: RdpScancodeKind::Normal,
                pressed: false
            },
        ]
    );
}
