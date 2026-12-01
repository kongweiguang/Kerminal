//! SSH 密钥生成器 Sidecar 视图状态与 RPC 动作编排。
//!
//! 每个视图 `instance` 维护独立内存状态，私钥材料仅以 `Zeroizing` 停留在进程内存，
//! 绝不通过 `view.open`、`view.action`、`view.update` 或 `view.snapshot` 回传给宿主。
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc};

use kerminal_plugin_sdk::{Context, Error, Result, Router};
use serde_json::{Value, json};
use ssh_key::PrivateKey;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

mod inspect;

use crate::{
    deploy::{
        DeployOutcome, build_authorized_keys_script, interpret_deploy_response,
        ssh_host_options_from_response,
    },
    keygen::{KeyAlgorithm, KeyMaterial, generate_keypair},
    storage::{
        default_comment, default_ssh_dir, normalize_user_path, write_key_pair,
        write_public_key_only,
    },
};

/// 协议约定的插件业务错误码（位于 `-32199..=-32100`，支持宿主内联 `action_error` 去重）。
pub(super) const BUSINESS_ERROR_CODE: i32 = -32100;
pub(super) const STALE_INSTANCE_CODE: i32 = -32004;
const INVALID_PARAMS_CODE: i32 = -32602;
pub(super) const CANCELLED_CODE: i32 = -32002;
const SSH_DEPLOY_TIMEOUT_MS: u64 = 20_000;

/// 单个视图实例的内存会话；关闭或清除时整项移除，自动触发内部私钥零化。
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct InstanceSession {
    pub(super) generated: Option<KeyMaterial>,
    pub(super) inspected: Option<InspectedSession>,
}

/// Tab 2 加载后的私钥会话：保留已解密对象用于后续改密/改注释另存。
///
/// @author kongweiguang
pub(super) struct InspectedSession {
    pub(super) decrypted_key: PrivateKey,
    pub(super) material: KeyMaterial,
    pub(super) source_path: String,
}

/// 跨请求共享的插件状态容器。
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub struct KeygenService {
    pub(super) instances: Arc<Mutex<HashMap<String, InstanceSession>>>,
}

impl KeygenService {
    /// 创建空状态服务实例。
    ///
    /// @author kongweiguang
    pub fn new() -> Self {
        Self::default()
    }

    /// 将所有视图生命周期方法注册到 SDK `Router`。
    ///
    /// @author kongweiguang
    pub fn register(self, router: &mut Router) -> Result<()> {
        let open_service = self.clone();
        router.method("view.open", move |cx, params, cancel| {
            let service = open_service.clone();
            async move { service.handle_open(cx, params, cancel).await }
        })?;

        let action_service = self.clone();
        router.method("view.action", move |cx, params, cancel| {
            let service = action_service.clone();
            async move { service.handle_action(cx, params, cancel).await }
        })?;

        let snapshot_service = self.clone();
        router.method("view.snapshot", move |_cx, params, _cancel| {
            let service = snapshot_service.clone();
            async move { service.handle_snapshot(params).await }
        })?;

        let close_service = self;
        router.method("view.close", move |_cx, params, _cancel| {
            let service = close_service.clone();
            async move { service.handle_close(params).await }
        })?;

        Ok(())
    }

    /// 初始化视图实例：预填默认 `~/.ssh` 目录与 `<user>@<host>` 注释，并预拉取已保存 SSH 主机列表。
    ///
    /// 主机列表读取失败不阻断面板打开，避免宿主暂无主机服务或瞬态异常影响核心密钥生成功能。
    ///
    /// @author kongweiguang
    async fn handle_open(
        &self,
        cx: Context,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let instance = required_instance(&params)?;
        {
            let mut map = self.instances.lock().await;
            map.entry(instance).or_default();
        }
        let ssh_dir = default_ssh_dir();
        let comment = default_comment();
        let hosts = fetch_ssh_host_options(&cx, cancel)
            .await
            .unwrap_or_default();
        let no_hosts = hosts.is_empty();

        Ok(json!({
            "data": {
                "algorithm": "ed25519",
                "comment": comment,
                "saveDir": ssh_dir,
                "reencryptDir": ssh_dir,
                "fileName": KeyAlgorithm::Ed25519.default_filename(),
                "sshHostOptions": hosts,
                "noSshHosts": no_hosts
            }
        }))
    }

