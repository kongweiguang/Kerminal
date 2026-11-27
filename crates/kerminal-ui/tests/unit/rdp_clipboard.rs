//! RDP 剪贴板与原生文件拖放的窗口和异步回归。
//!
//! @author kongweiguang

use super::*;
use gpui_kit::{
    ExternalPaths, FileDropEvent, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    VisualTestContext, point, px,
};
use kerminal_application::connections::rdp_session::{RdpClipboardContent, RdpSystemClipboardPort};
use std::{path::PathBuf, sync::atomic::AtomicBool};
use tokio::sync::oneshot;

#[derive(Default)]
struct MockClipboard {
    content: Mutex<Option<RdpClipboardContent>>,
    writes: Mutex<Vec<RdpClipboardContent>>,
    read_gate: Mutex<Option<oneshot::Receiver<()>>>,
    write_gate: Mutex<Option<oneshot::Receiver<()>>>,
    fail_writes: AtomicBool,
}

#[async_trait]
impl RdpSystemClipboardPort for MockClipboard {
    /// 先捕获本次快照，再由测试控制回执顺序，覆盖迟到读取。
    async fn read(&self) -> AppResult<Option<RdpClipboardContent>> {
        let content = self.content.lock().expect("clipboard").clone();
        let gate = self.read_gate.lock().expect("read gate").take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(content)
    }

    /// 文本端口保持完整契约，视图优先使用 GPUI 的同步文本写入。
    async fn write_text(&self, text: String) -> AppResult<()> {
        self.write(RdpClipboardContent::Text(text)).await
    }

    /// 记录真实传入的 PNG，并允许测试延迟写入回执。
    async fn write_image_png(&self, bytes: Arc<[u8]>) -> AppResult<()> {
        self.write(RdpClipboardContent::ImagePng(bytes)).await
    }

    /// 文件保持原有顺序，模拟系统粘贴板读回相同路径。
    async fn write_files(&self, paths: Vec<PathBuf>) -> AppResult<()> {
        self.write(RdpClipboardContent::Files(paths)).await
    }
}

impl MockClipboard {
    /// 将写入和随后读回绑定，使测试能发现双向回声。
    async fn write(&self, content: RdpClipboardContent) -> AppResult<()> {
        let gate = self.write_gate.lock().expect("write gate").take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("mock clipboard write failed"));
        }
        self.writes.lock().expect("writes").push(content.clone());
        *self.content.lock().expect("clipboard") = Some(content);
        Ok(())
    }
}

/// 交替推进 GPUI 和独立 Tokio 测试运行时，不等待真实系统时间。
fn pump(runtime: &tokio::runtime::Runtime, visual: &mut VisualTestContext) {
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
}

/// 连接内存句柄并注入模拟端口，不读取用户配置或真实剪贴板。
fn connect(
    view: &Entity<RdpSessionView>,
    visual: &mut VisualTestContext,
    clipboard: Arc<MockClipboard>,
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
) {
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.system_clipboard = Some(clipboard);
            view.session = Some(Arc::new(RecordingHandle {
                commands,
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.metadata.resolution = (1024, 768);
            cx.notify();
        })
    });
}

/// 使用画布实际命中区域投递文件，避免测试绕过拖放入口。
fn drop_on_canvas(
    view: &Entity<RdpSessionView>,
    visual: &mut VisualTestContext,
    paths: Vec<PathBuf>,
) {
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    let position = visual.update(|_, app| {
        let bounds = view.read(app).canvas_bounds.expect("canvas measured");
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        )
    });
    let paths = ExternalPaths(paths.into_iter().collect());
    visual.simulate_event(FileDropEvent::Entered {
        position: point(px(1.0), px(1.0)),
        paths,
    });
    visual.simulate_event(FileDropEvent::Pending { position });
    visual.simulate_event(FileDropEvent::Submit { position });
}

/// 模拟完整 Ctrl+V，便于验证剪贴板投递和按键之间的顺序。
fn press_paste(visual: &mut VisualTestContext) {
    visual.simulate_modifiers_change(Modifiers {
        control: true,
        ..Default::default()
    });
    let keystroke = Keystroke::parse("ctrl-v").expect("paste shortcut");
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent { keystroke });
    visual.simulate_modifiers_change(Modifiers::none());
}

