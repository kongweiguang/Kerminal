//! 偏好设置页面的主布局、导航、恢复提示与离开确认。
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, Focusable as _, IntoElement, KeyDownEvent, Render, Window,
    assets::IconName,
    base::{FocusTrapElement as _, Selectable},
    component::{
        Disableable, Icon,
        button::{Button, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};
use kerminal_domain::preferences::{ConfigurationMode, ConfigurationRecoveryState};

use crate::theme::ThemeTokens;
use crate::ui_surface::dialog_actions;

use super::panel::{PreferencesPanel, PreferencesSection, recovery_issue_label};

/// 搜索结果保存实际页面卡片索引，导航时可定位到对应设置而非只切换大类。
///
/// @author kongweiguang
struct NavigationTarget {
    id: String,
    section: PreferencesSection,
    label: gpui_kit::SharedString,
    description: String,
    keywords: String,
    icon: IconName,
    scroll_index: Option<usize>,
    category: bool,
}

/// 搜索栏过滤后的正文选择；无匹配时保留原 section 并呈现空态，外部目标独立投影。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NavigationSearchSelection {
    pub(super) section: PreferencesSection,
    pub(super) selected_target: Option<String>,
    pub(super) has_matches: bool,
    pub(super) scroll_index: Option<usize>,
}

/// 将查询投影为实际导航结果；字段命中优先于宽泛分类，避免展示不相关的页面入口。
///
/// @author kongweiguang
fn matching_navigation_targets(
    settings: Option<&kerminal_application::preferences::SettingsSnapshot>,
    mcp_runtime_available: bool,
    query: &str,
) -> Vec<NavigationTarget> {
    let query = query.trim().to_lowercase();
    let matches = navigation_targets(settings, mcp_runtime_available)
        .into_iter()
        .filter(|target| {
            (query.is_empty() || !target.category)
                && matches_navigation_query(&target.keywords, &query)
        })
        .take(if query.is_empty() { usize::MAX } else { 8 })
        .collect::<Vec<_>>();
    if query.is_empty() || !matches.iter().any(|target| !target.category) {
        return matches;
    }
    matches
        .into_iter()
        .filter(|target| !target.category)
        .collect()
}

/// 搜索优先选择具体设置字段，避免分类关键词遮住更精确的字段命中；空查询保留当前页。
///
/// @author kongweiguang
pub(super) fn resolve_navigation_search_selection(
    query: &str,
    current_section: PreferencesSection,
    current_target: Option<&str>,
    settings: Option<&kerminal_application::preferences::SettingsSnapshot>,
    mcp_runtime_available: bool,
) -> NavigationSearchSelection {
    if query.trim().is_empty() {
        return NavigationSearchSelection {
            section: current_section,
            selected_target: None,
            has_matches: true,
            scroll_index: None,
        };
    }

    let matches = matching_navigation_targets(settings, mcp_runtime_available, query);
    let Some(first) = matches.first() else {
        return NavigationSearchSelection {
            section: current_section,
            selected_target: None,
            has_matches: false,
            scroll_index: None,
        };
    };

    if let Some(selected) = current_target.and_then(|id| matches.iter().find(|t| t.id == id)) {
        return NavigationSearchSelection {
            section: selected.section,
            selected_target: Some(selected.id.clone()),
            has_matches: true,
            scroll_index: selected.scroll_index,
        };
    }
    if let Some(current_page_match) = matches
        .iter()
        .find(|target| target.section == current_section)
    {
        return NavigationSearchSelection {
            section: current_section,
            selected_target: Some(current_page_match.id.clone()),
            has_matches: true,
            scroll_index: current_page_match.scroll_index,
        };
    }

    NavigationSearchSelection {
        section: first.section,
        selected_target: Some(first.id.clone()),
        has_matches: true,
        scroll_index: first.scroll_index,
    }
}

/// 搜索导航字段在构建时保持成组，避免类别、可见标题和定位索引错位。
///
/// @author kongweiguang
struct NavigationTargetSpec<'a> {
    id: &'a str,
    section: PreferencesSection,
    zh_label: &'a str,
    en_label: &'a str,
    keywords: &'a str,
    icon: IconName,
    scroll_index: Option<usize>,
    category: bool,
}

