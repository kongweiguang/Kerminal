//! OpenSSH 导入只读解析、边界和真实主机事务验证。
//! @author kongweiguang

use kerminal_application::connections::management::HostManagementService;
use kerminal_domain::connections::SshAuthentication;
use kerminal_infrastructure::{
    configuration::ConfigurationStore,
    connections::{
        import_ssh_config_entries, management::HostConfigurationRepository,
        preview_ssh_config_import,
    },
};
use std::{fs, path::Path, sync::Arc};
use tempfile::tempdir;

/// 用绝对测试路径隔离 Include；斜杠写法兼容 Windows 和 Unix 的 OpenSSH 配置。
fn include_path(path: &Path) -> String {
    format!("\"{}\"", path.to_string_lossy().replace('\\', "/"))
}

/// 多别名、先值优先、条件 Include 和跳板逐项投影，同时确认来源和密钥文件未被修改。
#[tokio::test]
async fn preview_and_import_resolve_options_and_preserve_source() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::create_dir(root.path().join("config.d")).expect("include dir");
    let included = "Host jump\n HostName bastion.example\n User jumper\n Port 2222\n IdentityFile ~/jump_key\n";
    fs::write(root.path().join("config.d/10.conf"), included).expect("included config");
    let source = format!(
        "Include {}\nHost alpha beta\n HostName target.example\n User alice\n Port 2200\n IdentityFile ~/target_key\n ProxyJump bob@jump:2223,carol@other.example:24\n ForwardAgent yes\nHost *\n User ignored\n Port 22\n ForwardAgent no\n",
        include_path(&root.path().join("config.d/*.conf"))
    );
    fs::write(&config, &source).expect("source config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    let alpha = preview
        .candidates
        .iter()
        .find(|entry| entry.name == "alpha")
        .expect("alpha");
    assert_eq!(alpha.endpoint.host, "target.example");
    assert_eq!(alpha.endpoint.username, "alice");
    assert_eq!(alpha.endpoint.port, 2200);
    assert!(alpha.forward_agent);
    assert_eq!(
        alpha.identity_file.as_ref(),
        dirs::home_dir()
            .map(|home| home.join("target_key"))
            .as_ref()
    );
    assert_eq!(alpha.jump_hosts.len(), 2);
    assert_eq!(alpha.jump_hosts[0].endpoint.host, "bastion.example");
    assert_eq!(alpha.jump_hosts[0].endpoint.username, "bob");
    assert_eq!(alpha.jump_hosts[0].endpoint.port, 2223);
    assert_eq!(alpha.jump_hosts[1].endpoint.port, 24);
    assert!(
        preview
            .conflicts
            .iter()
            .any(|item| item.entry.name == "beta")
    );
    assert!(preview.skipped.iter().any(|item| item.name == "*"));

    let store = ConfigurationStore::initialize(root.path().join("app")).expect("isolated store");
    let service = HostManagementService::new(Arc::new(HostConfigurationRepository::new(store)));
    let report = import_ssh_config_entries(vec![alpha.clone()], &service, None)
        .await
        .expect("import");
    assert_eq!(report.imported.len(), 1);
    assert!(report.failed.is_empty());
    let saved = &report.imported[0];
    assert!(saved.terminal_options.forward_agent);
    assert_eq!(saved.route.jump_hosts.len(), 2);
    assert!(matches!(
        &saved.authentication,
        Some(SshAuthentication::PrivateKey {
            path: Some(_),
            secret: None,
            ..
        })
    ));
    let again =
        preview_ssh_config_import(Some(&config), &service.list_hosts().await.expect("list"))
            .await
            .expect("repeat preview");
    assert!(
        again
            .conflicts
            .iter()
            .any(|item| item.entry.name == "alpha")
    );
    let repeated = import_ssh_config_entries(vec![alpha.clone()], &service, None)
        .await
        .expect("repeat import");
    assert_eq!(repeated.skipped.len(), 1);
    assert_eq!(fs::read_to_string(&config).expect("source remains"), source);
    assert_eq!(
        fs::read_to_string(root.path().join("config.d/10.conf")).expect("include remains"),
        included
    );
}

/// 不完整或循环 Include 不能被当作完整可导入配置。
#[tokio::test]
async fn rejects_cycles_depth_and_oversized_files() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(
        &config,
        format!("Include {}\nHost x\n User u\n", include_path(&config)),
    )
    .expect("cycle config");
    assert!(preview_ssh_config_import(Some(&config), &[]).await.is_err());
    for index in 0..6 {
        let text = if index < 5 {
            format!(
                "Include {}\n",
                include_path(&root.path().join(format!("file{}", index + 1)))
            )
        } else {
            "Host x\n User u\n".to_owned()
        };
        fs::write(root.path().join(format!("file{index}")), text).expect("depth file");
    }
    assert!(
        preview_ssh_config_import(Some(&root.path().join("file0")), &[])
            .await
            .is_err()
    );
    fs::write(&config, vec![b'x'; 1024 * 1024 + 1]).expect("large file");
    assert!(preview_ssh_config_import(Some(&config), &[]).await.is_err());
}

