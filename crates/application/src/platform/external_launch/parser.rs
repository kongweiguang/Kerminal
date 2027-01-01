//! Strict allowlist parsing for parameters of external terminals and file clients.
//!
//! This module only converts parameters within the trusted range into connection intentions. It does not connect to the network, parse private session files, or receive passwords.
//!
//! @author kongweiguang

use std::{net::Ipv6Addr, path::PathBuf};

use percent_encoding::percent_decode_str;
use url::Url;

use crate::{AppError, AppResult, platform::command_line::split_command_line};

use super::{
    ExternalActivation, ExternalJumpHostDraft, ExternalLaunchIntent, ExternalLaunchRequest,
    ExternalLaunchSource, ExternalTargetDraft,
};
use kerminal_domain::connections::RemoteProtocol;

const DEFAULT_SSH_PORT: u16 = 22;

/// The JSON interface only accepts connections with publicly available credentials. Any unknown fields (including authentication secrets) will be rejected.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalSshJson {
    host: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default, alias = "user")]
    username: Option<String>,
}

/// The source is identified based on the explicit protocol prefix or verifiable client name. This allows applications to execute user-defined policies before full parsing occurs.
pub(super) fn source_hint(activation: &ExternalActivation) -> Option<ExternalLaunchSource> {
    let arguments = &activation.arguments;
    if arguments.iter().any(|argument| {
        argument
            .get(.."kerminal:".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("kerminal:"))
    }) {
        Some(ExternalLaunchSource::Kerminal)
    } else {
        identify_source(arguments)
    }
}

/// The single Kerminal connection and command parameters are parsed separately, ensuring that any additional parameters are not inadvertently ignored.
///
/// @author kongweiguang
pub(super) fn parse_activation(
    activation: &ExternalActivation,
) -> AppResult<Option<ExternalLaunchRequest>> {
    let arguments = &activation.arguments;
    if arguments.is_empty() {
        return Ok(None);
    }

    reject_secret_arguments(arguments)?;
    if let Some((index, raw_url)) = arguments.iter().enumerate().find(|(_, argument)| {
        argument
            .get(.."kerminal:".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("kerminal:"))
    }) {
        if index != 1 || arguments.len() != 2 {
            return Err(AppError::invalid("Kerminal 外部链接不能与其他参数混用"));
        }
        return parse_kerminal_url(raw_url, index).map(Some);
    }

    let source = identify_source(arguments);
    let Some(source) = source else {
        return Ok(None);
    };

    match source {
        ExternalLaunchSource::Kerminal => {
            if has_named_option(arguments, &["--external-ssh-json"]) {
                parse_kerminal_json(arguments).map(Some)
            } else {
                parse_kerminal_cli(arguments).map(Some)
            }
        }
        ExternalLaunchSource::OpenSsh => parse_openssh(arguments, source).map(Some),
        ExternalLaunchSource::Putty => parse_putty(arguments).map(Some),
        ExternalLaunchSource::SecureCrt => parse_securecrt(arguments).map(Some),
        ExternalLaunchSource::MobaXterm => parse_mobaxterm(arguments).map(Some),
        ExternalLaunchSource::Xshell => parse_xshell(arguments).map(Some),
        ExternalLaunchSource::SftpClient => parse_sftp_client(arguments).map(Some),
    }
}