/// 将设置页的可见卡片映射到同一搜索目录，索引对应各页滚动容器的直接子项。
/// 固定宽度导航使用简短标题，完整业务名称保留在页内，避免窄栏裁切。
/// Profile 与左栏本地主机共用同一服务，设置导航只暴露一个管理入口。
///
/// @author kongweiguang
fn navigation_targets(
    _settings: Option<&kerminal_application::preferences::SettingsSnapshot>,
    mcp_runtime_available: bool,
) -> Vec<NavigationTarget> {
    let _ = mcp_runtime_available;
    let pages = [
        (
            "appearance",
            PreferencesSection::Appearance,
            "界面外观",
            "Appearance",
            "语言 language 主题 theme 透明度 opacity 密度 density 背景 图片 background",
            IconName::MonitorCog,
        ),
        (
            "terminal",
            PreferencesSection::Terminal,
            "终端",
            "Terminal",
            "配色 color 字体 font 字号 行高 字重 光标 cursor 右键 滚屏 scrollback",
            IconName::Terminal,
        ),
        (
            "profiles",
            PreferencesSection::Profiles,
            "Profile",
            "Profiles",
            "本地终端 默认 default shell profile powershell cmd wsl 配置 新建",
            IconName::Terminal,
        ),
        (
            "keywords",
            PreferencesSection::KeywordHighlights,
            "关键词高亮",
            "Keyword highlights",
            "关键词 高亮 keyword highlight 规则 正则 regex 色板 颜色 预览",
            IconName::Highlighter,
        ),
        (
            "suggestions",
            PreferencesSection::CommandSuggestions,
            "命令提示",
            "Command suggestions",
            "命令 提示 suggestion Provider 历史 远端 路径 Git CLI Spec 接受键 Tab",
            IconName::Clipboard,
        ),
        (
            "extensions",
            PreferencesSection::Extensions,
            "扩展",
            "Extensions",
            "扩展 extensions plugins market 插件 市场 安装 更新 启用 禁用 卸载",
            IconName::Puzzle,
        ),
        (
            "sftp",
            PreferencesSection::Sftp,
            "SFTP",
            "SFTP",
            "SFTP 传输 并发 concurrency 流水线 pipeline 包大小 packet 超时 timeout 高级",
            IconName::Network,
        ),
        (
            "external-launch",
            PreferencesSection::ExternalLaunch,
            "外部启动",
            "External launch",
            "外部 启动 external launch SSH 协议 注册 URI 参数 来源 模板",
            IconName::Route,
        ),
        (
            "mcp",
            PreferencesSection::Mcp,
            "MCP",
            "MCP",
            "MCP 服务 启动 停止 endpoint JSON 连接信息 复制 端口 监听 本机 局域网 LAN port bind",
            IconName::Puzzle,
        ),
        (
            "sync",
            PreferencesSection::ConfigurationSync,
            "同步",
            "Sync",
            "同步 sync Git 工作区 密钥 vault key 保存",
            IconName::KeyRound,
        ),
        (
            "desktop",
            PreferencesSection::Desktop,
            "通知",
            "Notifications",
            "通知 notification 耗时 阈值 节流 高级",
            IconName::Bell,
        ),
        (
            "shortcuts",
            PreferencesSection::Shortcuts,
            "快捷键列表",
            "Keyboard shortcuts",
            "快捷键 shortcut keyboard Windows macOS 绑定 binding 默认 恢复",
            IconName::Keyboard,
        ),
        (
            "about",
            PreferencesSection::About,
            "关于",
            "About",
            "关于 about 版本 version 协议 license GitHub 更新 update 下载 安装 重启",
            IconName::Info,
        ),
    ];
    let mut targets: Vec<_> = pages
        .into_iter()
        .map(|(id, section, zh_label, en_label, keywords, icon)| {
            navigation_target(NavigationTargetSpec {
                id,
                section,
                zh_label,
                en_label,
                keywords,
                icon,
                scroll_index: Some(0),
                category: true,
            })
        })
        .collect();
    // 各设置入口的标题、说明、分类与关键词共同参与匹配。
    for (id, section, title, description, index) in [
        (
            "settings-interface-appearance-panel",
            PreferencesSection::Appearance,
            "应用外观",
            "切换深浅外观与应用配色。 dark light system app color scheme palette 主题 配色 深色 浅色 Kerminal JetBrains Fleet Xcode Claude VS Code vscode",
            0,
        ),
        (
            "settings-interface-basics-panel",
            PreferencesSection::Appearance,
            "界面基础设置",
            "界面语言、密度和窗口透明度。 language density opacity 语言 密度 透明度",
            0,
        ),
        (
            "settings-background-panel",
            PreferencesSection::Appearance,
            "主页面背景",
            "选择工作台背景图、透明度和铺放方式。 background image 壁纸 背景 图片",
            1,
        ),
        (
            "settings-terminal-theme-panel",
            PreferencesSection::Terminal,
            "终端主题",
            "选择终端主题，配色跟随应用明暗。 terminal color scheme 终端 主题 配色",
            0,
        ),
        (
            "settings-terminal-font-panel",
            PreferencesSection::Terminal,
            "字体配置",
            "终端字体、字号、行高和字重。 font size line height 字体 字号 行高 字重",
            0,
        ),
        (
            "settings-terminal-interaction-panel",
            PreferencesSection::Terminal,
            "终端交互",
            "选中复制、右键行为、自动重连和滚屏缓冲。 copy right click reconnect scrollback 右键 复制 重连 缓冲",
            1,
        ),
        (
            "settings-terminal-cursor-panel",
            PreferencesSection::Terminal,
            "光标形态",
            "光标样式和闪烁行为。 cursor blink 光标 闪烁",
            2,
        ),
        (
            "settings-profiles-panel",
            PreferencesSection::Profiles,
            "本地终端 Profile",
            "管理本地 Profile 和默认终端。 profile local shell powershell cmd wsl 默认 终端",
            0,
        ),
        (
            "settings-keyword-highlights-panel",
            PreferencesSection::KeywordHighlights,
            "关键词高亮规则",
            "全局终端文本、整词或安全正则高亮规则。 highlight keyword regex word 关键词 高亮 正则 整词 颜色",
            0,
        ),
        (
            "settings-command-suggestions-policy-panel",
            PreferencesSection::CommandSuggestions,
            "命令灰色提示",
            "灰色命令提示开关、接受按键和远端探测策略。 suggestion ghost inline 提示 灰色提示 接受按键",
            0,
        ),
        (
            "settings-command-suggestions-providers-panel",
            PreferencesSection::CommandSuggestions,
            "提示 Provider",
            "历史、远端路径、远端命令、Git 和 CLI Spec provider。 provider history git remote 历史 远端 spec",
            1,
        ),
        (
            "settings-sftp-panel",
            PreferencesSection::Sftp,
            "SFTP 传输",
            "SFTP 传输并发、pipeline 和超时。 sftp transfer pipeline timeout 传输 并发 超时",
            0,
        ),
        (
            "settings-external-launch-compatibility",
            PreferencesSection::ExternalLaunch,
            "外部 SSH 启动",
            "堡垒机、第三方 SSH 参数和 kerminal:// SSH 入口。 external bastion jump ssh putty mobaxterm xshell securecrt kerminal:// 跳板机 堡垒机 外部启动",
            0,
        ),
        (
            "settings-mcp-stdio",
            PreferencesSection::Mcp,
            "MCP 本地 stdio",
            "无需打开桌面的本地 CLI MCP 配置，支持 Claude、Codex、Pi。 mcp stdio cli claude codex pi 本地命令",
            0,
        ),
        (
            "settings-mcp-connection-info",
            PreferencesSection::Mcp,
            "MCP HTTP 服务",
            "Kerminal MCP HTTP Server 监听端口、局域网连接、endpoint 和工具导航。 mcp server http endpoint lan agent 工具",
            0,
        ),
        (
            "settings-sync-panel",
            PreferencesSection::ConfigurationSync,
            "同步",
            "Git、密钥和配置同步。 sync git key 同步 密钥",
            0,
        ),
        (
            "settings-desktop-panel",
            PreferencesSection::Desktop,
            "通知",
            "系统通知、后台事件和节流。 notification desktop background 通知 后台 节流",
            0,
        ),
        (
            "settings-keybindings-panel",
            PreferencesSection::Shortcuts,
            "快捷键",
            "Windows 和 macOS 快捷键列表。 keyboard shortcut keybinding 快捷键 键盘",
            0,
        ),
        (
            "settings-about-panel",
            PreferencesSection::About,
            "关于",
            "版本、更新和项目链接。 about version update 关于 版本 更新",
            0,
        ),
        (
            "settings-extensions-panel",
            PreferencesSection::Extensions,
            "扩展市场",
            "浏览、安装、更新、启用、禁用和卸载扩展。 extensions plugins market 插件 市场 安装 更新 启用 禁用 卸载",
            0,
        ),
    ] {
        let mut target = navigation_target(NavigationTargetSpec {
            id,
            section,
            zh_label: title,
            en_label: title,
            keywords: description,
            icon: IconName::Search,
            scroll_index: Some(index),
            category: false,
        });
        target.description = description.to_owned();
        targets.push(target);
    }

    targets
}

