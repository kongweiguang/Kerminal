//! 跨平台 SSH 密钥安全落盘、读取与文件权限收紧模块。
//!
//! 写入流程严格校验文件名与符号链接，支持 `~` 家目录展开与 Windows 引号清理，默认禁止静默覆盖已有密钥；
//! 私钥文件在 Unix 下以 `0600` 权限创建，在 Windows 下通过 `MoveFileExW` 单步原子替换并应用当前用户独占 DACL，
//! 满足 OpenSSH 客户端对私钥权限的严格检查。
//!
//! @author kongweiguang

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use zeroize::Zeroizing;

/// 读取本地私钥文件的字节上限（256 KiB），避免误选超大二进制文件占满进程内存。
const MAX_PRIVATE_KEY_FILE_BYTES: usize = 256 * 1024;
/// 单次进程内生成临时文件名的递增序号，避免并发保存冲突。
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 存储操作的结构化错误；区分已存在冲突与普通错误，便于界面按上下文给出准确指引。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageError {
    AlreadyExists(PathBuf),
    Message(String),
}

impl StorageError {
    /// 构造带固定提示前缀的 I/O 错误说明。
    ///
    /// @author kongweiguang
    fn io(action: &str, error: std::io::Error) -> Self {
        Self::Message(format!("{action}：{error}"))
    }

    /// 渲染面向有「允许覆盖」复选框的保存场景的用户提示。
    ///
    /// @author kongweiguang
    pub fn message_with_overwrite_hint(&self) -> String {
        match self {
            Self::AlreadyExists(path) => format!(
                "文件已存在：{}（如需替换请勾选“允许覆盖已存在的文件”）",
                path.display()
            ),
            Self::Message(msg) => msg.clone(),
        }
    }

    /// 渲染面向无覆盖开关的快捷导出场景（如 Tab 2 直接导出 `.pub`）的用户提示。
    ///
    /// @author kongweiguang
    pub fn message_for_export(&self) -> String {
        match self {
            Self::AlreadyExists(path) => format!(
                "公钥文件已存在：{}（如需替换或另存，请使用下方“修改口令或注释并另存”）",
                path.display()
            ),
            Self::Message(msg) => msg.clone(),
        }
    }
}

/// 密钥文件保存结果，返回最终写入路径供界面反馈。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedKeyPaths {
    pub private_path: Option<PathBuf>,
    pub public_path: Option<PathBuf>,
}

/// 返回用户默认的 `~/.ssh` 目录路径字符串；无法确定家目录时返回空串交由用户选择。
///
/// @author kongweiguang
pub fn default_ssh_dir() -> String {
    dirs::home_dir()
        .map(|home| home.join(".ssh").to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 生成默认 SSH 密钥注释（`<user>@<host>`），仅从环境变量读取，不阻塞或发起网络调用。
///
/// @author kongweiguang
pub fn default_comment() -> String {
    let user = env::var("USERNAME")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "user".into());
    let host = env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".into());
    let clean_user = user.trim();
    let clean_host = host.trim();
    if clean_user.is_empty() && clean_host.is_empty() {
        String::new()
    } else if clean_host.is_empty() {
        clean_user.to_owned()
    } else if clean_user.is_empty() {
        clean_host.to_owned()
    } else {
        format!("{clean_user}@{clean_host}")
    }
}

/// 规范化用户输入路径：清理首尾空白与 Windows「复制文件地址」带入的成对引号，并展开前导 `~`。
///
/// 若用户输入 `~` 但无法确定家目录，显式报错而非在当前工作目录创建字面量 `~` 目录。
///
/// @author kongweiguang
pub fn normalize_user_path(raw: &str) -> Result<PathBuf, StorageError> {
    let mut text = raw.trim();
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        text = text[1..text.len() - 1].trim();
    }
    if text.is_empty() {
        return Err(StorageError::Message("路径不能为空".into()));
    }
    if text.contains('\0') {
        return Err(StorageError::Message("路径不能包含空字符".into()));
    }
    if text == "~" {
        return dirs::home_dir()
            .ok_or_else(|| StorageError::Message("无法解析用户主目录（~）".into()));
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        let home = dirs::home_dir()
            .ok_or_else(|| StorageError::Message("无法解析用户主目录（~）".into()))?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(text))
}

/// 校验私钥基准文件名，拒绝路径穿越、分隔符、控制字符、尾随 `.pub` 及 Windows 保留设备名。
///
/// @author kongweiguang
pub fn validate_key_filename(raw: &str) -> Result<String, StorageError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(StorageError::Message("文件名不能为空".into()));
    }
    if name.len() > 128 {
        return Err(StorageError::Message(
            "文件名长度不能超过 128 个字符".into(),
        ));
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.ends_with('.')
        || name.ends_with(' ')
        || name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(StorageError::Message(
            "文件名包含非法字符，请仅输入纯文件名（不含路径分隔符）".into(),
        ));
    }
    if name.to_ascii_lowercase().ends_with(".pub") {
        return Err(StorageError::Message(
            "请填写私钥基础文件名（无需带 .pub 后缀，公钥会自动加 .pub）".into(),
        ));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    if matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    ) {
        return Err(StorageError::Message("文件名不能使用系统保留设备名".into()));
    }
    Ok(name.to_owned())
}