/// 无法无损转换的选项必须列为跳过，而不是静默改变实际连接目标。
#[tokio::test]
async fn skips_unsafe_patterns_and_unrepresentable_options() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(&config, "Host * !private\n User common\nHost private\n User alice\n Port 0\nHost multi\n IdentityFile ~/one\n IdentityFile ~/two\nHost command\n ProxyCommand ssh gateway\n").expect("config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    assert!(preview.candidates.is_empty());
    for name in ["*", "!private", "private", "multi", "command"] {
        assert!(
            preview.skipped.iter().any(|item| item.name == name),
            "missing {name}"
        );
    }
}

/// 条件 Include 中不可达的别名不能被错误导入；常见的等号分隔语法仍可解析。
#[tokio::test]
async fn conditional_include_does_not_export_unreachable_aliases() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(
        root.path().join("nested"),
        "Host other\n HostName hidden.example\n",
    )
    .expect("nested");
    fs::write(
        &config,
        format!(
            "Host alpha\n User = alice\n Include {}\n Port 2200\n",
            include_path(&root.path().join("nested"))
        ),
    )
    .expect("config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    let alpha = preview
        .candidates
        .iter()
        .find(|entry| entry.name == "alpha")
        .expect("alpha");
    assert_eq!(alpha.endpoint.username, "alice");
    assert_eq!(alpha.endpoint.port, 2200);
    assert!(preview.candidates.iter().all(|entry| entry.name != "other"));
    assert!(preview.skipped.iter().any(|entry| entry.name == "other"));
}

/// ProxyJump 与 ProxyCommand 共用先值优先规则，后出现的不可转换命令不能覆盖已确定跳板。
#[tokio::test]
async fn proxy_jump_and_proxy_command_follow_openssh_first_value() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(&config, "Host alpha\n User alice\n ProxyJump bob@jump.example:2200\n ProxyCommand ssh -W %h:%p gateway\nHost beta\n User alice\n ProxyCommand ssh -W %h:%p gateway\n ProxyJump bob@jump.example:2200\n").expect("config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    let alpha = preview
        .candidates
        .iter()
        .find(|entry| entry.name == "alpha")
        .expect("jump wins");
    assert_eq!(alpha.jump_hosts[0].endpoint.host, "jump.example");
    assert_eq!(alpha.jump_hosts[0].endpoint.username, "bob");
    assert_eq!(alpha.jump_hosts[0].endpoint.port, 2200);
    assert!(preview.skipped.iter().any(|entry| entry.name == "beta"));
}

/// 显式跳板用户名不应依赖当前系统 USER/USERNAME；子进程隔离环境修改。
#[tokio::test]
async fn proxy_jump_explicit_user_works_without_environment_default() {
    let marker = "KERMINAL_TEST_PROXY_CONFIG";
    if let Some(path) = std::env::var_os(marker) {
        let preview = preview_ssh_config_import(Some(Path::new(&path)), &[])
            .await
            .expect("preview");
        let entry = preview.candidates.first().expect("candidate");
        assert_eq!(entry.jump_hosts[0].endpoint.username, "jump-user");
        return;
    }
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(
        &config,
        "Host target\n User target-user\n ProxyJump jump-user@jump.example:2222\n",
    )
    .expect("config");
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("test executable"));
    child
        .kill_on_drop(true)
        .arg("--exact")
        .arg("proxy_jump_explicit_user_works_without_environment_default")
        .env(marker, &config)
        .env_remove("USER")
        .env_remove("USERNAME");
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.output())
        .await
        .expect("child timeout")
        .expect("child process");
    assert!(
        output.status.success(),
        "isolated child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 调用方修改预览条目后仍需校验路由上限，不能持久化连接层无法使用的配置。
#[tokio::test]
async fn rejects_modified_entry_with_too_many_jumps() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(&config, "Host test\n User test\n").expect("config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    let mut entry = preview.candidates.into_iter().next().expect("candidate");
    for index in 0..9 {
        entry
            .jump_hosts
            .push(kerminal_application::connections::SshConfigImportJump {
                endpoint: kerminal_domain::connections::HostEndpoint {
                    host: format!("jump{index}.example"),
                    port: 22,
                    username: "test".into(),
                },
                identity_file: None,
            });
    }
    let store = ConfigurationStore::initialize(root.path().join("app")).expect("isolated store");
    let service = HostManagementService::new(Arc::new(HostConfigurationRepository::new(store)));
    let report = import_ssh_config_entries(vec![entry], &service, None)
        .await
        .expect("report");
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].host_id.is_none());
    assert!(service.list_hosts().await.expect("list").is_empty());
}

/// 错误分组由主机服务校验并返回逐项失败，不产生半成品主机。
#[tokio::test]
async fn failed_group_save_is_reported_without_partial_host() {
    let root = tempdir().expect("temporary root");
    let config = root.path().join("config");
    fs::write(&config, "Host test\n User test\n").expect("config");
    let preview = preview_ssh_config_import(Some(&config), &[])
        .await
        .expect("preview");
    let store = ConfigurationStore::initialize(root.path().join("app")).expect("isolated store");
    let service = HostManagementService::new(Arc::new(HostConfigurationRepository::new(store)));
    let report = import_ssh_config_entries(preview.candidates, &service, Some("missing".into()))
        .await
        .expect("report");
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].host_id.is_some());
    assert!(service.list_hosts().await.expect("list").is_empty());
}