/// Identify startup parameters based on their stability and priority. Unknown parameters should not be guessed to prevent interference with other applications’ requests.
///
/// @author kongweiguang
fn identify_source(arguments: &[String]) -> Option<ExternalLaunchSource> {
    if has_named_option(
        arguments,
        &["--external-ssh", "--external-sftp", "--external-ssh-json"],
    ) {
        return Some(ExternalLaunchSource::Kerminal);
    }
    if arguments.iter().skip(1).any(|argument| {
        argument
            .get(.."sftp://".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sftp://"))
    }) {
        return Some(ExternalLaunchSource::SftpClient);
    }

    let executable = arguments.first().map(|value| executable_name(value));
    match executable.as_deref() {
        Some("ssh" | "ssh.exe" | "sftp" | "sftp.exe") => {
            return Some(ExternalLaunchSource::OpenSsh);
        }
        Some("putty" | "putty.exe" | "plink" | "plink.exe") => {
            return Some(ExternalLaunchSource::Putty);
        }
        Some("mobaxterm" | "mobaxterm.exe") => {
            return Some(ExternalLaunchSource::MobaXterm);
        }
        Some("xshell" | "xshell.exe") => return Some(ExternalLaunchSource::Xshell),
        Some("securecrt" | "securecrt.exe") => {
            return Some(ExternalLaunchSource::SecureCrt);
        }
        // The executable file itself receives parameters from external clients. It’s necessary to continue verifying the signature of these parameters.
        Some("kerminal" | "kerminal.exe") => {}
        Some("winscp" | "winscp.exe" | "filezilla" | "filezilla.exe" | "flashfxp") => {
            return Some(ExternalLaunchSource::SftpClient);
        }
        _ => {}
    }

    if has_named_option(arguments, &["/SSH2"]) {
        Some(ExternalLaunchSource::SecureCrt)
    } else if has_named_option(arguments, &["-newtab", "-exec"]) {
        Some(ExternalLaunchSource::MobaXterm)
    } else if has_named_option(arguments, &["-url", "-newwin"])
        || arguments
            .iter()
            .skip(1)
            .any(|argument| starts_with_scheme(argument, "ssh://"))
    {
        Some(ExternalLaunchSource::Xshell)
    } else if has_named_option(arguments, &["--host", "--hostname", "--remote-host"]) {
        Some(ExternalLaunchSource::Kerminal)
    } else if has_named_option(
        arguments,
        &["-ssh", "-load", "-pw", "-pwfile", "-passphrase"],
    ) || arguments.iter().skip(1).any(|argument| {
        argument.starts_with("-P") || argument.to_ascii_lowercase().starts_with("-pw")
    }) {
        Some(ExternalLaunchSource::Putty)
    } else if arguments.iter().skip(1).any(|argument| {
        ["-J", "-p", "-i", "-l"]
            .iter()
            .any(|option| argument.starts_with(option))
    }) || (arguments.len() == 2
        && arguments[1].contains('@')
        && !arguments[1].starts_with('-')
        && !arguments[1].starts_with('/')
        && !arguments[1].contains('\\'))
    {
        Some(ExternalLaunchSource::OpenSsh)
    } else {
        None
    }
}

/// The Kerminal provides its own SSH/SFTP URLs. The SFTP option in SSH only specifies subsequent actions, thereby avoiding any potential violations of the protocol rules.
///
/// @author kongweiguang
fn parse_kerminal_url(raw_url: &str, _argument_index: usize) -> AppResult<ExternalLaunchRequest> {
    let url = Url::parse(raw_url).map_err(|_| AppError::invalid("Kerminal 外部链接无效"))?;
    if url.scheme() != "kerminal"
        || url.username() != ""
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.fragment().is_some()
    {
        return Err(AppError::invalid("Kerminal 外部链接格式无效"));
    }
    let action = url
        .host_str()
        .ok_or_else(|| AppError::invalid("Kerminal 外部链接缺少动作"))?;
    let pairs = strict_query_pairs(&url)?;

    match action {
        "ssh" => {
            ensure_allowed_keys(
                &pairs,
                &[
                    "host",
                    "port",
                    "user",
                    "username",
                    "displayName",
                    "openSftp",
                    "open_sftp",
                ],
            )?;
            let target = query_target(&pairs, RemoteProtocol::Ssh)?;
            let display_name = query_value(&pairs, "displayName")
                .map(|value| validated_display_name(&value))
                .transpose()?;
            let open_sftp = query_value(&pairs, "openSftp")
                .or_else(|| query_value(&pairs, "open_sftp"))
                .is_some_and(|value| truthy(&value));
            let mut parsed = request(
                ExternalLaunchSource::Kerminal,
                target,
                ExternalLaunchIntent::SshTerminal {
                    remote_command: Vec::new(),
                },
                display_name,
                None,
            );
            parsed.open_sftp_after_connect = open_sftp;
            Ok(parsed)
        }
        "sftp" => {
            ensure_allowed_keys(&pairs, &["host", "port", "user", "username", "path"])?;
            let target = query_target(&pairs, RemoteProtocol::Sftp)?;
            let path = query_value(&pairs, "path").unwrap_or_else(|| "/".to_owned());
            validate_remote_path(&path)?;
            Ok(request(
                ExternalLaunchSource::Kerminal,
                target,
                ExternalLaunchIntent::SftpTransfer { remote_path: path },
                None,
                None,
            ))
        }
        _ => Err(AppError::invalid("不支持的 Kerminal 外部链接动作")),
    }
}

/// JSON is decoded based on a single parameter, and standard host validation mechanisms are used. Mixed options or secret fields that are not explicitly declared are rejected.
///
/// @author kongweiguang
fn parse_kerminal_json(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let option = arguments
        .get(1)
        .ok_or_else(|| AppError::invalid("外部启动 JSON 参数不完整"))?;
    let (name, inline) = split_long_option(option);
    if !name.eq_ignore_ascii_case("--external-ssh-json") {
        return Err(AppError::invalid("外部启动 JSON 不能与其他参数混用"));
    }
    let raw_json = match inline {
        Some(value) if arguments.len() == 2 => value,
        None if arguments.len() == 3 => &arguments[2],
        _ => return Err(AppError::invalid("外部启动 JSON 不能与其他参数混用")),
    };
    let parsed: ExternalSshJson = serde_json::from_str(raw_json)
        .map_err(|_| AppError::invalid("外部启动 JSON 格式或字段无效，认证信息请在应用内输入"))?;
    let port = parsed.port.unwrap_or(DEFAULT_SSH_PORT);
    if port == 0 {
        return Err(AppError::invalid("外部连接端口无效"));
    }
    Ok(request(
        ExternalLaunchSource::Kerminal,
        ExternalTargetDraft {
            protocol: RemoteProtocol::Ssh,
            host: validated_host(&parsed.host)?,
            port,
            username: parsed
                .username
                .as_deref()
                .map(validated_username)
                .transpose()?,
            jump_hosts: Vec::new(),
        },
        ExternalLaunchIntent::SshTerminal {
            remote_command: Vec::new(),
        },
        None,
        None,
    ))
}

/// Parse cursor consumption parameters based on options, ensuring that options that are directly adjacent to the hostname are not skipped twice.
///
/// @author kongweiguang
fn parse_kerminal_cli(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let mut protocol = RemoteProtocol::Ssh;
    let mut host = None;
    let mut port = DEFAULT_SSH_PORT;
    let mut username = None;
    let mut identity_file = None;
    let mut jumps = Vec::new();
    let mut remote_path = None;
    let mut display_name = None;
    let mut index = 1;

    while index < arguments.len() {
        let option = arguments[index].as_str();
        if option == "--external-sftp" {
            protocol = RemoteProtocol::Sftp;
            index += 1;
            continue;
        }
        if option == "--external-ssh" {
            protocol = RemoteProtocol::Ssh;
            index += 1;
            continue;
        }
        let (name, inline) = split_long_option(option);
        let value = match name {
            "--host" | "--hostname" | "--remote-host" => {
                if host.is_some() {
                    return Err(AppError::invalid("外部启动重复指定主机"));
                }
                take_option_value(arguments, &mut index, inline, name)?
            }
            "--port" => {
                port = parse_port(&take_option_value(arguments, &mut index, inline, name)?)?;
                continue;
            }
            "--user" | "--username" => {
                username = Some(validated_username(&take_option_value(
                    arguments, &mut index, inline, name,
                )?)?);
                continue;
            }
            "--identity-file" | "-i" => {
                identity_file = Some(nonempty_path(&take_option_value(
                    arguments, &mut index, inline, name,
                )?)?);
                continue;
            }
            "--jump" | "-J" => {
                jumps.extend(parse_jump_chain(&take_option_value(
                    arguments, &mut index, inline, name,
                )?)?);
                continue;
            }
            "--remote-path" => {
                remote_path = Some(take_option_value(arguments, &mut index, inline, name)?);
                continue;
            }
            "--display-name" => {
                display_name = Some(validated_display_name(&take_option_value(
                    arguments, &mut index, inline, name,
                )?)?);
                continue;
            }
            // The old caller may still carry the removed PIN value. This situation is compatible with consumption processes, and the value can be ignored, thereby preventing failure during the entire external startup process.
            "--host-key" | "--hostkey" => {
                ignore_removed_host_key_pin(arguments, &mut index, inline, name);
                continue;
            }
            _ => return Err(AppError::invalid("Kerminal 外部启动参数不受支持")),
        };
        host = Some(validated_host(&value)?);
    }

    let host = host.ok_or_else(|| AppError::invalid("外部连接缺少主机"))?;
    let target = ExternalTargetDraft {
        protocol,
        host,
        port,
        username,
        jump_hosts: jumps,
    };
    if protocol == RemoteProtocol::Ssh && remote_path.is_some() {
        return Err(AppError::invalid("SSH 终端参数不能包含 SFTP 远端路径"));
    }
    let intent = if protocol == RemoteProtocol::Sftp {
        let path = remote_path.unwrap_or_else(|| "/".to_owned());
        validate_remote_path(&path)?;
        ExternalLaunchIntent::SftpTransfer { remote_path: path }
    } else {
        ExternalLaunchIntent::SshTerminal {
            remote_command: Vec::new(),
        }
    };
    Ok(request(
        ExternalLaunchSource::Kerminal,
        target,
        intent,
        display_name,
        identity_file,
    ))
}

/// Parses OpenSSH-supported connection fields and preserves the argv boundaries of remote commands.
fn parse_openssh(
    arguments: &[String],
    source: ExternalLaunchSource,
) -> AppResult<ExternalLaunchRequest> {
    let mut host = None;
    let mut port = DEFAULT_SSH_PORT;
    let mut username = None;
    let mut identity_file = None;
    let mut jumps = Vec::new();
    let mut port_was_set = false;
    let mut index = 1;

    while index < arguments.len() {
        let token = arguments[index].as_str();
        if token == "--" {
            index += 1;
            host = arguments.get(index).cloned();
            if host.is_some() {
                index += 1;
            }
            break;
        }
        if token.starts_with('-') {
            let (name, attached) = split_short_option(token);
            match name {
                "-p" => {
                    if port_was_set {
                        return Err(AppError::invalid("OpenSSH 参数重复指定端口"));
                    }
                    port = parse_port(&next_option_value(arguments, &mut index, attached, name)?)?;
                    port_was_set = true;
                }
                "-l" => {
                    username = Some(validated_username(&next_option_value(
                        arguments, &mut index, attached, name,
                    )?)?)
                }
                "-i" => {
                    identity_file = Some(nonempty_path(&next_option_value(
                        arguments, &mut index, attached, name,
                    )?)?)
                }
                "-J" => jumps.extend(parse_jump_chain(&next_option_value(
                    arguments, &mut index, attached, name,
                )?)?),
                "-4" | "-6" | "-A" | "-a" | "-C" | "-f" | "-g" | "-K" | "-k" | "-M" | "-N"
                | "-n" | "-q" | "-s" | "-T" | "-t" | "-v" | "-X" | "-x" | "-Y" | "-y"
                    if attached.is_none() =>
                {
                    index += 1
                }
                "-o" | "-F" | "-S" | "-W" | "-w" | "-b" | "-B" | "-c" | "-D" | "-E" | "-e"
                | "-I" | "-L" | "-m" | "-O" | "-Q" | "-R" | "-V" => {
                    return Err(AppError::invalid("OpenSSH 参数包含不支持的配置或转发选项"));
                }
                _ => return Err(AppError::invalid("OpenSSH 参数不受支持")),
            }
            continue;
        }
        host = Some(token.to_owned());
        index += 1;
        break;
    }

    let destination = host.ok_or_else(|| AppError::invalid("OpenSSH 参数缺少目标主机"))?;
    let (destination_user, host, destination_port) = parse_user_host_port(&destination)?;
    if username.is_none() {
        username = destination_user;
    }
    if !port_was_set {
        port = destination_port.unwrap_or(DEFAULT_SSH_PORT);
    } else if destination_port.is_some() {
        return Err(AppError::invalid("OpenSSH 目标端口存在重复定义"));
    }
    let target = ExternalTargetDraft {
        protocol: RemoteProtocol::Ssh,
        host,
        port,
        username,
        jump_hosts: jumps,
    };
    Ok(request(
        source,
        target,
        ExternalLaunchIntent::SshTerminal {
            remote_command: arguments[index..].to_vec(),
        },
        None,
        identity_file,
    ))
}

/// Parse the public connection parameters of PuTTY/Plink; password parameters and saved sessions are not read or transferred.
fn parse_putty(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let mut host = None;
    let mut port = DEFAULT_SSH_PORT;
    let mut username = None;
    let mut identity_file = None;
    let mut port_was_set = false;
    let mut index = 1;
    while index < arguments.len() {
        let token = arguments[index].as_str();
        if token.eq_ignore_ascii_case("-ssh") {
            index += 1;
            continue;
        }
        if token.eq_ignore_ascii_case("-load") {
            return Err(AppError::invalid("PuTTY 保存会话不会被外部启动自动读取"));
        }
        let (name, attached) = split_short_option(token);
        match name.to_ascii_lowercase().as_str() {
            "-p" => {
                if port_was_set {
                    return Err(AppError::invalid("PuTTY 参数重复指定端口"));
                }
                port = parse_port(&next_option_value(arguments, &mut index, attached, name)?)?;
                port_was_set = true;
            }
            "-l" => {
                username = Some(validated_username(&next_option_value(
                    arguments, &mut index, attached, name,
                )?)?)
            }
            "-i" => {
                identity_file = Some(nonempty_path(&next_option_value(
                    arguments, &mut index, attached, name,
                )?)?)
            }
            "-pw" | "-pwfile" | "-passphrase" => {
                return Err(AppError::invalid("PuTTY 密码参数不允许通过外部启动传递"));
            }
            _ if token.starts_with('-') => return Err(AppError::invalid("PuTTY 参数不受支持")),
            _ => {
                if host.replace(token.to_owned()).is_some() {
                    return Err(AppError::invalid("PuTTY 参数包含多个目标主机"));
                }
                index += 1;
            }
        }
    }
    let destination = host.ok_or_else(|| AppError::invalid("PuTTY 参数缺少目标主机"))?;
    let (destination_user, host, destination_port) = parse_user_host_port(&destination)?;
    if username.is_none() {
        username = destination_user;
    }
    if !port_was_set {
        port = destination_port.unwrap_or(DEFAULT_SSH_PORT);
    } else if destination_port.is_some() {
        return Err(AppError::invalid("PuTTY 目标端口存在重复定义"));
    }
    Ok(request(
        ExternalLaunchSource::Putty,
        ExternalTargetDraft {
            protocol: RemoteProtocol::Ssh,
            host,
            port,
            username,
            jump_hosts: Vec::new(),
        },
        ExternalLaunchIntent::SshTerminal {
            remote_command: Vec::new(),
        },
        None,
        identity_file,
    ))
}

/// Parsing the /SSH2 direct connection parameters of SecureCRT; does not load any profiles or Windows Credential Manager entries.
fn parse_securecrt(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let mut host = None;
    let mut port = DEFAULT_SSH_PORT;
    let mut username = None;
    let mut identity_file = None;
    let mut index = 1;
    while index < arguments.len() {
        let token = arguments[index].as_str();
        match token.to_ascii_lowercase().as_str() {
            "/ssh2" => index += 1,
            "/l" => {
                username = Some(validated_username(&plain_next_value(
                    arguments, &mut index, "/L",
                )?)?)
            }
            "/p" => port = parse_port(&plain_next_value(arguments, &mut index, "/P")?)?,
            "/i" => {
                identity_file = Some(nonempty_path(&plain_next_value(
                    arguments, &mut index, "/I",
                )?)?)
            }
            "/password" | "/passphrase" => {
                return Err(AppError::invalid(
                    "SecureCRT 密码参数不允许通过外部启动传递",
                ));
            }
            _ if token.starts_with('/') || token.starts_with('-') => {
                return Err(AppError::invalid("SecureCRT 参数不受支持"));
            }
            _ => {
                if host.replace(token.to_owned()).is_some() {
                    return Err(AppError::invalid("SecureCRT 参数包含多个目标主机"));
                }
                index += 1;
            }
        }
    }
    let host = host.ok_or_else(|| AppError::invalid("SecureCRT 参数缺少目标主机"))?;
    Ok(request(
        ExternalLaunchSource::SecureCrt,
        ExternalTargetDraft {
            protocol: RemoteProtocol::Ssh,
            host: validated_host(&host)?,
            port,
            username,
            jump_hosts: Vec::new(),
        },
        ExternalLaunchIntent::SshTerminal {
            remote_command: Vec::new(),
        },
        None,
        identity_file,
    ))
}

/// Only OpenSSH commands carried directly by MobaXterm are accepted. Private.moba profiles are not decrypted or guessed at all.
fn parse_mobaxterm(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let marker = arguments
        .iter()
        .position(|argument| {
            argument.eq_ignore_ascii_case("-newtab") || argument.eq_ignore_ascii_case("-exec")
        })
        .ok_or_else(|| AppError::invalid("MobaXterm 只支持显式 SSH 命令启动"))?;
    let command = arguments
        .get(marker + 1)
        .ok_or_else(|| AppError::invalid("MobaXterm 启动命令缺少内容"))?;
    if command.to_ascii_lowercase().ends_with(".moba") {
        return Err(AppError::invalid(
            "MobaXterm 私有会话文件不会被外部启动读取",
        ));
    }
    let mut command_tokens = split_command_line(command)
        .map_err(|_| AppError::invalid("MobaXterm SSH 命令引号格式无效"))?;
    for trailing in &arguments[marker + 2..] {
        command_tokens.extend(
            split_command_line(trailing)
                .map_err(|_| AppError::invalid("MobaXterm SSH 命令引号格式无效"))?,
        );
    }
    if command_tokens.first().is_some_and(|value| {
        executable_name(value).eq_ignore_ascii_case("ssh")
            || executable_name(value).eq_ignore_ascii_case("ssh.exe")
    }) {
        command_tokens.remove(0);
    }
    if command_tokens.is_empty() {
        return Err(AppError::invalid("MobaXterm 启动命令缺少 SSH 目标"));
    }
    let mut argv = vec!["ssh".to_owned()];
    argv.extend(command_tokens);
    parse_openssh(&argv, ExternalLaunchSource::MobaXterm)
}

/// Parsed standard SSH URLs from Xshell -url; vendor-specific BHost and Base64 envelopes are completely rejected.
fn parse_xshell(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let mut raw_url = None;
    let mut index = 1;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        if argument.eq_ignore_ascii_case("-url") {
            if raw_url.is_some() {
                return Err(AppError::invalid("Xshell 外部启动包含多个 URL"));
            }
            raw_url = Some(
                arguments
                    .get(index + 1)
                    .ok_or_else(|| AppError::invalid("Xshell -url 缺少链接"))?
                    .as_str(),
            );
            index += 2;
        } else if argument.eq_ignore_ascii_case("-newwin") {
            index += 1;
        } else if starts_with_scheme(argument, "ssh://") {
            if raw_url.replace(argument).is_some() {
                return Err(AppError::invalid("Xshell 外部启动包含多个 URL"));
            }
            index += 1;
        } else {
            return Err(AppError::invalid("Xshell 参数不受支持"));
        }
    }
    let raw_url = raw_url.ok_or_else(|| AppError::invalid("Xshell 只支持标准 ssh:// 外部链接"))?;
    if raw_url.to_ascii_lowercase().starts_with("b64") {
        return Err(AppError::invalid("Xshell 私有编码链接不会被解码"));
    }
    parse_remote_url(raw_url, RemoteProtocol::Ssh, ExternalLaunchSource::Xshell)
}

