//! 只读 OpenSSH 配置预览与经主机管理事务提交的导入。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        SshConfigImportConflict, SshConfigImportEntry, SshConfigImportFailure, SshConfigImportJump,
        SshConfigImportPreview, SshConfigImportReport, SshConfigImportService,
        SshConfigImportSkipped,
        management::{
            HostAuthenticationMode, HostDraft, HostManagementService, HostRouteSettings,
            HostTerminalOptions, ManagedHost, ManagedJumpHost,
        },
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol, SshAuthentication},
    identity::HostId,
};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_FILES: usize = 256;
const MAX_STATEMENTS: usize = 16_384;
const MAX_HOST_PATTERNS: usize = 4_096;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_JUMPS: usize = 8;

/// 无状态适配器不持有用户目录或私钥；每次预览都读取调用方指定的配置快照。
pub struct FileSshConfigImportService;

#[async_trait]
impl SshConfigImportService for FileSshConfigImportService {
    /// 文件 I/O 移到 blocking worker，避免调用方执行器被磁盘读取阻塞。
    async fn preview(
        &self,
        path: Option<&Path>,
        existing_hosts: &[ManagedHost],
    ) -> AppResult<SshConfigImportPreview> {
        preview_ssh_config_import(path, existing_hosts).await
    }

    /// 所有持久化仍通过应用层主机管理用例与 revision 门禁。
    async fn import(
        &self,
        entries: Vec<SshConfigImportEntry>,
        hosts: &HostManagementService,
        group_id: Option<String>,
    ) -> AppResult<SshConfigImportReport> {
        import_ssh_config_entries(entries, hosts, group_id).await
    }
}

/// None 使用 ~/.ssh/config；相对 Include 始终以 ~/.ssh 为根，与 OpenSSH 用户配置一致。
pub async fn preview_ssh_config_import(
    path: Option<&Path>,
    existing_hosts: &[ManagedHost],
) -> AppResult<SshConfigImportPreview> {
    let ssh_directory = dirs::home_dir()
        .ok_or_else(|| AppError::not_found("无法确定用户主目录"))?
        .join(".ssh");
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ssh_directory.join("config"));
    let existing = existing_hosts.to_vec();
    tokio::task::spawn_blocking(move || preview_blocking(&path, &ssh_directory, &existing))
        .await
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置解析任务失败", error))?
}

/// 导入前逐项回读目录并分配稳定 ID；结果未知立即停止，避免盲目重复写入。
pub async fn import_ssh_config_entries(
    entries: Vec<SshConfigImportEntry>,
    hosts: &HostManagementService,
    group_id: Option<String>,
) -> AppResult<SshConfigImportReport> {
    let mut report = SshConfigImportReport::default();
    let mut entries = entries.into_iter();
    while let Some(entry) = entries.next() {
        if let Err(error) = validate_import_entry(&entry) {
            report.failed.push(SshConfigImportFailure {
                name: entry.name,
                host_id: None,
                error,
            });
            continue;
        }
        let existing = match hosts.list_hosts().await {
            Ok(existing) => existing,
            Err(error) => {
                report.failed.push(SshConfigImportFailure {
                    name: entry.name,
                    host_id: None,
                    error,
                });
                report
                    .skipped
                    .extend(entries.map(|entry| SshConfigImportSkipped {
                        name: entry.name,
                        reason: "主机目录不可读，未继续写入".into(),
                    }));
                break;
            }
        };
        if let Some(reason) = conflict_reason(&entry, &existing) {
            report.skipped.push(SshConfigImportSkipped {
                name: entry.name,
                reason,
            });
            continue;
        }
        let id = HostId::new();
        let name = entry.name.clone();
        match hosts
            .save_host(entry_to_draft(entry, id.clone(), group_id.clone()), None)
            .await
        {
            Ok(host) => report.imported.push(host),
            Err(error) => {
                let unknown = error.public_code() == PublicErrorCode::OutcomeUnknown;
                report.failed.push(SshConfigImportFailure {
                    name,
                    host_id: Some(id),
                    error,
                });
                if unknown {
                    report
                        .skipped
                        .extend(entries.map(|entry| SshConfigImportSkipped {
                            name: entry.name,
                            reason: "前一项写入结果未知，须先按主机 ID 回读".into(),
                        }));
                    break;
                }
            }
        }
    }
    Ok(report)
}

