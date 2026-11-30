//! 端到端加密同步原语：Argon2id + HKDF-SHA256 + XChaCha20-Poly1305 与恢复码。
//!
//! 远端所有清单与实体块在上传前先经 gzip 压缩，再绑定逻辑路径 AAD 执行
//! XChaCha20-Poly1305 认证加密；`key-envelope.json` 使用独立派生的 `wrap_key`
//! 包裹本机 Vault DEK，使新设备仅凭同步口令/恢复码即可无缝恢复解密能力。
//!
//! @author kongweiguang

use std::io::{Read, Write};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use hkdf::Hkdf;
use kerminal_application::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// 加密二进制帧固定魔数（4 字节），用于快速识别版本与防止误解损坏载荷。
const FRAME_MAGIC: &[u8; 4] = b"KSE1";
const NONCE_BYTES: usize = 24;
const KEY_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
/// 解压上限（16 MiB），防御恶意或损坏压缩包触发内存膨胀。
const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// 信封 schema 版本。
pub(crate) const KEY_ENVELOPE_SCHEMA_VERSION: u32 = 1;
/// 生产默认 Argon2id 参数：64 MiB 内存、3 次迭代、1 线程。
const DEFAULT_ARGON2_MEMORY_KIB: u32 = 64 * 1024;
const DEFAULT_ARGON2_ITERATIONS: u32 = 3;
const DEFAULT_ARGON2_PARALLELISM: u32 = 1;
/// 允许接受的最低 KDF 参数下界，抵御远端信封被篡改为极弱参数的降级攻击。
const MIN_ARGON2_MEMORY_KIB: u32 = 8 * 1024;
const MAX_ARGON2_MEMORY_KIB: u32 = 512 * 1024;
const MIN_ARGON2_ITERATIONS: u32 = 1;
const MAX_ARGON2_ITERATIONS: u32 = 16;

/// HKDF 域分离 info 标签，用于从 Argon2id 主口令密钥派生信封包裹密钥。
const HKDF_INFO_WRAP_KEY: &[u8] = b"kerminal-sync-v1-wrap-key";

/// Crockford Base32 字符表（排除易混淆的 I/L/O/U），用于生成人类可读恢复码。
const RECOVERY_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RECOVERY_PREFIX: &str = "KRM1";

/// 从远端密钥信封解包出的零化同步载荷加密密钥；禁止实现 Debug 以防密钥泄露。
#[derive(Clone)]
pub(crate) struct SyncDerivedKeys {
    payload_key: Zeroizing<[u8; KEY_BYTES]>,
}

/// 密文信封内部受 AEAD 保护的完整密钥材料（本地 Vault DEK + 独立随机同步载荷密钥）。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WrappedEnvelopePayload {
    #[serde(flatten)]
    vault_dek: WrappedVaultDek,
    #[serde(with = "zeroizing_string_serde")]
    payload_key: Zeroizing<String>,
}

/// KDF 配置参数，允许在隔离单元测试中使用低内存下界加速，生产始终使用强默认值。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KdfParameters {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl Default for KdfParameters {
    fn default() -> Self {
        Self {
            memory_kib: DEFAULT_ARGON2_MEMORY_KIB,
            iterations: DEFAULT_ARGON2_ITERATIONS,
            parallelism: DEFAULT_ARGON2_PARALLELISM,
        }
    }
}

impl KdfParameters {
    /// 校验参数落在安全且不会耗尽内存的合理区间内。
    fn validated(self) -> AppResult<Self> {
        if !(MIN_ARGON2_MEMORY_KIB..=MAX_ARGON2_MEMORY_KIB).contains(&self.memory_kib)
            || !(MIN_ARGON2_ITERATIONS..=MAX_ARGON2_ITERATIONS).contains(&self.iterations)
            || !(1..=8).contains(&self.parallelism)
        {
            return Err(AppError::invalid("远端加密信封的 KDF 参数超出允许安全范围"));
        }
        Ok(self)
    }
}

/// 远端 `key-envelope.json` 的磁盘/网络表示；只含盐值、参数与加密后的 Vault DEK。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeyEnvelope {
    pub schema_version: u32,
    pub kdf_algorithm: String,
    pub kdf: KdfParameters,
    pub salt: String,
    pub cipher: String,
    pub nonce: String,
    pub ciphertext: String,
}

