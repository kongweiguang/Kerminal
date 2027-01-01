//! Fragment text preparation: Direct variable substitution, as well as retaining the managed shell escape entries.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, HashMap};

use kerminal_domain::{
    commands::{
        SnippetCatalogItem, SnippetContextBindingKind, SnippetDefinition, SnippetScope,
        SnippetVariable, SnippetVariableKind, SnippetVariableRenderStrategy,
    },
    connections::RemoteShellDialect,
    identity::SessionId,
    sessions::{SessionInfo, SessionTarget},
};
use regex::Regex;

use super::{AppError, AppResult, CommandsService};

/// The renderer only supports approved POSIX shell and PowerShell single-parameter escape rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnippetRenderDialect {
    Posix,
    Fish,
    PowerShell,
}

impl SnippetRenderDialect {
    /// Only accepts shell dialects that have been confirmed during runtime. This prevents the use of the SSH protocol or unknown shells as POSIX interfaces.
    ///
    /// @author kongweiguang
    pub fn from_trusted_shell(dialect: RemoteShellDialect) -> AppResult<Self> {
        match dialect {
            RemoteShellDialect::Posix => Ok(Self::Posix),
            RemoteShellDialect::Fish => Ok(Self::Fish),
            RemoteShellDialect::PowerShell => Ok(Self::PowerShell),
            RemoteShellDialect::Unknown => Err(AppError::capability_not_supported(
                "当前 shell 未提供安全的命令片段转义规则",
            )),
        }
    }
}

/// Determine whether the preview results include secrets entered by the user. The caller can then decide whether to prohibit writes to the history and telemetry database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnippetRenderResult {
    pub command: String,
    pub sensitive: bool,
}

/// Send the variable that is replaced by its name directly. Placeholders that are unknown or not provided remain unchanged to avoid rewriting incomplete templates into other commands.
///
/// This path deliberately does not infer the target platform, shell, scope, or variable type, nor
/// does it perform shell quoting. The caller is responsible for sending the results to the terminal
/// selected by the user. The spacing around the placeholder names is consistent with that of the
/// main element; no further checks are performed on the replacement values to avoid triggering
/// recursive expansion due to curly braces in the user's values.
///
/// @author kongweiguang
pub fn direct_snippet_command(
    definition: &SnippetDefinition,
    values: &BTreeMap<String, String>,
) -> SnippetRenderResult {
    let mut command = String::with_capacity(definition.command.len());
    let mut remaining = definition.command.as_str();
    let mut sensitive = false;

    while let Some(open) = remaining.find("{{") {
        command.push_str(&remaining[..open]);
        let after_open = &remaining[open + 2..];
        let Some(close) = after_open.find("}}") else {
            command.push_str(&remaining[open..]);
            remaining = "";
            break;
        };

        let placeholder_end = open + 2 + close + 2;
        let placeholder = &remaining[open..placeholder_end];
        let name = after_open[..close].trim();
        let variable = definition
            .variables
            .iter()
            .find(|variable| variable.name == name);
        let replacement = variable.and_then(|variable| {
            values
                .get(&variable.name)
                .or(variable.default_value.as_ref())
                .map(|value| {
                    sensitive |= variable.sensitive || variable.kind == SnippetVariableKind::Secret;
                    value.as_str()
                })
        });

        if let Some(replacement) = replacement {
            command.push_str(replacement);
        } else {
            command.push_str(placeholder);
        }
        remaining = &remaining[placeholder_end..];
    }
    command.push_str(remaining);

    SnippetRenderResult { command, sensitive }
}

/// The same direct replacement logic is applied to directory entries. The platform and shell metadata are merely for display purposes only; they do not affect the decision regarding whether a message can be sent or not.
///
/// @author kongweiguang
pub fn direct_snippet_catalog_command(
    item: &SnippetCatalogItem,
    values: &BTreeMap<String, String>,
) -> SnippetRenderResult {
    let definition = super::snippet_catalog::definition_from_catalog_item(item);
    let mut rendered = direct_snippet_command(&definition, values);
    rendered.sensitive |= item.sensitive;
    rendered
}

impl CommandsService {
    /// Read the user's segments and render them locally. The variable values only remain in memory and are constrained by domain policies.
    pub async fn render_user_snippet(
        &self,
        snippet_id: String,
        values: BTreeMap<String, String>,
        dialect: SnippetRenderDialect,
    ) -> AppResult<SnippetRenderResult> {
        let definition = self
            .get_user_snippet(snippet_id)
            .await?
            .ok_or_else(|| AppError::not_found("用户命令片段不存在"))?;
        render_snippet_definition(&definition, &values, dialect)
    }

    /// Use a clear session-based verification mechanism for the scope of the fragment. Read the confirmed dialect from the session runtime. Do not use SSH type to infer the shell.
    pub async fn render_snippet_for_session(
        &self,
        snippet_id: String,
        session_id: SessionId,
        values: BTreeMap<String, String>,
    ) -> AppResult<SnippetRenderResult> {
        let definition = self
            .get_user_snippet(snippet_id)
            .await?
            .ok_or_else(|| AppError::not_found("用户命令片段不存在"))?;
        let session = self.session_info(session_id).await?;
        validate_snippet_session(&definition, &session)?;
        let dialect = self.trusted_render_dialect(&session).await?;
        render_snippet_definition(&definition, &values, dialect)
    }

