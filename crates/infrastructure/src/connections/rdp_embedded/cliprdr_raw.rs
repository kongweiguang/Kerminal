//! 在 IronRDP 改写文件名前校验原始 FileGroupDescriptorW 响应。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use kerminal_application::{AppError, AppResult};

use super::cliprdr_files::{MAX_FILE_BATCH, MAX_FILE_ENTRIES, validate_remote_name};

const FORMAT_DATA_RESPONSE: u16 = 5;
const RESPONSE_FAIL: u16 = 2;
const FILE_DESCRIPTOR_SIZE: usize = 592;
const FILE_NAME_OFFSET: usize = 72;
const FILE_NAME_BYTES: usize = 520;
const FILE_ATTRIBUTES_FLAG: u32 = 4;
const FILE_SIZE_FLAG: u32 = 0x40;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// 在上游解码及清洗前检查完整原始 PDU，拒绝截断、隐藏后缀及路径碰撞。
pub fn validate_file_list_pdu(pdu: &[u8]) -> AppResult<()> {
    if pdu.len() < 8 || read_u16(pdu, 0)? != FORMAT_DATA_RESPONSE {
        return Err(invalid());
    }
    let flags = read_u16(pdu, 2)?;
    let length = read_u32(pdu, 4)? as usize;
    if length != pdu.len() - 8 {
        return Err(invalid());
    }
    if flags & RESPONSE_FAIL != 0 {
        return if length == 0 { Ok(()) } else { Err(invalid()) };
    }
    let data = &pdu[8..];
    let count = read_u32(data, 0)? as usize;
    if count == 0 || count > MAX_FILE_ENTRIES {
        return Err(invalid());
    }
    let expected = count
        .checked_mul(FILE_DESCRIPTOR_SIZE)
        .and_then(|n| n.checked_add(4))
        .ok_or_else(invalid)?;
    if expected != data.len() {
        return Err(invalid());
    }
    let mut names = HashSet::new();
    let mut kinds = HashMap::new();
    let mut total = 0u64;
    for descriptor in data[4..].as_chunks::<FILE_DESCRIPTOR_SIZE>().0 {
        let field = &descriptor[FILE_NAME_OFFSET..FILE_NAME_OFFSET + FILE_NAME_BYTES];
        let units = field
            .as_chunks::<2>()
            .0
            .iter()
            .map(|word| u16::from_le_bytes(*word))
            .collect::<Vec<_>>();
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .ok_or_else(invalid)?;
        if units[end + 1..].iter().any(|unit| *unit != 0) {
            return Err(invalid());
        }
        let name = String::from_utf16(&units[..end]).map_err(|_| invalid())?;
        validate_remote_name(&name)?;
        let canonical = name.replace('/', "\\").to_lowercase();
        if !names.insert(canonical.clone()) {
            return Err(invalid());
        }
        let descriptor_flags = read_u32(descriptor, 0)?;
        let attrs = read_u32(descriptor, 36)?;
        let directory =
            descriptor_flags & FILE_ATTRIBUTES_FLAG != 0 && attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        kinds.insert(canonical, directory);
        if !directory && descriptor_flags & FILE_SIZE_FLAG != 0 {
            let size =
                (u64::from(read_u32(descriptor, 64)?) << 32) | u64::from(read_u32(descriptor, 68)?);
            total = total.checked_add(size).ok_or_else(invalid)?;
            if total > MAX_FILE_BATCH {
                return Err(invalid());
            }
        }
    }
    // 远端不能把某个普通文件同时声明为另一文件的父目录。
    for name in &names {
        let mut parent = name.as_str();
        while let Some((prefix, _)) = parent.rsplit_once('\\') {
            if kinds.get(prefix) == Some(&false) {
                return Err(invalid());
            }
            parent = prefix;
        }
    }
    Ok(())
}

/// 固定宽度读取只接受完整字段，不依赖宿主对齐或字节序。
fn read_u16(bytes: &[u8], offset: usize) -> AppResult<u16> {
    let value = bytes.get(offset..offset + 2).ok_or_else(invalid)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

/// 文件计数、属性和大小均来自不可信字节流，须先检查切片边界。
fn read_u32(bytes: &[u8], offset: usize) -> AppResult<u32> {
    let value = bytes.get(offset..offset + 4).ok_or_else(invalid)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

/// 固定错误文案不包含远端提供的文件名。
fn invalid() -> AppError {
    AppError::invalid("远端 RDP 剪贴板文件列表无效或过大")
}
