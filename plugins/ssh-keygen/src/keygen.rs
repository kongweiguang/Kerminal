//! SSH 公私钥对生成、解析与口令重加密领域模块。
//!
//! 本模块不涉及磁盘 I/O 或 JSON-RPC 协议，所有私钥 PEM 均以 `Zeroizing<String>` 持有，
//! 释放时自动擦除内存，避免敏感材料滞留堆空间。
//!
//! @author kongweiguang

use ssh_key::{
    Algorithm, EcdsaCurve, HashAlg, LineEnding, PrivateKey,
    getrandom::SysRng,
    private::{EcdsaKeypair, Ed25519Keypair, KeypairData, RsaKeypair},
    public::KeyData,
    rand_core::UnwrapErr,
};
use zeroize::Zeroizing;

/// 支持的 SSH 密钥算法与强度规格。
///
/// 将算法与位数收敛为单一枚举，避免用户在界面上分别选择算法和位数时产生非法组合。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyAlgorithm {
    Ed25519,
    EcdsaP256,
    EcdsaP384,
    Rsa2048,
    Rsa4096,
}

impl KeyAlgorithm {
    /// 从视图绑定值解析算法规格；未知值显式返回错误而非静默回退。
    ///
    /// @author kongweiguang
    pub fn parse(value: &str) -> Result<Self, KeygenError> {
        match value.trim() {
            "ed25519" => Ok(Self::Ed25519),
            "ecdsa-p256" => Ok(Self::EcdsaP256),
            "ecdsa-p384" => Ok(Self::EcdsaP384),
            "rsa-2048" => Ok(Self::Rsa2048),
            "rsa-4096" => Ok(Self::Rsa4096),
            other => Err(KeygenError::InvalidInput(format!(
                "不支持的密钥算法：{other}"
            ))),
        }
    }

    /// 返回 OpenSSH 惯例默认私钥文件名，用于界面切换算法时自动联动。
    ///
    /// @author kongweiguang
    pub const fn default_filename(self) -> &'static str {
        match self {
            Self::Ed25519 => "id_ed25519",
            Self::EcdsaP256 | Self::EcdsaP384 => "id_ecdsa",
            Self::Rsa2048 | Self::Rsa4096 => "id_rsa",
        }
    }

    /// 判断给定文件名是否为本插件的内置默认名，防止切换算法时覆盖用户自定义文件名。
    ///
    /// @author kongweiguang
    pub fn is_default_filename(name: &str) -> bool {
        matches!(name.trim(), "" | "id_ed25519" | "id_ecdsa" | "id_rsa")
    }
}

/// 密钥领域操作的结构化错误；文案面向用户，不包含任何私钥或口令明文。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeygenError {
    InvalidInput(String),
    PassphraseRequired,
    DecryptionFailed,
    ParseFailed(String),
    CryptoFailed(String),
}

impl KeygenError {
    /// 返回可安全展示到界面的错误提示。
    ///
    /// @author kongweiguang
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidInput(msg) | Self::ParseFailed(msg) | Self::CryptoFailed(msg) => msg,
            Self::PassphraseRequired => "该私钥已加密，请开启口令开关并输入解密口令",
            Self::DecryptionFailed => "私钥解密失败，请检查口令是否正确",
        }
    }
}

/// 生成或解析后的密钥完整快照。
///
/// 私钥 PEM 仅保存在 Sidecar 进程内存的 `Zeroizing<String>` 字段中，
/// 视图层只能消费非敏感摘要字段（公钥、指纹、算法标签、注释与加密状态）。
///
/// @author kongweiguang
#[derive(Clone)]
pub struct KeyMaterial {
    pub private_key_openssh: Zeroizing<String>,
    pub public_key_openssh: String,
    pub fingerprint_sha256: String,
    pub algorithm_badge: String,
    pub spec_label: String,
    pub comment: String,
    pub encrypted: bool,
}