/// Parses SFTP URLs and identifies limited security options. Private site storage, password files, and integrated authentication mechanisms are not considered during processing.
fn parse_sftp_client(arguments: &[String]) -> AppResult<ExternalLaunchRequest> {
    let mut raw_url = None;
    let mut identity_file = None;
    let mut username = None;
    let mut index = 1;
    while index < arguments.len() {
        let token = arguments[index].as_str();
        if starts_with_scheme(token, "sftp://") {
            if raw_url.replace(token).is_some() {
                return Err(AppError::invalid("SFTP 外部启动不能包含多个 URL"));
            }
            index += 1;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "-i" || lower == "/privatekey" {
            identity_file = Some(nonempty_path(&plain_next_value(
                arguments, &mut index, token,
            )?)?);
        } else if lower == "/username" || lower == "--user" {
            username = Some(validated_username(&plain_next_value(
                arguments, &mut index, token,
            )?)?);
        } else if lower == "/hostkey"
            || lower == "--host-key"
            || lower == "--hostkey"
            || lower.starts_with("/hostkey=")
            || lower.starts_with("--host-key=")
            || lower.starts_with("--hostkey=")
        {
            // It is compatible with the pin mechanism used in older SFTP scripts. Currently, it
            // automatically trusts each peer and attempts to record the known_hosts information.
            // Only standardized option names are allowed to be recorded in the logs; the original
            // pin values are never written to the logs.
            let option_name = if lower.starts_with("/hostkey") {
                "/hostkey"
            } else if lower.starts_with("--host-key") {
                "--host-key"
            } else {
                "--hostkey"
            };
            let inline = token.split_once('=').map(|(_, value)| value);
            ignore_removed_host_key_pin(arguments, &mut index, inline, option_name);
        } else if lower == "/password"
            || lower == "/passphrase"
            || lower == "--password"
            || lower == "--passphrase"
            || lower == "--site"
        {
            return Err(AppError::invalid(
                "SFTP 客户端密码或私有站点参数不允许外部启动",
            ));
        } else if token.starts_with('-') || token.starts_with('/') {
            return Err(AppError::invalid("SFTP 客户端参数不受支持"));
        } else {
            return Err(AppError::invalid("SFTP 客户端包含不支持的位置参数"));
        }
    }
    let raw_url = raw_url.ok_or_else(|| AppError::invalid("SFTP 客户端需要 sftp:// URL"))?;
    let mut request = parse_remote_url(
        raw_url,
        RemoteProtocol::Sftp,
        ExternalLaunchSource::SftpClient,
    )?;
    if request.target.username.is_none() {
        request.target.username = username;
    }
    request.identity_file = identity_file;
    Ok(request)
}

/// Reads the target and path from the standard URL, while retaining the original host name. This prevents any domain name changes in the URL database from affecting the connection matching process.
fn parse_remote_url(
    raw_url: &str,
    protocol: RemoteProtocol,
    source: ExternalLaunchSource,
) -> AppResult<ExternalLaunchRequest> {
    let url = Url::parse(raw_url).map_err(|_| AppError::invalid("外部连接 URL 无效"))?;
    let expected_scheme = if protocol == RemoteProtocol::Sftp {
        "sftp"
    } else {
        "ssh"
    };
    if url.scheme() != expected_scheme
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AppError::invalid("外部连接 URL 含不支持的协议或敏感字段"));
    }
    let (raw_user, host, port) =
        raw_url_authority(raw_url, url.port().unwrap_or(DEFAULT_SSH_PORT))?;
    let username = raw_user
        .map(|value| strict_percent_decode(value, "URL 用户名无效"))
        .transpose()?
        .map(|value| validated_username(&value))
        .transpose()?;
    let path = raw_url_path(raw_url)?;
    let intent = if protocol == RemoteProtocol::Sftp {
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        validate_remote_path(&path)?;
        ExternalLaunchIntent::SftpTransfer { remote_path: path }
    } else {
        if !path.is_empty() && path != "/" {
            return Err(AppError::invalid("SSH URL path不能作为远端命令"));
        }
        ExternalLaunchIntent::SshTerminal {
            remote_command: Vec::new(),
        }
    };
    Ok(request(
        source,
        ExternalTargetDraft {
            protocol,
            host,
            port,
            username,
            jump_hosts: Vec::new(),
        },
        intent,
        None,
        None,
    ))
}