/// 同时保存私钥与 `.pub` 公钥，保证权限收紧与防覆盖前置检查一致。
///
/// 若为新建场景且公钥写入失败，自动回滚删除刚创建的私钥文件，避免残留孤儿私钥。
///
/// @author kongweiguang
pub fn write_key_pair(
    directory: &Path,
    file_name: &str,
    private_pem: &str,
    public_openssh: &str,
    allow_overwrite: bool,
) -> Result<SavedKeyPaths, StorageError> {
    let base_name = validate_key_filename(file_name)?;
    let dir = ensure_safe_directory(directory)?;
    let private_path = dir.join(&base_name);
    let public_path = dir.join(format!("{base_name}.pub"));

    let private_existed = check_target_writable(&private_path, allow_overwrite)?;
    let _public_existed = check_target_writable(&public_path, allow_overwrite)?;

    write_file_atomically(&private_path, private_pem.as_bytes(), true)?;
    let mut public_line = public_openssh.trim_end_matches(['\r', '\n']).to_owned();
    public_line.push('\n');
    if let Err(err) = write_file_atomically(&public_path, public_line.as_bytes(), false) {
        if !private_existed {
            let _ = fs::remove_file(&private_path);
        }
        return Err(err);
    }

    Ok(SavedKeyPaths {
        private_path: Some(private_path),
        public_path: Some(public_path),
    })
}

/// 仅保存 `.pub` 公钥文件，便于生成后或从已有私钥派生后单独导出公钥。
///
/// @author kongweiguang
pub fn write_public_key_only(
    directory: &Path,
    file_name: &str,
    public_openssh: &str,
    allow_overwrite: bool,
) -> Result<SavedKeyPaths, StorageError> {
    let base_name = validate_key_filename(file_name)?;
    let dir = ensure_safe_directory(directory)?;
    let public_path = dir.join(format!("{base_name}.pub"));
    let _ = check_target_writable(&public_path, allow_overwrite)?;

    let mut public_line = public_openssh.trim_end_matches(['\r', '\n']).to_owned();
    public_line.push('\n');
    write_file_atomically(&public_path, public_line.as_bytes(), false)?;

    Ok(SavedKeyPaths {
        private_path: None,
        public_path: Some(public_path),
    })
}

/// 有界读取本地私钥文件并包裹在 `Zeroizing<Vec<u8>>` 中，拒绝目录与超大文件。
///
/// @author kongweiguang
pub fn read_private_key_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    if path.as_os_str().is_empty() {
        return Err(StorageError::Message("请先选择私钥文件".into()));
    }
    let metadata = fs::metadata(path).map_err(|err| StorageError::io("无法访问私钥文件", err))?;
    if !metadata.is_file() {
        return Err(StorageError::Message("所选路径不是普通文件".into()));
    }
    if metadata.len() as usize > MAX_PRIVATE_KEY_FILE_BYTES {
        return Err(StorageError::Message(
            "文件体积超过 256 KiB，不像是有效的 SSH 私钥".into(),
        ));
    }
    let bytes = fs::read(path).map_err(|err| StorageError::io("读取私钥文件失败", err))?;
    Ok(Zeroizing::new(bytes))
}

/// 校验或创建目标目录；拒绝符号链接目录，并在 Unix 上为新建目录设置 `0700` 权限。
///
/// @author kongweiguang
fn ensure_safe_directory(directory: &Path) -> Result<PathBuf, StorageError> {
    if directory.as_os_str().is_empty() {
        return Err(StorageError::Message("请先选择或填写保存目录".into()));
    }
    match fs::symlink_metadata(directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(StorageError::Message(
                    "拒绝写入符号链接目录，请选择真实目录".into(),
                ));
            }
            if !metadata.is_dir() {
                return Err(StorageError::Message("保存路径不是目录".into()));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(directory).map_err(|e| StorageError::io("创建保存目录失败", e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                    .map_err(|e| StorageError::io("设置目录权限失败", e))?;
            }
        }
        Err(err) => return Err(StorageError::io("检查保存目录失败", err)),
    }
    Ok(directory.to_path_buf())
}

