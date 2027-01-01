//! Use cases for previewing, masking and exporting old JSON v1 segments, as well as restoring them in bulk.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    io::{self, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use kerminal_domain::commands::{
    SnippetCatalogItem, SnippetCatalogListRequest, SnippetCatalogOrigin, SnippetContextBinding,
    SnippetContextBindingKind, SnippetDefaultAction, SnippetDefinition, SnippetRisk, SnippetScope,
    SnippetVariable, SnippetVariableKind, SnippetVariableRenderStrategy,
};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use super::{
    AppError, AppResult, CommandsService, MAX_SNIPPET_TRANSFER_BYTES, MAX_SNIPPET_TRANSFER_ITEMS,
    SnippetRepository,
};

/// The storage system receives a complete list of definitions at once, and is responsible for handling operations such as journaling, sequential addition, and atomic submission of files using the CreateNew function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnippetImportBatchRequest {
    pub batch_id: String,
    pub definitions: Vec<SnippetDefinition>,
}

/// The identity of the submitted file has been confirmed. Its order of execution matches that of the selected projects in this batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnippetImportReceipt {
    pub batch_id: String,
    pub imported_ids: Vec<String>,
}

/// Only those submission results that can be verified will be returned. Unknown results must be investigated first; no automatic replay of file writes is allowed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnippetImportBatchState {
    NotCommitted,
    Committed(SnippetImportReceipt),
    OutcomeUnknown,
}

/// The preview only shows candidates that pass the structure and domain validation checks. The defined IDs have been created, and the source identities are no longer used for export.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnippetImportCandidate {
    pub source_index: usize,
    pub definition: SnippetDefinition,
    pub title_conflicts: bool,
}

/// The preview of the imported security diagnostics does not display the actual commands, variable values, or any errors that occur during parsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnippetImportIssue {
    pub source_index: Option<usize>,
    pub message: String,
}

/// The preview also retains information about both valid and invalid entries. Users can choose to confirm only the valid options.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnippetImportPreview {
    pub candidates: Vec<SnippetImportCandidate>,
    pub issues: Vec<SnippetImportIssue>,
}

/// Reads the user directory to generate JSON v1-compatible files. Does not export built-in items, running values, favorites, or usage statistics.
/// @author kongweiguang
pub async fn export_user_snippets_json(repository: &dyn SnippetRepository) -> AppResult<String> {
    let items = list_all_user_snippets(repository).await?;
    if items.len() > MAX_SNIPPET_TRANSFER_ITEMS {
        return Err(AppError::invalid("片段导出超过单批 1,000 条限制"));
    }
    let snippets = items.iter().map(export_candidate).collect::<Vec<_>>();
    let document = SnippetTransferDocument {
        schema_version: 1,
        exported_at: utc_timestamp(),
        snippets,
    };
    let bytes = serialize_bounded_json(
        &document,
        true,
        "片段导出超过 32 MiB 限制",
        "命令片段导出序列化失败",
    )?;
    String::from_utf8(bytes).map_err(|_| AppError::infrastructure("命令片段导出编码失败"))
}

impl CommandsService {
    /// Parse the old JSON v1 format only, generate new IDs, and compare them with the actual user directories. The preview process does not involve any writing to the file.
    pub async fn preview_snippet_import(&self, source: &str) -> AppResult<SnippetImportPreview> {
        let existing = list_all_user_snippets(self.snippets.as_ref()).await?;
        Ok(preview_document(source, &existing))
    }

    /// After reviewing the selected definitions, the same dedicated journal is used for submission. Failed or unknown submissions will not be retried at the application level, one by one.
    pub async fn import_snippet_batch(
        &self,
        request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        validate_batch_request(&request)?;
        self.snippets.commit_import_batch(request).await
    }

    /// For imports with unknown write results, only the journal status should be read-back to avoid creating the same files repeatedly.
    pub async fn snippet_import_batch_status(
        &self,
        batch_id: String,
    ) -> AppResult<SnippetImportBatchState> {
        validate_batch_id(&batch_id)?;
        self.snippets.import_batch_status(batch_id).await
    }

    /// The exported file only contains the segments related to the current user. All sensitive variables are set to default values, and any recommended values are removed from the JSON structure according to JSON v1 standards.
    pub async fn export_user_snippets(&self) -> AppResult<String> {
        export_user_snippets_json(self.snippets.as_ref()).await
    }
}