/// 导入入口也校验调用方提交的条目，避免跳过预览或编辑后保存不可连接的路由。
fn validate_import_entry(entry: &SshConfigImportEntry) -> AppResult<()> {
    if entry.name.trim().is_empty()
        || entry.name.chars().count() > 128
        || entry.name.chars().any(char::is_control)
        || entry.endpoint.validate().is_err()
        || entry.jump_hosts.len() > MAX_JUMPS
    {
        return Err(AppError::invalid("SSH 导入主机或跳板配置无效"));
    }
    let mut endpoints = vec![&entry.endpoint];
    for jump in &entry.jump_hosts {
        if jump.endpoint.validate().is_err()
            || endpoints
                .iter()
                .any(|existing| same_endpoint(existing, &jump.endpoint))
        {
            return Err(AppError::invalid("SSH 导入跳板地址无效或重复"));
        }
        endpoints.push(&jump.endpoint);
    }
    let paths = std::iter::once(entry.identity_file.as_ref()).chain(
        entry
            .jump_hosts
            .iter()
            .map(|jump| jump.identity_file.as_ref()),
    );
    if paths.flatten().any(|path| {
        path.to_str()
            .is_none_or(|value| value.trim().is_empty() || value.chars().any(char::is_control))
    }) {
        return Err(AppError::invalid("SSH 导入私钥路径无效"));
    }
    Ok(())
}

/// 将路径引用映射到现有认证模型，缺省使用系统 Agent，不创建或复制凭据。
fn authentication_for_path(
    path: Option<PathBuf>,
) -> (Option<SshAuthentication>, HostAuthenticationMode) {
    match path {
        Some(path) => (
            Some(SshAuthentication::PrivateKey {
                path: Some(path),
                secret: None,
                passphrase: None,
            }),
            HostAuthenticationMode::PrivateKey,
        ),
        None => (
            Some(SshAuthentication::Agent),
            HostAuthenticationMode::Agent,
        ),
    }
}

