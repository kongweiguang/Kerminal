//! 内置关键词高亮模板库与导入规划。
//!
//! 预设在导入时一次性实例化为普通用户规则，不向设置 Schema 增加内置分组、
//! 覆盖项或运行期合并层。导入规划保持纯函数语义，统一处理去重、顺序、容量
//! 原子性与幂等结果；持久化与撤销继续复用现有规则事务。
//!
//! @author kongweiguang

use std::collections::HashSet;

use uuid::Uuid;

use super::settings::{
    MAX_KEYWORD_HIGHLIGHT_RULES, TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule,
    TerminalKeywordHighlightStyle, TerminalKeywordTriggerAction,
};

/// 预设分组稳定标识；分组名称属于界面文案，不进入持久化配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeywordHighlightPresetGroupId {
    LogLevels,
    FailureMessages,
    HttpErrors,
}

impl KeywordHighlightPresetGroupId {
    /// 稳定小写键，供日志与跨模块标识使用，不依赖本地化名称。
    pub const fn key(self) -> &'static str {
        match self {
            Self::LogLevels => "log_levels",
            Self::FailureMessages => "failure_messages",
            Self::HttpErrors => "http_errors",
        }
    }
}

/// 模板备注写入语言；用户持久化规则只保留当前语言单语说明，避免中英混排。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordHighlightPresetLanguage {
    ZhCn,
    EnUs,
}

/// 单条内置模板；不保存规则 ID 与运行时状态，每次导入时生成新的用户规则身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeywordHighlightPresetRule {
    pub pattern: &'static str,
    pub match_mode: TerminalKeywordHighlightMatchMode,
    pub case_sensitive: bool,
    pub note_zh: &'static str,
    pub note_en: &'static str,
    pub style: TerminalKeywordHighlightStyle,
}

impl KeywordHighlightPresetRule {
    /// 判断用户已有规则是否与模板语义相同：只比较模式、匹配方式和大小写。
    /// 颜色、备注、通知动作、启用状态、ID 与顺序均保留用户既有配置，避免重复导入覆盖。
    pub fn matches_identity(&self, rule: &TerminalKeywordHighlightRule) -> bool {
        rule.pattern == self.pattern
            && rule.match_mode == self.match_mode
            && rule.case_sensitive == self.case_sensitive
    }

    /// 按指定界面语言返回单语备注；导入后即为普通规则文本，可继续由用户编辑。
    pub const fn note(self, language: KeywordHighlightPresetLanguage) -> &'static str {
        match language {
            KeywordHighlightPresetLanguage::ZhCn => self.note_zh,
            KeywordHighlightPresetLanguage::EnUs => self.note_en,
        }
    }

    /// 将模板实例化为普通用户规则；ID 由应用层生成并避开已有身份。
    fn instantiate(
        self,
        used_ids: &mut HashSet<String>,
        language: KeywordHighlightPresetLanguage,
    ) -> TerminalKeywordHighlightRule {
        let id = loop {
            let id = Uuid::new_v4().to_string();
            if used_ids.insert(id.clone()) {
                break id;
            }
        };
        TerminalKeywordHighlightRule {
            id,
            enabled: true,
            pattern: self.pattern.to_owned(),
            match_mode: self.match_mode,
            case_sensitive: self.case_sensitive,
            note: self.note(language).to_owned(),
            style: self.style,
            custom_colors: None,
            trigger_action: TerminalKeywordTriggerAction::None,
        }
    }
}

/// 一个可一键导入的内置分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeywordHighlightPresetGroup {
    pub id: KeywordHighlightPresetGroupId,
    pub rules: &'static [KeywordHighlightPresetRule],
}

impl KeywordHighlightPresetGroup {
    /// 分组内预设总条数，供菜单进度和说明使用。
    pub const fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// 按语义三元组计算尚未存在的规则数；不生成新 ID，可用于菜单渲染。
    pub fn missing_rule_count(&self, existing: &[TerminalKeywordHighlightRule]) -> usize {
        self.rules
            .iter()
            .filter(|preset| !existing.iter().any(|rule| preset.matches_identity(rule)))
            .count()
    }

    /// 该组是否已全部存在于现有规则中。
    pub fn is_fully_applied(&self, existing: &[TerminalKeywordHighlightRule]) -> bool {
        self.missing_rule_count(existing) == 0
    }