/// For exporting and previewing conflicts, it’s necessary to have access to the entire user directory. For regular pages, smaller-sized pagination options can still be requested.
async fn list_all_user_snippets(
    repository: &dyn SnippetRepository,
) -> AppResult<Vec<SnippetCatalogItem>> {
    repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::User),
            limit: None,
            ..SnippetCatalogListRequest::default()
        })
        .await
}

/// Parses legacy JSON v1 format. Invalid entries are rejected line by line, ensuring that only valid entries can be imported as valid definitions.
/// @author kongweiguang
fn preview_document(source: &str, existing: &[SnippetCatalogItem]) -> SnippetImportPreview {
    if source.len() > MAX_SNIPPET_TRANSFER_BYTES {
        return invalid_document("导入文件超过 32 MiB 限制");
    }
    let root: Value = match serde_json::from_str(source) {
        Ok(value) => value,
        Err(_) => return invalid_document("导入文件不是有效 JSON"),
    };
    let Some(object) = root.as_object() else {
        return invalid_document("导入文件版本或结构不受支持");
    };
    if object.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
        return invalid_document("导入文件版本或结构不受支持");
    }
    let Some(rows) = object.get("snippets").and_then(Value::as_array) else {
        return invalid_document("导入文件版本或结构不受支持");
    };
    if rows.len() > MAX_SNIPPET_TRANSFER_ITEMS {
        return invalid_document("单次最多导入 1,000 个片段");
    }

    let mut preview = SnippetImportPreview::default();
    let mut titles = existing
        .iter()
        .map(|item| normalize_title(&item.title))
        .collect::<HashSet<_>>();
    for (index, row) in rows.iter().enumerate() {
        match parse_candidate(row, index) {
            Ok(definition) => {
                let title_conflicts = !titles.insert(normalize_title(&definition.title));
                preview.candidates.push(SnippetImportCandidate {
                    source_index: index,
                    definition,
                    title_conflicts,
                });
            }
            Err(message) => preview.issues.push(SnippetImportIssue {
                source_index: Some(index),
                message: message.to_owned(),
            }),
        }
    }
    preview
}

/// When comparing directory titles, all letters are treated as lowercase. Leading and trailing characters, as well as consecutive spaces, are also folded into one line. This prevents issues caused by differences in formatting alone, which could lead to confusion regarding the proper handling of duplicate names.
fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Verified the old transfer candidate and generated a new user ID. The original ID will not be accepted as a writable identity.
fn parse_candidate(value: &Value, source_index: usize) -> Result<SnippetDefinition, &'static str> {
    let Some(object) = value.as_object() else {
        return Err("不是对象");
    };
    let title = text(object.get("title"));
    let command = text(object.get("command"));
    if title.is_empty() || command.is_empty() {
        return Err("标题和命令不能为空");
    }
    if contains_sensitive_literal(&command) {
        return Err("命令包含疑似明文凭据");
    }
    let scope = match object.get("scope").and_then(Value::as_str) {
        Some("any") => SnippetScope::Any,
        Some("local") => SnippetScope::Local,
        Some("ssh") => SnippetScope::Ssh,
        _ => return Err("作用域无效"),
    };
    let risk = match object.get("risk").and_then(Value::as_str) {
        Some("inspect") => SnippetRisk::Inspect,
        Some("change") => SnippetRisk::Change,
        Some("destructive") => SnippetRisk::Destructive,
        Some("unknown") => SnippetRisk::Unknown,
        _ => return Err("风险类型无效"),
    };
    let default_action = match object.get("defaultAction").and_then(Value::as_str) {
        Some("insert") => SnippetDefaultAction::Insert,
        Some("run") => SnippetDefaultAction::Run,
        _ => return Err("默认动作无效"),
    };
    let variables = parse_variables(object.get("variables"))?;
    let context_bindings = parse_context_bindings(object.get("contextBindings"))?;
    let tags = object
        .get("tags")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .take(12)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let definition = SnippetDefinition {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        command,
        description: Some(text(object.get("description"))),
        tags,
        // The storage adapter will add the imported items to the end of the directory during batch locking, while maintaining the order of the requests.
        sort_order: source_index as i64,
        scope,
        category: Some(or_default_text(object.get("category"), "custom")),
        risk,
        default_action,
        variables,
        context_bindings,
        derived_from: optional_text(object.get("derivedFrom")),
    };
    definition
        .validate()
        .map_err(|_| "片段字段、变量或模板占位符未通过校验")?;
    Ok(definition)
}