/// 一次性构造完整草稿，避免保存后再补跳板或转发选项造成半成品。
fn entry_to_draft(entry: SshConfigImportEntry, id: HostId, group_id: Option<String>) -> HostDraft {
    let (authentication, authentication_mode) = authentication_for_path(entry.identity_file);
    let jump_hosts = entry
        .jump_hosts
        .into_iter()
        .map(|jump| {
            let (authentication, authentication_mode) = authentication_for_path(jump.identity_file);
            ManagedJumpHost {
                name: jump.endpoint.host.clone(),
                endpoint: jump.endpoint,
                authentication,
                authentication_mode,
            }
        })
        .collect();
    HostDraft {
        id: Some(id),
        group_id,
        name: entry.name,
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: entry.endpoint,
        authentication,
        authentication_mode,
        rdp_password: None,
        route: HostRouteSettings {
            proxy: None,
            jump_hosts,
        },
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions {
            forward_agent: entry.forward_agent,
            ..Default::default()
        },
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// 地址比较不把用户名当作不同网络端点，避免重复导入同一 host:port。
fn same_endpoint(left: &HostEndpoint, right: &HostEndpoint) -> bool {
    left.port == right.port && left.host.eq_ignore_ascii_case(&right.host)
}

/// 已有名称或网络端点任一冲突均不自动覆盖。
fn conflict_reason(entry: &SshConfigImportEntry, existing: &[ManagedHost]) -> Option<String> {
    let normalized_name = entry.name.to_lowercase();
    if existing
        .iter()
        .any(|host| host.name.to_lowercase() == normalized_name)
    {
        Some("已有同名主机".into())
    } else if existing
        .iter()
        .any(|host| same_endpoint(&host.endpoint, &entry.endpoint))
    {
        Some("已有相同 SSH 网络端点".into())
    } else {
        None
    }
}

#[derive(Clone)]
enum Statement {
    Host(Vec<String>),
    Option(String, Vec<String>),
    Include(Vec<Statement>),
    Match,
}

#[derive(Default)]
struct Loader {
    aliases: Vec<String>,
    skipped: Vec<SshConfigImportSkipped>,
    files: usize,
    total_bytes: usize,
    statements: usize,
}

/// 构造有序语句树再逐别名求值，保留 Include 的位置和 Host 条件。
fn preview_blocking(
    path: &Path,
    include_root: &Path,
    existing: &[ManagedHost],
) -> AppResult<SshConfigImportPreview> {
    let mut loader = Loader::default();
    let statements = load_file(path, include_root, 0, &mut Vec::new(), &mut loader)?;
    let mut preview = SshConfigImportPreview {
        skipped: loader.skipped,
        ..Default::default()
    };
    let mut seen_names = HashSet::new();
    for alias in loader.aliases {
        if !seen_names.insert(alias.to_ascii_lowercase()) {
            continue;
        }
        let mut discovery = Evaluated::default();
        evaluate(&statements, &alias, &mut true, &mut discovery);
        if !discovery.discovered {
            preview.skipped.push(SshConfigImportSkipped {
                name: alias,
                reason: "此别名所在的 Include 条件对它不生效".into(),
            });
            continue;
        }
        let entry = match resolve_entry(&alias, &statements) {
            Ok(entry) => entry,
            Err(reason) => {
                preview.skipped.push(SshConfigImportSkipped {
                    name: alias,
                    reason,
                });
                continue;
            }
        };
        let conflict = conflict_reason(&entry, existing).or_else(|| {
            preview
                .candidates
                .iter()
                .find(|other| same_endpoint(&entry.endpoint, &other.endpoint))
                .map(|_| "与本次预览中的其他主机具有相同网络端点".to_owned())
        });
        if let Some(reason) = conflict {
            preview
                .conflicts
                .push(SshConfigImportConflict { entry, reason });
        } else {
            preview.candidates.push(entry);
        }
    }
    Ok(preview)
}

/// 打开文件后限制实际读取字节；规范化当前递归栈以检测符号链接及相对路径循环。
fn load_file(
    path: &Path,
    base: &Path,
    depth: usize,
    stack: &mut Vec<PathBuf>,
    loader: &mut Loader,
) -> AppResult<Vec<Statement>> {
    if depth > MAX_INCLUDE_DEPTH || loader.files >= MAX_FILES {
        return Err(AppError::invalid("SSH Include 嵌套深度或文件数量超过上限"));
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件无法打开", error))?;
    if stack.contains(&canonical) {
        return Err(AppError::invalid("SSH Include 存在循环引用"));
    }
    loader.files += 1;
    let file = File::open(&canonical)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件无法读取", error))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件读取失败", error))?;
    if bytes.len() > MAX_FILE_BYTES as usize
        || loader.total_bytes.saturating_add(bytes.len()) > MAX_TOTAL_BYTES
    {
        return Err(AppError::invalid("SSH 配置文件大小超过上限"));
    }
    loader.total_bytes += bytes.len();
    let content = std::str::from_utf8(&bytes)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件编码无效", error))?;
    stack.push(canonical);
    let mut result = Vec::new();
    for line in content.lines() {
        let mut words =
            tokenize(line).map_err(|_| AppError::invalid("SSH 配置包含无效引号或转义"))?;
        if words.is_empty() {
            continue;
        }
        loader.statements += 1;
        if loader.statements > MAX_STATEMENTS {
            return Err(AppError::invalid("SSH 配置指令数量超过上限"));
        }
        let keyword = words.remove(0).to_ascii_lowercase();
        match keyword.as_str() {
            "host" => {
                if words.is_empty() {
                    return Err(AppError::invalid("SSH Host 缺少模式"));
                }
                for pattern in &words {
                    if loader.aliases.len() + loader.skipped.len() >= MAX_HOST_PATTERNS {
                        return Err(AppError::invalid("SSH Host 模式数量超过上限"));
                    }
                    if pattern.contains(['*', '?', '!']) {
                        loader.skipped.push(SshConfigImportSkipped {
                            name: pattern.clone(),
                            reason: "通配符或否定模式不作为独立主机导入".into(),
                        });
                    } else {
                        loader.aliases.push(pattern.clone());
                    }
                }
                result.push(Statement::Host(words));
            }
            "include" => {
                if words.is_empty() {
                    return Err(AppError::invalid("SSH Include 缺少路径"));
                }
                for word in words {
                    for included in expand_include(&word, base)? {
                        result.push(Statement::Include(load_file(
                            &included,
                            base,
                            depth + 1,
                            stack,
                            loader,
                        )?));
                    }
                }
            }
            "match" => result.push(Statement::Match),
            _ => result.push(Statement::Option(keyword, words)),
        }
    }
    stack.pop();
    Ok(result)
}

/// 只拆分配置参数；保留普通 Windows 路径中的反斜杠，不执行 shell 或环境变量展开。
fn tokenize(line: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek().is_some_and(|next| {
                next.is_whitespace() || matches!(next, '\\' | '"' | '\'' | '#')
            }) =>
            {
                if let Some(next) = chars.next() {
                    word.push(next);
                    started = true;
                }
            }
            '"' | '\'' if quote == Some(ch) => {
                quote = None;
                started = true;
            }
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                started = true;
            }
            '#' if quote.is_none() => break,
            '=' if quote.is_none() && words.len() <= 1 && !started => {}
            '=' if quote.is_none() && words.is_empty() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            ch if ch.is_whitespace() && quote.is_none() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(());
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// OpenSSH 通配符仅用于匹配路径分量；排序使 Include 展开顺序稳定。
fn expand_include(value: &str, base: &Path) -> AppResult<Vec<PathBuf>> {
    if value.contains(['[', ']']) {
        return Err(AppError::unsupported(
            "SSH Include 字符类模式暂不支持，无法保证预览完整",
        ));
    }
    let path = expand_home(value).map_err(|_| AppError::invalid("SSH Include 主目录无法展开"))?;
    let path = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    let mut paths = vec![PathBuf::new()];
    for component in path.components() {
        match component {
            Component::Normal(part) if part.to_string_lossy().contains(['*', '?']) => {
                let pattern = part.to_string_lossy();
                let mut matches = Vec::new();
                for parent in &paths {
                    match fs::read_dir(parent) {
                        Ok(entries) => {
                            for entry in entries {
                                let entry = entry.map_err(|error| {
                                    AppError::infrastructure_with_source(
                                        "SSH Include 目录读取失败",
                                        error,
                                    )
                                })?;
                                if wildcard_match_case(
                                    &pattern,
                                    &entry.file_name().to_string_lossy(),
                                    cfg!(windows),
                                ) {
                                    matches.push(entry.path());
                                    if matches.len() > MAX_FILES {
                                        return Err(AppError::invalid(
                                            "SSH Include 匹配文件数量超过上限",
                                        ));
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(AppError::infrastructure_with_source(
                                "SSH Include 目录读取失败",
                                error,
                            ));
                        }
                    }
                }
                matches.sort();
                paths = matches;
            }
            _ => {
                for parent in &mut paths {
                    parent.push(component.as_os_str());
                }
            }
        }
    }
    // OpenSSH 忽略没有匹配的 Include；其它文件系统错误不能伪装成完整预览。
    let mut existing = Vec::new();
    for path in paths {
        match fs::metadata(&path) {
            Ok(_) => existing.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AppError::infrastructure_with_source(
                    "SSH Include 路径无法读取",
                    error,
                ));
            }
        }
    }
    Ok(existing)
}

/// 路径只展开当前用户的 ~/，不读取 IdentityFile 的内容。
fn expand_home(value: &str) -> Result<PathBuf, ()> {
    if value == "~" {
        return dirs::home_dir().ok_or(());
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return dirs::home_dir().map(|home| home.join(rest)).ok_or(());
    }
    if value.starts_with('~') {
        return Err(());
    }
    Ok(PathBuf::from(value))
}

/// 主机模式不区分 ASCII 大小写；Include 路径另按平台的大小写语义匹配。
fn wildcard_match(pattern: &str, value: &str) -> bool {
    wildcard_match_case(pattern, value, true)
}

/// 使用有界回溯匹配 * 和 ?，不把不同平台的路径比较规则混为一谈。
fn wildcard_match_case(pattern: &str, value: &str, ignore_case: bool) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star, mut mark) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len()
            && (pattern[p] == b'?'
                || if ignore_case {
                    pattern[p].eq_ignore_ascii_case(&value[v])
                } else {
                    pattern[p] == value[v]
                })
        {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            mark = v;
        } else if let Some(index) = star {
            mark += 1;
            v = mark;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// 多模式至少命中一个正模式，任一否定命中即排除。
fn host_matches(patterns: &[String], alias: &str) -> bool {
    let mut matched = false;
    for pattern in patterns {
        if let Some(negative) = pattern.strip_prefix('!') {
            if wildcard_match(negative, alias) {
                return false;
            }
        } else if wildcard_match(pattern, alias) {
            matched = true;
        }
    }
    matched
}

#[derive(Default)]
struct Evaluated {
    values: HashMap<String, String>,
    identities: Vec<String>,
    unsupported: Option<String>,
    discovered: bool,
}

/// 每个字段采用 OpenSSH 的首值优先；Include 仅在当前 Host 条件有效时执行。
fn evaluate(statements: &[Statement], alias: &str, active: &mut bool, values: &mut Evaluated) {
    for statement in statements {
        match statement {
            Statement::Host(patterns) => {
                *active = host_matches(patterns, alias);
                if *active
                    && patterns.iter().any(|pattern| {
                        !pattern.contains(['*', '?', '!']) && pattern.eq_ignore_ascii_case(alias)
                    })
                {
                    values.discovered = true;
                }
            }
            Statement::Include(included) if *active => {
                // OpenSSH 在 Include 返回后恢复外层 Host 的匹配状态。
                let mut included_active = *active;
                evaluate(included, alias, &mut included_active, values);
            }
            Statement::Match => {
                values.unsupported = Some("含有无法安全求值的 Match 条件".into());
                *active = false;
            }
            Statement::Option(key, args) if *active => {
                if key == "identityfile" {
                    if args.len() == 1 {
                        values.identities.push(args[0].clone());
                    } else {
                        values.unsupported = Some("IdentityFile 参数无效".into());
                    }
                } else if matches!(key.as_str(), "proxyjump" | "proxycommand") {
                    // OpenSSH 将两种代理视为同一互斥设置，最先出现者决定路由。
                    if !values.values.contains_key("proxyjump")
                        && !values.values.contains_key("proxycommand")
                    {
                        if key == "proxycommand" && !args.is_empty() {
                            values.values.insert(key.clone(), args.join(" "));
                        } else if args.len() == 1 {
                            values.values.insert(key.clone(), args[0].clone());
                        } else {
                            values.unsupported = Some(format!("{} 参数无效", key));
                        }
                    }
                } else if matches!(key.as_str(), "hostname" | "user" | "port" | "forwardagent") {
                    if args.len() != 1 {
                        values.unsupported = Some(format!("{} 参数无效", key));
                    } else {
                        values
                            .values
                            .entry(key.clone())
                            .or_insert_with(|| args[0].clone());
                    }
                }
            }
            _ => {}
        }
    }
}

/// 单个目标的可投影属性；跳板会复用同一套配置求值而不是猜测别名地址。
struct Resolved {
    endpoint: HostEndpoint,
    identity: Option<PathBuf>,
    proxy_jump: Option<String>,
    forward_agent: bool,
}

/// 未支持的 token、多私钥和 ProxyCommand 会明确跳过，避免预览与实际 SSH 语义不一致。
fn resolve(
    alias: &str,
    statements: &[Statement],
    explicit_user: Option<&str>,
) -> Result<Resolved, String> {
    let mut values = Evaluated::default();
    evaluate(statements, alias, &mut true, &mut values);
    if let Some(reason) = values.unsupported {
        return Err(reason);
    }
    if values
        .values
        .get("proxycommand")
        .is_some_and(|value| !value.eq_ignore_ascii_case("none"))
    {
        return Err("ProxyCommand 无法转换为跳板配置".into());
    }
    let hostname = values
        .values
        .get("hostname")
        .map(String::as_str)
        .unwrap_or(alias)
        .replace("%h", alias);
    if hostname.contains('%') {
        return Err("HostName 含未支持的 token".into());
    }
    let username = explicit_user
        .map(str::to_owned)
        .or_else(|| values.values.get("user").cloned())
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("USERNAME").ok())
        .ok_or("无法确定 SSH 默认用户名")?;
    let port = match values.values.get("port") {
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or("SSH 端口无效")?,
        None => 22,
    };
    let forward_agent = match values
        .values
        .get("forwardagent")
        .map(|value| value.to_ascii_lowercase())
    {
        Some(value) if value == "yes" => true,
        Some(value) if value == "no" => false,
        Some(_) => return Err("ForwardAgent 仅支持 yes 或 no".into()),
        None => false,
    };
    let identities: Vec<_> = values
        .identities
        .iter()
        .filter(|identity| !identity.eq_ignore_ascii_case("none"))
        .collect();
    if identities.len() > 1 {
        return Err("多个 IdentityFile 无法安全映射到单个私钥路径".into());
    }
    let identity = match identities.first() {
        Some(path) if path.contains('%') => return Err("IdentityFile 含未支持的 token".into()),
        Some(path) => Some(expand_home(path).map_err(|_| "IdentityFile 主目录无法展开")?),
        None => None,
    };
    let endpoint = HostEndpoint {
        host: hostname,
        port,
        username,
    };
    endpoint
        .validate()
        .map_err(|_| "SSH 主机地址或用户名无效")?;
    Ok(Resolved {
        endpoint,
        identity,
        proxy_jump: values.values.get("proxyjump").cloned(),
        forward_agent,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/ssh_config_import_relative.rs"]
mod relative_include_tests;

/// ProxyJump 支持显式用户、端口、IPv6 方括号及有序多跳，并沿用各别名的认证配置。
fn resolve_entry(alias: &str, statements: &[Statement]) -> Result<SshConfigImportEntry, String> {
    let target = resolve(alias, statements, None)?;
    let mut jumps = Vec::new();
    if let Some(proxy) = target
        .proxy_jump
        .as_deref()
        .filter(|value| !value.eq_ignore_ascii_case("none"))
    {
        for item in proxy.split(',') {
            if jumps.len() >= MAX_JUMPS {
                return Err("ProxyJump 超过支持的跳板数量".into());
            }
            let (user, host, port) = parse_jump(item)?;
            let mut jump = resolve(host, statements, user)?;
            if jump
                .proxy_jump
                .as_deref()
                .is_some_and(|value| !value.eq_ignore_ascii_case("none"))
            {
                return Err("嵌套 ProxyJump 无法安全展开".into());
            }
            if let Some(port) = port {
                jump.endpoint.port = port;
            }
            jump.endpoint.validate().map_err(|_| "ProxyJump 端点无效")?;
            if same_endpoint(&jump.endpoint, &target.endpoint)
                || jumps.iter().any(|prior: &SshConfigImportJump| {
                    same_endpoint(&prior.endpoint, &jump.endpoint)
                })
            {
                return Err("ProxyJump 包含重复或循环端点".into());
            }
            jumps.push(SshConfigImportJump {
                endpoint: jump.endpoint,
                identity_file: jump.identity,
            });
        }
    }
    Ok(SshConfigImportEntry {
        name: alias.to_owned(),
        endpoint: target.endpoint,
        identity_file: target.identity,
        jump_hosts: jumps,
        forward_agent: target.forward_agent,
    })
}

/// 只接受可无损映射到 endpoint 的跳板语法，拒绝带密码或歧义的 URI。
fn parse_jump(value: &str) -> Result<(Option<&str>, &str, Option<u16>), String> {
    if value.is_empty() || value.contains("//") {
        return Err("ProxyJump 格式无效".into());
    }
    let (user, host_port) = match value.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !user.contains('@') => (Some(user), host),
        Some(_) => return Err("ProxyJump 用户名无效".into()),
        None => (None, value),
    };
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']').ok_or("ProxyJump IPv6 格式无效")?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or("ProxyJump 端口无效")?)
        };
        (host, port)
    } else if let Some((host, port)) = host_port.split_once(':') {
        if port.contains(':') {
            return Err("ProxyJump IPv6 地址必须使用方括号".into());
        }
        (host, Some(port))
    } else {
        (host_port, None)
    };
    if host.is_empty() {
        return Err("ProxyJump 主机名为空".into());
    }
    let port = match port {
        Some(port) => Some(
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or("ProxyJump 端口无效")?,
        ),
        None => None,
    };
    Ok((user, host, port))
}