    /// 以纯函数规划导入：先去重，再按全量上限原子校验，最后按组内顺序追加。
    pub fn plan_import(
        &self,
        existing: &[TerminalKeywordHighlightRule],
    ) -> KeywordHighlightPresetImportPlan {
        plan_keyword_highlight_preset_import(existing, self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeywordHighlightPresetImportOutcome {
    /// 至少有一条新规则，且全部可追加到现有规则之后。
    Imported,
    /// 该组所有规则已按语义存在，新增 0 条，不产生写入。
    AlreadyPresent,
    /// 去重后的新增条数超过剩余容量；整批拒绝，不返回部分导入结果。
    CapacityExceeded { available: usize, required: usize },
}

/// 导入规划结果；`rules` 仅在 `Imported` 时是完整的新规则列表，其余情况保持现有规则不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordHighlightPresetImportPlan {
    pub group: KeywordHighlightPresetGroupId,
    pub rules: Vec<TerminalKeywordHighlightRule>,
    pub added_rules: Vec<TerminalKeywordHighlightRule>,
    pub skipped: usize,
    pub outcome: KeywordHighlightPresetImportOutcome,
}

impl KeywordHighlightPresetImportPlan {
    /// 去重后实际新增条数；容量判断与界面反馈均读取同一结果。
    pub fn added(&self) -> usize {
        self.added_rules.len()
    }
}

const LOG_LEVEL_RULES: [KeywordHighlightPresetRule; 4] = [
    KeywordHighlightPresetRule {
        pattern: "ERROR",
        match_mode: TerminalKeywordHighlightMatchMode::WholeWord,
        case_sensitive: true,
        note_zh: "日志级别：ERROR",
        note_en: "Log level: ERROR",
        style: TerminalKeywordHighlightStyle::Red,
    },
    KeywordHighlightPresetRule {
        pattern: "FATAL",
        match_mode: TerminalKeywordHighlightMatchMode::WholeWord,
        case_sensitive: true,
        note_zh: "日志级别：FATAL",
        note_en: "Log level: FATAL",
        style: TerminalKeywordHighlightStyle::Red,
    },
    KeywordHighlightPresetRule {
        pattern: "WARN",
        match_mode: TerminalKeywordHighlightMatchMode::WholeWord,
        case_sensitive: true,
        note_zh: "日志级别：WARN",
        note_en: "Log level: WARN",
        style: TerminalKeywordHighlightStyle::Orange,
    },
    KeywordHighlightPresetRule {
        pattern: "WARNING",
        match_mode: TerminalKeywordHighlightMatchMode::WholeWord,
        case_sensitive: true,
        note_zh: "日志级别：WARNING",
        note_en: "Log level: WARNING",
        style: TerminalKeywordHighlightStyle::Orange,
    },
];

const FAILURE_MESSAGE_RULES: [KeywordHighlightPresetRule; 3] = [
    KeywordHighlightPresetRule {
        pattern: "Permission denied",
        match_mode: TerminalKeywordHighlightMatchMode::Literal,
        case_sensitive: false,
        note_zh: "故障信息：权限被拒绝",
        note_en: "Failure: permission denied",
        style: TerminalKeywordHighlightStyle::Red,
    },
    KeywordHighlightPresetRule {
        pattern: "Connection refused",
        match_mode: TerminalKeywordHighlightMatchMode::Literal,
        case_sensitive: false,
        note_zh: "故障信息：连接被拒绝",
        note_en: "Failure: connection refused",
        style: TerminalKeywordHighlightStyle::Red,
    },
    KeywordHighlightPresetRule {
        pattern: "Connection timed out",
        match_mode: TerminalKeywordHighlightMatchMode::Literal,
        case_sensitive: false,
        note_zh: "故障信息：连接超时",
        note_en: "Failure: connection timed out",
        style: TerminalKeywordHighlightStyle::Orange,
    },
];

const HTTP_ERROR_RULES: [KeywordHighlightPresetRule; 2] = [
    KeywordHighlightPresetRule {
        pattern: r#"\bHTTP/[0-9.]+["]?\s+4[0-9]{2}\b"#,
        match_mode: TerminalKeywordHighlightMatchMode::Regex,
        case_sensitive: true,
        note_zh: "HTTP 客户端错误（4xx）",
        note_en: "HTTP client error (4xx)",
        style: TerminalKeywordHighlightStyle::Orange,
    },
    KeywordHighlightPresetRule {
        pattern: r#"\bHTTP/[0-9.]+["]?\s+5[0-9]{2}\b"#,
        match_mode: TerminalKeywordHighlightMatchMode::Regex,
        case_sensitive: true,
        note_zh: "HTTP 服务端错误（5xx）",
        note_en: "HTTP server error (5xx)",
        style: TerminalKeywordHighlightStyle::Red,
    },
];

const LOG_LEVEL_GROUP: KeywordHighlightPresetGroup = KeywordHighlightPresetGroup {
    id: KeywordHighlightPresetGroupId::LogLevels,
    rules: &LOG_LEVEL_RULES,
};
const FAILURE_MESSAGE_GROUP: KeywordHighlightPresetGroup = KeywordHighlightPresetGroup {
    id: KeywordHighlightPresetGroupId::FailureMessages,
    rules: &FAILURE_MESSAGE_RULES,
};
const HTTP_ERROR_GROUP: KeywordHighlightPresetGroup = KeywordHighlightPresetGroup {
    id: KeywordHighlightPresetGroupId::HttpErrors,
    rules: &HTTP_ERROR_RULES,
};

/// 首批 9 条低误报精选规则，全部仅高亮不触发额外动作；数组顺序是唯一展示顺序来源。
pub const KEYWORD_HIGHLIGHT_PRESET_GROUPS: [KeywordHighlightPresetGroup; 3] =
    [LOG_LEVEL_GROUP, FAILURE_MESSAGE_GROUP, HTTP_ERROR_GROUP];

/// 返回固定顺序的内置分组快照，界面直接遍历同一来源。
pub fn keyword_highlight_preset_groups() -> &'static [KeywordHighlightPresetGroup] {
    &KEYWORD_HIGHLIGHT_PRESET_GROUPS
}

/// 按稳定分组 ID 穷举查找内置模板，避免未知分支伪装成无写入成功。
pub fn keyword_highlight_preset_group(
    id: KeywordHighlightPresetGroupId,
) -> &'static KeywordHighlightPresetGroup {
    match id {
        KeywordHighlightPresetGroupId::LogLevels => &LOG_LEVEL_GROUP,
        KeywordHighlightPresetGroupId::FailureMessages => &FAILURE_MESSAGE_GROUP,
        KeywordHighlightPresetGroupId::HttpErrors => &HTTP_ERROR_GROUP,
    }
}