/// It maintains the behavior of retaining the default empty variable array used in the old frontend. At the same time, it strictly verifies the types and security values of variables that contain content.
fn parse_variables(value: Option<&Value>) -> Result<Vec<SnippetVariable>, &'static str> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    rows.iter().map(parse_variable).collect()
}

/// Parse each variable individually to prevent incomplete transfer fields from being accepted as valid input during execution.
fn parse_variable(value: &Value) -> Result<SnippetVariable, &'static str> {
    let Some(object) = value.as_object() else {
        return Err("变量定义无效或包含敏感默认值");
    };
    let kind = match object.get("kind").and_then(Value::as_str) {
        Some("text") => SnippetVariableKind::Text,
        Some("path") => SnippetVariableKind::Path,
        Some("port") => SnippetVariableKind::Port,
        Some("integer") => SnippetVariableKind::Integer,
        Some("host") => SnippetVariableKind::Host,
        Some("url") => SnippetVariableKind::Url,
        Some("service") => SnippetVariableKind::Service,
        Some("container") => SnippetVariableKind::Container,
        Some("enum") => SnippetVariableKind::Enum,
        Some("secret") => SnippetVariableKind::Secret,
        Some("raw") => SnippetVariableKind::Raw,
        _ => return Err("变量定义无效或包含敏感默认值"),
    };
    let render_strategy = match object.get("renderStrategy").and_then(Value::as_str) {
        Some("shellArg") => SnippetVariableRenderStrategy::ShellArg,
        Some("validatedRaw") => SnippetVariableRenderStrategy::ValidatedRaw,
        Some("literal") => SnippetVariableRenderStrategy::Literal,
        _ => return Err("变量定义无效或包含敏感默认值"),
    };
    let suggestions = object
        .get("suggestions")
        .and_then(Value::as_array)
        .filter(|items| items.iter().all(Value::is_string))
        .ok_or("变量定义无效或包含敏感默认值")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let default_value = optional_raw_text(object.get("defaultValue"))?;
    let sensitive = object
        .get("sensitive")
        .and_then(Value::as_bool)
        .ok_or("变量定义无效或包含敏感默认值")?;
    let variable = SnippetVariable {
        name: text(object.get("name")),
        label: text(object.get("label")),
        description: text(object.get("description")),
        kind,
        required: object
            .get("required")
            .and_then(Value::as_bool)
            .ok_or("变量定义无效或包含敏感默认值")?,
        default_value,
        suggestions,
        validation: optional_raw_text(object.get("validation"))?,
        render_strategy,
        sensitive,
    };
    if (kind == SnippetVariableKind::Secret || sensitive)
        && (variable
            .default_value
            .as_deref()
            .is_some_and(|value| !value.is_empty())
            || !variable.suggestions.is_empty())
    {
        return Err("变量定义无效或包含敏感默认值");
    }
    Ok(variable)
}

/// When arrays are bound, compatibility with the old JSON v1 format for null values is ensured. For bound elements, the types must be supported by the system.
fn parse_context_bindings(
    value: Option<&Value>,
) -> Result<Vec<SnippetContextBinding>, &'static str> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    rows.iter()
        .map(|row| {
            let Some(object) = row.as_object() else {
                return Err("上下文绑定无效");
            };
            let kind = match object.get("kind").and_then(Value::as_str) {
                Some("global") => SnippetContextBindingKind::Global,
                Some("workspace") => SnippetContextBindingKind::Workspace,
                Some("host") => SnippetContextBindingKind::Host,
                Some("hostGroup") => SnippetContextBindingKind::HostGroup,
                _ => return Err("上下文绑定无效"),
            };
            let target_id = optional_raw_text(object.get("targetId"))?;
            Ok(SnippetContextBinding { kind, target_id })
        })
        .collect()
}

/// The data defined by the selected users will be written into the JSON v1 structure. All default values and recommended values for sensitive variables will also be cleared.
/// @author kongweiguang
fn export_candidate(item: &SnippetCatalogItem) -> SnippetTransferCandidate {
    let variables = item
        .variables
        .iter()
        .map(|variable| {
            let sensitive = variable.kind == SnippetVariableKind::Secret || variable.sensitive;
            SnippetTransferVariable {
                name: variable.name.clone(),
                label: variable.label.clone(),
                description: variable.description.clone(),
                kind: variable.kind,
                required: variable.required,
                // In the old JSON v1 format, sensitive fields are omitted, and all fields have a default value of “default”. For ordinary fields, the value “null” is still used as the default value.
                default_value: (!sensitive).then(|| variable.default_value.clone()),
                suggestions: if sensitive {
                    Vec::new()
                } else {
                    variable.suggestions.clone()
                },
                validation: variable.validation.clone(),
                render_strategy: variable.render_strategy,
                sensitive: variable.sensitive,
            }
        })
        .collect();
    SnippetTransferCandidate {
        title: item.title.clone(),
        command: item.template.clone(),
        description: item.description.clone(),
        tags: item.tags.clone(),
        scope: item.scope,
        category: item.category.clone(),
        risk: item.risk,
        default_action: item.default_action,
        variables,
        context_bindings: item.context_bindings.clone(),
        derived_from: item.derived_from.clone(),
    }
}