/// 双语标题和关键词在一个目标对象中共同过滤，图标与滚动索引只影响导航呈现。
///
/// @author kongweiguang
fn navigation_target(spec: NavigationTargetSpec<'_>) -> NavigationTarget {
    let NavigationTargetSpec {
        id,
        section,
        zh_label,
        en_label,
        keywords,
        icon,
        scroll_index,
        category,
    } = spec;
    NavigationTarget {
        id: id.to_owned(),
        section,
        label: crate::locale::text(zh_label, en_label),
        description: String::new(),
        keywords: format!("{zh_label} {en_label} {keywords}"),
        icon,
        scroll_index,
        category,
    }
}

impl Render for PreferencesPanel {
    /// 设置页跟踪独立焦点边界供确认层恢复；事务异常与恢复固定在正文外，搜索仍保留当前正文页。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(window, cx);
        let _search_selection = self.reconcile_navigation_search_selection();
        if let Some(index) = self.pending_navigation_search_scroll.take() {
            let scroll = self.content_scroll.clone();
            window.on_next_frame(move |_, _| scroll.scroll_to_top_of_item(index));
        }
        let theme = ThemeTokens::current(window, cx).for_settings();
        // 同一帧只读取一次写入状态，用于清理旧提示和决定是否显示当前提示。
        let extension_writing = self.extensions.is_writing(cx);
        if !extension_writing {
            self.extensions.clear_notice();
        }
        let extension_notice = if extension_writing {
            self.extensions.notice().map(str::to_owned)
        } else {
            None
        };
        let content = if let Some(page) = self
            .external_plugins
            .selected
            .as_ref()
            .and_then(|id| self.external_plugins.pages.page(id))
        {
            page.into_any_element()
        } else {
            match self.section {
                PreferencesSection::Appearance => {
                    self.render_appearance(theme, window, cx).into_any_element()
                }
                PreferencesSection::Terminal => {
                    self.render_terminal(theme, window, cx).into_any_element()
                }
                PreferencesSection::KeywordHighlights => self
                    .render_keyword_highlights(theme, window, cx)
                    .into_any_element(),
                PreferencesSection::CommandSuggestions => self
                    .render_command_suggestions(theme, window, cx)
                    .into_any_element(),
                PreferencesSection::Sftp => self.render_sftp(theme, window, cx).into_any_element(),
                PreferencesSection::Extensions => match self.extensions_page() {
                    Some(page) => page.into_any_element(),
                    None => div()
                        .p_4()
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "扩展服务不可用。",
                            "The extensions service is unavailable.",
                        ))
                        .into_any_element(),
                },
                PreferencesSection::ExternalLaunch => self
                    .render_external_launch(theme, window, cx)
                    .into_any_element(),
                PreferencesSection::Mcp => self.render_mcp_settings(theme, cx).into_any_element(),
                PreferencesSection::Desktop => {
                    self.render_desktop_settings(theme, cx).into_any_element()
                }
                PreferencesSection::About => {
                    self.render_about_settings(theme, cx).into_any_element()
                }
                PreferencesSection::Shortcuts => self
                    .render_keybindings_settings(theme, cx)
                    .into_any_element(),
                PreferencesSection::Profiles => {
                    self.render_profiles(theme, window, cx).into_any_element()
                }
                PreferencesSection::Integrations => {
                    self.render_integrations(theme, cx).into_any_element()
                }
                PreferencesSection::ConfigurationSync => {
                    self.render_configuration_sync(theme, cx).into_any_element()
                }
            }
        };

        // 写入中退出被拒绝时，正文顶部保留可见原因；页面本身仍可继续操作。
        let content = if let Some(notice) = extension_notice {
            div()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .rounded(theme.control_radius)
                        .border_1()
                        .border_color(theme.warning.opacity(0.2))
                        .bg(theme.warning.opacity(0.1))
                        .px_3()
                        .py_2()
                        .text_size(theme.text_sm)
                        .text_color(theme.warning)
                        .child(notice),
                )
                .child(div().flex_1().min_h(px(0.)).child(content))
                .into_any_element()
        } else {
            content
        };

        settings_text_font(
            div()
                .id("preferences-panel")
                .track_focus(&self.settings_panel_focus)
                .size_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .font_weight(gpui_kit::FontWeight::NORMAL)
                .text_color(theme.foreground)
                .child(self.render_header(theme, cx))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .flex()
                        .gap(px(16.))
                        .px(px(20.))
                        .py(px(16.))
                        .overflow_hidden()
                        .child(self.render_sidebar(theme, window, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .track_focus(&self.settings_content_focus)
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .child(self.render_recovery(theme, cx))
                                .child(content)
                                .when_some(
                                    self.render_save_recovery(theme, cx),
                                    |column, feedback| column.child(feedback),
                                ),
                        ),
                )
                .when_some(
                    self.render_close_confirmation(theme, cx),
                    |root, overlay| root.child(overlay),
                )
                .when_some(
                    self.render_profile_switch_confirmation(theme, cx),
                    |root, overlay| root.child(overlay),
                )
                .when_some(
                    self.render_profile_reload_confirmation(theme, cx),
                    |root, overlay| root.child(overlay),
                )
                .when_some(
                    self.render_profile_delete_confirmation(theme, cx),
                    |root, overlay| root.child(overlay),
                )
                .when_some(self.render_quit_confirmation(theme, cx), |root, overlay| {
                    root.child(overlay)
                }),
        )
    }
}