/// Break down the original authorization into components such as user, host, and port. This helps prevent the loss of passwords after they are temporarily merged together.
fn raw_url_authority(raw_url: &str, default_port: u16) -> AppResult<(Option<&str>, String, u16)> {
    let (_, remainder) = raw_url
        .split_once("://")
        .ok_or_else(|| AppError::invalid("外部连接 URL 缺少 authority"))?;
    let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    let (userinfo, hostport) = authority
        .rsplit_once('@')
        .map_or((None, authority), |parts| (Some(parts.0), parts.1));
    if userinfo.is_some_and(|value| value.contains(':')) {
        return Err(AppError::invalid("外部连接 URL 不允许携带密码"));
    }
    let (host, port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let close = bracketed
            .find(']')
            .ok_or_else(|| AppError::invalid("外部 IPv6 主机格式无效"))?;
        let host = &bracketed[..close];
        host.parse::<Ipv6Addr>()
            .map_err(|_| AppError::invalid("外部 IPv6 主机格式无效"))?;
        let suffix = &bracketed[close + 1..];
        let port = if suffix.is_empty() {
            default_port
        } else {
            let port = suffix
                .strip_prefix(':')
                .ok_or_else(|| AppError::invalid("外部 URL 端口格式无效"))?;
            parse_port(port)?
        };
        (host.to_owned(), port)
    } else {
        if hostport.matches(':').count() > 1 {
            return Err(AppError::invalid("IPv6 外部 URL 必须使用方括号"));
        }
        if let Some((host, raw_port)) = hostport.rsplit_once(':') {
            (validated_host(host)?, parse_port(raw_port)?)
        } else {
            (validated_host(hostport)?, default_port)
        }
    };
    Ok((userinfo, validated_host(&host)?, port))
}