/// 三种类型均精确发送一次；文件顺序变化不会造成重复发布。
#[gpui_kit::test]
fn rdp_clipboard_local_types_and_duplicates(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    let paths = vec![PathBuf::from("b"), PathBuf::from("a")];
    let image: Arc<[u8]> = Arc::from([1, 2, 3]);
    for (content, expected) in [
        (
            RdpClipboardContent::Files(paths.clone()),
            RdpInputCommand::SetClipboardFiles(paths),
        ),
        (
            RdpClipboardContent::ImagePng(image.clone()),
            RdpInputCommand::SetClipboardImagePng(image),
        ),
        (
            RdpClipboardContent::Text("hello".into()),
            RdpInputCommand::SetClipboardText("hello".into()),
        ),
    ] {
        *port.content.lock().unwrap() = Some(content);
        visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
        pump(&runtime, visual);
        visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
        pump(&runtime, visual);
        assert_eq!(commands.lock().unwrap().last(), Some(&expected));
    }
    assert_eq!(commands.lock().unwrap().len(), 3);
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Files(vec!["a".into(), "b".into()]));
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Files(vec!["b".into(), "a".into()]));
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    assert_eq!(commands.lock().unwrap().len(), 4);
}

/// 远端图片和文件完成系统写入后展示提示，读回同一内容不会再次发送。
#[gpui_kit::test]
fn rdp_clipboard_remote_writes_and_echo_suppression(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    // 模拟 PNG 完整结束块，系统内存读回可能额外带有分配对齐字节。
    let image: Arc<[u8]> = Arc::from(&b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xaeB\x60\x82"[..]);
    let paths = vec![PathBuf::from("remote-file")];
    for (event, expected) in [
        (
            RdpSessionEvent::ClipboardImageReceived(image.clone()),
            RdpClipboardContent::ImagePng(image),
        ),
        (
            RdpSessionEvent::ClipboardFilesReceived {
                count: 1,
                paths: paths.clone(),
            },
            RdpClipboardContent::Files(paths),
        ),
    ] {
        visual.update(|_, app| view.update(app, |view, cx| view.apply_event(event, cx)));
        pump(&runtime, visual);
        assert_eq!(port.writes.lock().unwrap().last(), Some(&expected));
        if let RdpClipboardContent::ImagePng(png) = &expected {
            let mut padded = png.to_vec();
            padded.extend_from_slice(&[0, 0, 0, 0]);
            *port.content.lock().unwrap() = Some(RdpClipboardContent::ImagePng(Arc::from(padded)));
        }
        visual.update(|_, app| {
            assert!(view.read(app).clipboard_message().is_some());
            view.update(app, |view, cx| view.sync_clipboard(cx));
        });
        pump(&runtime, visual);
        assert!(commands.lock().unwrap().is_empty());
    }
    visual.executor().advance_clock(Duration::from_secs(4));
    visual.run_until_parked();
    visual.update(|_, app| assert!(view.read(app).clipboard_message().is_none()));
}

/// 读回与按键依次完成；较慢的系统读取不能让 Ctrl+V 先到远端。
#[gpui_kit::test]
fn rdp_clipboard_paste_waits_for_read_and_preserves_key_order(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("paste".into()));
    let (sender, receiver) = oneshot::channel();
    *port.read_gate.lock().unwrap() = Some(receiver);
    connect(&view, visual, port, commands.clone());
    visual.update(|window, app| {
        view.update(app, |view, cx| window.focus(&view.focus, cx));
        window.draw(app).clear(app);
    });
    visual.simulate_modifiers_change(Modifiers {
        control: true,
        ..Default::default()
    });
    let keystroke = Keystroke::parse("ctrl-v").expect("paste shortcut");
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent { keystroke });
    visual.simulate_modifiers_change(Modifiers::none());
    pump(&runtime, visual);
    assert!(!commands.lock().unwrap().iter().any(|command| matches!(
        command,
        RdpInputCommand::SetClipboardText(_) | RdpInputCommand::KeyScancode { scancode: 0x2f, .. }
    )));
    sender.send(()).expect("release read");
    pump(&runtime, visual);
    let commands = commands.lock().unwrap();
    let clipboard_ix = commands
        .iter()
        .position(|command| *command == RdpInputCommand::SetClipboardText("paste".into()))
        .expect("clipboard");
    let press_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("V down");
    let release_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: false,
                    ..
                }
            )
        })
        .expect("V up");
    let ctrl_up_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x1d,
                    pressed: false,
                    ..
                }
            )
        })
        .expect("Ctrl up");
    assert!(clipboard_ix < press_ix && press_ix < release_ix && release_ix < ctrl_up_ix);
}