    /// Render the built-in definitions of read-only catalogs; reuse the same validation scope at the application layer to prevent the UI from bypassing domain boundaries.
    pub async fn render_definition_for_session(
        &self,
        definition: SnippetDefinition,
        session_id: SessionId,
        values: BTreeMap<String, String>,
    ) -> AppResult<SnippetRenderResult> {
        let session = self.session_info(session_id).await?;
        validate_snippet_session(&definition, &session)?;
        let dialect = self.trusted_render_dialect(&session).await?;
        render_snippet_definition(&definition, &values, dialect)
    }

    /// Before filling in or executing the segments, it is necessary to verify the actual runtime owner and generation. This prevents the old session ID from being reattached to the reconnection instance.
    ///
    /// @author kongweiguang
    pub async fn render_snippet_for_binding(
        &self,
        definition: &SnippetDefinition,
        binding: &crate::sessions::UiSessionBinding,
        values: &BTreeMap<String, String>,
    ) -> AppResult<SnippetRenderResult> {
        let session = self.session_info(binding.session_id.clone()).await?;
        if session.lifecycle != kerminal_domain::sessions::SessionLifecycle::Running
            || session.owner != binding.owner
        {
            return Err(AppError::conflict("片段目标会话已变化或已关闭"));
        }
        validate_snippet_session(definition, &session)?;
        let context = self
            .sessions
            .terminal_command_context(binding.session_id.clone())
            .await?;
        if context.session_id != binding.session_id
            || context.owner != binding.owner
            || context.session_generation != binding.session_generation
        {
            return Err(AppError::conflict("片段目标会话代次已变化"));
        }
        let dialect = SnippetRenderDialect::from_trusted_shell(context.shell_dialect)?;
        render_snippet_definition(definition, values, dialect)
    }

    /// Only the dialect information from the runtime context is used. If the metadata is missing or unknown, the command will be rejected to avoid possible errors in references.
    ///
    /// @author kongweiguang
    async fn trusted_render_dialect(
        &self,
        session: &SessionInfo,
    ) -> AppResult<SnippetRenderDialect> {
        let context = self
            .sessions
            .terminal_command_context(session.session_id.clone())
            .await?;
        if context.session_id != session.session_id || context.owner != session.owner {
            return Err(AppError::conflict("片段目标会话状态已变化"));
        }
        SnippetRenderDialect::from_trusted_shell(context.shell_dialect)
    }
}

/// Check the Local/SSH scope and reject any workspace or host-group bindings that cannot be proven from the current session.
fn validate_snippet_session(
    definition: &SnippetDefinition,
    session: &SessionInfo,
) -> AppResult<()> {
    let host_id = match &session.target {
        SessionTarget::Local(_) => {
            if definition.scope == SnippetScope::Ssh {
                return Err(AppError::conflict("命令片段不适用于本地终端"));
            }
            None
        }
        SessionTarget::Ssh(target) => {
            if definition.scope == SnippetScope::Local {
                return Err(AppError::conflict("命令片段不适用于 SSH 终端"));
            }
            Some(target.host_id.as_str())
        }
        SessionTarget::Telnet(_) | SessionTarget::Serial(_) => {
            if definition.scope != SnippetScope::Any {
                return Err(AppError::conflict("命令片段不适用于当前终端协议"));
            }
            None
        }
        SessionTarget::Container(target) => {
            if definition.scope != SnippetScope::Any {
                return Err(AppError::conflict("命令片段不适用于当前终端协议"));
            }
            target.host_id.as_ref().map(|host_id| host_id.as_str())
        }
    };
    for binding in &definition.context_bindings {
        let matches = match binding.kind {
            SnippetContextBindingKind::Global => true,
            SnippetContextBindingKind::Host => {
                host_id.is_some_and(|id| binding.target_id.as_deref() == Some(id))
            }
            SnippetContextBindingKind::Workspace | SnippetContextBindingKind::HostGroup => false,
        };
        if !matches {
            return Err(AppError::conflict("命令片段上下文绑定与当前会话不匹配"));
        }
    }
    Ok(())
}