/// Decodes the percent-encoded bytes in the URL path. The path retains its remote path semantics and is not involved in local file parsing.
fn raw_url_path(raw_url: &str) -> AppResult<String> {
    let (_, remainder) = raw_url
        .split_once("://")
        .ok_or_else(|| AppError::invalid("外部连接 URL 缺少 authority"))?;
    let path_and_more = remainder
        .find(['/', '?', '#'])
        .map(|index| &remainder[index..])
        .unwrap_or_default();
    let path = path_and_more.split(['?', '#']).next().unwrap_or_default();
    strict_percent_decode(path, "外部 URL 路径编码无效")
}

/// Reject repeated queries for the same fields, and ensure that all links are decoded using strict UTF-8 encoding. This helps prevent different interpretations of the same link due to variations in parsing processes.
fn strict_query_pairs(url: &Url) -> AppResult<Vec<(String, String)>> {
    let Some(query) = url.query() else {
        return Ok(Vec::new());
    };
    let mut pairs = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = strict_query_component(key)?;
        let value = strict_query_component(value)?;
        if pairs.iter().any(|(existing, _)| existing == &key) {
            return Err(AppError::invalid("外部链接包含重复参数"));
        }
        pairs.push((key, value));
    }
    Ok(pairs)
}

/// The plus sign used in form queries represents a space character. Both percent encoding and UTF-8 formats are strictly validated.
fn strict_query_component(value: &str) -> AppResult<String> {
    strict_percent_decode(&value.replace('+', " "), "外部链接查询参数编码无效")
}