/// 并发远端更新按顺序写入，较慢的旧图片不能覆盖后到的文件。
#[gpui_kit::test]
fn rdp_clipboard_remote_writes_preserve_latest_content(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    let image: Arc<[u8]> = Arc::from([1, 7, 9]);
    let paths = vec![PathBuf::from("latest-file")];
    let (sender, receiver) = oneshot::channel();
    *port.write_gate.lock().unwrap() = Some(receiver);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(RdpSessionEvent::ClipboardImageReceived(image.clone()), cx);
        })
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::ClipboardFilesReceived {
                    count: 1,
                    paths: paths.clone(),
                },
                cx,
            );
        })
    });
    pump(&runtime, visual);
    assert!(port.writes.lock().unwrap().is_empty());
    sender.send(()).expect("release write");
    pump(&runtime, visual);
    assert_eq!(
        *port.writes.lock().unwrap(),
        vec![
            RdpClipboardContent::ImagePng(image),
            RdpClipboardContent::Files(paths)
        ]
    );
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    assert!(commands.lock().unwrap().is_empty());
}

/// 远端文本写入 GPUI 并抑制回声；无系统端口时仍可发送本地文本。
#[gpui_kit::test]
fn rdp_clipboard_remote_text_and_headless_fallback(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.phase = RdpViewPhase::Session(RdpSessionPhase::WaitingFirstFrame);
            view.apply_event(
                RdpSessionEvent::ClipboardTextReceived("remote text".into()),
                cx,
            );
            view.apply_event(
                RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::Connected,
                    detail: None,
                },
                cx,
            );
        })
    });
    assert_eq!(
        visual
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some("remote text")
    );
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("remote text".into()));
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    assert!(commands.lock().unwrap().is_empty());
    visual.write_to_clipboard(gpui_kit::ClipboardItem::new_string("fallback".into()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.system_clipboard = None;
            view.sync_clipboard(cx);
        })
    });
    assert_eq!(
        *commands.lock().unwrap(),
        vec![RdpInputCommand::SetClipboardText("fallback".into())]
    );
}

/// 写入失败只显示非致命提示，不记录成功摘要，重试仍能发布。
#[gpui_kit::test]
fn rdp_clipboard_failed_remote_write_is_visible_and_retryable(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands);
    port.fail_writes.store(true, Ordering::SeqCst);
    let image: Arc<[u8]> = Arc::from([9, 1]);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(RdpSessionEvent::ClipboardImageReceived(image.clone()), cx)
        })
    });
    pump(&runtime, visual);
    visual.update(|_, app| assert!(view.read(app).clipboard_message().is_some()));
    assert!(port.writes.lock().unwrap().is_empty());
    port.fail_writes.store(false, Ordering::SeqCst);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(RdpSessionEvent::ClipboardImageReceived(image.clone()), cx)
        })
    });
    pump(&runtime, visual);
    assert_eq!(
        *port.writes.lock().unwrap(),
        vec![RdpClipboardContent::ImagePng(image)]
    );
}

/// 断开会使旧读取和旧写入回执失效，不能给新会话发送数据或提示。
#[gpui_kit::test]
fn rdp_clipboard_late_results_do_not_leak_to_reconnect(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    let (sender, receiver) = oneshot::channel();
    *port.read_gate.lock().unwrap() = Some(receiver);
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("old".into()));
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::Disconnected,
                    detail: None,
                },
                cx,
            );
            view.opening_generation = view.opening_generation.wrapping_add(1);
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
        })
    });
    sender.send(()).unwrap();
    pump(&runtime, visual);
    assert!(commands.lock().unwrap().is_empty());
    let (sender, receiver) = oneshot::channel();
    *port.write_gate.lock().unwrap() = Some(receiver);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::ClipboardImageReceived(Arc::from([7, 8])),
                cx,
            )
        })
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::Reconnecting,
                    detail: None,
                },
                cx,
            );
            // 协议自身的重连可以沿用打开代次，仍不得显示旧写入回执。
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
        })
    });
    sender.send(()).unwrap();
    pump(&runtime, visual);
    visual.update(|_, app| assert!(view.read(app).clipboard_message().is_none()));
}

