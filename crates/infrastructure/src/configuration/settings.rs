//! settings.toml 的磁盘 DTO、解码与保留式 patch。
//!
//! @author kongweiguang

use kerminal_application::preferences::{
    AgentLauncherSettings, AppColorScheme, BackgroundFit, DesktopNotificationSettings,
    ExternalLaunchSettings, InterfaceDensity, InterfaceLanguage, KeybindingPreference,
    SettingsSnapshot, SftpPerformanceSettings, TerminalSettings, ThemeMode, ToolRailSettings,
    WorkbenchLayoutSettings,
};
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

use kerminal_application::{AppError, AppResult};

mod patch;

/// 磁盘 DTO 固定旧版 appearance 嵌套结构，避免应用投影改变文件 schema。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct SettingsDocument {
    theme_mode: ThemeMode,
    interface_density: InterfaceDensity,
    appearance: AppearanceSettings,
    terminal: TerminalSettings,
    keybindings: Vec<KeybindingPreference>,
    desktop_notifications: DesktopNotificationSettings,
    external_launch: ExternalLaunchSettings,
    mcp: kerminal_application::preferences::settings::McpSettings,
    /// 顶层 camelCase 键 `pluginCatalogUrl`；空串表示官方默认来源。
    plugin_catalog_url: String,
    agent_launcher: AgentLauncherSettings,
    sftp: SftpPerformanceSettings,
    tool_rail: ToolRailSettings,
    workbench_layout: WorkbenchLayoutSettings,
}

/// appearance 表承载语言、背景与透明度设置，字段名沿用旧 TOML 契约。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct AppearanceSettings {
    color_scheme: AppColorScheme,
    interface_language: InterfaceLanguage,
    background_enabled: bool,
    background_fit: BackgroundFit,
    background_image_path: String,
    background_opacity: u8,
    window_opacity: u8,
}

impl Default for SettingsDocument {
    /// 缺省磁盘字段映射自应用默认值，首次读取不因此创建或改写文件。
    fn default() -> Self {
        Self::from_snapshot(SettingsSnapshot::default())
    }
}

impl SettingsDocument {
    /// 将应用投影转换为兼容磁盘 DTO，显式把扁平 appearance 字段放回子表。
    ///
    /// @author kongweiguang
    fn from_snapshot(settings: SettingsSnapshot) -> Self {
        Self {
            theme_mode: settings.theme_mode,
            interface_density: settings.interface_density,
            appearance: AppearanceSettings {
                color_scheme: settings.app_color_scheme,
                interface_language: settings.interface_language,
                background_enabled: settings.background_enabled,
                background_fit: settings.background_fit,
                background_image_path: settings.background_image_path,
                background_opacity: settings.background_opacity,
                window_opacity: settings.window_opacity,
            },
            terminal: settings.terminal,
            keybindings: settings.keybindings,
            desktop_notifications: settings.desktop_notifications,
            external_launch: settings.external_launch,
            mcp: settings.mcp,
            plugin_catalog_url: settings.plugin_catalog_url,
            agent_launcher: settings.agent_launcher,
            sftp: settings.sftp,
            tool_rail: settings.tool_rail,
            workbench_layout: settings.workbench_layout,
        }
    }

    /// 将磁盘层级转换成 application 快照，不把文件表结构传给用例或 UI。
    ///
    /// @author kongweiguang
    fn into_snapshot(self) -> SettingsSnapshot {
        SettingsSnapshot {
            theme_mode: self.theme_mode,
            app_color_scheme: self.appearance.color_scheme,
            interface_language: self.appearance.interface_language,
            interface_density: self.interface_density,
            background_enabled: self.appearance.background_enabled,
            background_fit: self.appearance.background_fit,
            background_image_path: self.appearance.background_image_path,
            background_opacity: self.appearance.background_opacity,
            window_opacity: self.appearance.window_opacity,
            terminal: self.terminal,
            keybindings: self.keybindings,
            desktop_notifications: self.desktop_notifications,
            external_launch: self.external_launch,
            mcp: self.mcp,
            plugin_catalog_url: self.plugin_catalog_url,
            agent_launcher: self.agent_launcher,
            sftp: self.sftp,
            tool_rail: self.tool_rail,
            workbench_layout: self.workbench_layout,
        }
    }
}