/// Replace the double curly brace template with the value obtained from the type verification. Any missing or extra variables will result in an error during execution.
pub fn render_snippet_definition(
    definition: &SnippetDefinition,
    values: &BTreeMap<String, String>,
    dialect: SnippetRenderDialect,
) -> AppResult<SnippetRenderResult> {
    definition
        .validate()
        .map_err(|_| AppError::invalid("命令片段定义未通过校验"))?;
    let known_names = definition
        .variables
        .iter()
        .map(|variable| variable.name.as_str())
        .collect::<std::collections::HashSet<_>>();
    if values
        .keys()
        .any(|name| !known_names.contains(name.as_str()))
    {
        return Err(AppError::invalid("命令片段包含未声明变量输入"));
    }

    let mut resolved = HashMap::with_capacity(definition.variables.len());
    let mut sensitive = false;
    for variable in &definition.variables {
        let value = values
            .get(&variable.name)
            .or(variable.default_value.as_ref())
            .cloned()
            .unwrap_or_default();
        if variable.required && value.is_empty() {
            return Err(AppError::invalid("命令片段缺少必填变量"));
        }
        if value.is_empty() && !variable.required {
            let rendered = match variable.render_strategy {
                SnippetVariableRenderStrategy::ValidatedRaw => String::new(),
                SnippetVariableRenderStrategy::ShellArg
                | SnippetVariableRenderStrategy::Literal => quote_shell_argument(&value, dialect),
            };
            sensitive |= variable.sensitive || variable.kind == SnippetVariableKind::Secret;
            resolved.insert(variable.name.as_str(), rendered);
            continue;
        }
        validate_variable_value(variable, &value)?;
        let rendered = match variable.render_strategy {
            SnippetVariableRenderStrategy::ValidatedRaw => value,
            SnippetVariableRenderStrategy::ShellArg | SnippetVariableRenderStrategy::Literal => {
                quote_shell_argument(&value, dialect)
            }
        };
        sensitive |= variable.sensitive || variable.kind == SnippetVariableKind::Secret;
        resolved.insert(variable.name.as_str(), rendered);
    }

    let placeholders = Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_]*)\}\}")
        .map_err(|_| AppError::infrastructure("片段占位符解析器不可用"))?;
    let mut rendered = String::with_capacity(definition.command.len());
    let mut last_end = 0;
    for captures in placeholders.captures_iter(&definition.command) {
        let Some(matched) = captures.get(0) else {
            return Err(AppError::invalid("命令片段占位符不完整"));
        };
        let Some(name) = captures.get(1).map(|value| value.as_str()) else {
            return Err(AppError::invalid("命令片段占位符不完整"));
        };
        rendered.push_str(&definition.command[last_end..matched.start()]);
        let replacement = resolved
            .get(name)
            .ok_or_else(|| AppError::invalid("命令片段引用了未知变量"))?;
        rendered.push_str(replacement);
        last_end = matched.end();
    }
    rendered.push_str(&definition.command[last_end..]);
    if rendered.chars().count() > 16_000 {
        return Err(AppError::invalid("渲染后的命令超过长度限制"));
    }
    Ok(SnippetRenderResult {
        command: rendered,
        sensitive,
    })
}

/// Implementing dual validation for variable types and optional regular expressions helps prevent the template from interpreting suspicious text as shell syntax.
fn validate_variable_value(variable: &SnippetVariable, value: &str) -> AppResult<()> {
    if value.chars().count() > 4_000 || value.chars().any(char::is_control) {
        return Err(AppError::invalid("命令片段变量包含过长或控制字符"));
    }
    let type_valid = match variable.kind {
        SnippetVariableKind::Text | SnippetVariableKind::Path | SnippetVariableKind::Secret => true,
        SnippetVariableKind::Port => value.parse::<u16>().is_ok_and(|port| port > 0),
        SnippetVariableKind::Integer => value.parse::<i64>().is_ok(),
        SnippetVariableKind::Host => {
            !value.is_empty()
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':'))
        }
        SnippetVariableKind::Url => value.split_once("://").is_some_and(|(scheme, rest)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
                && !rest.is_empty()
                && !rest.chars().any(char::is_whitespace)
        }),
        SnippetVariableKind::Service | SnippetVariableKind::Container => {
            !value.is_empty()
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        }
        SnippetVariableKind::Enum => variable.suggestions.iter().any(|item| item == value),
        SnippetVariableKind::Raw => value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '.' | '/' | ':' | '@' | '+' | ',' | '=' | '-')
        }),
    };
    if !type_valid {
        return Err(AppError::invalid("命令片段变量不符合类型约束"));
    }
    if let Some(pattern) = variable.validation.as_deref() {
        let expression = Regex::new(&format!("^(?:{pattern})$"))
            .map_err(|_| AppError::invalid("命令片段变量校验规则无效"))?;
        if !expression.is_match(value) {
            return Err(AppError::invalid("命令片段变量未通过校验"));
        }
    }
    if variable.render_strategy == SnippetVariableRenderStrategy::ValidatedRaw
        && !value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '.' | '/' | ':' | '@' | '+' | ',' | '=' | '-')
        })
    {
        return Err(AppError::invalid("原样变量包含不允许的 shell 字符"));
    }
    Ok(())
}

/// Use the appropriate single quotes in the shell syntax to enclose parameters, thereby preventing spaces, quotes, and other formatting elements in the variables from being executed.
fn quote_shell_argument(value: &str, dialect: SnippetRenderDialect) -> String {
    match dialect {
        SnippetRenderDialect::Posix => format!("'{}'", value.replace('\'', "'\\''")),
        SnippetRenderDialect::Fish => {
            let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
            format!("'{escaped}'")
        }
        SnippetRenderDialect::PowerShell => format!("'{}'", value.replace('\'', "''")),
    }
}