/// Windows Segoe UI does not contain CJK glyphs; direct its fallback to the same YaHei UI family WebView resolves first.
/// The settings subtree owns this fallback so other GPUI surfaces keep their existing platform typography.
///
/// @author kongweiguang
fn settings_text_font<T: gpui_kit::Styled>(element: T) -> T {
    #[cfg(target_os = "windows")]
    {
        let font = gpui_pre::font("Segoe UI");
        element.font(gpui_pre::Font {
            fallbacks: Some(gpui_pre::FontFallbacks::from_fonts(vec![
                "Microsoft YaHei UI".to_owned(),
                "Microsoft YaHei".to_owned(),
            ])),
            ..font
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        element
    }
}

impl PreferencesPanel {
    /// 标题栏保持 main 的 36px 关闭控件和上下 16px 留白，不随正文的 flex 压缩。
    /// Root 恢复打开前页面，离开仍执行同一草稿关闭门禁。
    ///
    /// @author kongweiguang
    fn render_header(&mut self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .h(px(69.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .px_5()
            .flex()
            .items_start()
            .py_4()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .text_size(px(17.))
                    .line_height(px(24.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(crate::locale::text("设置", "Settings")),
            )
            .child(
                Button::new("preferences-close")
                    .focus_handle(&self.settings_close_focus)
                    .size(px(36.))
                    .compact()
                    .custom(super::render_settings::settings_ghost_variant(theme, cx))
                    .icon(IconName::Close)
                    .accessibility_label(crate::locale::text("关闭设置", "Close settings"))
                    .tooltip(crate::locale::text("关闭设置", "Close settings"))
                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                        panel.close_button(window, cx);
                    })),
            )
    }

    /// 分类与搜索结果共用 main 的窄侧栏；暴露裁切边界供验收先滚动再点击，避免误点栏外控件。
    ///
    /// @author kongweiguang
    fn render_sidebar(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.navigation_search_query.trim().to_owned();
        let matches = matching_navigation_targets(
            self.settings.as_ref().map(|draft| draft.value()),
            self.mcp_runtime_available,
            &query,
        );
        let matches: Vec<_> = if query.is_empty() {
            matches
                .into_iter()
                .filter(|target| target.category)
                .collect()
        } else {
            matches
        };
        let query_lower = query.to_lowercase();
        let locale = match crate::locale::current_language() {
            crate::locale::UiLanguage::ZhCn => "zh-CN",
            crate::locale::UiLanguage::EnUs => "en-US",
        };
        let plugin_matches: Vec<_> = self
            .external_plugins
            .plugins
            .iter()
            .filter(|plugin| {
                query.is_empty()
                    || plugin.id.as_str().to_lowercase().contains(&query_lower)
                    || plugin
                        .package
                        .manifest
                        .name
                        .values()
                        .any(|name| name.to_lowercase().contains(&query_lower))
            })
            .map(|plugin| {
                let names = &plugin.package.manifest.name;
                let label = names
                    .get(locale)
                    .or_else(|| names.get("en"))
                    .or_else(|| names.values().next())
                    .cloned()
                    .unwrap_or_else(|| plugin.id.to_string());
                (plugin.id.clone(), label)
            })
            .collect();
        let mut sidebar = div()
            .w(px(190.))
            .flex_shrink_0()
            .self_start()
            .max_h_full()
            .flex()
            .flex_col()
            .gap_2()
            .pr(px(16.))
            .border_r_1()
            .border_color(theme.border)
            .child(
                div().id("preferences-search").child(
                    gpui_kit::Styled::h(
                        super::render_settings::settings_input(&self.navigation_search, theme),
                        px(36.),
                    )
                    .w_full()
                    .prefix(
                        Icon::new(IconName::Search)
                            .size(px(16.))
                            .text_color(theme.muted),
                    )
                    .suffix(div().when(
                        !self.navigation_search_query.is_empty(),
                        |row| {
                            row.child(
                                Button::new("preferences-search-clear")
                                    .custom(super::render_settings::settings_ghost_variant(
                                        theme, cx,
                                    ))
                                    .size(px(24.))
                                    .icon(IconName::Close)
                                    .accessibility_label(crate::locale::text(
                                        "清除设置搜索",
                                        "Clear settings search",
                                    ))
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.navigation_search_query.clear();
                                        panel.navigation_search.update(cx, |input, cx| {
                                            input.set_value(String::new(), window, cx)
                                        });
                                        cx.notify();
                                    })),
                            )
                        },
                    )),
                ),
            );
        let no_matches = !query.is_empty() && matches.is_empty() && plugin_matches.is_empty();
        let mut nav_rows = matches
            .into_iter()
            .map(|target| self.nav_button(target, theme, cx).into_any_element())
            .collect::<Vec<_>>();
        for (id, label) in plugin_matches {
            let selected = self.external_plugins.selected.as_ref() == Some(&id);
            let button_id = format!("preferences-plugin-{id}");
            nav_rows.push(
                Button::new(button_id)
                    .w_full()
                    .min_h(px(40.))
                    .compact()
                    .custom(super::render_settings::settings_ghost_variant(theme, cx))
                    .selected(selected)
                    .when(selected, |button| button.bg(theme.surface_selected()))
                    .child(label)
                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                        panel.open_external_plugin(&id, window, cx);
                    }))
                    .into_any_element(),
            );
        }
        // 搜索无结果时保留可见空态，避免侧栏只剩搜索框而没有解释。
        if no_matches {
            nav_rows.push(
                div()
                    .px_2()
                    .text_size(theme.text_sm)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "没有找到匹配设置。",
                        "No matching settings found.",
                    ))
                    .into_any_element(),
            );
        }
        sidebar = sidebar.child(
            div()
                .id("preferences-navigation-results")
                .debug_selector(|| "preferences-navigation-viewport".into())
                .flex_shrink_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .children(nav_rows),
        );
        sidebar
    }

    /// 导航项保持左对齐的扁平 ghost 外观；外部工作区目标经共享离开门禁处理。
    ///
    /// @author kongweiguang
    fn nav_button(
        &mut self,
        target: NavigationTarget,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let selected = if self.external_plugins.selected.is_some() {
            false
        } else if self.navigation_search_query.trim().is_empty() {
            target.category && self.section == target.section
        } else {
            self.selected_navigation_target.as_deref() == Some(target.id.as_str())
        };
        let target_id = target.id.clone();
        let target_section = target.section;
        let scroll_index = target.scroll_index;
        if !target.category {
            let description = target
                .description
                .split_once('。')
                .map_or(target.description.as_str(), |(text, _)| text)
                .to_owned();
            let category = navigation_targets(None, self.mcp_runtime_available)
                .into_iter()
                .find(|entry| entry.category && entry.section == target.section)
                .map(|entry| entry.label)
                .unwrap_or_default();
            let description = format!("{category} · {description}。");
            return Button::new(format!("preferences-nav-{}", target.id))
                .custom(super::render_settings::settings_ghost_variant(theme, cx))
                .w_full()
                .h_auto()
                .px(px(10.))
                .py(px(8.))
                .accessibility_label(format!("打开设置项：{}", target.label))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_left()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(theme.settings_medium_font_weight())
                                .child(target.label),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted)
                                .child(description),
                        ),
                )
                .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                    panel.navigate_to_target(
                        target_id.clone(),
                        target_section,
                        scroll_index,
                        window,
                        cx,
                    );
                }))
                .into_any_element();
        }
        let label = target.label.clone();
        let text_color = theme.settings_choice_foreground(selected);
        let icon_color = if selected { text_color } else { theme.muted };
        let button = Button::new(format!("preferences-nav-{}", target.id))
            .w_full()
            .min_h(px(40.))
            .h_auto()
            .compact()
            .px(px(8.))
            .py(px(6.))
            .custom(super::render_settings::settings_ghost_variant(theme, cx))
            .selected(selected)
            .when(selected, |button| button.bg(theme.surface_selected()))
            .accessibility_label(label.clone())
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(32.))
                            .flex_shrink_0()
                            .rounded(theme.radius_sm)
                            .bg(if selected {
                                theme.surface_selected()
                            } else {
                                theme.muted_surface()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(target.icon).size(px(16.)).text_color(icon_color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_left()
                            .text_size(px(13.))
                            .font_weight(theme.settings_medium_font_weight())
                            .text_color(text_color)
                            .child(label),
                    ),
            )
            .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                panel.navigate_to_target(
                    target_id.clone(),
                    target_section,
                    scroll_index,
                    window,
                    cx,
                );
            }));
        div()
            .w_full()
            .rounded(theme.control_radius)
            .child(button)
            .into_any_element()
    }

    /// 切页保留关键词草稿；延迟聚焦前重新检查确认状态，避免键盘穿透遮罩。
    ///
    /// @author kongweiguang
    fn navigate_to_target(
        &mut self,
        id: String,
        section: PreferencesSection,
        scroll_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hide_external_plugin(cx);
        let changed = self.section != section
            || self.selected_navigation_target.as_deref() != Some(id.as_str());
        if self.section != section {
            self.cancel_shortcut_capture(cx);
            self.reset_page_disclosures();
            if self.section == PreferencesSection::Extensions
                && section != PreferencesSection::Extensions
            {
                self.extensions.deactivate(cx);
            }
        }
        self.section = section;
        // 扩展页自带独立滚动，切入时直接由面板创建或复用页面并重新读取目录。
        if section == PreferencesSection::Extensions {
            self.extensions.activate(window, cx);
        }
        match id.as_str() {
            "settings-external-launch-compatibility" => {
                self.reveal_connectivity_target("external-sources", cx)
            }
            "settings-mcp-stdio" => {
                self.select_mcp_access_mode(super::panel::McpAccessMode::Stdio, cx)
            }
            "settings-mcp-connection-info" => {
                self.select_mcp_access_mode(super::panel::McpAccessMode::Http, cx);
                self.reveal_connectivity_target("mcp-connection", cx);
            }
            _ => {}
        }
        match section {
            PreferencesSection::Sftp if id == "settings-sftp-panel" => {
                self.reveal_sftp_advanced(cx)
            }
            PreferencesSection::Desktop if id == "settings-desktop-panel" => {
                self.reveal_desktop_advanced(cx)
            }
            _ => {}
        }
        let focus = match id.as_str() {
            "settings-background-panel" => self
                .settings_inputs
                .background_path
                .read(cx)
                .focus_handle(cx),
            _ => self.settings_content_focus.clone(),
        };
        self.selected_navigation_target = Some(id);
        self.navigation_search_query.clear();
        self.navigation_search
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        if changed {
            cx.notify();
        }
        if section != PreferencesSection::Profiles
            && section != PreferencesSection::Extensions
            && let Some(index) = scroll_index
        {
            let scroll = self.content_scroll.clone();
            window.on_next_frame(move |_, _| scroll.scroll_to_top_of_item(index));
        }
        let panel = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            if panel
                .upgrade()
                .is_some_and(|panel| !panel.read(cx).has_leave_confirmation())
            {
                window.focus(&focus, cx);
            }
        });
    }

    /// 只读恢复条目提供固定配置目录入口，状态只反映系统请求回执，不承诺窗口已显示。
    ///
    /// @author kongweiguang
    fn render_recovery(&mut self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let can_open_directory = self.configuration_directory.is_some();
        let request_pending = matches!(
            self.recovery_directory_status.as_ref(),
            Some(&super::panel::RecoveryDirectoryStatus::Requesting)
        );
        let status = self.recovery_directory_status.clone();

        div().when_some(recovery_banner(&self.recovery, theme), |root, banner| {
            root.child(banner).child(
                div()
                    .w_full()
                    .px_4()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("preferences-open-config-directory")
                            .compact()
                            .label(crate::locale::text("打开配置目录", "Open configuration folder"))
                            .disabled(!can_open_directory || request_pending)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.open_recovery_configuration_directory(cx);
                            })),
                    )
                    .when_some(status, |row, status| {
                        let (message, is_error) = match status {
                            super::panel::RecoveryDirectoryStatus::Requesting => (
                                crate::locale::text(
                                    "正在请求打开配置目录…",
                                    "Requesting the configuration folder…",
                                )
                                .to_string(),
                                false,
                            ),
                            super::panel::RecoveryDirectoryStatus::Accepted => (
                                crate::locale::text(
                                    "系统已接受请求；文件管理器是否显示由系统决定。",
                                    "The OS accepted the request; folder visibility depends on the system.",
                                )
                                .to_string(),
                                false,
                            ),
                            super::panel::RecoveryDirectoryStatus::Failed(message) => {
                                (message, true)
                            }
                        };
                        row.child(
                            div()
                                .flex_1()
                                .text_size(theme.text_xs)
                                .text_color(if is_error { theme.error } else { theme.muted })
                                .child(message),
                        )
                    }),
            )
        })
    }

    /// 普通状态留在正文末尾；设置事务异常交给固定反馈区，避免滚动后出现重复错误。
    /// @author kongweiguang
    pub(super) fn render_save_notice(&self, theme: ThemeTokens) -> impl IntoElement {
        if self.settings_error.is_some()
            || self.settings.as_ref().is_some_and(|draft| {
                matches!(
                    draft.status(),
                    super::DraftStatus::Failed
                        | super::DraftStatus::ExternalConflict
                        | super::DraftStatus::OutcomeUnknown
                )
            })
        {
            return div();
        }
        let message = self
            .settings_error
            .as_deref()
            .or(self.status.as_deref())
            .map(str::to_owned)
            .or_else(|| {
                self.settings_success_status
                    .map(|state| state.message(crate::locale::current_language()).to_owned())
            });
        div().when_some(message, |row, message| {
            let failed = self.settings_error.is_some()
                || !self.settings_input_errors.is_empty()
                || self.settings_issues.iter().any(|issue| issue.blocks_save())
                || self.settings.as_ref().is_some_and(|draft| {
                    matches!(
                        draft.status(),
                        super::DraftStatus::Failed
                            | super::DraftStatus::ExternalConflict
                            | super::DraftStatus::OutcomeUnknown
                    )
                });
            let color = if failed { theme.error } else { theme.success };
            row.rounded(theme.control_radius)
                .border_1()
                .border_color(color.opacity(0.2))
                .bg(color.opacity(0.1))
                .px_3()
                .py_2()
                .text_size(px(13.))
                .text_color(if failed {
                    color
                } else {
                    theme.settings_saved_foreground()
                })
                .flex()
                .items_center()
                .gap_2()
                .when(
                    !failed
                        && self.status.is_none()
                        && self.settings_success_status
                            == Some(super::panel::SettingsSuccessStatus::Saved),
                    |notice| notice.child(Icon::new(IconName::Check).size(px(16.))),
                )
                .child(message)
        })
    }

    /// 只为最上层确认注册焦点范围；Escape 保留当前草稿并回到原面板控件。
    ///
    /// @author kongweiguang
    fn render_close_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        (self.close_confirmation
            && !self.profile_switch_confirmation
            && !self.profile_reload_confirmation
            && !self.profile_delete_confirmation
            && !self.quit_confirmation)
            .then(|| {
                div()
                    .id("preferences-close-confirmation-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(theme.metrics.panel_padding)
                    .bg(theme.dialog_scrim)
                    .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key.eq_ignore_ascii_case("escape")
                            && !event.keystroke.modifiers.modified()
                            && !event.is_held
                        {
                            panel.cancel_close(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(420.))
                            .p(theme.metrics.dialog_padding)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.border)
                            .rounded(theme.radius_dialog)
                            .child(crate::locale::text(
                                crate::locale::text(
                                    "设置尚有未保存修改",
                                    "Settings contain unsaved changes",
                                ),
                                "Preferences contain unsaved changes",
                            ))
                            .child(
                                dialog_actions(theme)
                                    .child(
                                        Button::new("preferences-close-cancel")
                                            .focus_handle(
                                                &self.close_confirmation_focus.keep_editing,
                                            )
                                            .compact()
                                            .label(crate::locale::text("继续编辑", "Keep editing"))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, _, cx| {
                                                    panel.cancel_close(cx)
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("preferences-close-discard")
                                            .focus_handle(&self.close_confirmation_focus.discard)
                                            .compact()
                                            .label(crate::locale::text(
                                                crate::locale::text(
                                                    "丢弃并返回",
                                                    "Discard and return",
                                                ),
                                                "Discard and return",
                                            ))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, window, cx| {
                                                    panel.discard_and_close(window, cx)
                                                },
                                            )),
                                    ),
                            )
                            .focus_trap(
                                "preferences-close-confirmation-focus",
                                &self.close_confirmation_focus.container,
                            ),
                    )
            })
    }

    /// 切换确认只在顶层注册焦点范围；取消保留草稿并恢复本次弹层之前的焦点。
    ///
    /// @author kongweiguang
    fn render_profile_switch_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        (self.profile_switch_confirmation
            && !self.profile_reload_confirmation
            && !self.profile_delete_confirmation
            && !self.quit_confirmation)
            .then(|| {
                div()
                    .id("profile-switch-confirmation-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(theme.metrics.panel_padding)
                    .bg(theme.dialog_scrim)
                    .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key.eq_ignore_ascii_case("escape")
                            && !event.keystroke.modifiers.modified()
                            && !event.is_held
                        {
                            panel.cancel_profile_switch(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(420.))
                            .p(theme.metrics.dialog_padding)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.border)
                            .rounded(theme.radius_dialog)
                            .child(crate::locale::text(
                                crate::locale::text(
                                    "当前 Profile 有未保存修改",
                                    "This profile has unsaved changes",
                                ),
                                "This profile has unsaved changes",
                            ))
                            .child(
                                dialog_actions(theme)
                                    .child(
                                        Button::new("profile-switch-cancel")
                                            .focus_handle(
                                                &self
                                                    .profile_switch_confirmation_focus
                                                    .keep_editing,
                                            )
                                            .compact()
                                            .label(crate::locale::text("继续编辑", "Keep editing"))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, _, cx| {
                                                    panel.cancel_profile_switch(cx);
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("profile-switch-discard")
                                            .focus_handle(
                                                &self.profile_switch_confirmation_focus.discard,
                                            )
                                            .compact()
                                            .label(crate::locale::text(
                                                crate::locale::text(
                                                    "丢弃并切换",
                                                    "Discard and switch",
                                                ),
                                                "Discard and switch",
                                            ))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, window, cx| {
                                                    panel.confirm_profile_discard(window, cx)
                                                },
                                            )),
                                    ),
                            )
                            .focus_trap(
                                "profile-switch-confirmation-focus",
                                &self.profile_switch_confirmation_focus.container,
                            ),
                    )
            })
    }

    /// 重读确认只在顶层注册焦点范围；窄窗口允许动作换行而不裁掉结果。
    ///
    /// @author kongweiguang
    fn render_profile_reload_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        (self.profile_reload_confirmation
            && !self.profile_delete_confirmation
            && !self.quit_confirmation)
            .then(|| {
                div()
                    .id("profile-reload-confirmation-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(theme.metrics.panel_padding)
                    .bg(theme.dialog_scrim)
                    .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key.eq_ignore_ascii_case("escape")
                            && !event.keystroke.modifiers.modified()
                            && !event.is_held
                        {
                            panel.cancel_profile_reload(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(420.))
                            .p(theme.metrics.dialog_padding)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.border)
                            .rounded(theme.radius_dialog)
                            .child(crate::locale::text(
                                crate::locale::text(
                                    "重新读取会放弃当前 Profile 草稿",
                                    "Reloading will discard this profile draft",
                                ),
                                "Reloading will discard this profile draft",
                            ))
                            .child(
                                dialog_actions(theme)
                                    .child(
                                        Button::new("profile-reload-cancel")
                                            .focus_handle(
                                                &self
                                                    .profile_reload_confirmation_focus
                                                    .keep_editing,
                                            )
                                            .compact()
                                            .label(crate::locale::text("继续编辑", "Keep editing"))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, _, cx| {
                                                    panel.cancel_profile_reload(cx)
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("profile-reload-confirm")
                                            .focus_handle(
                                                &self.profile_reload_confirmation_focus.discard,
                                            )
                                            .compact()
                                            .label(crate::locale::text(
                                                crate::locale::text(
                                                    "丢弃并重新读取",
                                                    "Discard and reload",
                                                ),
                                                "Discard and reload",
                                            ))
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, _, cx| {
                                                    panel.confirm_profile_reload(cx)
                                                },
                                            )),
                                    ),
                            )
                            .focus_trap(
                                "profile-reload-confirmation-focus",
                                &self.profile_reload_confirmation_focus.container,
                            ),
                    )
            })
    }

    /// 删除确认在顶层显示具体模板并先聚焦取消，避免隐藏陷阱与退出确认争夺焦点。
    ///
    /// @author kongweiguang
    fn render_profile_delete_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        (self.profile_delete_confirmation && !self.quit_confirmation).then(|| {
            let name = self
                .pending_profile_delete
                .as_ref()
                .map(|pending| pending.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or("Profile");
            let title = crate::locale::text(
                format!("删除 Profile“{name}”？"),
                format!("Delete profile ‘{name}’?"),
            );
            div()
                .id("profile-delete-confirmation-overlay")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p(theme.metrics.panel_padding)
                .bg(theme.dialog_scrim)
                .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key.eq_ignore_ascii_case("escape")
                        && !event.keystroke.modifiers.modified()
                        && !event.is_held
                    {
                        panel.cancel_delete_profile(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .w_full()
                        .max_w(px(420.))
                        .p(theme.metrics.dialog_padding)
                        .flex()
                        .flex_col()
                        .gap_3()
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(theme.radius_dialog)
                        .child(title)
                        .child(crate::locale::text(
                            "删除后无法从设置面板撤销。",
                            "This cannot be undone from Preferences.",
                        ))
                        .child(
                            dialog_actions(theme)
                                .child(
                                    Button::new("profile-delete-cancel")
                                        .focus_handle(
                                            &self.profile_delete_confirmation_focus.keep_editing,
                                        )
                                        .compact()
                                        .label(crate::locale::text("取消", "Cancel"))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.cancel_delete_profile(cx)
                                        })),
                                )
                                .child(
                                    Button::new("profile-delete-confirm")
                                        .focus_handle(
                                            &self.profile_delete_confirmation_focus.discard,
                                        )
                                        .compact()
                                        .danger()
                                        .label(crate::locale::text(
                                            "删除 Profile",
                                            "Delete profile",
                                        ))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.confirm_delete_profile(cx)
                                        })),
                                ),
                        )
                        .focus_trap(
                            "profile-delete-confirmation-focus",
                            &self.profile_delete_confirmation_focus.container,
                        ),
                )
        })
    }

    /// 退出确认独占焦点范围并保留取消语义，避免键盘落到遮罩后的设置页。
    ///
    /// @author kongweiguang
    fn render_quit_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        self.quit_confirmation.then(|| {
            div()
                .id("preferences-quit-confirmation-overlay")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p(theme.metrics.panel_padding)
                .bg(theme.dialog_scrim)
                .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key.eq_ignore_ascii_case("escape")
                        && !event.keystroke.modifiers.modified()
                        && !event.is_held
                    {
                        panel.cancel_quit(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .w_full()
                        .max_w(px(440.))
                        .p(theme.metrics.dialog_padding)
                        .flex()
                        .flex_col()
                        .gap_3()
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(theme.radius_dialog)
                        .child(crate::locale::text(
                            crate::locale::text("偏好设置有未保存修改", "Preferences contain unsaved changes"),
                            "Preferences contain unsaved changes",
                        ))
                        .child(crate::locale::text(
                            crate::locale::text("退出将丢弃未保存的设置、Profile、关键词规则和临时输入。", "Quitting will discard unsaved settings, profiles, keyword rules, and pending inputs."),
                            "Quitting will discard unsaved settings, profiles, keyword rules, and pending inputs.",
                        ))
                        .child(
                            dialog_actions(theme)
                                .child(
                                    Button::new("preferences-quit-cancel")
                                        .focus_handle(&self.quit_confirmation_focus.keep_editing)
                                        .compact()
                                        .label(crate::locale::text("继续编辑", "Keep editing"))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.cancel_quit(cx)
                                        })),
                                )
                                .child(
                                    Button::new("preferences-quit-confirm")
                                        .focus_handle(&self.quit_confirmation_focus.discard)
                                        .compact()
                                        .label(crate::locale::text(
                                            crate::locale::text("丢弃并退出", "Discard and quit"),
                                            "Discard and quit",
                                        ))
                                        .on_click(cx.listener(
                                            |panel, _: &ClickEvent, window, cx| {
                                                panel.confirm_quit(window, cx)
                                            },
                                        )),
                                ),
                        )
                        .focus_trap("preferences-quit-confirmation-focus", &self.quit_confirmation_focus.container),
                )
        })
    }
}