/// Decodes a field encoded in percent notation. Invalid bytes are rejected, and input errors are corrected using alternative characters instead of masking them.
fn strict_percent_decode(value: &str, error: &'static str) -> AppResult<String> {
    percent_decode_str(value)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| AppError::invalid(error))
}

/// Unique query values have been extracted; any duplicate entries have been rejected in strict_query_pairs.
fn query_value(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

/// Convert the required fields of the Kerminal URL into target drafts. By default, the system retains the authentication prompt process during this process.
fn query_target(
    pairs: &[(String, String)],
    protocol: RemoteProtocol,
) -> AppResult<ExternalTargetDraft> {
    let host = query_value(pairs, "host").ok_or_else(|| AppError::invalid("外部链接缺少 host"))?;
    let username = query_value(pairs, "user").or_else(|| query_value(pairs, "username"));
    if query_value(pairs, "user").is_some() && query_value(pairs, "username").is_some() {
        return Err(AppError::invalid("外部链接不能同时指定 user 和 username"));
    }
    let username = username
        .map(|value| validated_username(&value))
        .transpose()?;
    let port = query_value(pairs, "port")
        .map(|value| parse_port(&value))
        .transpose()?
        .unwrap_or(DEFAULT_SSH_PORT);
    Ok(ExternalTargetDraft {
        protocol,
        host: validated_host(&host)?,
        port,
        username,
        jump_hosts: Vec::new(),
    })
}

/// Implement an allowlist for each query field to prevent ignored authentication and local path parameters that are not implemented.
fn ensure_allowed_keys(pairs: &[(String, String)], allowed: &[&str]) -> AppResult<()> {
    if pairs
        .iter()
        .any(|(key, _)| !allowed.contains(&key.as_str()))
    {
        Err(AppError::invalid("外部链接包含不支持的参数"))
    } else {
        Ok(())
    }
}

/// It supports the same syntax as OpenSSH and PuTTY, namely host[:port] and user@host.
fn parse_user_host_port(value: &str) -> AppResult<(Option<String>, String, Option<u16>)> {
    let (username, hostport) = value
        .rsplit_once('@')
        .map_or((None, value), |(user, host)| (Some(user.to_owned()), host));
    let username = username.map(|user| validated_username(&user)).transpose()?;
    if let Some(bracketed) = hostport.strip_prefix('[') {
        let close = bracketed
            .find(']')
            .ok_or_else(|| AppError::invalid("IPv6 目标格式无效"))?;
        let host = &bracketed[..close];
        host.parse::<Ipv6Addr>()
            .map_err(|_| AppError::invalid("IPv6 目标格式无效"))?;
        let suffix = &bracketed[close + 1..];
        let port = if suffix.is_empty() {
            None
        } else {
            Some(parse_port(
                suffix
                    .strip_prefix(':')
                    .ok_or_else(|| AppError::invalid("目标端口格式无效"))?,
            )?)
        };
        return Ok((username, host.to_owned(), port));
    }
    if hostport.matches(':').count() > 1 {
        return Err(AppError::invalid("IPv6 目标必须使用方括号"));
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((host, port)) => (host, Some(parse_port(port)?)),
        None => (hostport, None),
    };
    Ok((username, validated_host(host)?, port))
}

/// Interpret the jump servers listed in OpenSSH-J as an ordered identity chain at the application layer.
fn parse_jump_chain(value: &str) -> AppResult<Vec<ExternalJumpHostDraft>> {
    let mut jumps = Vec::new();
    for item in value.split(',') {
        if item.trim().is_empty() {
            return Err(AppError::invalid("跳板链包含空目标"));
        }
        let (username, host, port) = parse_user_host_port(item)?;
        jumps.push(ExternalJumpHostDraft {
            host,
            port: port.unwrap_or(DEFAULT_SSH_PORT),
            username,
        });
    }
    if jumps.len() > 8 {
        return Err(AppError::invalid("跳板链超过支持上限"));
    }
    Ok(jumps)
}

/// Verify that the remote path is an absolute path and contains no control characters. This ensures that the client does not misinterpret relative paths as actual command parameters.
fn validate_remote_path(path: &str) -> AppResult<()> {
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return Err(AppError::invalid("SFTP 远端路径必须是无控制字符的绝对路径"));
    }
    Ok(())
}