/// 在基础设施边界读取旧文件结构；未知键由 TOML 解析器忽略并由原文仓储保留。
pub(super) fn decode_settings(source: &str) -> Result<SettingsSnapshot, toml::de::Error> {
    let document = toml::from_str::<toml::Value>(source)?;
    let legacy_color_scheme_missing = document
        .get("terminal")
        .and_then(toml::Value::as_table)
        .is_some_and(|terminal| {
            !terminal.contains_key("colorScheme")
                && (terminal.contains_key("lightColorScheme")
                    || terminal.contains_key("darkColorScheme"))
        });
    let mut settings = document.try_into::<SettingsDocument>()?.into_snapshot();
    settings.terminal.legacy_color_scheme_missing = legacy_color_scheme_missing;
    Ok(settings)
}

/// 对原始 TOML 做注释和扩展字段保留式更新，仅在创建文件时初始化 schema 版本。
pub(super) fn patch_settings_document(
    source: Option<&str>,
    settings: &SettingsSnapshot,
) -> AppResult<String> {
    let mut document = match source {
        Some(source) => source
            .parse::<DocumentMut>()
            .map_err(|error| AppError::configuration_corrupt("设置").with_source(error))?,
        None => DocumentMut::new(),
    };
    if source.is_none() {
        document["schema_version"] = toml_edit::value(1);
    }
    // serde 的数组投影可能由数组表变为内联数组；先保留原行以便按 ID 归还扩展字段。
    let original_schemes = document
        .get("terminal")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|terminal| terminal.get("customColorSchemes"))
        .cloned();
    // serde 不序列化 None；必须显式删除旧引用，否则取消选择后再次读取会复活旧值。
    if settings.terminal.custom_color_scheme_id.is_none()
        && let Some(terminal) = document
            .get_mut("terminal")
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        terminal.remove("customColorSchemeId");
    }
    patch::apply_settings_snapshot(&mut document, settings)?;
    if let Some(original) = original_schemes
        && let Some(current) = document
            .get_mut("terminal")
            .and_then(toml_edit::Item::as_table_like_mut)
            .and_then(|terminal| terminal.get_mut("customColorSchemes"))
    {
        preserve_custom_scheme_extensions(&original, current);
    }
    Ok(document.to_string())
}

/// 按自定义色盘 ID 恢复原数组表或内联行，避免 serde 投影丢弃扩展字段。
///
/// @author kongweiguang
fn preserve_custom_scheme_extensions(original: &toml_edit::Item, current: &mut toml_edit::Item) {
    use toml_edit::{ArrayOfTables, Item, Value};

    if let (Some(old_rows), Some(new_rows)) = (
        original.as_array_of_tables(),
        current.as_value().and_then(Value::as_array),
    ) {
        if new_rows.is_empty() {
            return;
        }
        let mut merged = ArrayOfTables::new();
        for (index, value) in new_rows.iter().enumerate() {
            let Some(inline) = value.as_inline_table() else {
                return;
            };
            let incoming = inline.clone().into_table();
            let id = incoming.get("id").and_then(Item::as_str);
            let previous = old_rows
                .iter()
                .find(|row| row.get("id").and_then(Item::as_str).map(str::trim) == id);
            let mut row = previous.cloned().unwrap_or_else(|| incoming.clone());
            if previous.is_some() {
                for (key, item) in incoming.iter() {
                    let mut item = item.clone();
                    if let (Some(existing), Some(next)) =
                        (row.get(key).and_then(Item::as_value), item.as_value_mut())
                    {
                        preserve_palette_value(existing, next);
                    }
                    row.insert(key, item);
                }
            }
            // TOML 输出按文档位置排序；沿用目标槽位的位置，防止重排后回到旧顺序。
            let position = old_rows.get(index).and_then(toml_edit::Table::position);
            set_palette_table_position(&mut row, position);
            merged.push(row);
        }
        *current = Item::ArrayOfTables(merged);
        return;
    }

    let (Some(old_rows), Some(new_rows)) = (
        original.as_value().and_then(Value::as_array),
        current.as_value_mut().and_then(Value::as_array_mut),
    ) else {
        return;
    };
    for value in new_rows.iter_mut() {
        let Some(incoming) = value.as_inline_table() else {
            continue;
        };
        let id = incoming.get("id").and_then(Value::as_str);
        let previous = old_rows
            .iter()
            .filter_map(Value::as_inline_table)
            .find(|row| row.get("id").and_then(Value::as_str).map(str::trim) == id);
        let Some(previous) = previous else { continue };
        let mut merged = previous.clone();
        for (key, incoming) in incoming.iter() {
            let mut incoming = incoming.clone();
            if let Some(existing) = merged.get(key) {
                preserve_palette_value(existing, &mut incoming);
            }
            merged.insert(key, incoming);
        }
        *value = Value::InlineTable(merged);
    }
}

