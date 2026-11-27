//! 画布坐标和远端输入的纯逻辑回归，不启动窗口或访问用户配置。
//!
//! @author kongweiguang

use super::{
    RdpEncodedInput, RdpKeyboardEncoder, RdpSpecialKeyCombo, RdpViewportGeometry,
    encode_special_combo,
};
use gpui_kit::{Keystroke, Modifiers};

/// 直接构造实际 GPUI 键名，避免解析器对大写和符号的修饰键归一化掩盖平台输入。
fn stroke(key: &str) -> Keystroke {
    Keystroke {
        key: key.to_owned(),
        ..Default::default()
    }
}

/// 使用明确期望值检查按下和释放，防止扩展位或释放状态在同一键上不一致。
fn assert_key(key: &str, scancode: u8, extended: bool) {
    let encoder = RdpKeyboardEncoder::default();
    for pressed in [true, false] {
        assert_eq!(
            encoder.encode_key(&stroke(key), pressed),
            Some(RdpEncodedInput::KeyScancode {
                scancode,
                extended,
                pressed,
            }),
            "key {key:?} pressed={pressed}"
        );
    }
}

/// 字母和数字使用 XT 物理键位的非连续表，大小写不改变扫描码。
#[test]
fn rdp_input_maps_all_letters_and_digits() {
    for (key, scancode) in [
        ("a", 0x1e),
        ("b", 0x30),
        ("c", 0x2e),
        ("d", 0x20),
        ("e", 0x12),
        ("f", 0x21),
        ("g", 0x22),
        ("h", 0x23),
        ("i", 0x17),
        ("j", 0x24),
        ("k", 0x25),
        ("l", 0x26),
        ("m", 0x32),
        ("n", 0x31),
        ("o", 0x18),
        ("p", 0x19),
        ("q", 0x10),
        ("r", 0x13),
        ("s", 0x1f),
        ("t", 0x14),
        ("u", 0x16),
        ("v", 0x2f),
        ("w", 0x11),
        ("x", 0x2d),
        ("y", 0x15),
        ("z", 0x2c),
        ("1", 0x02),
        ("2", 0x03),
        ("3", 0x04),
        ("4", 0x05),
        ("5", 0x06),
        ("6", 0x07),
        ("7", 0x08),
        ("8", 0x09),
        ("9", 0x0a),
        ("0", 0x0b),
    ] {
        assert_key(key, scancode, false);
        assert_key(&key.to_ascii_uppercase(), scancode, false);
    }
}

/// Windows 和 Linux 均可能把 Shift 后的符号作为键名，仍须映射到同一物理位置。
#[test]
fn rdp_input_maps_shifted_and_unshifted_us_punctuation() {
    for (unshifted, shifted, scancode) in [
        ("1", "!", 0x02),
        ("2", "@", 0x03),
        ("3", "#", 0x04),
        ("4", "$", 0x05),
        ("5", "%", 0x06),
        ("6", "^", 0x07),
        ("7", "&", 0x08),
        ("8", "*", 0x09),
        ("9", "(", 0x0a),
        ("0", ")", 0x0b),
        ("-", "_", 0x0c),
        ("=", "+", 0x0d),
        ("[", "{", 0x1a),
        ("]", "}", 0x1b),
        (";", ":", 0x27),
        ("'", "\"", 0x28),
        ("`", "~", 0x29),
        ("\\", "|", 0x2b),
        (",", "<", 0x33),
        (".", ">", 0x34),
        ("/", "?", 0x35),
    ] {
        assert_key(unshifted, scancode, false);
        assert_key(shifted, scancode, false);
    }
}