/// 被信封加密保护的本机 Vault DEK 核心材料；内存中始终零化。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WrappedVaultDek {
    pub key_id: String,
    pub created_at: String,
    #[serde(with = "zeroizing_string_serde")]
    pub master_key: Zeroizing<String>,
}

/// 为 `Zeroizing<String>` 提供自定义 serde 编解码，避免依赖外部 `zeroize/serde` 特性。
pub(crate) mod zeroizing_string_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    pub(crate) fn serialize<S>(value: &Zeroizing<String>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(value.as_str())
    }

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Zeroizing<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Zeroizing::new)
    }
}

/// 为 `Option<Zeroizing<String>>` 提供自定义 serde 编解码。
pub(crate) mod option_zeroizing_string_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    pub(crate) fn serialize<S>(
        value: &Option<Zeroizing<String>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(inner) => serializer.serialize_some(inner.as_str()),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Option<Zeroizing<String>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer).map(|opt| opt.map(Zeroizing::new))
    }
}

impl WrappedVaultDek {
    /// 校验解码出的 DEK 确为 32 字节 Base64 密钥。
    pub(crate) fn validated(&self) -> AppResult<()> {
        if self.key_id.trim().is_empty() || self.created_at.trim().is_empty() {
            return Err(AppError::invalid("信封中的 Vault 密钥元数据不完整"));
        }
        let decoded = Zeroizing::new(
            BASE64
                .decode(self.master_key.as_str())
                .map_err(|_| AppError::invalid("信封中的 Vault 密钥编码无效"))?,
        );
        if decoded.len() != KEY_BYTES {
            return Err(AppError::invalid("信封中的 Vault 密钥长度无效"));
        }
        Ok(())
    }
}

/// 使用 Argon2id + HKDF-SHA256 从同步口令与随机盐派生信封包裹密钥（KEK）。
///
/// @author kongweiguang
fn derive_wrap_key(
    passphrase: &str,
    salt: &[u8],
    params: KdfParameters,
) -> AppResult<Zeroizing<[u8; KEY_BYTES]>> {
    let params = params.validated()?;
    if salt.len() < SALT_BYTES {
        return Err(AppError::invalid("加密信封盐值长度不足"));
    }
    let argon2_params = Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        Some(KEY_BYTES),
    )
    .map_err(|_| AppError::infrastructure("构造 Argon2id 参数失败"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon2_params);
    let mut master_kek = Zeroizing::new([0_u8; KEY_BYTES]);
    argon2
        .hash_password_into(passphrase.trim().as_bytes(), salt, master_kek.as_mut())
        .map_err(|_| AppError::infrastructure("同步口令密钥派生失败"))?;

    let hkdf = Hkdf::<Sha256>::new(Some(salt), master_kek.as_ref());
    let mut wrap_key = Zeroizing::new([0_u8; KEY_BYTES]);
    hkdf.expand(HKDF_INFO_WRAP_KEY, wrap_key.as_mut())
        .map_err(|_| AppError::infrastructure("派生信封包裹密钥失败"))?;
    Ok(wrap_key)
}

/// 生成独立随机 256 位同步载荷密钥，并用同步口令创建 `key-envelope.json` 与对应会话密钥。
///
/// @author kongweiguang
pub(crate) fn create_key_envelope(
    passphrase: &str,
    dek: &WrappedVaultDek,
    params: KdfParameters,
) -> AppResult<(KeyEnvelope, SyncDerivedKeys)> {
    let mut payload_key = Zeroizing::new([0_u8; KEY_BYTES]);
    getrandom::fill(payload_key.as_mut())
        .map_err(|_| AppError::infrastructure("生成随机同步载荷密钥失败"))?;
    let keys = SyncDerivedKeys { payload_key };
    let envelope = rewrap_key_envelope(passphrase, dek, &keys, params)?;
    Ok((envelope, keys))
}

