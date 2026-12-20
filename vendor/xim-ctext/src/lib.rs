//! X11 Compound Text encoding and decoding.

#![no_std]

extern crate alloc;

#[cfg(any(feature = "std", test))]
extern crate std;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

#[cfg(feature = "std")]
use std::io::{self, Write};

const ESC: u8 = 0x1B;
const UTF8_START: &[u8] = &[0x1B, 0x25, 0x47];
const UTF8_END: &[u8] = &[0x1B, 0x25, 0x40];

/// Wrapper for reduce allocation
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct CText<'s> {
    utf8: &'s str,
}

impl<'s> fmt::Debug for CText<'s> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.utf8)
    }
}

impl<'s> fmt::Display for CText<'s> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.utf8)
    }
}

impl<'s> CText<'s> {
    pub const fn new(utf8: &'s str) -> Self {
        Self { utf8 }
    }

    pub const fn len(self) -> usize {
        self.utf8.len() + UTF8_START.len() + UTF8_END.len()
    }

    #[cfg(feature = "std")]
    pub fn write(self, mut out: impl Write) -> io::Result<usize> {
        let mut writed = 0;
        writed += out.write(UTF8_START)?;
        writed += out.write(self.utf8.as_bytes())?;
        writed += out.write(UTF8_END)?;
        Ok(writed)
    }
}

/// Encoding utf8 to COMPOUND_TEXT with utf8 escape
pub fn utf8_to_compound_text(text: &str) -> Vec<u8> {
    let mut ret = Vec::with_capacity(text.len() + 6);
    ret.extend_from_slice(UTF8_START);
    ret.extend_from_slice(text.as_bytes());
    ret.extend_from_slice(UTF8_END);
    ret
}

#[derive(Debug, Clone)]
pub enum DecodeError {
    InvalidEncoding,
    UnsupportedEncoding,
    Utf8Error(alloc::string::FromUtf8Error),
}

impl From<alloc::string::FromUtf8Error> for DecodeError {
    fn from(err: alloc::string::FromUtf8Error) -> Self {
        DecodeError::Utf8Error(err)
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEncoding => write!(f, "Invalid compound text"),
            Self::UnsupportedEncoding => write!(f, "This encoding is not supported yet"),
            Self::Utf8Error(e) => write!(f, "Not a valid utf8 {}", e),
        }
    }
}

#[derive(Clone, Copy)]
enum GlCharset {
    Ascii,
    JisRoman,
    Gb2312,
    JisX0208,
    KsX1001,
}