/// 功能键、编辑键和扩展导航键分别验证标准码，避免小键盘与方向键混淆。
#[test]
fn rdp_input_maps_navigation_function_and_lock_keys() {
    for (key, code, extended) in [
        ("escape", 0x01, false),
        ("backspace", 0x0e, false),
        ("tab", 0x0f, false),
        ("enter", 0x1c, false),
        ("space", 0x39, false),
        ("caps_lock", 0x3a, false),
        ("num_lock", 0x45, false),
        ("scroll_lock", 0x46, false),
        ("f1", 0x3b, false),
        ("f2", 0x3c, false),
        ("f3", 0x3d, false),
        ("f4", 0x3e, false),
        ("f5", 0x3f, false),
        ("f6", 0x40, false),
        ("f7", 0x41, false),
        ("f8", 0x42, false),
        ("f9", 0x43, false),
        ("f10", 0x44, false),
        ("f11", 0x57, false),
        ("f12", 0x58, false),
        ("print", 0x37, true),
        ("home", 0x47, true),
        ("up", 0x48, true),
        ("pageup", 0x49, true),
        ("left", 0x4b, true),
        ("right", 0x4d, true),
        ("end", 0x4f, true),
        ("down", 0x50, true),
        ("pagedown", 0x51, true),
        ("insert", 0x52, true),
        ("delete", 0x53, true),
    ] {
        assert_key(key, code, extended);
    }
}

/// 契约无法表达 Pause 的 E1 前缀时明确拒绝，不能误触发 NumLock。
#[test]
fn rdp_input_rejects_unrepresentable_or_unknown_keys() {
    let encoder = RdpKeyboardEncoder::default();
    for key in ["pause", "unknown", "中", ""] {
        assert_eq!(encoder.encode_key(&stroke(key), true), None, "{key:?}");
    }
}

/// 远端系统组合键的按下顺序和逆序释放必须完整，防止遗漏释放造成远端卡键。
#[test]
fn rdp_input_encodes_special_combinations_in_order() {
    use RdpEncodedInput::KeyScancode as Key;
    for (combo, expected) in [
        (
            RdpSpecialKeyCombo::CtrlAltDel,
            vec![
                Key {
                    scancode: 0x1d,
                    extended: false,
                    pressed: true,
                },
                Key {
                    scancode: 0x38,
                    extended: false,
                    pressed: true,
                },
                Key {
                    scancode: 0x53,
                    extended: true,
                    pressed: true,
                },
                Key {
                    scancode: 0x53,
                    extended: true,
                    pressed: false,
                },
                Key {
                    scancode: 0x38,
                    extended: false,
                    pressed: false,
                },
                Key {
                    scancode: 0x1d,
                    extended: false,
                    pressed: false,
                },
            ],
        ),
        (
            RdpSpecialKeyCombo::WinKey,
            vec![
                Key {
                    scancode: 0x5b,
                    extended: true,
                    pressed: true,
                },
                Key {
                    scancode: 0x5b,
                    extended: true,
                    pressed: false,
                },
            ],
        ),
        (
            RdpSpecialKeyCombo::AltTab,
            vec![
                Key {
                    scancode: 0x38,
                    extended: false,
                    pressed: true,
                },
                Key {
                    scancode: 0x0f,
                    extended: false,
                    pressed: true,
                },
                Key {
                    scancode: 0x0f,
                    extended: false,
                    pressed: false,
                },
                Key {
                    scancode: 0x38,
                    extended: false,
                    pressed: false,
                },
            ],
        ),
        (
            RdpSpecialKeyCombo::PrintScreen,
            vec![
                Key {
                    scancode: 0x37,
                    extended: true,
                    pressed: true,
                },
                Key {
                    scancode: 0x37,
                    extended: true,
                    pressed: false,
                },
            ],
        ),
    ] {
        assert_eq!(encode_special_combo(combo), expected, "{combo:?}");
    }
}