/// 成功拖放会替换远端剪贴板；随后粘贴相同本地内容时必须先重新发送。
#[gpui_kit::test]
fn rdp_clipboard_paste_resends_local_content_after_file_drop(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("local A".into()));
    connect(&view, visual, port, commands.clone());
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    assert_eq!(
        *commands.lock().unwrap(),
        vec![RdpInputCommand::SetClipboardText("local A".into())]
    );

    drop_on_canvas(&view, visual, vec![PathBuf::from("drop B")]);
    assert!(matches!(
        commands.lock().unwrap().last(),
        Some(RdpInputCommand::DropLocalFiles { .. })
    ));

    press_paste(visual);
    pump(&runtime, visual);
    let commands = commands.lock().unwrap();
    let drop_ix = commands
        .iter()
        .position(|command| matches!(command, RdpInputCommand::DropLocalFiles { .. }))
        .expect("drop");
    let resend_ix = commands
        .iter()
        .rposition(|command| *command == RdpInputCommand::SetClipboardText("local A".into()))
        .expect("local content");
    let paste_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("V down");
    assert!(drop_ix < resend_ix && resend_ix < paste_ix);
}

/// 已受理拖放使在途读取失效，但等待中的粘贴按键仍须由新读取继续投递。
#[gpui_kit::test]
fn rdp_clipboard_drop_restarts_pending_paste_read(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("local A".into()));
    connect(&view, visual, port.clone(), commands.clone());
    visual.update(|_, app| view.update(app, |view, cx| view.sync_clipboard(cx)));
    pump(&runtime, visual);
    visual.update(|window, app| {
        view.update(app, |view, cx| window.focus(&view.focus, cx));
        window.draw(app).clear(app);
    });
    pump(&runtime, visual);
    let (sender, receiver) = oneshot::channel();
    *port.read_gate.lock().unwrap() = Some(receiver);
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("stale read".into()));
    press_paste(visual);
    pump(&runtime, visual);
    assert!(
        port.read_gate.lock().unwrap().is_none(),
        "paste read must be in flight"
    );
    {
        let recorded = commands.lock().unwrap();
        assert!(
            !recorded.iter().any(|command| matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: true,
                    ..
                }
            )),
            "paste must remain queued while the read is blocked"
        );
        assert!(
            !recorded.iter().any(|command| matches!(command, RdpInputCommand::SetClipboardText(text) if text == "stale read")),
            "old read must still be blocked before the drop: {recorded:?}"
        );
    }
    *port.content.lock().unwrap() = Some(RdpClipboardContent::Text("local A".into()));
    // 画布接收路径由独立拖放回归覆盖；这里直接进入已受理后的状态边界。
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session
                .as_ref()
                .expect("connected session")
                .try_send_input(RdpInputCommand::DropLocalFiles {
                    paths: vec![PathBuf::from("drop B")],
                    x: 0,
                    y: 0,
                })
                .expect("accept drop");
            view.invalidate_clipboard_digest(cx);
        });
    });
    sender.send(()).expect("release old read");
    pump(&runtime, visual);
    let commands = commands.lock().unwrap();
    assert!(
        !commands.contains(&RdpInputCommand::SetClipboardText("stale read".into())),
        "stale clipboard result reached remote: {commands:?}"
    );
    let drop_ix = commands
        .iter()
        .position(|command| matches!(command, RdpInputCommand::DropLocalFiles { .. }))
        .expect("drop");
    let resend_ix = commands
        .iter()
        .rposition(|command| *command == RdpInputCommand::SetClipboardText("local A".into()))
        .expect("local content");
    let paste_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("V down");
    assert!(drop_ix < resend_ix && resend_ix < paste_ix);
}

/// 拖放不取消已排队的远端写入；这些旧回执不能使后续粘贴误判成回声。
#[gpui_kit::test]
fn rdp_clipboard_drop_keeps_remote_writes_without_restoring_stale_digest(app: &mut TestAppContext) {
    let (runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port.clone(), commands.clone());
    let image: Arc<[u8]> = Arc::from([1, 2, 3]);
    let paths = vec![PathBuf::from("remote file")];
    let (sender, receiver) = oneshot::channel();
    *port.write_gate.lock().unwrap() = Some(receiver);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(RdpSessionEvent::ClipboardImageReceived(image.clone()), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::ClipboardFilesReceived {
                    count: 1,
                    paths: paths.clone(),
                },
                cx,
            );
        });
    });
    drop_on_canvas(&view, visual, vec![PathBuf::from("drop B")]);
    press_paste(visual);
    pump(&runtime, visual);
    assert!(port.writes.lock().unwrap().is_empty());
    sender.send(()).expect("release remote write");
    pump(&runtime, visual);
    assert_eq!(
        *port.writes.lock().unwrap(),
        vec![
            RdpClipboardContent::ImagePng(image),
            RdpClipboardContent::Files(paths.clone())
        ]
    );
    let commands = commands.lock().unwrap();
    let drop_ix = commands
        .iter()
        .position(|command| matches!(command, RdpInputCommand::DropLocalFiles { .. }))
        .expect("drop");
    let resend_ix = commands
        .iter()
        .position(|command| *command == RdpInputCommand::SetClipboardFiles(paths.clone()))
        .expect("remote content resynchronized");
    let paste_ix = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RdpInputCommand::KeyScancode {
                    scancode: 0x2f,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("V down");
    assert!(drop_ix < resend_ix && resend_ix < paste_ix);
}

