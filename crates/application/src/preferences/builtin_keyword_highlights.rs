//! There is also a built-in library of highlighter templates for keywords, along with tools for importing and planning purposes.
//!
//! The rules are instantiated as ordinary users during the import process, without adding any
//! built-in groups, override items, or merge layers during runtime. The import planning maintains
//! pure functional semantics, handling deduplication, order, capacity, atomicity, and idempotent
//! results uniformly. Persistence and undo operations continue to reuse existing rule transactions.
//!
//! @author kongweiguang

use std::collections::HashSet;

use uuid::Uuid;

use super::settings::{
    MAX_KEYWORD_HIGHLIGHT_RULES, TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule,
    TerminalKeywordHighlightStyle, TerminalKeywordTriggerAction,
};

/// Preset group stability identifier; the group names are part of the interface text and do not undergo persistent configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeywordHighlightPresetGroupId {
    LogLevels,
    FailureMessages,
    HttpErrors,
}

impl KeywordHighlightPresetGroupId {
    /// Stabilizes lowercase keys, useful for logging and cross-module identification purposes. Does not depend on localized names.
    pub const fn key(self) -> &'static str {
        match self {
            Self::LogLevels => "log_levels",
            Self::FailureMessages => "failure_messages",
            Self::HttpErrors => "http_errors",
        }
    }
}

/// Language used for template notes; the user's persistence rules only retain descriptions in the current language, to avoid mixing Chinese and English in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordHighlightPresetLanguage {
    ZhCn,
    EnUs,
}

/// It’s a single built-in template. The rule IDs and runtime status are not saved. Each time it’s imported, a new user-specific rule is generated.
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
    /// Determine whether the user’s existing rules have the same semantics as the template rules.
    /// Only patterns, matching methods, and case sensitivity will be compared. Colors, notes,
    /// notification actions, activation status, IDs, and order numbers will remain unchanged from
    /// the user’s current configuration, to avoid duplicate imports and overwriting of settings.
    pub fn matches_identity(&self, rule: &TerminalKeywordHighlightRule) -> bool {
        rule.pattern == self.pattern
            && rule.match_mode == self.match_mode
            && rule.case_sensitive == self.case_sensitive
    }

    /// Return to the multilingual notes section based on the specified interface language. After import, it will become regular rule text, which can be further edited by users.
    pub const fn note(self, language: KeywordHighlightPresetLanguage) -> &'static str {
        match language {
            KeywordHighlightPresetLanguage::ZhCn => self.note_zh,
            KeywordHighlightPresetLanguage::EnUs => self.note_en,
        }
    }

    /// Instantiate the template as a regular user rule. The ID is generated at the application layer, and must be unique and not match any existing identities.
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

/// It’s a built-in group that can be imported with one click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeywordHighlightPresetGroup {
    pub id: KeywordHighlightPresetGroupId,
    pub rules: &'static [KeywordHighlightPresetRule],
}

impl KeywordHighlightPresetGroup {
    /// There is a preset total number of items within each group, which is used for indicating the progress and providing instructions during the menu navigation.
    pub const fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Count the number of rules that do not exist based on semantic triples; no new IDs are generated, which can be used for menu rendering.
    pub fn missing_rule_count(&self, existing: &[TerminalKeywordHighlightRule]) -> usize {
        self.rules
            .iter()
            .filter(|preset| !existing.iter().any(|rule| preset.matches_identity(rule)))
            .count()
    }

    /// Does this group actually exist in all of the existing rules?
    pub fn is_fully_applied(&self, existing: &[TerminalKeywordHighlightRule]) -> bool {
        self.missing_rule_count(existing) == 0
    }

    /// Import using pure function-based methods: First, remove duplicates. Then, perform atomic verification based on the maximum allowed values. Finally, append the elements in order within each group.
    pub fn plan_import(
        &self,
        existing: &[TerminalKeywordHighlightRule],
    ) -> KeywordHighlightPresetImportPlan {
        plan_keyword_highlight_preset_import(existing, self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeywordHighlightPresetImportOutcome {
    /// There is at least one new rule, and all of them can be appended to the existing rules.
    Imported,
    /// All rules in this group are organized according to semantic principles. There are 0 new rules added, and no writes are required.
    AlreadyPresent,
    /// The number of unique entries after deduplication exceeds the remaining capacity. Therefore, the entire batch is rejected, and no partial import results are returned.
    CapacityExceeded { available: usize, required: usize },
}

/// Imported planning results: `rules` represents a complete list of new rules, which is only applicable when `Imported` is true. In other cases, the existing rules remain unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordHighlightPresetImportPlan {
    pub group: KeywordHighlightPresetGroupId,
    pub rules: Vec<TerminalKeywordHighlightRule>,
    pub added_rules: Vec<TerminalKeywordHighlightRule>,
    pub skipped: usize,
    pub outcome: KeywordHighlightPresetImportOutcome,
}

impl KeywordHighlightPresetImportPlan {
    /// The actual number of new entries after deduplication; both capacity assessment and interface feedback provide the same results.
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

/// The first batch of 9 rules for reducing false positives. All these rules only highlight the problematic entries, without triggering any additional actions. The order in which the rules are displayed is determined by their array sequence.
pub const KEYWORD_HIGHLIGHT_PRESET_GROUPS: [KeywordHighlightPresetGroup; 3] =
    [LOG_LEVEL_GROUP, FAILURE_MESSAGE_GROUP, HTTP_ERROR_GROUP];

/// Return snapshots of predefined groups in a fixed order. The interface directly iterates through snapshots from the same source.
pub fn keyword_highlight_preset_groups() -> &'static [KeywordHighlightPresetGroup] {
    &KEYWORD_HIGHLIGHT_PRESET_GROUPS
}

/// Iterate through all available built-in templates, sorting them by stable group IDs. This helps prevent unknown branches from being disguised as successfully written files.
pub fn keyword_highlight_preset_group(
    id: KeywordHighlightPresetGroupId,
) -> &'static KeywordHighlightPresetGroup {
    match id {
        KeywordHighlightPresetGroupId::LogLevels => &LOG_LEVEL_GROUP,
        KeywordHighlightPresetGroupId::FailureMessages => &FAILURE_MESSAGE_GROUP,
        KeywordHighlightPresetGroupId::HttpErrors => &HTTP_ERROR_GROUP,
    }
}

/// Pure function import scheme: Preserves the existing rules and order of objects. Only the missing entries are added at the end, using new UUIDs for identification.
///
/// Duplication is determined based on `(pattern, match_mode, case_sensitive)` semantics. If there
/// are already rules governing the same data, duplication will be skipped. Users’ styles, remarks,
/// notification actions, activation status, and location will remain intact. Capacity verification
/// is performed after deduplication, and if the remaining capacity is insufficient, requests for
/// that batch will be rejected, and only the necessary number of items will be accepted. This
/// prevents the writing of half-baked data.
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

/// It shares the same deduplication/capacity logic as the default plan. Note: Rules for single-language content are only written in the language of the caller.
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