/// Re-verify the identities, quantities, unique IDs, and sensitive information of the imported candidates. This helps prevent the UI DTOs from being directly forged.
/// @author kongweiguang
fn validate_batch_request(request: &SnippetImportBatchRequest) -> AppResult<()> {
    validate_batch_id(&request.batch_id)?;
    if request.definitions.is_empty() || request.definitions.len() > MAX_SNIPPET_TRANSFER_ITEMS {
        return Err(AppError::invalid("导入片段数量无效"));
    }
    let mut ids = HashSet::with_capacity(request.definitions.len());
    for definition in &request.definitions {
        if !ids.insert(definition.id.as_str()) {
            return Err(AppError::invalid("导入片段标识重复"));
        }
        validate_transfer_definition(definition)?;
    }
    let _ = serialize_bounded_json(
        &request.definitions,
        false,
        "片段导入批次超过 32 MiB 限制",
        "命令片段批次序列化失败",
    )?;
    Ok(())
}

/// Only batch IDs that are short in length and contain no path or control characters are accepted. This ensures that the journal key does not overlap with the file name boundary.
fn validate_batch_id(batch_id: &str) -> AppResult<()> {
    if batch_id.is_empty()
        || batch_id.chars().count() > 160
        || batch_id
            .chars()
            .any(|value| value.is_control() || matches!(value, '/' | '\\'))
    {
        return Err(AppError::invalid("片段导入批次标识无效"));
    }
    Ok(())
}

/// Before writing the file, we again reject any sensitive data or invalid templates. This ensures that the preview results don’t become the only criterion for security verification.
fn validate_transfer_definition(definition: &SnippetDefinition) -> AppResult<()> {
    definition
        .validate()
        .map_err(|_| AppError::invalid("导入片段未通过定义校验"))?;
    if contains_sensitive_literal(&definition.command) {
        return Err(AppError::invalid("导入片段命令包含疑似明文凭据"));
    }
    if definition.id.trim().is_empty()
        || definition.id.chars().count() > 160
        || definition
            .id
            .chars()
            .any(|value| value.is_control() || matches!(value, '/' | '\\'))
    {
        return Err(AppError::invalid("导入片段标识无效"));
    }
    Ok(())
}

/// Uses the same set of credential-based rules as the old JSON v1 format. However, errors are only reported for specific categories, without providing additional details about the exact violations that occurred.
fn contains_sensitive_literal(command: &str) -> bool {
    let command = command.replace("{{ ", "{{").replace(" }}", "}}");
    static PRIVATE_KEY: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)-----BEGIN [A-Z ]*PRIVATE KEY-----").expect("固定私钥扫描表达式必须可编译")
    });
    static BEARER: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#"(?i)\bBearer\s+([^\s'";]{8,})"#).expect("固定 bearer 扫描表达式必须可编译")
    });
    static ASSIGNMENT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#"(?i)\b(password|passwd|token|api[_-]?key|secret|key[_-]?passphrase)\s*[:=]\s*([^\s'";,]{4,})"#)
            .expect("固定凭据赋值扫描表达式必须可编译")
    });
    static PROVIDER_TOKEN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"\b(?:sk|ghp|github_pat|xox[baprs])[-_][A-Za-z0-9_-]{12,}\b")
            .expect("固定服务令牌扫描表达式必须可编译")
    });
    let placeholders =
        Regex::new(r"\{\{\s*[A-Za-z][A-Za-z0-9_]*\s*\}\}").expect("固定模板变量表达式必须可编译");
    let scrubbed = placeholders.replace_all(&command, "[variable]");
    PRIVATE_KEY.is_match(&scrubbed)
        || BEARER
            .captures(&scrubbed)
            .and_then(|captures| captures.get(1))
            .is_some_and(|token| token.as_str() != "[variable]")
        || ASSIGNMENT
            .captures(&scrubbed)
            .and_then(|captures| captures.get(2))
            .is_some_and(|value| value.as_str() != "[variable]")
        || PROVIDER_TOKEN.is_match(&scrubbed)
}