/// 用新同步口令与新随机盐重新包裹既有 `(vault_dek, payload_key)`，实现 O(1) 原子单次口令轮换。
///
/// 修改同步口令无需重写远端全部 `manifest.enc` / `blobs/*.enc`，彻底消除双写分裂风险。
///
/// @author kongweiguang
pub(crate) fn rewrap_key_envelope(
    passphrase: &str,
    dek: &WrappedVaultDek,
    keys: &SyncDerivedKeys,
    params: KdfParameters,
) -> AppResult<KeyEnvelope> {
    dek.validated()?;
    let params = params.validated()?;
    let mut salt = [0_u8; SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|_| AppError::infrastructure("生成随机加密盐失败"))?;
    let salt_b64 = BASE64.encode(salt);
    let wrap_key = derive_wrap_key(passphrase, &salt, params)?;
    let wrapped = WrappedEnvelopePayload {
        vault_dek: dek.clone(),
        payload_key: Zeroizing::new(BASE64.encode(keys.payload_key.as_slice())),
    };
    let plaintext = Zeroizing::new(
        serde_json::to_vec(&wrapped)
            .map_err(|_| AppError::infrastructure("序列化密钥信封载荷失败"))?,
    );
    let mut nonce = [0_u8; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| AppError::infrastructure("生成随机 Nonce 失败"))?;
    let aad = envelope_aad(&salt_b64);
    let cipher = XChaCha20Poly1305::new_from_slice(wrap_key.as_ref())
        .map_err(|_| AppError::infrastructure("初始化信封加密器失败"))?;
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext.as_slice(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| AppError::infrastructure("加密密钥信封失败"))?;

    Ok(KeyEnvelope {
        schema_version: KEY_ENVELOPE_SCHEMA_VERSION,
        kdf_algorithm: "argon2id".to_owned(),
        kdf: params,
        salt: salt_b64,
        cipher: "xchacha20poly1305".to_owned(),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(ciphertext),
    })
}

/// 用同步口令解开远端 `key-envelope.json`，返回校验过的 Vault DEK 与独立同步载荷密钥。
///
/// @author kongweiguang
pub(crate) fn open_key_envelope(
    passphrase: &str,
    envelope: &KeyEnvelope,
) -> AppResult<(WrappedVaultDek, SyncDerivedKeys)> {
    if envelope.schema_version != KEY_ENVELOPE_SCHEMA_VERSION
        || envelope.kdf_algorithm != "argon2id"
        || envelope.cipher != "xchacha20poly1305"
    {
        return Err(AppError::invalid("不支持的远端加密信封版本或算法"));
    }
    let salt = BASE64
        .decode(envelope.salt.as_str())
        .map_err(|_| AppError::invalid("远端加密信封盐值损坏"))?;
    let nonce_bytes = BASE64
        .decode(envelope.nonce.as_str())
        .map_err(|_| AppError::invalid("远端加密信封 Nonce 损坏"))?;
    if nonce_bytes.len() != NONCE_BYTES {
        return Err(AppError::invalid("远端加密信封 Nonce 长度无效"));
    }
    let ciphertext = BASE64
        .decode(envelope.ciphertext.as_str())
        .map_err(|_| AppError::invalid("远端加密信封密文编码损坏"))?;

    let wrap_key = derive_wrap_key(passphrase, &salt, envelope.kdf)?;
    let cipher = XChaCha20Poly1305::new_from_slice(wrap_key.as_ref())
        .map_err(|_| AppError::infrastructure("初始化信封解密器失败"))?;
    let aad = envelope_aad(&envelope.salt);
    let nonce = XNonce::try_from(nonce_bytes.as_slice())
        .map_err(|_| AppError::invalid("远端加密信封 Nonce 长度无效"))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext.as_slice(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| AppError::invalid("同步口令不正确或远端加密信封已损坏"))?,
    );
    let wrapped: WrappedEnvelopePayload = serde_json::from_slice(plaintext.as_slice())
        .map_err(|_| AppError::invalid("解密后的密钥信封格式无效"))?;
    wrapped.vault_dek.validated()?;
    let decoded_payload_key = Zeroizing::new(
        BASE64
            .decode(wrapped.payload_key.as_str())
            .map_err(|_| AppError::invalid("信封中的同步载荷密钥编码无效"))?,
    );
    let payload_key: [u8; KEY_BYTES] = decoded_payload_key
        .as_slice()
        .try_into()
        .map_err(|_| AppError::invalid("信封中的同步载荷密钥长度无效"))?;
    Ok((
        wrapped.vault_dek,
        SyncDerivedKeys {
            payload_key: Zeroizing::new(payload_key),
        },
    ))
}