/// 修饰键快照只发送发生变化的键；失焦释放全部并可安全重复调用。
#[test]
fn rdp_input_tracks_modifier_transitions_and_focus_loss() {
    use RdpEncodedInput::KeyScancode as Key;
    let mut encoder = RdpKeyboardEncoder::default();
    let all = Modifiers {
        control: true,
        alt: true,
        shift: true,
        platform: true,
        function: true,
    };
    assert_eq!(
        encoder.encode_modifiers_changed(all),
        vec![
            Key {
                scancode: 0x1d,
                extended: false,
                pressed: true
            },
            Key {
                scancode: 0x38,
                extended: false,
                pressed: true
            },
            Key {
                scancode: 0x2a,
                extended: false,
                pressed: true
            },
            Key {
                scancode: 0x5b,
                extended: true,
                pressed: true
            },
        ]
    );
    assert!(encoder.encode_modifiers_changed(all).is_empty());
    assert_eq!(
        encoder.release_all_modifiers(),
        vec![
            Key {
                scancode: 0x5b,
                extended: true,
                pressed: false
            },
            Key {
                scancode: 0x2a,
                extended: false,
                pressed: false
            },
            Key {
                scancode: 0x38,
                extended: false,
                pressed: false
            },
            Key {
                scancode: 0x1d,
                extended: false,
                pressed: false
            },
        ]
    );
    assert!(encoder.release_all_modifiers().is_empty());
    assert_eq!(
        encoder.encode_modifiers_changed(Modifiers::control()),
        vec![Key {
            scancode: 0x1d,
            extended: false,
            pressed: true
        },]
    );
    assert_eq!(
        encoder.encode_modifiers_changed(Modifiers::shift()),
        vec![
            Key {
                scancode: 0x1d,
                extended: false,
                pressed: false
            },
            Key {
                scancode: 0x2a,
                extended: false,
                pressed: true
            },
        ]
    );
}

/// IME 提交支持中文、补充平面字符与多个字符，不把控制字符当作可打印输入。
#[test]
fn rdp_input_encodes_committed_unicode_and_skips_c0() {
    use RdpEncodedInput::UnicodeChar as Char;
    assert_eq!(
        RdpKeyboardEncoder::encode_ime_text("中\0文\n😀a\t"),
        vec![
            Char {
                ch: '中',
                pressed: true
            },
            Char {
                ch: '中',
                pressed: false
            },
            Char {
                ch: '文',
                pressed: true
            },
            Char {
                ch: '文',
                pressed: false
            },
            Char {
                ch: '😀',
                pressed: true
            },
            Char {
                ch: '😀',
                pressed: false
            },
            Char {
                ch: 'a',
                pressed: true
            },
            Char {
                ch: 'a',
                pressed: false
            },
        ]
    );
    assert!(RdpKeyboardEncoder::encode_ime_text("").is_empty());
}

/// 只把专用退出快捷键留给本地，其他 Ctrl+Alt+Shift 组合仍可传给远端。
#[test]
fn rdp_input_detects_dedicated_capture_release_shortcut() {
    for (key, expected) in [
        ("ctrl-alt-shift-escape", true),
        ("ctrl-alt-escape", false),
        ("ctrl-alt-shift-a", false),
        ("ctrl-alt-shift-win-escape", false),
        ("ctrl-alt-shift-fn-escape", false),
    ] {
        let keystroke = Keystroke::parse(key).expect("valid shortcut");
        assert_eq!(
            RdpKeyboardEncoder::is_release_capture_shortcut(&keystroke),
            expected,
            "{key}"
        );
    }
}

/// Fit 模式严格按图像命中：横向黑边和纵向黑边均不得发送远端点击。
#[test]
fn rdp_input_fit_mapping_excludes_letterbox_and_pillarbox() {
    let letterbox = RdpViewportGeometry::new(800.0, 800.0, 1600, 900, true);
    assert_eq!(
        RdpViewportGeometry::compute_image_bounds(800.0, 800.0, 1600, 900, true),
        (0.0, 175.0, 800.0, 450.0)
    );
    assert_eq!(letterbox.map_pointer(0.0, 175.0), Some((0, 0)));
    assert_eq!(letterbox.map_pointer(400.0, 400.0), Some((800, 450)));
    assert_eq!(letterbox.map_pointer(799.5, 624.5), Some((1599, 899)));
    for point in [(0.0, 174.99), (400.0, 625.0), (800.0, 400.0), (-0.1, 400.0)] {
        assert_eq!(letterbox.map_pointer(point.0, point.1), None);
    }

    let pillarbox = RdpViewportGeometry::new(1000.0, 600.0, 800, 600, true);
    assert_eq!(
        RdpViewportGeometry::compute_image_bounds(1000.0, 600.0, 800, 600, true),
        (100.0, 0.0, 800.0, 600.0)
    );
    assert_eq!(pillarbox.map_pointer(100.0, 0.0), Some((0, 0)));
    assert_eq!(pillarbox.map_pointer(899.0, 599.0), Some((799, 599)));
    assert_eq!(pillarbox.map_pointer(99.0, 300.0), None);
    assert_eq!(pillarbox.map_pointer(900.0, 300.0), None);
}