/// Cancel the preview issue with structural errors as having no source content, so that the UI can maintain a process for selecting files that are cancelable.
fn invalid_document(message: &str) -> SnippetImportPreview {
    SnippetImportPreview {
        candidates: Vec::new(),
        issues: vec![SnippetImportIssue {
            source_index: None,
            message: message.to_owned(),
        }],
    }
}

/// Output JSON v1 candidate fields identical to those in the old frontend version. No source IDs or directory statistics are disclosed.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnippetTransferDocument {
    schema_version: u32,
    exported_at: String,
    snippets: Vec<SnippetTransferCandidate>,
}

/// The transmission candidate does not carry any information about storage IDs, favorite status, or usage data.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnippetTransferCandidate {
    title: String,
    command: String,
    description: String,
    tags: Vec<String>,
    scope: SnippetScope,
    category: String,
    risk: SnippetRisk,
    default_action: SnippetDefaultAction,
    variables: Vec<SnippetTransferVariable>,
    context_bindings: Vec<SnippetContextBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    derived_from: Option<String>,
}

/// In JSON v1, nested options are used for exporting projections. Sensitive fields are omitted, and both normal null values and default values are also ignored.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnippetTransferVariable {
    name: String,
    label: String,
    description: String,
    kind: SnippetVariableKind,
    required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_value: Option<Option<String>>,
    suggestions: Vec<String>,
    validation: Option<String>,
    render_strategy: SnippetVariableRenderStrategy,
    sensitive: bool,
}

/// Limit the number of bytes that can be serialized as JSON, thereby avoiding the need to generate extremely large strings before checking for exceeding the maximum size limit.
/// @author kongweiguang
fn serialize_bounded_json<T: Serialize>(
    value: &T,
    pretty: bool,
    too_large: &'static str,
    serialization_error: &'static str,
) -> AppResult<Vec<u8>> {
    let mut writer = BoundedJsonWriter::new(MAX_SNIPPET_TRANSFER_BYTES);
    let result = if pretty {
        serde_json::to_writer_pretty(&mut writer, value)
    } else {
        serde_json::to_writer(&mut writer, value)
    };
    if result.is_err() {
        return if writer.exceeded {
            Err(AppError::invalid(too_large))
        } else {
            Err(AppError::infrastructure(serialization_error))
        };
    }
    Ok(writer.bytes)
}

/// Collect JSON data based on the specified serialization byte budget. If the limit is exceeded, writing will be immediately stopped, without generating a partial file.
struct BoundedJsonWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
    exceeded: bool,
}

impl BoundedJsonWriter {
    /// Start with a small capacity, and apply a uniform budget for each write operation. This ensures that the initial allocation is not determined by the size of the directory.
    /// @author kongweiguang
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(4 * 1024),
            max_bytes,
            exceeded: false,
        }
    }
}

impl Write for BoundedJsonWriter {
    /// Only when the entire write block fits within the budget will an additional copy be created. If serialization fails, the caller will discard the temporary buffer.
    /// @author kongweiguang
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.max_bytes.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snippet JSON byte budget exceeded",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    /// The memory writer does not have any external buffers pending submission. It is recommended to stick to the standard Write contract.
    /// @author kongweiguang
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The old UI would ignore any top-level extensions that involve time-related information. However, this setting still outputs “ISO UTC `exportedAt`” to ensure compatibility with the file’s appearance.
fn utc_timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.000Z")
}

/// Use the 400-year cycle of the Gregorian calendar to convert Unix day numbers into actual dates. This prevents any operational dependencies arising from optional time formats during export.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// When reading string fields, only the metadata is displayed; the default values of variables are retained as they were originally defined.
fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

/// For categories that continue from the old importer, use `custom` for missing or empty strings.
fn or_default_text(value: Option<&Value>, default: &str) -> String {
    let value = text(value);
    if value.is_empty() {
        default.to_owned()
    } else {
        value
    }
}

/// When optional metadata is missing or not in string format, it will be ignored according to the old transfer semantics.
fn optional_text(value: Option<&Value>) -> Option<String> {
    let value = text(value);
    (!value.is_empty()).then_some(value)
}

/// Variable values are not subjected to trimming. However, non-string fields are rejected to prevent any silent changes to users’ preset values.
fn optional_raw_text(value: Option<&Value>) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        _ => Err("变量定义无效或包含敏感默认值"),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/snippet_transfer.rs"]
mod tests;