/// 压缩并认证加密同步载荷（清单或实体块），AAD 绑定对象逻辑路径防止远端替换攻击。
///
/// @author kongweiguang
pub(crate) fn encrypt_payload(
    keys: &SyncDerivedKeys,
    aad: &[u8],
    plaintext: &[u8],
) -> AppResult<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(plaintext)
        .map_err(|_| AppError::infrastructure("压缩同步数据失败"))?;
    let compressed = encoder
        .finish()
        .map_err(|_| AppError::infrastructure("完成同步数据压缩失败"))?;

    let mut nonce = [0_u8; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| AppError::infrastructure("生成随机 Nonce 失败"))?;
    let cipher = XChaCha20Poly1305::new_from_slice(keys.payload_key.as_ref())
        .map_err(|_| AppError::infrastructure("初始化载荷加密器失败"))?;
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: compressed.as_slice(),
                aad,
            },
        )
        .map_err(|_| AppError::infrastructure("加密同步数据失败"))?;

    let mut frame = Vec::with_capacity(FRAME_MAGIC.len() + NONCE_BYTES + ciphertext.len());
    frame.extend_from_slice(FRAME_MAGIC);
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&ciphertext);
    Ok(frame)
}

/// 认证解密并限量解压远端载荷，抵御密文篡改、对象错绑与压缩炸弹。
///
/// @author kongweiguang
pub(crate) fn decrypt_payload(
    keys: &SyncDerivedKeys,
    aad: &[u8],
    frame: &[u8],
) -> AppResult<Vec<u8>> {
    let header_len = FRAME_MAGIC.len() + NONCE_BYTES;
    if frame.len() <= header_len || &frame[..FRAME_MAGIC.len()] != FRAME_MAGIC {
        return Err(AppError::invalid("远端加密数据帧格式无效"));
    }
    let nonce = XNonce::try_from(&frame[FRAME_MAGIC.len()..header_len])
        .map_err(|_| AppError::invalid("远端加密数据帧 Nonce 无效"))?;
    let ciphertext = &frame[header_len..];
    let cipher = XChaCha20Poly1305::new_from_slice(keys.payload_key.as_ref())
        .map_err(|_| AppError::infrastructure("初始化载荷解密器失败"))?;
    let compressed = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| AppError::invalid("远端同步数据解密校验失败，请确认同步口令或数据完整性"))?;

    let mut decoder =
        GzDecoder::new(compressed.as_slice()).take((MAX_DECOMPRESSED_BYTES + 1) as u64);
    let mut plaintext = Vec::new();
    decoder
        .read_to_end(&mut plaintext)
        .map_err(|_| AppError::invalid("解压远端同步数据失败"))?;
    if plaintext.len() > MAX_DECOMPRESSED_BYTES {
        return Err(AppError::invalid("远端同步数据体积超过安全上限"));
    }
    Ok(plaintext)
}

/// 计算标准小写十六进制 SHA-256 摘要，用作内容寻址与变更判定。
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

/// 生成 120 位真随机熵的 24 位 Crockford Base32 分组恢复码（`KRM1-XXXX-...`）。
///
/// @author kongweiguang
pub(crate) fn generate_recovery_code() -> AppResult<Zeroizing<String>> {
    let mut random = Zeroizing::new([0_u8; 15]);
    getrandom::fill(random.as_mut()).map_err(|_| AppError::infrastructure("生成高熵恢复码失败"))?;

    // 将 15 字节（120 位）按每 5 位一组编码为 24 个 Crockford Base32 字符。
    let mut chars = Vec::with_capacity(24);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in random.iter().copied() {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((buffer >> bits) & 0x1F) as usize;
            chars.push(RECOVERY_ALPHABET[index] as char);
        }
    }

    let mut formatted = String::with_capacity(RECOVERY_PREFIX.len() + 24 + 6);
    formatted.push_str(RECOVERY_PREFIX);
    for chunk in chars.chunks(4) {
        formatted.push('-');
        for ch in chunk {
            formatted.push(*ch);
        }
    }
    Ok(Zeroizing::new(formatted))
}

/// 小写十六进制编码辅助函数，避免为简单摘要额外引入 `hex` crate。
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(LUT[(byte >> 4) as usize] as char);
        out.push(LUT[(byte & 0x0F) as usize] as char);
    }
    out
}

fn envelope_aad(salt_b64: &str) -> String {
    format!("kerminal-sync-key-envelope-v1:{salt_b64}")
}

#[cfg(test)]
#[path = "../../tests/unit/configuration_sync_crypto.rs"]
mod tests;