/// 原生尺寸小于视口时居中，溢出时从左上角开始并可准确命中滚动后的四角。
#[test]
fn rdp_input_native_mapping_handles_centering_and_scrolling() {
    let smaller = RdpViewportGeometry::new(1000.0, 800.0, 600, 400, false);
    assert_eq!(
        RdpViewportGeometry::compute_image_bounds(1000.0, 800.0, 600, 400, false),
        (200.0, 200.0, 600.0, 400.0)
    );
    assert_eq!(smaller.map_pointer(200.0, 200.0), Some((0, 0)));
    assert_eq!(smaller.map_pointer(799.0, 599.0), Some((599, 399)));
    assert_eq!(smaller.map_pointer(800.0, 300.0), None);
    let top_left = RdpViewportGeometry::new(400.0, 200.0, 800, 600, false);
    assert_eq!(top_left.image_bounds(), (0.0, 0.0, 800.0, 600.0));
    assert_eq!(top_left.map_pointer(0.0, 0.0), Some((0, 0)));
    let bottom_right = top_left.with_native_scroll((900.0, 900.0));
    assert_eq!(bottom_right.image_bounds(), (-400.0, -400.0, 800.0, 600.0));
    assert_eq!(bottom_right.map_pointer(0.0, 0.0), Some((400, 400)));
    assert_eq!(bottom_right.map_pointer(399.0, 199.0), Some((799, 599)));
    assert_eq!(bottom_right.map_pointer(400.0, 100.0), None);
    let mixed =
        RdpViewportGeometry::new(1000.0, 200.0, 800, 600, false).with_native_scroll((400.0, 100.0));
    assert_eq!(mixed.image_bounds(), (100.0, -100.0, 800.0, 600.0));
    assert_eq!(mixed.map_pointer(100.0, 0.0), Some((0, 100)));
}

/// 1:1 画布上的整数坐标必须保持原像素，避免除法舍入让鼠标事件偏移。
#[test]
fn rdp_input_native_mapping_keeps_integer_pixel_positions() {
    let geometry = RdpViewportGeometry::new(800.0, 600.0, 3000, 2000, false);
    for x in 0..800 {
        assert_eq!(geometry.map_pointer(f32::from(x), 108.0), Some((x, 108)));
    }
}

/// 无效或尚未布局的尺寸和非有限指针不产生坐标，避免除零与饱和转换产生误点击。
#[test]
fn rdp_input_invalid_geometry_never_maps_a_pointer() {
    for (width, height, remote_width, remote_height) in [
        (0.0, 100.0, 800, 600),
        (-1.0, 100.0, 800, 600),
        (f32::NAN, 100.0, 800, 600),
        (100.0, f32::INFINITY, 800, 600),
        (100.0, 100.0, 0, 600),
        (100.0, 100.0, 800, 0),
    ] {
        assert_eq!(
            RdpViewportGeometry::compute_image_bounds(
                width,
                height,
                remote_width,
                remote_height,
                true
            ),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_eq!(
            RdpViewportGeometry::new(width, height, remote_width, remote_height, true)
                .map_pointer(0.0, 0.0),
            None
        );
    }
    let geometry = RdpViewportGeometry::new(100.0, 100.0, 100, 100, true);
    assert_eq!(geometry.map_pointer(f32::NAN, 1.0), None);
    assert_eq!(geometry.map_pointer(1.0, f32::INFINITY), None);
}
