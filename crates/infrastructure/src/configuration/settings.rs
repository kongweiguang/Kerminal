//! settings.toml 的磁盘 DTO、解码与保留式 patch。
//!
//! @author kongweiguang

use kerminal_application::preferences::{
    AgentLauncherSettings, AppColorScheme, BackgroundFit, DesktopNotificationSettings,
    ExternalLaunchSettings, InterfaceDensity, InterfaceLanguage, KeybindingPreference,
    SettingsSnapshot, SftpPerformanceSettings, TerminalSettings, ThemeMode, ToolRailSettings,
    WindowBackdrop, WorkbenchLayoutSettings,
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
    /// 顶层 camelCase 键 `autoCheckUpdates`；缺省启用后台静默检查更新。
    auto_check_updates: bool,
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
    window_backdrop: WindowBackdrop,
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
                window_backdrop: settings.window_backdrop,
            },
            terminal: settings.terminal,
            keybindings: settings.keybindings,
            desktop_notifications: settings.desktop_notifications,
            external_launch: settings.external_launch,
            mcp: settings.mcp,
            auto_check_updates: settings.auto_check_updates,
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
            window_backdrop: self.appearance.window_backdrop,
            terminal: self.terminal,
            keybindings: self.keybindings,
            desktop_notifications: self.desktop_notifications,
            external_launch: self.external_launch,
            mcp: self.mcp,
            auto_check_updates: self.auto_check_updates,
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
    // 遗留 toolRail.bottom 已在归一化时并入 zones 并清空，保存时删除旧键避免与 zones 并存。
    if settings.tool_rail.bottom.is_empty()
        && let Some(tool_rail) = document
            .get_mut("toolRail")
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        tool_rail.remove("bottom");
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
#[path = "../../tests/unit/configuration_settings_wp1b.rs"]
mod tests;