/// 将色盘及其嵌套扩展绑定到同一输出槽位，避免重排时子表落到另一条色盘下。
fn set_palette_table_position(table: &mut toml_edit::Table, position: Option<isize>) {
    table.set_position(position);
    for (_, item) in table.iter_mut() {
        if let Some(nested) = item.as_table_mut() {
            set_palette_table_position(nested, position);
        } else if let Some(rows) = item.as_array_of_tables_mut() {
            for nested in rows.iter_mut() {
                set_palette_table_position(nested, position);
            }
        }
    }
}

/// 更新已知值时复用原值及数组元素装饰，让注释随未变更的颜色保留。
fn preserve_palette_value(existing: &toml_edit::Value, incoming: &mut toml_edit::Value) {
    *incoming.decor_mut() = existing.decor().clone();
    if let (Some(old), Some(new)) = (existing.as_array(), incoming.as_array_mut()) {
        for value in new.iter_mut() {
            if let Some(previous) = old
                .iter()
                .find(|item| item.to_string() == value.to_string())
            {
                *value.decor_mut() = previous.decor().clone();
            }
        }
    }
}

/// 只把经过领域校验的投影写成嵌套磁盘表，避免 TOML patch 依赖应用 DTO 的 serde 形状。
fn serialize_settings_document(settings: &SettingsSnapshot) -> AppResult<DocumentMut> {
    toml_edit::ser::to_document(&SettingsDocument::from_snapshot(settings.clone()))
        .map_err(|error| AppError::configuration_corrupt("设置").with_source(error))
}

#[cfg(test)]
mod wp1b_tests {
    use super::*;
    use kerminal_application::preferences::settings::{
        CustomTerminalColorScheme, TerminalBellMode, TerminalColorScheme,
        TerminalKeywordTriggerAction,
    };

    /// 旧文件缺省所有新字段且含未知键时，读取、校验及写回仍保留旧数据。
    #[test]
    fn legacy_toml_defaults_and_unknown_fields_survive_patch() {
        let source = "schema_version = 1\n[terminal]\ncolorScheme = \"github\"\nfutureOption = \"keep\" # 用户注释\n";
        let snapshot = decode_settings(source)
            .expect("legacy settings")
            .validated()
            .expect("valid");
        assert_eq!(snapshot.terminal.bell_mode, TerminalBellMode::Visual);
        assert!(snapshot.terminal.osc52_clipboard_write);
        let updated = patch_settings_document(Some(source), &snapshot).expect("patch");
        assert!(updated.contains("futureOption = \"keep\" # 用户注释"));
        assert_eq!(
            decode_settings(&updated).expect("read back").terminal,
            snapshot.terminal
        );
        assert_eq!(
            updated.parse::<DocumentMut>().expect("document")["schema_version"].as_integer(),
            Some(1)
        );
    }

    /// 新字段和规则动作经过真实 TOML patch 双向读写，删除引用不能复活旧值。
    #[test]
    fn new_fields_roundtrip_and_clear_selected_palette() {
        let mut snapshot = SettingsSnapshot::default();
        snapshot.terminal.color_scheme = TerminalColorScheme::OneDark;
        snapshot.terminal.bell_mode = TerminalBellMode::Notification;
        snapshot.terminal.background_command_notify_seconds = 0;
        snapshot.terminal.osc52_clipboard_write = false;
        snapshot.terminal.confirm_multiline_paste = false;
        snapshot.terminal.font_ligatures = false;
        snapshot.terminal.minimum_contrast = 4.5;
        snapshot.terminal.font_fallbacks = vec!["Cascadia Code".to_owned(), "等宽".to_owned()];
        snapshot.terminal.custom_color_scheme_id = Some("custom".to_owned());
        snapshot.terminal.custom_color_schemes = vec![CustomTerminalColorScheme {
            id: "custom".to_owned(),
            name: "测试".to_owned(),
            foreground: "#ABCDEF".to_owned(),
            background: "#123456".to_owned(),
            cursor: "#000000".to_owned(),
            ansi: std::array::from_fn(|_| "#102030".to_owned()),
        }];
        let mut rule =
            kerminal_application::preferences::TerminalKeywordHighlightRule::new("error", "");
        rule.trigger_action = TerminalKeywordTriggerAction::TabBadge;
        snapshot.terminal.keyword_highlights.rules.push(rule);
        let snapshot = snapshot.validated().expect("valid");
        let text = patch_settings_document(None, &snapshot).expect("write");
        let restored = decode_settings(&text)
            .expect("read")
            .validated()
            .expect("valid");
        assert_eq!(restored.terminal, snapshot.terminal);
        let mut cleared = restored;
        cleared.terminal.custom_color_scheme_id = None;
        let text = patch_settings_document(Some(&text), &cleared).expect("clear");
        let restored = decode_settings(&text).expect("read cleared");
        assert_eq!(restored.terminal.custom_color_scheme_id, None);
        assert_eq!(
            restored.terminal.custom_color_schemes,
            cleared.terminal.custom_color_schemes
        );
    }