/// 落盘前检查目标路径：拒绝符号链接与目录，未显式允许覆盖时返回 `AlreadyExists`；返回值表示原文件是否存在。
///
/// @author kongweiguang
fn check_target_writable(path: &Path, allow_overwrite: bool) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(StorageError::Message(format!(
                    "目标路径是符号链接，拒绝写入：{}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                return Err(StorageError::Message(format!(
                    "目标路径是目录，无法覆盖：{}",
                    path.display()
                )));
            }
            if !allow_overwrite {
                return Err(StorageError::AlreadyExists(path.to_path_buf()));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StorageError::io("检查目标文件失败", err)),
    }
}

/// 在同目录创建受控临时文件，完成写入、刷盘与权限收紧后再原子替换目标文件。
///
/// 任何中途失败均立即尝试删除临时文件，防止残留损坏的密钥片段。
///
/// @author kongweiguang
fn write_file_atomically(
    target: &Path,
    bytes: &[u8],
    restrict_private: bool,
) -> Result<(), StorageError> {
    let parent = target
        .parent()
        .ok_or_else(|| StorageError::Message("无法解析目标文件的父目录".into()))?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let temp_path = parent.join(format!(".kerminal-keygen-{pid}-{seq}.tmp"));

    let write_result = (|| -> Result<(), StorageError> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if restrict_private { 0o600 } else { 0o644 });
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|e| StorageError::io("创建临时文件失败", e))?;
        file.write_all(bytes)
            .map_err(|e| StorageError::io("写入密钥内容失败", e))?;
        file.sync_all()
            .map_err(|e| StorageError::io("同步密钥文件到磁盘失败", e))?;
        drop(file);

        if restrict_private {
            apply_private_key_permissions(&temp_path)?;
        }

        replace_file(&temp_path, target)?;

        if restrict_private {
            // 替换后再次确认受保护 DACL，避免目标目录继承覆写权限。
            apply_private_key_permissions(target)?;
        }
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// 单步原子替换目标文件：Unix 使用 `rename`，Windows 使用 `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` 避免先删后移的丢失窗口。
///
/// @author kongweiguang
fn replace_file(temp_path: &Path, target: &Path) -> Result<(), StorageError> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };

        let src: Vec<u16> = temp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            return Err(StorageError::io(
                "原子提交密钥文件失败",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp_path, target).map_err(|err| StorageError::io("提交密钥文件失败", err))
    }
}

/// 对私钥文件收紧访问权限：Unix 强制 `0600`，Windows 设置仅当前用户 SID 可读写的受保护 DACL。
///
/// @author kongweiguang
fn apply_private_key_permissions(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| StorageError::io("收紧私钥文件权限失败", e))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        restrict_windows_private_key_acl(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// Windows 下使用当前进程用户 SID 构造受保护 DACL（移除继承权限），与 OpenSSH for Windows 要求一致。
///
/// @author kongweiguang
#[cfg(windows)]
fn restrict_windows_private_key_acl(path: &Path) -> Result<(), StorageError> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree},
        Security::{
            ACL,
            Authorization::{
                EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT,
                SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
                TRUSTEE_W,
            },
            DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    struct TokenHandle(HANDLE);
    impl Drop for TokenHandle {
        /// 关闭当前进程令牌句柄，避免内核句柄泄漏。
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    struct AclHandle(*mut ACL);
    impl Drop for AclHandle {
        /// 释放 `SetEntriesInAclW` 分配的本地堆内存。
        fn drop(&mut self) {
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(StorageError::io(
            "打开当前用户令牌失败",
            std::io::Error::last_os_error(),
        ));
    }
    let _token = TokenHandle(token);

    let mut required = 0_u32;
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut required);
    }
    if required == 0 {
        return Err(StorageError::io(
            "查询当前用户 SID 长度失败",
            std::io::Error::last_os_error(),
        ));
    }
    let mut storage = vec![0_u64; (required as usize).div_ceil(size_of::<u64>())];
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            storage.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    } == 0
    {
        return Err(StorageError::io(
            "读取当前用户 SID 失败",
            std::io::Error::last_os_error(),
        ));
    }

    let token_user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: 0x001F_01FF,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: token_user.User.Sid.cast(),
        },
    };
    let mut acl = ptr::null_mut();
    let status = unsafe { SetEntriesInAclW(1, &entry, ptr::null(), &mut acl) };
    if status != ERROR_SUCCESS {
        return Err(StorageError::io(
            "构造私钥 ACL 失败",
            std::io::Error::from_raw_os_error(status as i32),
        ));
    }
    let _acl = AclHandle(acl);

    let canonical =
        fs::canonicalize(path).map_err(|e| StorageError::io("解析私钥规范路径失败", e))?;
    let wide: Vec<u16> = canonical.as_os_str().encode_wide().chain(Some(0)).collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(StorageError::io(
            "应用私钥独占访问权限失败",
            std::io::Error::from_raw_os_error(status as i32),
        ));
    }
    Ok(())
}