    /// 按协议要求返回无敏感信息的空配置快照，确保私钥与口令永不进入工作区持久化文件。
    ///
    /// @author kongweiguang
    async fn handle_snapshot(&self, params: Value) -> Result<Value> {
        let instance = required_instance(&params)?;
        let exists = self.instances.lock().await.contains_key(&instance);
        if !exists {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        }
        Ok(json!({
            "state_version": 1,
            "state": {}
        }))
    }

    /// 关闭实例并立即释放其内存中的私钥与已解密对象。
    ///
    /// @author kongweiguang
    async fn handle_close(&self, params: Value) -> Result<Value> {
        let instance = required_instance(&params)?;
        let removed = self.instances.lock().await.remove(&instance);
        if removed.is_none() {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        }
        Ok(json!({}))
    }

    /// 统一分派所有按钮与下拉联动动作；业务失败先回写内联错误再返回 `-32100`，避免双弹窗。
    ///
    /// @author kongweiguang
    async fn handle_action(
        &self,
        cx: Context,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let instance = required_instance(&params)?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::new(INVALID_PARAMS_CODE, "缺少动作标识"))?;
        let data = params.get("data").cloned().unwrap_or_else(|| json!({}));

        if !self.instances.lock().await.contains_key(&instance) {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        }

        let is_inspect_tab = action.starts_with("inspect_");
        let outcome = match action {
            "algorithm_changed" => self.action_algorithm_changed(&data).await,
            "generate" => self.action_generate(&instance, &data, cancel.clone()).await,
            "clear_generated" => self.action_clear_generated(&instance).await,
            "copy_public_key" => {
                self.action_copy_generated_public(&cx, &instance, cancel.clone())
                    .await
            }
            "save_pair" => {
                self.action_save_generated(&cx, &instance, &data, true, cancel.clone())
                    .await
            }
            "save_public_only" => {
                self.action_save_generated(&cx, &instance, &data, false, cancel.clone())
                    .await
            }
            "refresh_hosts" => self.action_refresh_hosts(&cx, cancel.clone()).await,
            "deploy_host" => {
                self.action_deploy_host(&cx, &instance, &data, cancel.clone())
                    .await
            }
            "inspect_load" => {
                self.action_inspect_load(&cx, &instance, &data, cancel.clone())
                    .await
            }
            "inspect_clear" => self.action_inspect_clear(&instance).await,
            "inspect_copy_public" => {
                self.action_inspect_copy_public(&cx, &instance, cancel.clone())
                    .await
            }
            "inspect_export_public" => {
                self.action_inspect_export_public(&cx, &instance, cancel.clone())
                    .await
            }
            "inspect_save_reencrypted" => {
                self.action_inspect_save_reencrypted(&cx, &instance, &data, cancel.clone())
                    .await
            }
            other => Err(Error::new(
                INVALID_PARAMS_CODE,
                format!("未知动作：{other}"),
            )),
        };