    /// 自定义色盘数组表使用稳定 ID 合并，外部扩展键和注释不因保存丢失。
    #[test]
    fn custom_palette_array_table_preserves_unknown_fields() {
        let colors = std::iter::repeat_n("\"#102030\"", 16)
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            "schema_version = 1\n[terminal]\ncustomColorSchemeId = \"custom\"\n[[terminal.customColorSchemes]]\nid = \"custom\"\nname = \"示例\"\nforeground = \"#123456\"\nbackground = \"#ABCDEF\"\ncursor = \"#000000\"\nansi = [{colors}]\nfutureOption = \"keep\" # 自定义扩展\n"
        );
        let snapshot = decode_settings(&source)
            .expect("read")
            .validated()
            .expect("valid");
        let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
        assert!(updated.contains("futureOption = \"keep\" # 自定义扩展"));
        assert_eq!(
            decode_settings(&updated).expect("read back").terminal,
            snapshot.terminal
        );
    }

    /// 规则和色盘可重排；扩展字段必须随 ID 走，而不是随原数组下标走。
    #[test]
    fn custom_palette_extensions_follow_reordered_ids() {
        let colors = std::iter::repeat_n("\"#102030\"", 16)
            .collect::<Vec<_>>()
            .join(", ");
        let row = |id: &str| {
            format!(
                "[[terminal.customColorSchemes]]\nid = \"{id}\"\nname = \"{id}\"\nforeground = \"#123456\"\nbackground = \"#ABCDEF\"\ncursor = \"#000000\"\nansi = [{colors}]\nfutureOption = \"{id}-extra\"\n[terminal.customColorSchemes.extra]\nowner = \"{id}\"\n"
            )
        };
        let source = format!(
            "schema_version = 1\n[terminal]\n{}{}",
            row("first"),
            row("second")
        );
        let mut snapshot = decode_settings(&source)
            .expect("read")
            .validated()
            .expect("valid");
        snapshot.terminal.custom_color_schemes.reverse();
        let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
        let document: toml::Value = toml::from_str(&updated).expect("read back");
        let rows = document["terminal"]["customColorSchemes"]
            .as_array()
            .expect("array");
        assert_eq!(rows[0]["id"].as_str(), Some("second"));
        assert_eq!(rows[0]["futureOption"].as_str(), Some("second-extra"));
        assert_eq!(rows[0]["extra"]["owner"].as_str(), Some("second"));
        assert_eq!(rows[1]["id"].as_str(), Some("first"));
        assert_eq!(rows[1]["futureOption"].as_str(), Some("first-extra"));
        assert_eq!(rows[1]["extra"]["owner"].as_str(), Some("first"));
    }

    /// 内联数组同样按 ID 合并；编辑已知字段不能覆盖同一行的扩展字段。
    #[test]
    fn custom_palette_inline_array_preserves_unknown_fields() {
        let colors = std::iter::repeat_n("\"#102030\"", 16)
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            "schema_version = 1\n[terminal]\ncustomColorSchemes = [{{ id = \"custom\", name = \"Old\", foreground = \"#123456\", background = \"#ABCDEF\", cursor = \"#000000\", ansi = [{colors}], futureOption = \"keep\" }}]\n"
        );
        let mut snapshot = decode_settings(&source)
            .expect("read")
            .validated()
            .expect("valid");
        snapshot.terminal.custom_color_schemes[0].name = "New".to_owned();
        let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
        assert!(updated.contains("futureOption = \"keep\""));
        assert_eq!(
            decode_settings(&updated).expect("read back").terminal,
            snapshot.terminal
        );
        snapshot.terminal.custom_color_schemes.clear();
        let cleared = patch_settings_document(Some(&updated), &snapshot).expect("remove");
        assert!(
            decode_settings(&cleared)
                .expect("read cleared")
                .terminal
                .custom_color_schemes
                .is_empty()
        );
        assert!(!cleared.contains("futureOption"));
    }

    /// 内联表也遵守取消选择语义，同时保留其原有扩展字段。
    #[test]
    fn clearing_palette_from_inline_terminal_preserves_extensions() {
        let source = "schema_version = 1\nterminal = { customColorSchemeId = \"old\", futureOption = \"keep\" }\n";
        let updated =
            patch_settings_document(Some(source), &SettingsSnapshot::default()).expect("patch");
        assert!(!updated.contains("customColorSchemeId"));
        assert!(updated.contains("futureOption = \"keep\""));
        assert!(decode_settings(&updated).is_ok());
    }
}
