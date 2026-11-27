//! RDP 组合键在队列失败和修饰键已持有时的释放边界。
//!
//! @author kongweiguang

use super::*;
use kerminal_application::connections::rdp_session::RdpScancodeKind;

struct FailShortcutRelease {
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
    attempts: AtomicUsize,
}

impl RdpSessionHandle for FailShortcutRelease {
    /// 固定身份使测试只验证同一个会话的输入恢复。
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }

    /// 第三次发送模拟字母松开发生队列错误，后续释放允许成功。
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 2 {
            return Err(AppError::infrastructure("test input queue failure"));
        }
        self.commands.lock().expect("commands").push(command);
        Ok(())
    }

    /// 输入恢复测试不依赖事件流。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }

    /// 此测试不创建实际协议资源。
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// 字母松开失败时仍释放 Windows 键，并将未释放的字母留给失焦清理。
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

/// 已经按住的 Windows 修饰键由原输入路径管理，菜单不能提前释放它。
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