        match outcome {
            Ok(result) => Ok(result),
            Err(error) if error.code == BUSINESS_ERROR_CODE => {
                let patch = if is_inspect_tab {
                    json!({
                        "inspectError": error.message,
                        "hasInspectError": true,
                        "inspectNotice": "",
                        "actionError": error.message,
                        "hasError": false
                    })
                } else {
                    json!({
                        "actionError": error.message,
                        "hasError": true,
                        "saveNotice": "",
                        "deployNotice": ""
                    })
                };
                let _ = cx
                    .request(
                        "view.update",
                        json!({"instance": instance, "patch": patch}),
                        CancellationToken::new(),
                    )
                    .await;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// 切换算法时，仅当文件名仍为内置默认名时自动联动更新，绝不覆盖用户自定义文件名。
    ///
    /// @author kongweiguang
    async fn action_algorithm_changed(&self, data: &Value) -> Result<Value> {
        let raw_alg = field_str(data, "algorithm");
        let algorithm = KeyAlgorithm::parse(raw_alg).map_err(business_error_from_keygen)?;
        let current_name = field_str(data, "fileName");

        let mut patch = serde_json::Map::new();
        patch.insert("algorithm".into(), Value::String(raw_alg.to_owned()));
        patch.insert("actionError".into(), Value::String(String::new()));
        patch.insert("hasError".into(), Value::Bool(false));
        if KeyAlgorithm::is_default_filename(current_name) {
            patch.insert(
                "fileName".into(),
                Value::String(algorithm.default_filename().to_owned()),
            );
        }
        Ok(json!({ "patch": Value::Object(patch) }))
    }

    /// 在阻塞线程池中生成 OpenSSH 密钥对，并响应宿主 `$/cancel` 取消信号。
    ///
    /// 私钥材料仅保存在实例内存；视图补丁只回传公钥、指纹与非敏感元信息。
    ///
    /// @author kongweiguang
    async fn action_generate(
        &self,
        instance: &str,
        data: &Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let algorithm = KeyAlgorithm::parse(field_str(data, "algorithm"))
            .map_err(business_error_from_keygen)?;
        let comment = field_str(data, "comment").to_owned();
        let use_passphrase = field_bool(data, "usePassphrase");
        let passphrase =
            use_passphrase.then(|| Zeroizing::new(field_str(data, "passphrase").to_owned()));

        let join = tokio::task::spawn_blocking(move || {
            generate_keypair(
                algorithm,
                &comment,
                passphrase.as_deref().map(String::as_str),
            )
        });
        let material = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::new(CANCELLED_CODE, "cancelled")),
            joined = join => match joined {
                Ok(Ok(material)) => material,
                Ok(Err(error)) => return Err(business_error_from_keygen(error)),
                Err(_) => return Err(business_error("密钥生成任务意外中止")),
            }
        };

        let mut patch = generated_summary_patch(&material);
        let current_name = field_str(data, "fileName");
        if KeyAlgorithm::is_default_filename(current_name)
            && let Some(map) = patch.as_object_mut()
        {
            map.insert(
                "fileName".into(),
                Value::String(algorithm.default_filename().to_owned()),
            );
        }

        let mut map = self.instances.lock().await;
        let Some(session) = map.get_mut(instance) else {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        };
        session.generated = Some(material);
        Ok(json!({ "patch": patch }))
    }