#[derive(Clone, Copy)]
enum GrCharset {
    Latin1,
    SingleByte(&'static encoding_rs::Encoding),
    Gb2312,
    JisX0208,
    KsX1001,
}

/// 以受控扩容驱动 encoding_rs，并把任何恶码或未完整消费的输入拒绝为错误。
///
/// 每次只解码一个单字节字符或一个双字节字符，因此不需要跨段维持私有解码状态；
/// OutputFull 时额外保证容量严格增长，避免原宏在零增长时无限循环。
fn decode_encoded(
    encoding: &'static encoding_rs::Encoding,
    bytes: &[u8],
    output: &mut String,
) -> Result<(), DecodeError> {
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut read_total = 0usize;
    let mut had_errors = false;

    loop {
        let remaining = bytes
            .get(read_total..)
            .ok_or(DecodeError::InvalidEncoding)?;
        let (result, read, errors) = decoder.decode_to_string(remaining, output, true);
        had_errors |= errors;
        read_total = read_total
            .checked_add(read)
            .ok_or(DecodeError::InvalidEncoding)?;

        match result {
            encoding_rs::CoderResult::InputEmpty => {
                if had_errors || read_total != bytes.len() {
                    return Err(DecodeError::InvalidEncoding);
                }
                return Ok(());
            }
            encoding_rs::CoderResult::OutputFull => {
                let remaining_len = bytes
                    .len()
                    .checked_sub(read_total)
                    .ok_or(DecodeError::InvalidEncoding)?;
                let needed = match decoder.max_utf8_buffer_length(remaining_len) {
                    Some(value) => value.max(1),
                    None => return Err(DecodeError::InvalidEncoding),
                };
                let old_capacity = output.capacity();
                let required_capacity = old_capacity
                    .checked_add(needed)
                    .and_then(|value| value.checked_add(1))
                    .ok_or(DecodeError::InvalidEncoding)?;
                let additional = required_capacity
                    .checked_sub(output.len())
                    .ok_or(DecodeError::InvalidEncoding)?;
                output.reserve(additional);
                if output.capacity() <= old_capacity {
                    return Err(DecodeError::InvalidEncoding);
                }
            }
        }
    }
}

/// 解码一个 GL 双字节字符，先严格检查 94 字符范围再设置高位。
///
/// GB2312 借用 GB18030 的双字节映射，JIS X 0208 借用 EUC-JP；这样无需伪造
/// ISO-2022-JP escape 前缀，也能让既有 GL 日文测试保持相同结果。
fn decode_gl_pair(
    encoding: &'static encoding_rs::Encoding,
    bytes: &[u8],
    index: usize,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let first = *bytes.get(index).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(first, 0x21..=0x7E) {
        return Err(DecodeError::InvalidEncoding);
    }
    let second = *bytes.get(index + 1).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(second, 0x21..=0x7E) {
        return Err(DecodeError::InvalidEncoding);
    }

    decode_encoded(encoding, &[first | 0x80, second | 0x80], output)?;
    Ok(index + 2)
}

/// 解码一个 GR 双字节字符，拒绝 A0、FF 及奇数结尾，不做有损补齐。
fn decode_gr_pair(
    encoding: &'static encoding_rs::Encoding,
    bytes: &[u8],
    index: usize,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let first = *bytes.get(index).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(first, 0xA1..=0xFE) {
        return Err(DecodeError::InvalidEncoding);
    }
    let second = *bytes.get(index + 1).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(second, 0xA1..=0xFE) {
        return Err(DecodeError::InvalidEncoding);
    }

    decode_encoded(encoding, &[first, second], output)?;
    Ok(index + 2)
}

/// 按当前 G0 集合解码一个 GL 字节；JIS Roman 仅映射日元符和上划线。
///
/// 其余可打印字符与 ASCII 相同；这样既保留 JIS X 0201 Roman 的两个标准差异，
/// 又避免把反斜杠和波浪线静默误码。0x20 在所有 G0 集合中都是 ASCII 空格，
/// 必须先于 94x94 双字节解码处理，避免被误判为非法前导字节。
fn decode_gl(
    charset: GlCharset,
    bytes: &[u8],
    index: usize,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let first = *bytes.get(index).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(first, 0x20..=0x7E) {
        return Err(DecodeError::InvalidEncoding);
    }
    if first == 0x20 {
        output.push(' ');
        return Ok(index + 1);
    }

    match charset {
        GlCharset::Ascii => {
            output.push(char::from(first));
            Ok(index + 1)
        }
        GlCharset::JisRoman => {
            let decoded = match first {
                0x5C => '\u{00A5}',
                0x7E => '\u{203E}',
                _ => char::from(first),
            };
            output.push(decoded);
            Ok(index + 1)
        }
        GlCharset::Gb2312 => decode_gl_pair(encoding_rs::GB18030, bytes, index, output),
        GlCharset::JisX0208 => decode_gl_pair(encoding_rs::EUC_JP, bytes, index, output),
        GlCharset::KsX1001 => decode_gl_pair(encoding_rs::EUC_KR, bytes, index, output),
    }
}

/// 按当前 G1 集合解码一个 GR 字节，单字节集合同样拒绝未定义映射。
fn decode_gr(
    charset: GrCharset,
    bytes: &[u8],
    index: usize,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let first = *bytes.get(index).ok_or(DecodeError::InvalidEncoding)?;
    if !matches!(first, 0xA0..=0xFF) {
        return Err(DecodeError::InvalidEncoding);
    }

    match charset {
        GrCharset::Latin1 => {
            output.push(char::from(first));
            Ok(index + 1)
        }
        GrCharset::SingleByte(encoding) => {
            decode_encoded(encoding, &[first], output)?;
            Ok(index + 1)
        }
        GrCharset::Gb2312 => decode_gr_pair(encoding_rs::GB18030, bytes, index, output),
        GrCharset::JisX0208 => decode_gr_pair(encoding_rs::EUC_JP, bytes, index, output),
        GrCharset::KsX1001 => decode_gr_pair(encoding_rs::EUC_KR, bytes, index, output),
    }
}

/// 解码一个必须由 ESC % @ 闭合的 UTF-8 段，并返回正常模式的续读位置。
///
/// 先验证内容再检查闭合标记：无效 UTF-8 保留上游的 Utf8Error 合同，
/// 有效但未闭合的内容则明确返回 InvalidEncoding，绝不执行长度减法或切片下溢。
fn decode_utf8_segment(
    bytes: &[u8],
    index: usize,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let start = index + UTF8_START.len();
    let terminator = bytes.get(start..).and_then(|tail| {
        tail.windows(UTF8_END.len())
            .position(|window| window == UTF8_END)
            .and_then(|offset| start.checked_add(offset))
    });
    let content_end = match terminator {
        Some(end) => end,
        None => bytes.len(),
    };
    let content = bytes
        .get(start..content_end)
        .ok_or(DecodeError::InvalidEncoding)?;
    let decoded = String::from_utf8(content.to_vec())?;

    match terminator {
        Some(end) => {
            output.push_str(&decoded);
            Ok(end + UTF8_END.len())
        }
        None => Err(DecodeError::InvalidEncoding),
    }
}

/// 解析一个 escape 序列并只修改其明确指定的 G0 或 G1 状态。
///
/// 已知前缀缺少最终字节视为 InvalidEncoding；完整但未知的 designation 视为
/// UnsupportedEncoding。0x24 分支同时支持三字节 G0 和四字节 G0/G1 形式；
/// 扩展段不尝试按 UTF-8 或私有编码猜测解码。
fn parse_escape(
    bytes: &[u8],
    index: usize,
    gl: &mut GlCharset,
    gr: &mut GrCharset,
    output: &mut String,
) -> Result<usize, DecodeError> {
    let second = *bytes.get(index + 1).ok_or(DecodeError::InvalidEncoding)?;
    match second {
        0x25 => {
            let final_byte = *bytes.get(index + 2).ok_or(DecodeError::InvalidEncoding)?;
            match final_byte {
                0x47 => decode_utf8_segment(bytes, index, output),
                0x40 => Err(DecodeError::InvalidEncoding),
                0x2F => Err(DecodeError::UnsupportedEncoding),
                _ => Err(DecodeError::UnsupportedEncoding),
            }
        }
        0x28 => {
            let final_byte = *bytes.get(index + 2).ok_or(DecodeError::InvalidEncoding)?;
            match final_byte {
                0x42 => *gl = GlCharset::Ascii,
                0x4A => *gl = GlCharset::JisRoman,
                _ => return Err(DecodeError::UnsupportedEncoding),
            }
            Ok(index + 3)
        }
        0x24 => {
            let intermediate = *bytes.get(index + 2).ok_or(DecodeError::InvalidEncoding)?;
            match intermediate {
                0x41 => {
                    *gl = GlCharset::Gb2312;
                    return Ok(index + 3);
                }
                0x42 | 0x40 => {
                    *gl = GlCharset::JisX0208;
                    return Ok(index + 3);
                }
                0x28 | 0x29 => {}
                _ => return Err(DecodeError::UnsupportedEncoding),
            }
            let final_byte = *bytes.get(index + 3).ok_or(DecodeError::InvalidEncoding)?;
            if intermediate == 0x28 {
                *gl = match final_byte {
                    0x41 => GlCharset::Gb2312,
                    0x42 => GlCharset::JisX0208,
                    0x43 => GlCharset::KsX1001,
                    _ => return Err(DecodeError::UnsupportedEncoding),
                };
            } else {
                *gr = match final_byte {
                    0x41 => GrCharset::Gb2312,
                    0x42 => GrCharset::JisX0208,
                    0x43 => GrCharset::KsX1001,
                    _ => return Err(DecodeError::UnsupportedEncoding),
                };
            }
            Ok(index + 4)
        }
        0x2D => {
            let final_byte = *bytes.get(index + 2).ok_or(DecodeError::InvalidEncoding)?;
            *gr = match final_byte {
                0x41 => GrCharset::Latin1,
                0x42 => GrCharset::SingleByte(encoding_rs::ISO_8859_2),
                0x43 => GrCharset::SingleByte(encoding_rs::ISO_8859_3),
                0x44 => GrCharset::SingleByte(encoding_rs::ISO_8859_4),
                0x46 => GrCharset::SingleByte(encoding_rs::ISO_8859_7),
                0x47 => GrCharset::SingleByte(encoding_rs::ISO_8859_6),
                0x48 => GrCharset::SingleByte(encoding_rs::ISO_8859_8),
                0x4C => GrCharset::SingleByte(encoding_rs::ISO_8859_5),
                // encoding_rs 没有 ISO_8859_9；WINDOWS_1254 在本解码器接受的
                // GR 范围（A0..=FF）与 ISO-8859-9 的映射完全一致。
                0x4D => GrCharset::SingleByte(encoding_rs::WINDOWS_1254),
                _ => return Err(DecodeError::UnsupportedEncoding),
            };
            Ok(index + 3)
        }
        _ => Err(DecodeError::UnsupportedEncoding),
    }
}

/// 以独立的 G0/GL 和 G1/GR 状态逐段解码整段 X11 Compound Text。
///
/// 无 ESC 时优先尝试裸 UTF-8，失败后回退到同一初始状态机以接受 Latin-1。
/// 状态机中 C0（不含 ESC、SI、SO）和 DEL 保留为同码位控制字符；不支持的锁定
/// 移位返回 UnsupportedEncoding，C1 字节及非法 charset 字节返回 InvalidEncoding，
/// 避免把控制序列误当作可见文本。
pub fn compound_text_to_utf8(bytes: &[u8]) -> Result<String, DecodeError> {
    if bytes.is_empty() {
        return Ok(String::new());
    }
    if !bytes.contains(&ESC) {
        if let Ok(text) = String::from_utf8(bytes.to_vec()) {
            return Ok(text);
        }
    }

    let mut output = String::with_capacity(bytes.len());
    let mut gl = GlCharset::Ascii;
    let mut gr = GrCharset::Latin1;
    let mut index = 0usize;

    while index < bytes.len() {
        let byte = *bytes.get(index).ok_or(DecodeError::InvalidEncoding)?;
        match byte {
            ESC => {
                index = parse_escape(bytes, index, &mut gl, &mut gr, &mut output)?;
            }
            0x20..=0x7E => {
                index = decode_gl(gl, bytes, index, &mut output)?;
            }
            0xA0..=0xFF => {
                index = decode_gr(gr, bytes, index, &mut output)?;
            }
            0x0E | 0x0F => return Err(DecodeError::UnsupportedEncoding),
            0x00..=0x1F | 0x7F => {
                output.push(char::from(byte));
                index += 1;
            }
            _ => return Err(DecodeError::InvalidEncoding),
        }
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;

    #[test]
    fn korean() {
        const UTF8: &str = "가나다";
        const COMP: &[u8] = &[
            27, 37, 71, 234, 176, 128, 235, 130, 152, 235, 139, 164, 27, 37, 64,
        ];
        assert_eq!(crate::utf8_to_compound_text(UTF8), COMP);
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), UTF8);
    }