/// Exclude inline secrets and key envelopes; regular SSH JSON fields are checked by a separate allowlist parser.
///
/// @author kongweiguang
fn reject_secret_arguments(arguments: &[String]) -> AppResult<()> {
    for argument in arguments {
        let normalized = argument
            .split_once('=')
            .map_or(argument.as_str(), |(name, _)| name)
            .to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "-pw"
                | "-pwfile"
                | "--password"
                | "--passphrase"
                | "--key-passphrase"
                | "-passphrase"
                | "/password"
                | "/passphrase"
                | "--external-key-json"
                | "--password-file"
                | "--key-passphrase-file"
        ) || argument.to_ascii_lowercase().starts_with("-pw")
            || argument.to_ascii_lowercase().starts_with("b64%3e%3e")
            || argument.to_ascii_lowercase().starts_with("b64>>")
        {
            return Err(AppError::invalid("外部启动不能携带密码、口令或私钥信封"));
        }
        if (normalized == "-pw" || normalized == "/password") && argument.contains('=') {
            return Err(AppError::invalid("外部启动不能携带密码"));
        }
    }
    Ok(())
}

/// When matching options based on parameter names, case sensitivity is ignored. However, values are not mistaken for actual options.
fn has_named_option(arguments: &[String], options: &[&str]) -> bool {
    arguments.iter().any(|argument| {
        let name = argument
            .split_once('=')
            .map_or(argument.as_str(), |(key, _)| key);
        options
            .iter()
            .any(|option| name.eq_ignore_ascii_case(option))
    })
}

/// The host key pin has been exited from the connection admission process; the old script may still
/// transmit values. The system will consume the next available option and issue an alarm, but it
/// will not verify, save, or interrupt the process due to missing values. The connection will
/// continue to use the unified automatic trust policy. The next option is only considered as a
/// “separate value” candidate: empty strings, URLs starting with `-`/`/`, and those ending with
/// `sftp://`/`ssh://` are all considered subsequent options or targets and should not be confused
/// with other options. The log only records the name of the option and whether there is a value,
/// and never copies the original pin value.
///
/// @author kongweiguang
fn ignore_removed_host_key_pin(
    arguments: &[String],
    index: &mut usize,
    inline: Option<&str>,
    name: &str,
) {
    let has_value = if let Some(value) = inline {
        *index += 1;
        !value.trim().is_empty()
    } else {
        match arguments.get(*index + 1) {
            // An empty string is treated as a missing value. However, it needs to be accounted for in the loop logic, so that it doesn’t cause issues when used as an illegal positional parameter.
            Some(value) if value.is_empty() => {
                *index += 2;
                false
            }
            Some(value) if is_removed_host_key_value_candidate(value) => {
                *index += 2;
                true
            }
            _ => {
                *index += 1;
                false
            }
        }
    };
    match has_value {
        true => tracing::warn!(
            option = name,
            value_present = true,
            "忽略已移除的 SSH host key pin；连接将自动信任并尽力记录主机密钥"
        ),
        false => tracing::warn!(
            option = name,
            value_present = false,
            "忽略缺少值的 SSH host key pin；连接将自动信任并尽力记录主机密钥"
        ),
    }
}

