//! Tab 2「查看 / 改密」动作处理器：读取本地 OpenSSH 私钥、派生/导出公钥及改密另存。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_plugin_sdk::{Context, Error, Result};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    keygen::{KeygenError, inspect_private_key, reencrypt_private_key},
    storage::{
        default_ssh_dir, normalize_user_path, read_private_key_file, write_key_pair,
        write_public_key_only,
    },
};

use super::{
    CANCELLED_CODE, InspectedSession, KeygenService, STALE_INSTANCE_CODE, business_error,
    field_bool, field_str, notify_host,
};

impl KeygenService {
    /// 读取并解析本地 OpenSSH 私钥文件，支持口令解密并预填改密/另存默认目录与文件名。
    ///
    /// 若检测到私钥已加密而用户尚未开启口令保护开关，自动展开口令输入区，减少一次手动切换。
    ///
    /// @author kongweiguang
    pub(super) async fn action_inspect_load(
        &self,
        cx: &Context,
        instance: &str,
        data: &Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let path_raw = field_str(data, "inspectPath").trim().to_owned();
        if path_raw.is_empty() {
            return Err(business_error("请先选择要查看的私钥文件"));
        }
        let use_passphrase = field_bool(data, "inspectUsePassphrase");
        let passphrase =
            use_passphrase.then(|| Zeroizing::new(field_str(data, "inspectPassphrase").to_owned()));

        let path_for_io = path_raw.clone();
        let join = tokio::task::spawn_blocking(move || {
            let resolved =
                normalize_user_path(&path_for_io).map_err(|err| err.message_for_export())?;
            let bytes = read_private_key_file(&resolved).map_err(|err| err.message_for_export())?;
            inspect_private_key(&bytes, passphrase.as_deref().map(String::as_str))
                .map(|(key, mat)| (resolved, key, mat))
                .map_err(|err| match err {
                    KeygenError::PassphraseRequired => "__PASSPHRASE_REQUIRED__".to_owned(),
                    other => other.message().to_owned(),
                })
        });
        let (resolved_path, decrypted_key, material) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::new(CANCELLED_CODE, "cancelled")),
            joined = join => match joined {
                Ok(Ok(triple)) => triple,
                Ok(Err(message)) if message == "__PASSPHRASE_REQUIRED__" => {
                    if !use_passphrase {
                        let _ = cx
                            .request(
                                "view.update",
                                json!({
                                    "instance": instance,
                                    "patch": { "inspectUsePassphrase": true }
                                }),
                                CancellationToken::new(),
                            )
                            .await;
                    }
                    return Err(business_error(KeygenError::PassphraseRequired.message()));
                }
                Ok(Err(message)) => return Err(business_error(message)),
                Err(_) => return Err(business_error("读取私钥任务意外中止")),
            }
        };

        let default_dir = resolved_path
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(default_ssh_dir);
        let suggested_name = resolved_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| format!("{n}_updated"))
            .unwrap_or_else(|| "id_updated".into());

        let has_comment = !material.comment.is_empty();
        let patch = json!({
            "inspectHasKey": true,
            "inspectAlgorithmBadge": material.algorithm_badge,
            "inspectEncrypted": material.encrypted,
            "inspectUnencrypted": !material.encrypted,
            "inspectFingerprint": material.fingerprint_sha256,
            "inspectSpec": material.spec_label,
            "inspectComment": material.comment,
            "inspectHasComment": has_comment,
            "inspectPublicKey": material.public_key_openssh,
            "inspectNotice": "",
            "inspectError": "",
            "hasInspectError": false,
            "actionError": "",
            "hasError": false,
            "reencryptComment": material.comment,
            "reencryptDir": default_dir,
            "reencryptFileName": suggested_name
        });

        let mut map = self.instances.lock().await;
        let Some(session) = map.get_mut(instance) else {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        };
        session.inspected = Some(InspectedSession {
            decrypted_key,
            material,
            source_path: resolved_path.to_string_lossy().into_owned(),
        });

        Ok(json!({ "patch": patch }))
    }

    /// 清空 Tab 2 已加载私钥状态并擦除内存中的解密对象。
    ///
    /// @author kongweiguang
    pub(super) async fn action_inspect_clear(&self, instance: &str) -> Result<Value> {
        let mut map = self.instances.lock().await;
        let Some(session) = map.get_mut(instance) else {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        };
        session.inspected = None;
        Ok(json!({
            "patch": {
                "inspectHasKey": false,
                "inspectAlgorithmBadge": "",
                "inspectEncrypted": false,
                "inspectUnencrypted": false,
                "inspectFingerprint": "",
                "inspectSpec": "",
                "inspectComment": "",
                "inspectHasComment": false,
                "inspectPublicKey": "",
                "inspectNotice": "",
                "inspectError": "",
                "hasInspectError": false,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 复制从本地私钥派生的 OpenSSH 公钥。
    ///
    /// @author kongweiguang
    pub(super) async fn action_inspect_copy_public(
        &self,
        cx: &Context,
        instance: &str,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let public_key = {
            let map = self.instances.lock().await;
            map.get(instance)
                .and_then(|s| s.inspected.as_ref())
                .map(|i| i.material.public_key_openssh.clone())
        }
        .ok_or_else(|| business_error("请先读取本地私钥"))?;

        cx.request("clipboard.write", json!({ "text": public_key }), cancel)
            .await
            .map_err(|_| business_error("写入剪贴板失败"))?;

        Ok(json!({
            "patch": {
                "inspectNotice": "已复制派生公钥到剪贴板",
                "inspectError": "",
                "hasInspectError": false,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 将派生公钥导出为原私钥同目录下的 `<原文件名>.pub`（不覆盖已有文件）。
    ///
    /// @author kongweiguang
    pub(super) async fn action_inspect_export_public(
        &self,
        cx: &Context,
        instance: &str,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (source_path, public_key) = {
            let map = self.instances.lock().await;
            map.get(instance)
                .and_then(|s| s.inspected.as_ref())
                .map(|i| (i.source_path.clone(), i.material.public_key_openssh.clone()))
        }
        .ok_or_else(|| business_error("请先读取本地私钥"))?;

        let join = tokio::task::spawn_blocking(move || {
            let src = PathBuf::from(&source_path);
            let dir = src
                .parent()
                .ok_or_else(|| "无法解析原私钥所在目录".to_owned())?;
            let file_name = src
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "无法解析原私钥文件名".to_owned())?;
            write_public_key_only(dir, file_name, &public_key, false)
                .map_err(|err| err.message_for_export())
        });
        let saved = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::new(CANCELLED_CODE, "cancelled")),
            joined = join => match joined {
                Ok(Ok(paths)) => paths,
                Ok(Err(message)) => return Err(business_error(message)),
                Err(_) => return Err(business_error("导出公钥任务意外中止")),
            }
        };

        let notice = saved
            .public_path
            .as_ref()
            .map(|p| format!("已导出公钥：{}", p.display()))
            .unwrap_or_else(|| "已导出公钥".into());
        notify_host(cx, "success", &notice).await;

        Ok(json!({
            "patch": {
                "inspectNotice": notice,
                "inspectError": "",
                "hasInspectError": false,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 修改已加载私钥的口令（或移除口令）与注释，并安全另存为新的密钥对。
    ///
    /// @author kongweiguang
    pub(super) async fn action_inspect_save_reencrypted(
        &self,
        cx: &Context,
        instance: &str,
        data: &Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let decrypted = {
            let map = self.instances.lock().await;
            map.get(instance)
                .and_then(|s| s.inspected.as_ref())
                .map(|i| i.decrypted_key.clone())
        }
        .ok_or_else(|| business_error("请先读取本地私钥"))?;

        let new_comment = field_str(data, "reencryptComment").to_owned();
        let use_new_pass = field_bool(data, "reencryptUsePassphrase");
        let new_pass =
            use_new_pass.then(|| Zeroizing::new(field_str(data, "reencryptPassphrase").to_owned()));
        let dir_raw = field_str(data, "reencryptDir").trim().to_owned();
        let file_name = field_str(data, "reencryptFileName").trim().to_owned();
        let allow_overwrite = field_bool(data, "reencryptOverwrite");

        let join = tokio::task::spawn_blocking(move || {
            let dir =
                normalize_user_path(&dir_raw).map_err(|err| err.message_with_overwrite_hint())?;
            let updated = reencrypt_private_key(
                &decrypted,
                &new_comment,
                new_pass.as_deref().map(String::as_str),
            )
            .map_err(|err| err.message().to_owned())?;
            let saved = write_key_pair(
                &dir,
                &file_name,
                &updated.private_key_openssh,
                &updated.public_key_openssh,
                allow_overwrite,
            )
            .map_err(|err| err.message_with_overwrite_hint())?;
            Ok::<_, String>((updated, saved))
        });
        let (updated, saved) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::new(CANCELLED_CODE, "cancelled")),
            joined = join => match joined {
                Ok(Ok(pair)) => pair,
                Ok(Err(message)) => return Err(business_error(message)),
                Err(_) => return Err(business_error("另存私钥任务意外中止")),
            }
        };

        let notice = match (&saved.private_path, &saved.public_path) {
            (Some(priv_p), Some(pub_p)) => format!(
                "已另存更新后的密钥对（{}）：{} 与 {}",
                if updated.encrypted {
                    "已口令保护"
                } else {
                    "无口令"
                },
                priv_p.display(),
                pub_p.display()
            ),
            _ => "已另存更新后的密钥对".into(),
        };
        notify_host(cx, "success", &notice).await;

        Ok(json!({
            "patch": {
                "inspectNotice": notice,
                "inspectError": "",
                "hasInspectError": false,
                "actionError": "",
                "hasError": false
            }
        }))
    }
}