/// 搜索查询按空格分词并要求全部命中，支持中文词与英文多词设置名。
///
/// @author kongweiguang
fn matches_navigation_query(keywords: &str, query: &str) -> bool {
    let keywords = keywords.to_lowercase();
    query.is_empty() || query.split_whitespace().all(|term| keywords.contains(term))
}

#[cfg(test)]
#[path = "../../../tests/unit/preferences_navigation.rs"]
mod tests;

/// 只读恢复提示独立于当前 section，原因由受控枚举映射而不是原始解析器错误组成。
pub(super) fn recovery_banner(
    state: &ConfigurationRecoveryState,
    theme: ThemeTokens,
) -> Option<impl IntoElement> {
    if state.mode != ConfigurationMode::ReadOnlyRecovery {
        return None;
    }
    let rows = state.issues.iter().map(|issue| {
        let position = match (issue.line, issue.column) {
            (Some(line), Some(column)) => crate::locale::text(
                format!("第 {line} 行，第 {column} 列"),
                format!("Line {line}, column {column}"),
            )
            .to_string(),
            (Some(line), None) => {
                crate::locale::text(format!("第 {line} 行"), format!("Line {line}")).to_string()
            }
            _ => crate::locale::text("位置未知", "Location unknown").to_string(),
        };
        div()
            .w_full()
            .flex()
            .gap_2()
            .text_size(px(12.))
            .text_color(theme.error)
            .child(format!(
                "{} · {} · {}",
                issue.relative_path,
                recovery_issue_label(issue.kind),
                position
            ))
    });
    Some(
        div()
            .w_full()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_1()
            .bg(theme.panel)
            .child(crate::locale::text("配置处于只读恢复模式。请先备份并修复列出的文件；应用不会用默认值覆盖原内容。", "Configuration is in read-only recovery mode. Back up and repair the listed files; defaults will not overwrite them."))
            .children(rows),
    )
}

/// 保存错误或重载中的错误通过安全文案显示；调用方从不格式化 AppError source。
pub(in crate::features::preferences) fn settings_error_banner(
    message: Option<&str>,
    theme: ThemeTokens,
) -> Option<impl IntoElement> {
    message.map(|message| {
        div()
            .w_full()
            .px_3()
            .py_2()
            .text_color(theme.error)
            .bg(theme.panel)
            .child(message.to_owned())
    })
}