/// The independent PIN value must not be a path prefix, option name, or next connection URL. The PIN value itself does not require further explanation.
///
/// @author kongweiguang
fn is_removed_host_key_value_candidate(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.starts_with('/')
        && !starts_with_scheme(value, "sftp://")
        && !starts_with_scheme(value, "ssh://")
}

/// Remove an optional parameter from a position. The `--name=value` format is supported, and empty values are not allowed.
fn take_option_value(
    arguments: &[String],
    index: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> AppResult<String> {
    let value = if let Some(value) = inline {
        *index += 1;
        value.to_owned()
    } else {
        plain_next_value(arguments, index, name)?
    };
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(AppError::invalid("外部启动参数值无效"));
    }
    Ok(value)
}

/// Obtain the short-form value of the parameter. When parameters are concatenated within the same element, no additional resources will be consumed.
fn next_option_value(
    arguments: &[String],
    index: &mut usize,
    attached: Option<&str>,
    name: &str,
) -> AppResult<String> {
    let value = if let Some(value) = attached {
        *index += 1;
        value.to_owned()
    } else {
        plain_next_value(arguments, index, name)?
    };
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(AppError::invalid("外部启动参数值无效"));
    }
    Ok(value)
}

/// Get the next parameter and move the cursor forward. Missing values are not allowed, and no other options can be used as values.
fn plain_next_value(arguments: &[String], index: &mut usize, option: &str) -> AppResult<String> {
    let value = arguments
        .get(*index + 1)
        .filter(|value| !value.is_empty() && !value.starts_with('-'))
        .ok_or_else(|| {
            let _ = option;
            AppError::invalid("外部启动选项缺少参数值")
        })?
        .clone();
    *index += 2;
    Ok(value)
}

/// Limit the port to a value other than 0. This prevents any conflicts with the default port value and ensures that the connection port is properly configured.
fn parse_port(value: &str) -> AppResult<u16> {
    let port = value
        .parse::<u16>()
        .map_err(|_| AppError::invalid("外部连接端口无效"))?;
    if port == 0 {
        return Err(AppError::invalid("外部连接端口无效"));
    }
    Ok(port)
}

/// Hosts containing blank characters, control characters, or URI delimiters are rejected. Only valid IPv6 addresses are allowed for use in identity normalization purposes.
fn validated_host(host: &str) -> AppResult<String> {
    let host = host.trim();
    if host.is_empty()
        || host.len() > 253
        || host.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '/' | '\\' | '?' | '#' | '@')
        })
    {
        return Err(AppError::invalid("外部连接主机名无效"));
    }
    Ok(host.to_owned())
}

/// The username should retain its case sensitivity, and empty values as well as characters that could cause conflicts with other characters should be rejected. This ensures that the “exact saved lookup” mechanism can accurately replicate the semantics of previous identities.
fn validated_username(username: &str) -> AppResult<String> {
    let username = username.trim();
    if username.is_empty() || username.chars().any(char::is_control) {
        return Err(AppError::invalid("外部连接用户名无效"));
    }
    Ok(username.to_owned())
}

/// The display name is an external input. The length is limited, and special characters are not allowed to prevent any potential contamination of the window title or system notifications.
fn validated_display_name(value: &str) -> AppResult<String> {
    if value.len() > 160 || value.chars().any(char::is_control) {
        return Err(AppError::invalid("外部连接显示名无效"));
    }
    Ok(value.to_owned())
}

/// The private key path is only retained for this specific execution request. It isn’t expanded, written into any configurations, nor displayed in the debug output.
fn nonempty_path(value: &str) -> AppResult<PathBuf> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(AppError::invalid("外部私钥路径无效"));
    }
    Ok(PathBuf::from(value))
}

/// Only the executable file name of the command is extracted. This method is compatible with Windows paths, and does not depend on the path semantics of the current operating system.
fn executable_name(value: &str) -> String {
    value
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(value)
        .to_ascii_lowercase()
}

/// When identifying a scheme prefix, case-insensitivity is used to avoid discrepancies in URL formatting that could lead to confusion in source identification or security verification processes.
fn starts_with_scheme(value: &str, scheme: &str) -> bool {
    value
        .get(..scheme.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
}

/// The `--option=value` has been removed. The values of regular options will still be consumed by the caller using the cursor.
fn split_long_option(value: &str) -> (&str, Option<&str>) {
    value
        .split_once('=')
        .map_or((value, None), |(name, value)| (name, Some(value)))
}

/// Compact options like `-p22` in OpenSSH style have been separated out. Unknown long options will not be truncated, ensuring that they can still be properly recognized.
fn split_short_option(value: &str) -> (&str, Option<&str>) {
    if value.starts_with("--") || value.len() <= 2 {
        (value, None)
    } else {
        match (value.get(..2), value.get(2..)) {
            (Some(name), Some(attached)) => (name, Some(attached)),
            _ => (value, None),
        }
    }
}

/// Identify the finite true values of the query Boolean expressions. All other values are considered “off”, and thus do not trigger any implicit functions.
fn truthy(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// By default, SFTP is not enabled. Only when there is an explicit URL field or saved preferences, can subsequent actions be enabled.
///
/// @author kongweiguang
fn request(
    source: ExternalLaunchSource,
    target: ExternalTargetDraft,
    intent: ExternalLaunchIntent,
    display_name: Option<String>,
    identity_file: Option<PathBuf>,
) -> ExternalLaunchRequest {
    ExternalLaunchRequest {
        source,
        target,
        intent,
        display_name: display_name.filter(|value| !value.trim().is_empty()),
        identity_file,
        open_sftp_after_connect: false,
    }
}