/// 纯函数导入规划：保留已有规则的对象与顺序，仅将缺失预设以新 UUID 追加在末尾。
///
/// 去重按 `(pattern, match_mode, case_sensitive)` 语义判定，已有同义规则时跳过，
/// 完全保留用户样式、备注、通知动作、启用状态与位置。容量校验在去重后对整批
/// 新增条数执行，剩余容量不足时整批拒绝并返回可用与需求条数，避免半批写入。
pub fn plan_keyword_highlight_preset_import(
    existing: &[TerminalKeywordHighlightRule],
    group_id: KeywordHighlightPresetGroupId,
) -> KeywordHighlightPresetImportPlan {
    plan_keyword_highlight_preset_import_localized(
        existing,
        group_id,
        KeywordHighlightPresetLanguage::ZhCn,
    )
}

/// 与默认规划共用同一去重/容量逻辑，仅按调用方语言写入单语规则备注。
pub fn plan_keyword_highlight_preset_import_localized(
    existing: &[TerminalKeywordHighlightRule],
    group_id: KeywordHighlightPresetGroupId,
    language: KeywordHighlightPresetLanguage,
) -> KeywordHighlightPresetImportPlan {
    let group = keyword_highlight_preset_group(group_id);
    let mut used_ids = existing
        .iter()
        .map(|rule| rule.id.clone())
        .collect::<HashSet<_>>();
    let mut added_rules = Vec::new();
    let mut skipped = 0;
    for preset in group.rules {
        if existing.iter().any(|rule| preset.matches_identity(rule))
            || added_rules
                .iter()
                .any(|rule: &TerminalKeywordHighlightRule| preset.matches_identity(rule))
        {
            skipped += 1;
            continue;
        }
        added_rules.push(preset.instantiate(&mut used_ids, language));
    }

    if added_rules.is_empty() {
        return KeywordHighlightPresetImportPlan {
            group: group_id,
            rules: existing.to_vec(),
            added_rules,
            skipped,
            outcome: KeywordHighlightPresetImportOutcome::AlreadyPresent,
        };
    }

    let available = MAX_KEYWORD_HIGHLIGHT_RULES.saturating_sub(existing.len());
    let required = added_rules.len();
    if required > available {
        return KeywordHighlightPresetImportPlan {
            group: group_id,
            rules: existing.to_vec(),
            added_rules: Vec::new(),
            skipped,
            outcome: KeywordHighlightPresetImportOutcome::CapacityExceeded {
                available,
                required,
            },
        };
    }

    let mut rules = Vec::with_capacity(existing.len() + added_rules.len());
    rules.extend_from_slice(existing);
    rules.extend(added_rules.iter().cloned());
    KeywordHighlightPresetImportPlan {
        group: group_id,
        rules,
        added_rules,
        skipped,
        outcome: KeywordHighlightPresetImportOutcome::Imported,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/builtin_keyword_highlights.rs"]
mod preset_tests;