    #[test]
    fn iso_2011_jp() {
        const UTF8: &str = "東京";
        const COMP: &[u8] = &[27, 36, 40, 66, 69, 108, 53, 126];
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), UTF8);
    }

    /// 验证空输入、裸 UTF-8 优先、无 ESC 的 Latin-1 回退及 C1 拒绝。
    #[test]
    fn empty_ascii_and_bare_utf8() {
        assert_eq!(crate::compound_text_to_utf8(b"").unwrap(), "");
        assert_eq!(
            crate::compound_text_to_utf8(b"plain ASCII\n").unwrap(),
            "plain ASCII\n"
        );
        assert_eq!(
            crate::compound_text_to_utf8("你好，世界".as_bytes()).unwrap(),
            "你好，世界"
        );
        assert_eq!(crate::compound_text_to_utf8(b"caf\xE9").unwrap(), "café");
        assert_eq!(crate::compound_text_to_utf8(&[0xFF]).unwrap(), "\u{00FF}");
        for &byte in &[0x80, 0x9F] {
            assert!(matches!(
                crate::compound_text_to_utf8(&[byte]),
                Err(crate::DecodeError::InvalidEncoding)
            ));
        }
    }

    /// 验证三字节 G0 designation 与既有四字节形式解码相同文本。
    #[test]
    fn three_byte_g0_designations() {
        const GB2312: &[u8] = &[0x1B, 0x24, 0x41, 0x56, 0x50, 0x4E, 0x44];
        const JIS_B: &[u8] = &[0x1B, 0x24, 0x42, 0x45, 0x6C, 0x35, 0x7E];
        const JIS_AT: &[u8] = &[0x1B, 0x24, 0x40, 0x45, 0x6C, 0x35, 0x7E];
        assert_eq!(crate::compound_text_to_utf8(GB2312).unwrap(), "中文");
        assert_eq!(crate::compound_text_to_utf8(JIS_B).unwrap(), "東京");
        assert_eq!(crate::compound_text_to_utf8(JIS_AT).unwrap(), "東京");
    }

    /// 验证 94x94 GL 集合中的 0x20 始终解码为 ASCII 空格。
    #[test]
    fn gl_spaces_in_multibyte_charsets() {
        const GB2312: &[u8] = &[0x1B, 0x24, 0x28, 0x41, 0x56, 0x50, 0x20, 0x4E, 0x44];
        const JIS: &[u8] = &[0x1B, 0x24, 0x28, 0x42, 0x45, 0x6C, 0x20, 0x35, 0x7E];
        const KOREAN: &[u8] = &[0x1B, 0x24, 0x28, 0x43, 0x30, 0x21, 0x20, 0x33, 0x2A];
        assert_eq!(crate::compound_text_to_utf8(GB2312).unwrap(), "中 文");
        assert_eq!(crate::compound_text_to_utf8(JIS).unwrap(), "東 京");
        assert_eq!(crate::compound_text_to_utf8(KOREAN).unwrap(), "가 나");
    }

    /// 验证 GB2312 的 GL 高位转换和 GR 直接双字节解码。
    #[test]
    fn gb2312_gl_and_gr() {
        const GL: &[u8] = &[0x1B, 0x24, 0x28, 0x41, 0x56, 0x50, 0x4E, 0x44];
        const GR: &[u8] = &[
            0x1B, 0x24, 0x29, 0x41, 0xC4, 0xE3, 0xBA, 0xC3, 0xCA, 0xC0, 0xBD, 0xE7,
        ];
        assert_eq!(crate::compound_text_to_utf8(GL).unwrap(), "中文");
        assert_eq!(crate::compound_text_to_utf8(GR).unwrap(), "你好世界");
    }

    /// 验证 GR JIS X 0208 直接通过 EUC-JP 解码且不影响既有 GL 日文。
    #[test]
    fn jis_gr() {
        const COMP: &[u8] = &[0x1B, 0x24, 0x29, 0x42, 0xC5, 0xEC, 0xB5, 0xFE];
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), "東京");
    }

    /// 验证 KS X 1001 的 GL 和 GR 两种表示解码为相同韩文。
    #[test]
    fn korean_gl_and_gr() {
        const GL: &[u8] = &[0x1B, 0x24, 0x28, 0x43, 0x30, 0x21, 0x33, 0x2A, 0x34, 0x59];
        const GR: &[u8] = &[0x1B, 0x24, 0x29, 0x43, 0xB0, 0xA1, 0xB3, 0xAA, 0xB4, 0xD9];
        assert_eq!(crate::compound_text_to_utf8(GL).unwrap(), "가나다");
        assert_eq!(crate::compound_text_to_utf8(GR).unwrap(), "가나다");
    }

    /// 验证所有新增 ISO-8859 G1 designation 的实际字符映射。
    #[test]
    fn iso_8859_gr_sets() {
        let cases: &[(&[u8], &str)] = &[
            (&[0x1B, 0x2D, 0x41, b'c', b'a', b'f', 0xE9], "café"),
            (&[0x1B, 0x2D, 0x42, 0xB1], "ą"),
            (&[0x1B, 0x2D, 0x43, 0xD8], "Ĝ"),
            (&[0x1B, 0x2D, 0x44, 0xAA], "Ē"),
            (
                &[0x1B, 0x2D, 0x4C, 0xBF, 0xE0, 0xD8, 0xD2, 0xD5, 0xE2],
                "Привет",
            ),
            (&[0x1B, 0x2D, 0x47, 0xD3, 0xE4, 0xC7, 0xE5], "سلام"),
            (&[0x1B, 0x2D, 0x46, 0xD9], "Ω"),
            (&[0x1B, 0x2D, 0x48, 0xF9, 0xEC, 0xE5, 0xED], "שלום"),
            (&[0x1B, 0x2D, 0x4D, 0xD0], "Ğ"),
        ];

        for &(bytes, expected) in cases {
            assert_eq!(crate::compound_text_to_utf8(bytes).unwrap(), expected);
        }
    }

    /// 验证 ASCII、GB2312、UTF-8 段可连续切换并恢复正常模式。
    #[test]
    fn mixed_multi_segment() {
        const COMP: &[u8] = &[
            b'A', 0x1B, 0x24, 0x29, 0x41, 0xD6, 0xD0, 0x1B, 0x28, 0x42, b'B', 0x1B, 0x25, 0x47,
            0xE8, 0xAA, 0x9E, 0x1B, 0x25, 0x40, b'C',
        ];
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), "A中B語C");
    }

    /// 验证初始 GL/GR 默认集合，以及双方状态切换互不重置。
    #[test]
    fn gl_and_gr_switch_independently() {
        assert_eq!(
            crate::compound_text_to_utf8(&[b'A', 0xE9, 0x1B, 0x28, 0x42, b'B']).unwrap(),
            "AéB"
        );
        const GR_WITH_ASCII: &[u8] = &[0x1B, 0x24, 0x29, 0x41, 0xD6, 0xD0, b'X', b'Y', 0xCE, 0xC4];
        const GL_WITH_LATIN1: &[u8] = &[
            0x1B, 0x24, 0x28, 0x41, 0x56, 0x50, 0x1B, 0x2D, 0x41, 0xE9, 0x4E, 0x44,
        ];
        assert_eq!(
            crate::compound_text_to_utf8(GR_WITH_ASCII).unwrap(),
            "中XY文"
        );
        assert_eq!(
            crate::compound_text_to_utf8(GL_WITH_LATIN1).unwrap(),
            "中é文"
        );
    }

    /// 验证短的或未闭合 UTF-8 段只返回错误，不发生长度下溢 panic。
    #[test]
    fn short_utf8_segments_are_errors() {
        let cases: &[&[u8]] = &[b"\x1b%G", b"\x1b%Ga", b"\x1b%Gab"];
        for &bytes in cases {
            assert!(matches!(
                crate::compound_text_to_utf8(bytes),
                Err(crate::DecodeError::InvalidEncoding)
            ));
        }
    }

    /// 验证扩展段明确不受支持，且不会被误识别为 UTF-8。
    #[test]
    fn extended_segment_is_unsupported() {
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b%/1\x80\x88test"),
            Err(crate::DecodeError::UnsupportedEncoding)
        ));
    }

    /// 验证所有已知 escape 前缀在缺少最终字节时安全返回 InvalidEncoding。
    #[test]
    fn truncated_escape_sequences_are_errors() {
        let cases: &[&[u8]] = &[b"\x1b", b"\x1b$", b"\x1b$(", b"\x1b-"];
        for &bytes in cases {
            assert!(matches!(
                crate::compound_text_to_utf8(bytes),
                Err(crate::DecodeError::InvalidEncoding)
            ));
        }
    }

    /// 验证三种 CJK charset 在 GL/GR 下的奇字节结尾均不会 panic。
    #[test]
    fn odd_cjk_bytes_are_errors() {
        let cases: &[&[u8]] = &[
            &[0x1B, 0x24, 0x28, 0x41, 0x56],
            &[0x1B, 0x24, 0x29, 0x41, 0xD6],
            &[0x1B, 0x24, 0x28, 0x42, 0x45],
            &[0x1B, 0x24, 0x29, 0x42, 0xC5],
            &[0x1B, 0x24, 0x28, 0x43, 0x30],
            &[0x1B, 0x24, 0x29, 0x43, 0xB0],
        ];
        for &bytes in cases {
            assert!(matches!(
                crate::compound_text_to_utf8(bytes),
                Err(crate::DecodeError::InvalidEncoding)
            ));
        }
    }

    /// 验证 UTF-8 段中的恶码保留 Utf8Error，即使闭合标记缺失也不改错误类型。
    #[test]
    fn invalid_utf8_segment_is_utf8_error() {
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b%G\xF0\x28\x8C\x28\x1b%@"),
            Err(crate::DecodeError::Utf8Error(_))
        ));
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b%G\xFF"),
            Err(crate::DecodeError::Utf8Error(_))
        ));
    }

    /// 验证 encoding_rs 报出的未定义映射不会成为替换字符。
    #[test]
    fn undefined_encoded_byte_is_an_error() {
        assert!(matches!(
            crate::compound_text_to_utf8(&[0x1B, 0x2D, 0x43, 0xA5]),
            Err(crate::DecodeError::InvalidEncoding)
        ));
    }

    /// 验证长 CJK 输出撑满初始缓冲区时可以受控扩容且不重不漏。
    #[test]
    fn long_cjk_output_grows_buffer() {
        let mut bytes = Vec::new();
        let mut expected = String::new();
        bytes.extend_from_slice(&[0x1B, 0x24, 0x28, 0x41]);
        for _ in 0..64 {
            bytes.extend_from_slice(&[0x56, 0x50]);
            expected.push('中');
        }

        assert_eq!(crate::compound_text_to_utf8(&bytes).unwrap(), expected);
    }

    /// 对确定性伪随机短输入做无 panic 冒烟，Ok 和类型化 Err 均为合法结果。
    #[test]
    fn arbitrary_short_inputs_do_not_panic() {
        let mut state = 0x4D59_5DF4u32;
        for len in 0..33usize {
            for _ in 0..64 {
                let mut bytes = Vec::with_capacity(len);
                for _ in 0..len {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    bytes.push((state >> 24) as u8);
                }
                drop(crate::compound_text_to_utf8(&bytes));
            }
        }
    }

    /// 锁定 JIS Roman 的两个差异以及含 ESC 时控制字节的明确边界。
    #[test]
    fn jis_roman_and_control_boundaries() {
        assert_eq!(
            crate::compound_text_to_utf8(&[0x1B, 0x28, 0x4A, 0x5C, 0x7E, b'\n', 0x7F]).unwrap(),
            "\u{00A5}\u{203E}\n\u{007F}"
        );
        assert!(matches!(
            crate::compound_text_to_utf8(&[0x1B, 0x28, 0x42, 0x80]),
            Err(crate::DecodeError::InvalidEncoding)
        ));
        assert!(matches!(
            crate::compound_text_to_utf8(&[0x1B, 0x28, 0x42, 0x0E]),
            Err(crate::DecodeError::UnsupportedEncoding)
        ));
    }
}