    /// 清空当前实例已生成的密钥并触发内存零化，同时重置结果展示与提示。
    ///
    /// @author kongweiguang
    async fn action_clear_generated(&self, instance: &str) -> Result<Value> {
        let mut map = self.instances.lock().await;
        let Some(session) = map.get_mut(instance) else {
            return Err(Error::new(STALE_INSTANCE_CODE, "视图实例不存在或已关闭"));
        };
        session.generated = None;
        Ok(json!({
            "patch": {
                "hasKey": false,
                "keyAlgorithmBadge": "",
                "keyEncrypted": false,
                "keyUnencrypted": false,
                "fingerprint": "",
                "keySpec": "",
                "keyComment": "",
                "hasKeyComment": false,
                "publicKey": "",
                "copyHint": "",
                "hasCopyHint": false,
                "saveNotice": "",
                "deployNotice": "",
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 将已生成的标准 OpenSSH 公钥写入系统剪贴板并给出即时视觉反馈。
    ///
    /// @author kongweiguang
    async fn action_copy_generated_public(
        &self,
        cx: &Context,
        instance: &str,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let public_key = {
            let map = self.instances.lock().await;
            map.get(instance)
                .and_then(|s| s.generated.as_ref())
                .map(|m| m.public_key_openssh.clone())
        }
        .ok_or_else(|| business_error("请先生成密钥对"))?;

        cx.request("clipboard.write", json!({ "text": public_key }), cancel)
            .await
            .map_err(|_| business_error("写入剪贴板失败"))?;

        Ok(json!({
            "patch": {
                "copyHint": "已复制公钥到剪贴板",
                "hasCopyHint": true,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 保存已生成的密钥对或仅保存 `.pub` 公钥，执行路径校验、防误覆盖与私钥权限收紧。
    ///
    /// @author kongweiguang
    async fn action_save_generated(
        &self,
        cx: &Context,
        instance: &str,
        data: &Value,
        include_private: bool,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let material = {
            let map = self.instances.lock().await;
            map.get(instance).and_then(|s| s.generated.clone())
        }
        .ok_or_else(|| business_error("没有可保存的密钥，请先生成密钥对"))?;

        let dir_raw = field_str(data, "saveDir").trim().to_owned();
        let file_name = field_str(data, "fileName").trim().to_owned();
        let allow_overwrite = field_bool(data, "allowOverwrite");

        let join = tokio::task::spawn_blocking(move || {
            let dir =
                normalize_user_path(&dir_raw).map_err(|err| err.message_with_overwrite_hint())?;
            let result = if include_private {
                write_key_pair(
                    &dir,
                    &file_name,
                    &material.private_key_openssh,
                    &material.public_key_openssh,
                    allow_overwrite,
                )
            } else {
                write_public_key_only(
                    &dir,
                    &file_name,
                    &material.public_key_openssh,
                    allow_overwrite,
                )
            };
            result.map_err(|err| err.message_with_overwrite_hint())
        });
        let saved = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::new(CANCELLED_CODE, "cancelled")),
            joined = join => match joined {
                Ok(Ok(paths)) => paths,
                Ok(Err(message)) => return Err(business_error(message)),
                Err(_) => return Err(business_error("保存密钥任务意外中止")),
            }
        };

        let notice = match (&saved.private_path, &saved.public_path) {
            (Some(priv_p), Some(pub_p)) => format!(
                "已安全保存密钥对（已收紧私钥访问权限）：{} 与 {}",
                priv_p.display(),
                pub_p.display()
            ),
            (None, Some(pub_p)) => format!("已保存公钥：{}", pub_p.display()),
            _ => "保存完成".into(),
        };
        notify_host(cx, "success", &notice).await;

        Ok(json!({
            "patch": {
                "saveNotice": notice,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 刷新已保存的 SSH 主机下拉列表，仅展示 `kind == "ssh"` 的安全摘要。
    ///
    /// @author kongweiguang
    async fn action_refresh_hosts(&self, cx: &Context, cancel: CancellationToken) -> Result<Value> {
        let hosts = fetch_ssh_host_options(cx, cancel)
            .await
            .map_err(|_| business_error("无法读取已保存的主机列表"))?;
        let no_hosts = hosts.is_empty();
        Ok(json!({
            "patch": {
                "sshHostOptions": hosts,
                "noSshHosts": no_hosts,
                "actionError": "",
                "hasError": false
            }
        }))
    }

    /// 通过宿主受控 `ssh.exec` 将当前已生成的公钥幂等追加至目标主机 `~/.ssh/authorized_keys`。
    ///
    /// @author kongweiguang
    async fn action_deploy_host(
        &self,
        cx: &Context,
        instance: &str,
        data: &Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let host_id = field_str(data, "deployHostId").trim().to_owned();
        if host_id.is_empty() {
            return Err(business_error("请先选择目标 SSH 主机"));
        }
        let public_key = {
            let map = self.instances.lock().await;
            map.get(instance)
                .and_then(|s| s.generated.as_ref())
                .map(|m| m.public_key_openssh.clone())
        }
        .ok_or_else(|| business_error("请先生成密钥对再部署"))?;

        let script = build_authorized_keys_script(&public_key).map_err(business_error)?;
        let response = cx
            .request(
                "ssh.exec",
                json!({
                    "hostId": host_id,
                    "command": script,
                    "timeoutMs": SSH_DEPLOY_TIMEOUT_MS
                }),
                cancel,
            )
            .await
            .map_err(|error| {
                if error.code == CANCELLED_CODE {
                    error
                } else {
                    business_error(format!("部署公钥失败：{}", error.message))
                }
            })?;

        let outcome = interpret_deploy_response(&response).map_err(business_error)?;
        let notice = match outcome {
            DeployOutcome::Added => "公钥已成功追加到远端 ~/.ssh/authorized_keys（权限 600）",
            DeployOutcome::AlreadyExists => {
                "该公钥已存在于远端 ~/.ssh/authorized_keys，无需重复添加"
            }
        };
        notify_host(cx, "success", notice).await;

        Ok(json!({
            "patch": {
                "deployNotice": notice,
                "actionError": "",
                "hasError": false
            }
        }))
    }
}

/// 构造生成成功后的安全展示补丁（只包含公钥与摘要，绝不包含私钥）。
///
/// @author kongweiguang
fn generated_summary_patch(material: &KeyMaterial) -> Value {
    json!({
        "hasKey": true,
        "keyAlgorithmBadge": material.algorithm_badge,
        "keyEncrypted": material.encrypted,
        "keyUnencrypted": !material.encrypted,
        "fingerprint": material.fingerprint_sha256,
        "keySpec": material.spec_label,
        "keyComment": material.comment,
        "hasKeyComment": !material.comment.is_empty(),
        "publicKey": material.public_key_openssh,
        "copyHint": "",
        "hasCopyHint": false,
        "saveNotice": "",
        "deployNotice": "",
        "actionError": "",
        "hasError": false
    })
}

/// 向宿主请求 `hosts.list` 并投影 SSH 主机下拉选项。
///
/// @author kongweiguang
async fn fetch_ssh_host_options(cx: &Context, cancel: CancellationToken) -> Result<Vec<Value>> {
    let response = cx.request("hosts.list", json!({}), cancel).await?;
    Ok(ssh_host_options_from_response(&response))
}

/// 发送宿主轻提示；失败不影响主业务结果。
///
/// @author kongweiguang
pub(super) async fn notify_host(cx: &Context, level: &str, message: &str) {
    let _ = cx
        .request(
            "ui.notify",
            json!({ "level": level, "message": message }),
            CancellationToken::new(),
        )
        .await;
}

/// 读取请求参数中的必填 `instance` 标识。
///
/// @author kongweiguang
fn required_instance(params: &Value) -> Result<String> {
    params
        .get("instance")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::new(INVALID_PARAMS_CODE, "缺少视图实例标识"))
}

/// 从动作快照中安全读取字符串字段，缺失时返回空串。
///
/// @author kongweiguang
pub(super) fn field_str<'a>(data: &'a Value, key: &str) -> &'a str {
    data.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// 从动作快照中安全读取布尔字段，缺失时返回 `false`。
///
/// @author kongweiguang
pub(super) fn field_bool(data: &Value, key: &str) -> bool {
    data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// 构造插件业务错误。
///
/// @author kongweiguang
pub(super) fn business_error(message: impl Into<String>) -> Error {
    Error::new(BUSINESS_ERROR_CODE, message)
}

/// 将领域密钥错误映射为插件业务错误。
///
/// @author kongweiguang
fn business_error_from_keygen(error: crate::keygen::KeygenError) -> Error {
    business_error(error.message())
}