/// 按入队顺序唤醒，取消已唤醒的队首后交给下一位，新任务不能抢占等待者。
#[test]
fn rdp_clipboard_lock_is_fifo_and_cancellation_safe() {
    use std::task::{Context as TaskContext, Poll, Wake, Waker};

    struct CountWake(Arc<AtomicUsize>);
    impl Wake for CountWake {
        /// 独立计数可区分旧句柄、队首和后续等待者。
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let lock = super::super::clipboard::ClipboardLock::default();
    let counts: Vec<_> = (0..5).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let wakers: Vec<_> = counts
        .iter()
        .map(|count| Waker::from(Arc::new(CountWake(count.clone()))))
        .collect();
    let mut first = Box::pin(lock.lock());
    let guard = match first
        .as_mut()
        .poll(&mut TaskContext::from_waker(&wakers[0]))
    {
        Poll::Ready(guard) => guard,
        Poll::Pending => panic!("uncontended lock"),
    };
    let mut cancelled = Box::pin(lock.lock());
    let mut second = Box::pin(lock.lock());
    let mut third = Box::pin(lock.lock());
    assert!(
        cancelled
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[0]))
            .is_pending()
    );
    assert!(
        second
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[1]))
            .is_pending()
    );
    assert!(
        third
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[3]))
            .is_pending()
    );
    assert!(
        second
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[2]))
            .is_pending()
    );
    drop(cancelled);
    drop(guard);
    assert_eq!(counts[1].load(Ordering::SeqCst), 0);
    assert_eq!(counts[2].load(Ordering::SeqCst), 1);
    assert_eq!(counts[3].load(Ordering::SeqCst), 0);
    let mut newcomer = Box::pin(lock.lock());
    assert!(
        newcomer
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[4]))
            .is_pending()
    );
    drop(second);
    assert_eq!(counts[3].load(Ordering::SeqCst), 1);
    let guard = match third
        .as_mut()
        .poll(&mut TaskContext::from_waker(&wakers[3]))
    {
        Poll::Ready(guard) => guard,
        Poll::Pending => panic!("next waiter should acquire"),
    };
    assert_eq!(counts[4].load(Ordering::SeqCst), 0);
    drop(guard);
    assert_eq!(counts[4].load(Ordering::SeqCst), 1);
    assert!(
        newcomer
            .as_mut()
            .poll(&mut TaskContext::from_waker(&wakers[4]))
            .is_ready()
    );
}

/// 原生拖放事件经过真实 GPUI 画布命中并使用释放坐标；断开后不再接收文件。
#[gpui_kit::test]
fn rdp_clipboard_external_file_drop_targets_canvas_only_when_connected(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let port = Arc::new(MockClipboard::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    connect(&view, visual, port, commands.clone());
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    let position = visual.update(|_, app| {
        let bounds = view.read(app).canvas_bounds.expect("canvas measured");
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        )
    });
    let paths = ExternalPaths(
        [PathBuf::from("local-one"), PathBuf::from("local-two")]
            .into_iter()
            .collect(),
    );
    visual.simulate_event(FileDropEvent::Entered {
        position: point(px(1.0), px(1.0)),
        paths: paths.clone(),
    });
    visual.simulate_event(FileDropEvent::Pending { position });
    visual.simulate_event(FileDropEvent::Submit { position });
    let drops: Vec<_> = commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            RdpInputCommand::DropLocalFiles { paths, x, y } => Some((paths.clone(), *x, *y)),
            _ => None,
        })
        .collect();
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0].0, paths.paths());
    assert!((500..=524).contains(&drops[0].1));
    assert!((372..=396).contains(&drops[0].2));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::Disconnected,
                    detail: None,
                },
                cx,
            );
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_event(FileDropEvent::Entered { position, paths });
    visual.simulate_event(FileDropEvent::Submit { position });
    assert_eq!(
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|command| matches!(command, RdpInputCommand::DropLocalFiles { .. }))
            .count(),
        1
    );
}