/// 校验并清理注释文本：禁止换行与控制字符，避免破坏 OpenSSH 单行公钥格式。
///
/// @author kongweiguang
pub fn sanitize_comment(raw: &str) -> Result<String, KeygenError> {
    let trimmed = raw.trim();
    if trimmed.len() > 256 {
        return Err(KeygenError::InvalidInput(
            "注释长度不能超过 256 字节".into(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(KeygenError::InvalidInput(
            "注释不能包含换行或控制字符".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 按指定算法、注释与可选口令生成标准 OpenSSH 密钥对。
///
/// 使用系统密码学随机源（`SysRng`）；开启口令时通过 OpenSSH 标准 `bcrypt-pbkdf + aes256-ctr`
/// 加密私钥，未开启口令时输出明文 OpenSSH PEM。
///
/// @author kongweiguang
pub fn generate_keypair(
    algorithm: KeyAlgorithm,
    comment: &str,
    passphrase: Option<&str>,
) -> Result<KeyMaterial, KeygenError> {
    let comment = sanitize_comment(comment)?;
    let passphrase = normalize_passphrase(passphrase)?;
    let mut rng = UnwrapErr(SysRng);

    let keypair_data = match algorithm {
        KeyAlgorithm::Ed25519 => KeypairData::from(Ed25519Keypair::random(&mut rng)),
        KeyAlgorithm::EcdsaP256 => KeypairData::from(
            EcdsaKeypair::random(&mut rng, EcdsaCurve::NistP256)
                .map_err(|_| KeygenError::CryptoFailed("生成 ECDSA P-256 密钥失败".into()))?,
        ),
        KeyAlgorithm::EcdsaP384 => KeypairData::from(
            EcdsaKeypair::random(&mut rng, EcdsaCurve::NistP384)
                .map_err(|_| KeygenError::CryptoFailed("生成 ECDSA P-384 密钥失败".into()))?,
        ),
        KeyAlgorithm::Rsa2048 => KeypairData::from(
            RsaKeypair::random(&mut rng, 2048)
                .map_err(|_| KeygenError::CryptoFailed("生成 RSA-2048 密钥失败".into()))?,
        ),
        KeyAlgorithm::Rsa4096 => KeypairData::from(
            RsaKeypair::random(&mut rng, 4096)
                .map_err(|_| KeygenError::CryptoFailed("生成 RSA-4096 密钥失败".into()))?,
        ),
    };

    let unencrypted = PrivateKey::new(keypair_data, comment.clone())
        .map_err(|_| KeygenError::CryptoFailed("组装 OpenSSH 私钥失败".into()))?;
    encode_key_material(
        &unencrypted,
        &comment,
        passphrase.as_deref().map(String::as_str),
    )
}

/// 读取并解析 OpenSSH PEM 私钥，支持受口令保护的私钥解密与公钥派生。
///
/// 返回的 `KeyMaterial` 同时保留解密后的原始未加密私钥对象以便后续修改口令/注释；
/// 解析失败时按常见文件头精准识别 `.pub` 公钥、PuTTY `.ppk` 与传统 PEM/PKCS#8 格式，
/// 给出直接可操作的指引，而非笼统报错。
///
/// @author kongweiguang
pub fn inspect_private_key(
    pem_bytes: &[u8],
    passphrase: Option<&str>,
) -> Result<(PrivateKey, KeyMaterial), KeygenError> {
    let parsed = PrivateKey::from_openssh(pem_bytes)
        .map_err(|_| classify_unrecognized_key_format(pem_bytes))?;

    let originally_encrypted = parsed.is_encrypted();
    let decrypted = if originally_encrypted {
        let Some(secret) = passphrase.filter(|value| !value.is_empty()) else {
            return Err(KeygenError::PassphraseRequired);
        };
        parsed
            .decrypt(secret)
            .map_err(|_| KeygenError::DecryptionFailed)?
    } else {
        parsed.clone()
    };

    let private_pem = parsed
        .to_openssh(LineEnding::LF)
        .map_err(|_| KeygenError::CryptoFailed("编码私钥失败".into()))?;
    let material = summarize_key(&decrypted, private_pem, originally_encrypted)?;
    Ok((decrypted, material))
}

/// 在 OpenSSH 私钥解析失败时识别常见误选文件格式，提供针对性操作建议。
///
/// @author kongweiguang
fn classify_unrecognized_key_format(raw: &[u8]) -> KeygenError {
    let text = std::str::from_utf8(raw).unwrap_or_default().trim();
    if ssh_key::PublicKey::from_openssh(text).is_ok() {
        return KeygenError::ParseFailed(
            "检测到这是 OpenSSH 公钥文件（.pub），请选择对应的私钥文件".into(),
        );
    }
    if text.starts_with("PuTTY-User-Key-File") {
        return KeygenError::ParseFailed(
            "检测到 PuTTY (.ppk) 格式，请先导出为 OpenSSH 格式私钥后再读取".into(),
        );
    }
    if text.contains("-----BEGIN RSA PRIVATE KEY-----")
        || text.contains("-----BEGIN EC PRIVATE KEY-----")
        || text.contains("-----BEGIN DSA PRIVATE KEY-----")
        || text.contains("-----BEGIN PRIVATE KEY-----")
        || text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----")
    {
        return KeygenError::ParseFailed(
            "检测到传统 PEM/PKCS#8 格式私钥；可使用 `ssh-keygen -p -o -f <文件>` 转为 OpenSSH 格式"
                .into(),
        );
    }
    KeygenError::ParseFailed("无法解析该文件：仅支持标准 OpenSSH 格式私钥".into())
}

/// 基于已解密私钥更新注释及口令保护（可设置新口令或传 `None` 移除口令）并重新编码。
///
/// 始终构造新的 `PrivateKey` 副本，不修改原始已加载对象，确保另存失败时内存状态不污染。
///
/// @author kongweiguang
pub fn reencrypt_private_key(
    decrypted_key: &PrivateKey,
    new_comment: &str,
    new_passphrase: Option<&str>,
) -> Result<KeyMaterial, KeygenError> {
    let comment = sanitize_comment(new_comment)?;
    let passphrase = normalize_passphrase(new_passphrase)?;
    let rebuilt = PrivateKey::new(decrypted_key.key_data().clone(), comment.clone())
        .map_err(|_| KeygenError::CryptoFailed("重建 OpenSSH 私钥失败".into()))?;
    encode_key_material(
        &rebuilt,
        &comment,
        passphrase.as_deref().map(String::as_str),
    )
}

/// 校验可选口令边界：若显式开启加密则口令不能为空，防止用户误以为已加密实则明文落盘。
///
/// @author kongweiguang
fn normalize_passphrase(
    passphrase: Option<&str>,
) -> Result<Option<Zeroizing<String>>, KeygenError> {
    match passphrase {
        None => Ok(None),
        Some("") => Err(KeygenError::InvalidInput(
            "已启用口令保护，请输入非空口令（或关闭口令保护开关）".into(),
        )),
        Some(raw) if raw.len() > 1024 => Err(KeygenError::InvalidInput(
            "口令长度不能超过 1024 字节".into(),
        )),
        Some(raw) => Ok(Some(Zeroizing::new(raw.to_owned()))),
    }
}

/// 将未加密私钥按需加密并输出统一的 `KeyMaterial` 摘要与 PEM。
///
/// 注意 `ssh-key::PrivateKey::encrypt` 会重建不含注释的公开头，这里显式保留 `unencrypted`
/// 的注释写入 `PublicKey`，确保生成的 `.pub` 文件与界面展示一致携带用户注释。
///
/// @author kongweiguang
fn encode_key_material(
    unencrypted: &PrivateKey,
    comment: &str,
    passphrase: Option<&str>,
) -> Result<KeyMaterial, KeygenError> {
    let (encoded_key, encrypted) = match passphrase {
        Some(secret) => {
            let mut enc = unencrypted
                .encrypt(&mut SysRng, secret)
                .map_err(|_| KeygenError::CryptoFailed("使用口令加密私钥失败".into()))?;
            enc.set_comment(comment);
            (enc, true)
        }
        None => (unencrypted.clone(), false),
    };

    let private_pem = encoded_key
        .to_openssh(LineEnding::LF)
        .map_err(|_| KeygenError::CryptoFailed("编码 OpenSSH 私钥失败".into()))?;

    summarize_key(unencrypted, private_pem, encrypted)
}

/// 提取算法徽章、规格位数、SHA-256 指纹与单行 OpenSSH 公钥字符串。
///
/// @author kongweiguang
fn summarize_key(
    decrypted: &PrivateKey,
    private_key_openssh: Zeroizing<String>,
    encrypted: bool,
) -> Result<KeyMaterial, KeygenError> {
    let public = decrypted.public_key();
    let public_key_openssh = public
        .to_openssh()
        .map_err(|_| KeygenError::CryptoFailed("编码 OpenSSH 公钥失败".into()))?;
    let fingerprint_sha256 = decrypted.fingerprint(HashAlg::Sha256).to_string();
    let (algorithm_badge, spec_label) = describe_key_spec(public.key_data(), decrypted.algorithm());
    let comment = decrypted.comment().to_string();

    Ok(KeyMaterial {
        private_key_openssh,
        public_key_openssh,
        fingerprint_sha256,
        algorithm_badge,
        spec_label,
        comment,
        encrypted,
    })
}

/// 为展示层生成人类可读的算法短徽章与完整位数规格。
///
/// @author kongweiguang
fn describe_key_spec(key_data: &KeyData, algorithm: Algorithm) -> (String, String) {
    match key_data {
        KeyData::Ed25519(_) => ("Ed25519".into(), "ssh-ed25519 (256-bit)".into()),
        KeyData::Ecdsa(ecdsa) => match ecdsa.curve() {
            EcdsaCurve::NistP256 => ("ECDSA P-256".into(), "ecdsa-sha2-nistp256 (256-bit)".into()),
            EcdsaCurve::NistP384 => ("ECDSA P-384".into(), "ecdsa-sha2-nistp384 (384-bit)".into()),
            EcdsaCurve::NistP521 => ("ECDSA P-521".into(), "ecdsa-sha2-nistp521 (521-bit)".into()),
        },
        KeyData::Rsa(rsa) => {
            let bits = rsa.key_size();
            (format!("RSA-{bits}"), format!("ssh-rsa ({bits}-bit)"))
        }
        _ => (algorithm.as_str().to_owned(), algorithm.as_str().to_owned()),
    }
}
