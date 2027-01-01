//! Terminal recommendations and keyword rules are currently being edited in the typed draft format.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, ScrollHandle, SharedString, Subscription,
    Task, Window,
    component::{
        Colorize as _,
        color_picker::{ColorPickerEvent, ColorPickerState},
        input::{InputEvent, InputState, TextareaState},
        select::{SelectEvent, SelectState},
    },
    rgb,
};
use kerminal_application::{
    AppError,
    preferences::{
        KeywordHighlightPresetGroupId, KeywordHighlightPresetImportOutcome,
        KeywordHighlightPresetLanguage, MAX_KEYWORD_HIGHLIGHT_RULES, MAX_THEME_IMPORT_BYTES,
        SettingsSnapshot, TerminalCommandSuggestionPresentation,
        TerminalCommandSuggestionRemoteRefresh, TerminalInlineSuggestionAcceptKey,
        TerminalKeywordHighlightCustomColors, TerminalKeywordHighlightMatchMode,
        TerminalKeywordHighlightRule, TerminalKeywordHighlightStyle,
        plan_keyword_highlight_preset_import_localized, settings::TerminalKeywordTriggerAction,
    },
};

use super::super::DraftStatus;
use super::super::theme_import::{parse_theme, validate_theme_path};
use super::forms::{set_input, set_textarea};
use super::{PreferencesEvent, PreferencesPanel};

/// The preset import process is successful. Now, the system will be shut down. This operation will only be performed after the actual save operation is confirmed to be successful.
///
/// @author kongweiguang
fn preset_import_success_message(added: usize, skipped: usize, enabled: bool) -> String {
    let zh_cn = match (skipped, enabled) {
        (0, true) => format!("已添加 {added} 条预设规则。"),
        (skipped, true) => {
            format!("已添加 {added} 条预设规则，跳过 {skipped} 条已有规则。")
        }
        (0, false) => format!("已添加 {added} 条预设规则；功能总开关当前关闭，开启后生效。"),
        (skipped, false) => format!(
            "已添加 {added} 条预设规则，跳过 {skipped} 条已有规则；功能总开关当前关闭，开启后生效。"
        ),
    };
    let en_us = match (skipped, enabled) {
        (0, true) => format!("Added {added} preset rules."),
        (skipped, true) => {
            format!("Added {added} preset rules and skipped {skipped} existing ones.")
        }
        (0, false) => format!(
            "Added {added} preset rules. The global switch is off; enable it to apply them."
        ),
        (skipped, false) => format!(
            "Added {added} preset rules and skipped {skipped} existing ones. The global switch is off; enable it to apply them."
        ),
    };
    crate::locale::text(zh_cn, en_us).to_string()
}

pub(in crate::features::preferences) const KEYWORD_RULE_LIMIT: usize = MAX_KEYWORD_HIGHLIGHT_RULES;
const KEYWORD_PATTERN_LIMIT: usize = 256;
const KEYWORD_NOTE_LIMIT: usize = 160;
const KEYWORD_DELETE_UNDO_WINDOW: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct SuggestionSelectOptionSpec {
    value: &'static str,
    label_zh: &'static str,
    label_en: &'static str,
}

const SUGGESTION_PRESENTATION_OPTIONS: [SuggestionSelectOptionSpec; 3] = [
    SuggestionSelectOptionSpec {
        value: "inlineAndMenu",
        label_zh: "灰色提示和候选列表",
        label_en: "Ghost text and candidate list",
    },
    SuggestionSelectOptionSpec {
        value: "inline",
        label_zh: "仅灰色提示",
        label_en: "Ghost text only",
    },
    SuggestionSelectOptionSpec {
        value: "off",
        label_zh: "关闭",
        label_en: "Off",
    },
];

const SUGGESTION_ACCEPT_KEY_OPTIONS: [SuggestionSelectOptionSpec; 2] = [
    SuggestionSelectOptionSpec {
        value: "rightArrow",
        label_zh: "右方向键",
        label_en: "Right arrow",
    },
    SuggestionSelectOptionSpec {
        value: "disabled",
        label_zh: "不绑定",
        label_en: "Disabled",
    },
];

const SUGGESTION_REMOTE_REFRESH_OPTIONS: [SuggestionSelectOptionSpec; 2] = [
    SuggestionSelectOptionSpec {
        value: "safe",
        label_zh: "安全后台刷新",
        label_en: "Safe background refresh",
    },
    SuggestionSelectOptionSpec {
        value: "off",
        label_zh: "仅使用已有缓存",
        label_en: "Use cached results only",
    },
];

#[derive(Clone)]
pub(in crate::features::preferences) struct SuggestionSelectOption {
    value: String,
    label: SharedString,
}

impl SearchableListItem for SuggestionSelectOption {
    type Value = String;

    /// The drop-down options are displayed using the localized labels of “main”. The values remain consistent with the configured enumeration codes.
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// If you choose to use callbacks, only the stable configuration values will be transmitted. The configuration values will not be derived from the text that is visible to users.
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// These three standards share the same owner. After the options are confirmed, the PreferencesPanel will update the individual settings accordingly.
///
/// @author kongweiguang
pub(in crate::features::preferences) struct SuggestionSelects {
    pub(in crate::features::preferences) presentation:
        Entity<SelectState<Vec<SuggestionSelectOption>>>,
    pub(in crate::features::preferences) accept_key:
        Entity<SelectState<Vec<SuggestionSelectOption>>>,
    pub(in crate::features::preferences) remote_refresh:
        Entity<SelectState<Vec<SuggestionSelectOption>>>,
    _subscriptions: Vec<Subscription>,
}

impl SuggestionSelects {
    /// First, create a snapshot in the Select state without any side effects. After the real snapshot is loaded, `sync_from_settings` will select the corresponding value.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn new(
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) -> Self {
        let presentation = cx.new(|cx| {
            SelectState::new(
                suggestion_select_options(&SUGGESTION_PRESENTATION_OPTIONS),
                None,
                window,
                cx,
            )
        });
        let accept_key = cx.new(|cx| {
            SelectState::new(
                suggestion_select_options(&SUGGESTION_ACCEPT_KEY_OPTIONS),
                None,
                window,
                cx,
            )
        });
        let remote_refresh = cx.new(|cx| {
            SelectState::new(
                suggestion_select_options(&SUGGESTION_REMOTE_REFRESH_OPTIONS),
                None,
                window,
                cx,
            )
        });
        let subscriptions = vec![
            cx.subscribe(
                &presentation,
                |panel, _, event: &SelectEvent<Vec<SuggestionSelectOption>>, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    let presentation = match value.as_str() {
                        "inlineAndMenu" => TerminalCommandSuggestionPresentation::InlineAndMenu,
                        "inline" => TerminalCommandSuggestionPresentation::Inline,
                        "off" => TerminalCommandSuggestionPresentation::Off,
                        _ => return,
                    };
                    panel.edit_settings(
                        |settings| {
                            let suggestion = &mut settings.terminal.inline_suggestion;
                            suggestion.presentation = presentation;
                            suggestion.enabled =
                                presentation != TerminalCommandSuggestionPresentation::Off;
                        },
                        cx,
                    );
                },
            ),
            cx.subscribe(
                &accept_key,
                |panel, _, event: &SelectEvent<Vec<SuggestionSelectOption>>, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    let accept_key = match value.as_str() {
                        "rightArrow" => TerminalInlineSuggestionAcceptKey::RightArrow,
                        "disabled" => TerminalInlineSuggestionAcceptKey::Disabled,
                        _ => return,
                    };
                    panel.edit_settings(
                        |settings| {
                            settings.terminal.inline_suggestion.accept_key = accept_key;
                        },
                        cx,
                    );
                },
            ),
            cx.subscribe(
                &remote_refresh,
                |panel, _, event: &SelectEvent<Vec<SuggestionSelectOption>>, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    let remote_refresh = match value.as_str() {
                        "safe" => TerminalCommandSuggestionRemoteRefresh::Safe,
                        "off" => TerminalCommandSuggestionRemoteRefresh::Off,
                        _ => return,
                    };
                    panel.edit_settings(
                        |settings| {
                            let suggestion = &mut settings.terminal.inline_suggestion;
                            suggestion.remote_refresh = remote_refresh;
                            suggestion.remote_probe_enabled =
                                remote_refresh != TerminalCommandSuggestionRemoteRefresh::Off;
                        },
                        cx,
                    );
                },
            ),
        ];

        Self {
            presentation,
            accept_key,
            remote_refresh,
            _subscriptions: subscriptions,
        }
    }

    /// After setting the read-back or concurrent confirmation options, synchronize the three controls to avoid discrepancies between the displayed status and the persistent snapshot.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn sync_from_settings(
        &self,
        settings: &SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        let suggestion = &settings.terminal.inline_suggestion;
        sync_suggestion_select(
            &self.presentation,
            presentation_option_value(suggestion.presentation).to_owned(),
            window,
            cx,
        );
        sync_suggestion_select(
            &self.accept_key,
            accept_key_option_value(suggestion.accept_key).to_owned(),
            window,
            cx,
        );
        sync_suggestion_select(
            &self.remote_refresh,
            remote_refresh_option_value(suggestion.remote_refresh).to_owned(),
            window,
            cx,
        );
    }
}

/// Project the static protocol options as reusable data items in the “Select” menu.
///
/// @author kongweiguang
fn suggestion_select_options(specs: &[SuggestionSelectOptionSpec]) -> Vec<SuggestionSelectOption> {
    specs
        .iter()
        .map(|spec| SuggestionSelectOption {
            value: spec.value.to_owned(),
            label: crate::locale::text(spec.label_zh, spec.label_en),
        })
        .collect()
}

/// Synchronize the dropdown only when the selected value changes, to avoid repeatedly resetting the focus and menu state during snapshot readbacks.
///
/// @author kongweiguang
fn sync_suggestion_select(
    select: &Entity<SelectState<Vec<SuggestionSelectOption>>>,
    value: String,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    if select
        .read(cx)
        .selected_value()
        .is_some_and(|selected| selected == &value)
    {
        return;
    }
    select.update(cx, |select, cx| {
        select.set_selected_value(&value, window, cx)
    });
}

/// Map the presentation mode to the settings without text, which is used for snapshot read-back synchronization.
///
/// @author kongweiguang
fn presentation_option_value(value: TerminalCommandSuggestionPresentation) -> &'static str {
    match value {
        TerminalCommandSuggestionPresentation::Off => "off",
        TerminalCommandSuggestionPresentation::Inline => "inline",
        TerminalCommandSuggestionPresentation::InlineAndMenu => "inlineAndMenu",
    }
}

/// Map the received key presses to the setting value without text, which is used for snapshot read-back synchronization.
///
/// @author kongweiguang
fn accept_key_option_value(value: TerminalInlineSuggestionAcceptKey) -> &'static str {
    match value {
        TerminalInlineSuggestionAcceptKey::Disabled => "disabled",
        TerminalInlineSuggestionAcceptKey::RightArrow => "rightArrow",
    }
}

/// Map the remote refresh policy to the default setting values, which are used for snapshot read-back synchronization.
///
/// @author kongweiguang
fn remote_refresh_option_value(value: TerminalCommandSuggestionRemoteRefresh) -> &'static str {
    match value {
        TerminalCommandSuggestionRemoteRefresh::Off => "off",
        TerminalCommandSuggestionRemoteRefresh::Safe => "safe",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::preferences) enum KeywordColorTarget {
    LightForeground,
    LightBackground,
    DarkForeground,
    DarkBackground,
}

impl KeywordColorTarget {
    const ALL: [Self; 4] = [
        Self::LightForeground,
        Self::LightBackground,
        Self::DarkForeground,
        Self::DarkBackground,
    ];

    fn is_foreground(self) -> bool {
        matches!(self, Self::LightForeground | Self::DarkForeground)
    }

    fn is_light(self) -> bool {
        matches!(self, Self::LightForeground | Self::LightBackground)
    }

    fn fallback_color(self) -> gpui_kit::Hsla {
        if self.is_foreground() {
            rgb(0xE5E7EB).into()
        } else {
            rgb(0x374151).into()
        }
    }

    pub(in crate::features::preferences) fn setting_value(
        self,
        colors: Option<&TerminalKeywordHighlightCustomColors>,
    ) -> Option<String> {
        let pair = if self.is_light() {
            colors.map(|colors| &colors.light)
        } else {
            colors.map(|colors| &colors.dark)
        };
        pair.and_then(|pair| {
            if self.is_foreground() {
                pair.foreground.clone()
            } else {
                pair.background.clone()
            }
        })
    }

    fn update(self, colors: &mut TerminalKeywordHighlightCustomColors, value: Option<String>) {
        let pair = if self.is_light() {
            &mut colors.light
        } else {
            &mut colors.dark
        };
        if self.is_foreground() {
            pair.foreground = value;
        } else {
            pair.background = value;
        }
    }

    pub(in crate::features::preferences) fn id_part(self) -> &'static str {
        match self {
            Self::LightForeground => "light-foreground",
            Self::LightBackground => "light-background",
            Self::DarkForeground => "dark-foreground",
            Self::DarkBackground => "dark-background",
        }
    }
}

pub(in crate::features::preferences) struct KeywordColorField {
    pub(in crate::features::preferences) target: KeywordColorTarget,
    pub(in crate::features::preferences) input: Entity<InputState>,
    pub(in crate::features::preferences) picker: Entity<ColorPickerState>,
    pub(in crate::features::preferences) picker_view:
        Entity<super::super::color_picker::ColorPickerView>,
}

#[derive(Clone)]
pub(in crate::features::preferences) struct KeywordEditSession {
    pub(in crate::features::preferences) base: Option<TerminalKeywordHighlightRule>,
    pub(in crate::features::preferences) draft: TerminalKeywordHighlightRule,
    pub(in crate::features::preferences) is_new: bool,
    return_rule_id: Option<String>,
    generation: u64,
    last_submitted: Option<TerminalKeywordHighlightRule>,
}

/// Saving a receipt requires matching the correct user identity and editing the session simultaneously, to prevent late receipts from overwriting the previously selected drafts.
pub(in crate::features::preferences) struct KeywordPendingSave {
    rule: TerminalKeywordHighlightRule,
    draft: TerminalKeywordHighlightRule,
    generation: u64,
}

impl KeywordPendingSave {
    /// The receipt is only valid for the same generation and session. You cannot consider other drafts as submitted.
    ///
    /// @author kongweiguang
    fn owns_session(&self, session: &KeywordEditSession) -> bool {
        self.generation == session.generation && self.rule.id == session.draft.id
    }
}

pub(in crate::features::preferences) struct KeywordDeleteUndoReceipt {
    pub(in crate::features::preferences) expires_at: Instant,
    pub(in crate::features::preferences) index: usize,
    pub(in crate::features::preferences) rule: TerminalKeywordHighlightRule,
    session: KeywordEditSession,
    generation: u64,
}

/// Preset local feedback for importation; Variants refer to semantic tones, with text itself also indicating results, not just through colors.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::preferences) enum KeywordPresetNotice {
    Info(String),
    Success(String),
    Warning(String),
    Error(String),
}

/// When saving the receipt, only the identities of those who newly added rules in this batch are verified against the authoritative snapshot. This prevents issues such as the display of old numbers after deleting or modifying other settings mid-process.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
struct KeywordPresetPending {
    added_ids: Vec<String>,
    skipped: usize,
}

/// Presets the internal mechanism for import prompts. Successful feedback is tracked, and a message
/// is generated based on the current status of the switch during the reading process. This prevents
/// the stored switch state from becoming an expired warning.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
enum KeywordPresetNoticeState {
    Message(KeywordPresetNotice),
    Imported { added: usize, skipped: usize },
}

impl KeywordPresetNoticeState {
    /// Only those successful feedback messages will be retained after the normal save confirmation process. All other messages will be cleared by the new receipt system.
    ///
    /// @author kongweiguang
    fn is_success(&self) -> bool {
        matches!(
            self,
            Self::Imported { .. } | Self::Message(KeywordPresetNotice::Success(_))
        )
    }
}

/// Make the keyword list, individual rules, draft edits, and reversible deletion functionality become exclusive to the settings panel.
///
/// @author kongweiguang
pub(in crate::features::preferences) struct KeywordEditorState {
    pub(in crate::features::preferences) search_input: Entity<InputState>,
    pub(in crate::features::preferences) pattern_input: Entity<InputState>,
    pub(in crate::features::preferences) note_input: Entity<TextareaState>,
    pub(in crate::features::preferences) colors: Vec<KeywordColorField>,
    pub(in crate::features::preferences) query: String,
    pub(in crate::features::preferences) session: Option<KeywordEditSession>,
    pub(in crate::features::preferences) save_pending: Option<KeywordPendingSave>,
    pub(in crate::features::preferences) error: Option<String>,
    /// When the field is not empty, only the latest preset import/verification results will be displayed at the top of the page.
    preset_notice: Option<KeywordPresetNoticeState>,
    /// The presence of this option indicates that the recently imported batch files are still in transit or require explicit restoration.
    preset_pending: Option<KeywordPresetPending>,
    pub(in crate::features::preferences) undo_receipt: Option<KeywordDeleteUndoReceipt>,
    pub(in crate::features::preferences) list_scroll: ScrollHandle,
    pub(in crate::features::preferences) editor_scroll: ScrollHandle,
    parked_sessions: BTreeMap<String, KeywordEditSession>,
    session_generation: u64,
    _subscriptions: Vec<Subscription>,
    undo_task: Option<Task<()>>,
    undo_generation: u64,
}

impl KeywordEditorState {
    /// Fix the editor's input and scrolling state during panel creation, to avoid redrawing or rebuilding entities or losing focus.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn new(
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索关键词、备注或模式",
                "Search keywords, notes, or match modes",
            ))
        });
        let pattern_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "例如 error、java-test 或 error|exception",
                "For example error, java-test, or error|exception",
            ))
        });
        let note_input = cx.new(|cx| {
            // The render layer in `render_keyword_highlights.rs` has a fixed height through
            // `.h(px(56.))`. `auto_grow` is removed to prevent remarks from overflowing and
            // covering the controls below. Additionally, `tab_indent` is disabled to maintain the
            // focus navigation of forms at `Tab` and `Shift-Tab`.
            TextareaState::new(window, cx)
                .placeholder(crate::locale::text(
                    "可选，用于说明规则用途",
                    "Optional rule note",
                ))
                .tab_indent(false)
        });

        let mut subscriptions = vec![
            cx.subscribe(&search_input, |panel, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    panel.keyword_editor.query = input.read(cx).value().to_string();
                    cx.notify();
                }
            }),
            cx.subscribe(&pattern_input, |panel, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    panel.update_keyword_editor_pattern(input.read(cx).value().to_string(), cx);
                }
            }),
            cx.subscribe(&note_input, |panel, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    panel.update_keyword_editor_note(input.read(cx).value().to_string(), cx);
                }
            }),
        ];

        let mut colors = Vec::with_capacity(KeywordColorTarget::ALL.len());
        for target in KeywordColorTarget::ALL {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("#RRGGBB"));
            let picker = cx
                .new(|cx| ColorPickerState::new(window, cx).default_value(target.fallback_color()));
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |panel, input, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        panel.update_keyword_editor_color_text(
                            target,
                            input.read(cx).value().to_string(),
                            window,
                            cx,
                        );
                    }
                },
            ));
            subscriptions.push(cx.subscribe_in(
                &picker,
                window,
                move |panel, _, event: &ColorPickerEvent, window, cx| {
                    let ColorPickerEvent::Change(color) = event;
                    panel.update_keyword_editor_color(
                        target,
                        color.map(|color| color.to_hex()),
                        window,
                        cx,
                    );
                },
            ));
            let panel = cx.entity().downgrade();
            let on_sample: super::super::color_picker::ScreenColorPickerCallback =
                std::rc::Rc::new(move |picker, window, cx| {
                    let _ = panel.update(cx, |panel, cx| {
                        panel.sample_keyword_screen_color(picker, window, cx)
                    });
                });
            let picker_view = cx.new(|cx| {
                super::super::color_picker::ColorPickerView::new(
                    picker.clone(),
                    Some(on_sample),
                    window,
                    cx,
                )
            });
            colors.push(KeywordColorField {
                target,
                input,
                picker,
                picker_view,
            });
        }

        Self {
            search_input,
            pattern_input,
            note_input,
            colors,
            query: String::new(),
            session: None,
            save_pending: None,
            error: None,
            preset_notice: None,
            preset_pending: None,
            undo_receipt: None,
            list_scroll: ScrollHandle::default(),
            editor_scroll: ScrollHandle::default(),
            parked_sessions: BTreeMap::new(),
            session_generation: 0,
            _subscriptions: subscriptions,
            undo_task: None,
            undo_generation: 0,
        }
    }

    /// Each new session creates a new generation. Even if the rule ID is the same, the old asynchronous reply cannot be reused.
    ///
    /// @author kongweiguang
    fn next_session_generation(&mut self) -> u64 {
        self.session_generation = self.session_generation.wrapping_add(1);
        self.session_generation
    }

    /// Only those sessions that have been modified or pending confirmation will be retained. The switching rules will not lose any unsubmitted inputs.
    ///
    /// @author kongweiguang
    fn park_current_session(&mut self) {
        if let Some(session) = self.session.take()
            && (session.is_new
                || session.base.as_ref() != Some(&session.draft)
                || self.save_pending.as_ref().is_some_and(|pending| {
                    pending.generation == session.generation && pending.rule.id == session.draft.id
                }))
        {
            self.parked_sessions
                .insert(session.draft.id.clone(), session);
        }
    }

    /// Prioritize restoring local drafts of the same rule. Clean the session by establishing a baseline based on the latest saved values.
    ///
    /// @author kongweiguang
    fn session_for_rule(&mut self, rule: TerminalKeywordHighlightRule) -> KeywordEditSession {
        if let Some(mut session) = self.parked_sessions.remove(&rule.id) {
            if !session.is_new && session.base.as_ref() == Some(&session.draft) {
                session.base = Some(rule.clone());
                session.draft = rule;
            }
            session
        } else {
            let generation = self.next_session_generation();
            existing_session(rule, generation)
        }
    }

    /// The new draft can be restored after the saved rules are resumed. The button indicates the actual subsequent steps to take.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn has_parked_new(&self) -> bool {
        self.parked_sessions.values().any(|session| session.is_new)
    }

    /// Closing the gate will cover all local drafts, but it will not misclassify snapshots that have been submitted and for which no receipt has been received as unsubmitted.
    ///
    /// @author kongweiguang
    pub(super) fn has_unsaved_drafts(&self) -> bool {
        self.session
            .iter()
            .chain(self.parked_sessions.values())
            .any(|session| {
                let dirty = session.is_new || session.base.as_ref() != Some(&session.draft);
                let submitted = self.save_pending.as_ref().is_some_and(|pending| {
                    pending.owns_session(session) && pending.draft == session.draft
                });
                dirty && !submitted
            })
    }
}

impl PreferencesPanel {
    /// File selection and bounded loading share the same import generation, ensuring that only the currently editable drafts can receive the parsing results.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn choose_terminal_theme(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() || self.theme_import_loading {
            return;
        }
        self.theme_import_generation = self.theme_import_generation.wrapping_add(1);
        let generation = self.theme_import_generation;
        self.theme_import_loading = true;
        self.theme_import_error = None;
        let paths = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择终端主题文件",
                "Choose a terminal theme file",
            )),
        });
        let loader = self.theme_import_loader.clone();
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let selection = paths.await;
            let active = this
                .update(cx, |panel, _| {
                    panel.theme_import_generation == generation && panel.theme_import_loading
                })
                .unwrap_or(false);
            if !active {
                return;
            }
            let result = match selection {
                Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                    Some(path) => Some(
                        executor
                            .run(move |cancel| async move {
                                if cancel.is_cancelled() {
                                    return Err(AppError::cancelled("主题导入已取消"));
                                }
                                let (extension, name) = validate_theme_path(&path)?;
                                let loader = loader.ok_or_else(|| {
                                    AppError::infrastructure("主题文件加载服务尚未配置")
                                })?;
                                let bytes =
                                    loader.load_theme_file(&path, MAX_THEME_IMPORT_BYTES).await;
                                if cancel.is_cancelled() {
                                    return Err(AppError::cancelled("主题导入已取消"));
                                }
                                parse_theme(extension, &bytes?, &name)
                            })
                            .await,
                    ),
                    None => None,
                },
                Ok(Ok(None)) => None,
                Ok(Err(_)) | Err(_) => Some(Err(AppError::infrastructure("系统文件选择器不可用"))),
            };
            let _ = this.update_in(cx, |panel, _, cx| {
                if panel.theme_import_generation != generation {
                    return;
                }
                panel.theme_import_loading = false;
                match result {
                    None => {}
                    Some(Err(error)) => {
                        panel.theme_import_error = Some(error.public_message().to_owned())
                    }
                    Some(Ok(parsed)) if panel.settings_controls_locked() => {
                        panel.theme_import_error = Some(
                            crate::locale::text(
                                "设置暂不可编辑，请稍后重试。",
                                "Settings are currently read-only. Try again later.",
                            )
                            .to_string(),
                        );
                        let _ = parsed;
                    }
                    Some(Ok(parsed)) => {
                        let Some(settings) = panel.settings.as_ref().map(|draft| draft.value())
                        else {
                            panel.theme_import_error = Some(
                                crate::locale::text(
                                    "设置尚未加载，请重试。",
                                    "Settings are not loaded. Try again.",
                                )
                                .to_string(),
                            );
                            cx.notify();
                            return;
                        };
                        if settings.terminal.custom_color_schemes.len() >= 32 {
                            panel.theme_import_error = Some(
                                crate::locale::text(
                                    "自定义主题最多 32 套。",
                                    "At most 32 custom themes can be saved.",
                                )
                                .to_string(),
                            );
                        } else {
                            let id = loop {
                                let id = uuid::Uuid::new_v4().to_string();
                                if !settings
                                    .terminal
                                    .custom_color_schemes
                                    .iter()
                                    .any(|scheme| scheme.id == id)
                                {
                                    break id;
                                }
                            };
                            let scheme = parsed.into_scheme(id.clone());
                            panel.edit_settings(
                                |settings| {
                                    settings.terminal.custom_color_schemes.push(scheme);
                                    settings.terminal.custom_color_scheme_id = Some(id);
                                },
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Clean up all preset local feedback and unacknowledged tracking data. This can be achieved through a unified process of reloading, discarding, and resetting, thereby preventing external parties from directly accessing internal state information.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn clear_keyword_preset_state(&mut self) {
        self.keyword_editor.preset_notice = None;
        self.keyword_editor.preset_pending = None;
    }

    /// When the user continues to edit rules or switches the main switch, the prompt for expired imports is cleared. However, the status of batches in transit is retained for verification of the actual number of items persisted to disk.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn clear_keyword_preset_notice(&mut self) {
        self.keyword_editor.preset_notice = None;
    }

    /// Closing only discards unsubmitted edits; the CASs that have been sent will remain in their respective sessions, so that late receipts can still be verified.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn discard_pending_keyword_rule(&mut self) {
        let pending = self.keyword_editor.save_pending.as_ref().map(|pending| {
            (
                pending.rule.id.clone(),
                pending.generation,
                pending.draft.clone(),
            )
        });
        if let Some((id, generation, draft)) = pending {
            if let Some(session) = self.keyword_editor.session.as_mut() {
                if session.generation == generation && session.draft.id == id {
                    session.draft.clone_from(&draft);
                } else {
                    self.keyword_editor.session = None;
                }
            }
            self.keyword_editor.parked_sessions.retain(|_, session| {
                if session.generation == generation && session.draft.id == id {
                    session.draft.clone_from(&draft);
                    true
                } else {
                    false
                }
            });
        } else {
            self.keyword_editor.session = None;
            self.keyword_editor.parked_sessions.clear();
        }
        self.keyword_editor.error = None;
        self.clear_keyword_preset_state();
    }

    /// Only the clean drafts are synchronized when rules change. The drafts that the user is currently editing remain unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_keyword_editor(
        &mut self,
        rules: &[TerminalKeywordHighlightRule],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing_id = self
            .keyword_editor
            .session
            .as_ref()
            .filter(|session| !session.is_new)
            .map(|session| session.draft.id.clone());
        let selected = existing_id
            .as_deref()
            .and_then(|id| rules.iter().find(|rule| rule.id == id));

        let mut replacement = None;
        match self.keyword_editor.session.as_mut() {
            Some(session) if session.is_new => return,
            Some(session) if session.base.as_ref() != Some(&session.draft) => return,
            Some(session) => {
                if let Some(rule) = selected {
                    session.base = Some(rule.clone());
                    session.draft = rule.clone();
                } else {
                    replacement = rules.first().cloned();
                }
            }
            None => replacement = rules.first().cloned(),
        }
        if let Some(rule) = replacement {
            self.keyword_editor.session = Some(self.keyword_editor.session_for_rule(rule));
        } else if selected.is_none()
            && self
                .keyword_editor
                .session
                .as_ref()
                .is_some_and(|session| !session.is_new)
        {
            self.keyword_editor.session = None;
        }
        self.sync_keyword_editor_inputs(window, cx);
    }

    /// Load editing fields based on individual rules. If there are no selected rules, the input field remains blank, allowing for the creation of new rules.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn sync_keyword_editor_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self
            .keyword_editor
            .session
            .as_ref()
            .map(|session| session.draft.clone());
        let pattern = draft
            .as_ref()
            .map(|rule| rule.pattern.clone())
            .unwrap_or_default();
        let note = draft
            .as_ref()
            .map(|rule| rule.note.clone())
            .unwrap_or_default();
        set_input(&self.keyword_editor.pattern_input, pattern, window, cx);
        set_textarea(&self.keyword_editor.note_input, note, window, cx);
        for color in &self.keyword_editor.colors {
            let value = KeywordColorTarget::setting_value(
                color.target,
                draft.as_ref().and_then(|rule| rule.custom_colors.as_ref()),
            );
            set_input(&color.input, value.clone().unwrap_or_default(), window, cx);
            let picker_value = value
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or_else(|| color.target.fallback_color());
            color
                .picker
                .update(cx, |state, cx| state.set_value(picker_value, window, cx));
        }
    }

    /// One-click import of built-in preset groups: Duplicates are removed, and items are added in
    /// order within each group. All items are saved as a batch within the same setting transaction.
    /// Presets serve only as a source of rules for ordinary users. No changes are made to
    /// individual rule drafts or temporary storage states, nor are overall settings altered. If
    /// there is insufficient space or saving fails, the original rules will be retained, along with
    /// a description of the specific errors. In case of failure, the save operation can be retried
    /// using the existing drafts.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn import_keyword_highlight_preset(
        &mut self,
        group_id: KeywordHighlightPresetGroupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() || self.keyword_editor.save_pending.is_some() {
            return;
        }
        let Some(settings_ref) = self.settings.as_ref() else {
            return;
        };
        if settings_ref.status() == DraftStatus::Saving {
            return;
        }
        let settings_value = settings_ref.value().clone();
        // The new operation first clears any old failed or invalid states, ensuring that issues related to insufficient capacity or duplicate imports are not obscured by past failures.
        self.keyword_editor.preset_notice = None;
        self.keyword_editor.preset_pending = None;
        let previous_highlights = settings_value.terminal.keyword_highlights.clone();
        let empty_state_visible = previous_highlights.rules.is_empty()
            && !self
                .keyword_editor
                .session
                .as_ref()
                .is_some_and(|session| session.is_new);
        let language = match crate::locale::current_language() {
            crate::locale::UiLanguage::ZhCn => KeywordHighlightPresetLanguage::ZhCn,
            crate::locale::UiLanguage::EnUs => KeywordHighlightPresetLanguage::EnUs,
        };
        let plan = plan_keyword_highlight_preset_import_localized(
            &previous_highlights.rules,
            group_id,
            language,
        );
        match &plan.outcome {
            KeywordHighlightPresetImportOutcome::AlreadyPresent => {
                self.keyword_editor.preset_notice =
                    Some(KeywordPresetNoticeState::Message(KeywordPresetNotice::Info(
                        crate::locale::text(
                            "该组预设规则已全部存在，未新增。",
                            "All preset rules in this group are already present; nothing was added.",
                        )
                        .to_string(),
                    )));
                cx.notify();
                return;
            }
            KeywordHighlightPresetImportOutcome::CapacityExceeded {
                available,
                required,
            } => {
                self.keyword_editor.preset_notice =
                    Some(KeywordPresetNoticeState::Message(KeywordPresetNotice::Error(
                        crate::locale::text(
                            format!(
                                "剩余容量不足：本次需要新增 {required} 条，当前仅可添加 {available} 条。"
                            ),
                            format!(
                                "Not enough capacity: this group needs {required} new rules, but only {available} can be added."
                            ),
                        )
                        .to_string(),
                    )));
                cx.notify();
                return;
            }
            KeywordHighlightPresetImportOutcome::Imported => {}
        }

        let added_ids = plan
            .added_rules
            .iter()
            .map(|rule| rule.id.clone())
            .collect::<Vec<_>>();
        let skipped = plan.skipped;
        let expected_rule_count = previous_highlights.rules.len() + added_ids.len();
        let new_rules = plan.rules;
        self.edit_settings(
            |settings| settings.terminal.keyword_highlights.rules = new_rules,
            cx,
        );
        let applied = self.settings.as_ref().is_some_and(|draft| {
            draft.value().terminal.keyword_highlights.rules.len() == expected_rule_count
        });
        if !applied {
            self.keyword_editor.preset_notice =
                Some(KeywordPresetNoticeState::Message(KeywordPresetNotice::Error(
                    crate::locale::text(
                        "预设规则未能写入当前设置草稿，请重试。",
                        "Preset rules could not be written to the current settings draft. Try again.",
                    )
                    .to_string(),
                )));
            cx.notify();
            return;
        }
        if !self.save_settings(cx) {
            let reason = self.status.clone().filter(|message| !message.is_empty());
            self.edit_settings(
                |settings| settings.terminal.keyword_highlights = previous_highlights,
                cx,
            );
            let message = match reason {
                Some(reason) => crate::locale::text(
                    format!("未能保存预设规则，已恢复原规则：{reason}"),
                    format!(
                        "Could not save preset rules; the original rules were restored: {reason}"
                    ),
                ),
                None => crate::locale::text(
                    "未能保存预设规则，已恢复原规则；请稍后重试。",
                    "Could not save preset rules. The original rules were restored; try again.",
                ),
            };
            self.keyword_editor.preset_notice = Some(KeywordPresetNoticeState::Message(
                KeywordPresetNotice::Error(message.to_string()),
            ));
            cx.notify();
            return;
        }
        self.keyword_editor.preset_pending = Some(KeywordPresetPending { added_ids, skipped });
        if empty_state_visible {
            // The empty state button will be unmounted at this frame. The search box will be re-mounted at the next frame, ensuring that the focus is transferred properly, so that the focus does not remain on a control that has been removed.
            let focus = self.keyword_editor.search_input.read(cx).focus_handle(cx);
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
        cx.notify();
    }

    /// Reading import feedback: Continues to use DraftStatus to indicate whether the save is successful, failed, conflicting, or unknown. No need for repeated confirmation of results.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn keyword_preset_notice(
        &self,
    ) -> Option<KeywordPresetNotice> {
        if self.keyword_editor.preset_pending.is_some() {
            let draft = self.settings.as_ref()?;
            return match draft.status() {
                DraftStatus::Saving => Some(KeywordPresetNotice::Info(
                    crate::locale::text("正在保存预设规则…", "Saving preset rules…").to_string(),
                )),
                DraftStatus::Failed => Some(KeywordPresetNotice::Error(
                    crate::locale::text(
                        "预设规则未保存，规则已保留；可重试保存。",
                        "Preset rules were not saved. The rules are preserved; retry saving.",
                    )
                    .to_string(),
                )),
                DraftStatus::ExternalConflict => Some(KeywordPresetNotice::Warning(
                    crate::locale::text(
                        "设置已在外部更改，预设规则已保留；请读回核对。",
                        "Settings changed externally. Preset rules are preserved; read back to verify.",
                    )
                    .to_string(),
                )),
                DraftStatus::OutcomeUnknown => Some(KeywordPresetNotice::Warning(
                    crate::locale::text(
                        "保存结果未确认，预设规则已保留；请读回核对。",
                        "The save outcome is unconfirmed. Preset rules are preserved; read back to verify.",
                    )
                    .to_string(),
                )),
                DraftStatus::Ready => self.resolve_keyword_preset_notice(),
            };
        }
        self.resolve_keyword_preset_notice()
    }

    /// Successful feedback indicates that each read is generated based on the current state of the authoritative switch. Snapshots saved after expiration cannot continue to claim that the switch is off.
    ///
    /// @author kongweiguang
    fn resolve_keyword_preset_notice(&self) -> Option<KeywordPresetNotice> {
        self.keyword_editor
            .preset_notice
            .as_ref()
            .map(|notice| match notice {
                KeywordPresetNoticeState::Message(message) => message.clone(),
                KeywordPresetNoticeState::Imported { added, skipped } => {
                    let enabled = self
                        .settings
                        .as_ref()
                        .is_none_or(|draft| draft.value().terminal.keyword_highlights.enabled);
                    KeywordPresetNotice::Success(preset_import_success_message(
                        *added, *skipped, enabled,
                    ))
                }
            })
    }

    /// Restoring existing drafts does not require additional storage space; however, creating or saving new rules still follows the same limit on the number of rules that can be created at once.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn start_keyword_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.screen_color_sampling.cancel();
        if self.settings_controls_locked() {
            return;
        }
        if self
            .keyword_editor
            .session
            .as_ref()
            .is_some_and(|session| session.is_new)
        {
            return;
        }
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value()) else {
            return;
        };
        if settings.terminal.keyword_highlights.rules.len() >= KEYWORD_RULE_LIMIT
            && !self.keyword_editor.has_parked_new()
        {
            self.keyword_editor.error = Some(
                crate::locale::text(
                    format!("关键词规则最多保存 {KEYWORD_RULE_LIMIT} 条。"),
                    format!("At most {KEYWORD_RULE_LIMIT} keyword rules can be saved."),
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let return_rule_id = self
            .keyword_editor
            .session
            .as_ref()
            .map(|session| session.draft.id.clone())
            .or_else(|| {
                settings
                    .terminal
                    .keyword_highlights
                    .rules
                    .first()
                    .map(|rule| rule.id.clone())
            });
        self.keyword_editor.park_current_session();
        let pending_new = self
            .keyword_editor
            .parked_sessions
            .iter()
            .find_map(|(id, session)| session.is_new.then(|| id.clone()));
        self.keyword_editor.session = if let Some(id) = pending_new {
            self.keyword_editor.parked_sessions.remove(&id)
        } else {
            let generation = self.keyword_editor.next_session_generation();
            Some(KeywordEditSession {
                base: None,
                draft: TerminalKeywordHighlightRule::new("", ""),
                is_new: true,
                return_rule_id,
                generation,
                last_submitted: None,
            })
        };
        self.keyword_editor.error = None;
        self.keyword_editor.preset_notice = None;
        self.keyword_editor
            .editor_scroll
            .set_offset(Default::default());
        self.sync_keyword_editor_inputs(window, cx);
        cx.notify();
    }

    /// When switching between rules, it’s recommended to save the current draft by using the stable ID. This prevents loss of edited changes when clicking on the list or creating new entries.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn select_keyword_rule(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.screen_color_sampling.cancel();
        if self
            .keyword_editor
            .session
            .as_ref()
            .is_some_and(|session| session.draft.id == id)
        {
            return;
        }
        let Some(rule) = self.settings.as_ref().and_then(|draft| {
            draft
                .value()
                .terminal
                .keyword_highlights
                .rules
                .iter()
                .find(|rule| rule.id == id)
                .cloned()
        }) else {
            return;
        };
        self.keyword_editor.park_current_session();
        self.keyword_editor.session = Some(self.keyword_editor.session_for_rule(rule));
        self.keyword_editor.error = None;
        self.keyword_editor.preset_notice = None;
        self.keyword_editor
            .editor_scroll
            .set_offset(Default::default());
        self.sync_keyword_editor_inputs(window, cx);
        cx.notify();
    }

    /// Making changes to the input will only modify the current draft version. The new length will be calculated based on the number of Unicode characters, and the changes will be reflected immediately on the interface.
    fn update_keyword_editor_pattern(&mut self, value: String, cx: &mut Context<Self>) {
        self.update_keyword_rule_draft(
            |draft| draft.pattern = truncate_chars(value, KEYWORD_PATTERN_LIMIT),
            cx,
        );
    }

    /// Notes are only stored in the current draft version. This limitation ensures consistency with the validation requirements of the application.
    fn update_keyword_editor_note(&mut self, value: String, cx: &mut Context<Self>) {
        self.update_keyword_rule_draft(
            |draft| draft.note = truncate_chars(value, KEYWORD_NOTE_LIMIT),
            cx,
        );
    }

    /// The HEX field contains some text that is still being edited. Only valid colors will be synced to the color palette; the rest will remain in the draft version for verification purposes.
    fn update_keyword_editor_color_text(
        &mut self,
        target: KeywordColorTarget,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = value.trim().to_ascii_uppercase();
        let setting_value = (!value.is_empty()).then_some(value.clone());
        self.apply_keyword_editor_color(target, setting_value, cx);
        if let (Some(color), Some(field)) = (
            parse_hex_color(&value),
            self.keyword_editor
                .colors
                .iter()
                .find(|field| field.target == target),
        ) {
            field
                .picker
                .update(cx, |state, cx| state.set_value(color, window, cx));
        }
    }

    /// The color selection interface uses the same update mechanism as the HEX input, thereby avoiding any conflicts or discrepancies in the theme’s color settings.
    pub(in crate::features::preferences) fn update_keyword_editor_color(
        &mut self,
        target: KeywordColorTarget,
        value: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = value.map(|value| value.to_ascii_uppercase());
        self.apply_keyword_editor_color(target, value.clone(), cx);
        if let Some(field) = self
            .keyword_editor
            .colors
            .iter()
            .find(|field| field.target == target)
        {
            set_input(&field.input, value.unwrap_or_default(), window, cx);
        }
    }

    /// Write a single color value into one of the two topics, while keeping the other topic unchanged, and using the same color for the other topic as well.
    fn apply_keyword_editor_color(
        &mut self,
        target: KeywordColorTarget,
        value: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.update_keyword_rule_draft(
            |draft| {
                target.update(
                    draft.custom_colors.get_or_insert_with(Default::default),
                    value,
                );
            },
            cx,
        );
    }

    /// When the custom color palette is switched between different themes, the currently saved colors of both themes are copied. When the application is reopened, the user’s previously saved colors will be retained.
    pub(in crate::features::preferences) fn set_keyword_rule_style(
        &mut self,
        style: TerminalKeywordHighlightStyle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.keyword_editor.session.as_mut() {
            if style == TerminalKeywordHighlightStyle::Custom
                && session.draft.custom_colors.is_none()
            {
                session.draft.custom_colors = Some(preset_custom_colors(session.draft.style));
            }
            session.draft.style = style;
            self.keyword_editor.error = None;
            self.keyword_editor.preset_notice = None;
            self.sync_keyword_editor_inputs(window, cx);
            cx.notify();
        }
    }

    /// The matching method and case-sensitive setting only affect the draft rules. The existing rules in the list remain unchanged.
    pub(in crate::features::preferences) fn update_keyword_rule_draft(
        &mut self,
        update: impl FnOnce(&mut TerminalKeywordHighlightRule),
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.keyword_editor.session.as_mut() {
            update(&mut session.draft);
            self.keyword_editor.error = None;
            self.keyword_editor.preset_notice = None;
            cx.notify();
        }
    }

    /// Save by executing the same rule verification first, and freeze the session generation and the original draft to isolate any subsequent rule changes.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn save_keyword_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        if self.keyword_editor.save_pending.is_some() {
            return;
        }
        let Some(session) = self.keyword_editor.session.as_ref() else {
            return;
        };
        let mut candidate = session.draft.clone();
        let is_new = session.is_new;
        let draft = session.draft.clone();
        let generation = session.generation;
        let base = session.base.clone();
        let last_submitted = session.last_submitted.clone();
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        let rules = &settings.terminal.keyword_highlights.rules;
        let existing = rules.iter().find(|rule| rule.id == candidate.id);
        let retrying = existing.is_some() && existing == last_submitted.as_ref();
        if is_new && existing.is_some() && !retrying {
            self.keyword_editor.error = Some(
                crate::locale::text("规则 ID 冲突。", "The rule ID conflicts with another rule.")
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let error = validate_keyword_rule(&candidate, rules, is_new && !retrying);
        if let Some(error) = error {
            self.keyword_editor.error = Some(error);
            cx.notify();
            return;
        }

        candidate.pattern = candidate.pattern.trim().to_owned();
        candidate.note = candidate.note.trim().to_owned();
        normalize_rule_colors(&mut candidate);
        if !is_new && !retrying && base.as_ref() == Some(&candidate) && existing == Some(&candidate)
        {
            if let Some(session) = self.keyword_editor.session.as_mut() {
                session.draft = candidate;
            }
            self.keyword_editor.error = None;
            self.sync_keyword_editor_inputs(window, cx);
            cx.notify();
            return;
        }
        let mut next = settings.terminal.keyword_highlights.clone();
        if is_new && !retrying {
            next.rules.push(candidate.clone());
        } else if let Some(rule) = next.rules.iter_mut().find(|rule| rule.id == candidate.id) {
            if base.as_ref() != Some(&*rule) && !retrying {
                self.keyword_editor.error = Some(crate::locale::text(
                    "规则已在外部更改，草稿仍保留；请核对后取消或重新编辑。",
                    "This rule changed externally. The draft is retained; review it before cancelling or editing again.",
                ).to_string());
                cx.notify();
                return;
            }
            *rule = candidate.clone();
        } else {
            self.keyword_editor.error = Some(
                crate::locale::text(
                    "规则已从设置中移除，未保存编辑内容。",
                    "This rule was removed from settings; the draft was not saved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if let Some(session) = self.keyword_editor.session.as_mut() {
            session.last_submitted = Some(candidate.clone());
        }
        self.keyword_editor.save_pending = Some(KeywordPendingSave {
            rule: candidate,
            draft,
            generation,
        });
        self.edit_settings(|settings| settings.terminal.keyword_highlights = next, cx);
        self.keyword_editor.error = None;
        if !self.save_settings(cx) {
            self.fail_keyword_rule_save(cx);
        }
        let _ = window;
        cx.notify();
    }

    /// The reply form is updated only for the same rule and generation of the session. The editor after the switch and the newer drafts remain unchanged.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_keyword_rule_saved(
        &mut self,
        saved: &SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(preset_pending) = self.keyword_editor.preset_pending.take() {
            let saved_rules = &saved.terminal.keyword_highlights.rules;
            let persisted_added = preset_pending
                .added_ids
                .iter()
                .filter(|id| saved_rules.iter().any(|rule| &rule.id == *id))
                .count();
            if persisted_added > 0 {
                self.keyword_editor.preset_notice = Some(KeywordPresetNoticeState::Imported {
                    added: persisted_added,
                    skipped: preset_pending.skipped,
                });
            } else {
                self.keyword_editor.preset_notice = None;
            }
            cx.notify();
        } else if self
            .keyword_editor
            .preset_notice
            .as_ref()
            .is_some_and(|notice| !notice.is_success())
        {
            self.keyword_editor.preset_notice = None;
            cx.notify();
        }
        let Some(pending) = self.keyword_editor.save_pending.as_ref() else {
            return;
        };
        let Some(rule) = saved
            .terminal
            .keyword_highlights
            .rules
            .iter()
            .find(|rule| rule.id == pending.rule.id)
        else {
            return;
        };
        if rule != &pending.rule {
            return;
        }
        let Some(pending) = self.keyword_editor.save_pending.take() else {
            return;
        };
        let active_matches = self.keyword_editor.session.as_ref().is_some_and(|session| {
            session.generation == pending.generation && session.draft.id == rule.id
        });
        if active_matches {
            if let Some(session) = self.keyword_editor.session.as_mut() {
                apply_keyword_save_receipt(session, &pending, rule);
            }
            self.keyword_editor.error = None;
            self.sync_keyword_editor_inputs(window, cx);
        } else if let Some(session) = self.keyword_editor.parked_sessions.get_mut(&rule.id)
            && session.generation == pending.generation
        {
            apply_keyword_save_receipt(session, &pending, rule);
        }
        cx.notify();
    }

    /// If the CAS fails, the original edit draft will be retained and the save operation will be unlocked for retrying. If the result is unknown, further waiting is required for read-back verification.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn fail_keyword_rule_save(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if let Some(pending) = self.keyword_editor.save_pending.take() {
            self.restore_failed_keyword_projection(&pending.rule, cx);
            if self.keyword_editor.session.as_ref().is_some_and(|session| {
                session.generation == pending.generation && session.draft.id == pending.rule.id
            }) {
                self.keyword_editor.error = Some(
                    crate::locale::text(
                        "规则未保存，编辑内容仍保留；修正后可以重试。",
                        "The rule was not saved. The draft is retained and can be retried.",
                    )
                    .to_string(),
                );
            }
            cx.notify();
        }
    }

    /// Only rules that have been partially retracted will be considered successful. During saving, any errors in the current projection can be corrected without replaying or overwriting other edits.
    ///
    /// @author kongweiguang
    fn restore_failed_keyword_projection(
        &mut self,
        submitted: &TerminalKeywordHighlightRule,
        cx: &mut Context<Self>,
    ) {
        let rollback = self.settings.as_ref().and_then(|settings| {
            let current = settings
                .value()
                .terminal
                .keyword_highlights
                .rules
                .iter()
                .find(|rule| rule.id == submitted.id);
            (current == Some(submitted)).then(|| {
                let confirmed = settings
                    .baseline_value()
                    .terminal
                    .keyword_highlights
                    .rules
                    .iter()
                    .find(|rule| rule.id == submitted.id)
                    .cloned();
                (settings.value().clone(), confirmed, settings.status())
            })
        });
        let Some((mut value, confirmed, status)) = rollback else {
            return;
        };
        let rules = &mut value.terminal.keyword_highlights.rules;
        if let Some(index) = rules.iter().position(|rule| rule.id == submitted.id) {
            if let Some(confirmed) = confirmed {
                rules[index] = confirmed;
            } else {
                rules.remove(index);
            }
        }
        if status == super::super::DraftStatus::Saving {
            if self
                .settings
                .as_mut()
                .is_some_and(|draft| draft.replace_value_during_save(value.clone()).is_ok())
            {
                self.refresh_settings_issues();
                cx.emit(PreferencesEvent::SettingsPreview(value));
                cx.notify();
            }
        } else if !self.settings_controls_locked() {
            self.edit_settings(|settings| *settings = value, cx);
        }
    }

    /// Cancel will only discard the current session, and restore the independently saved drafts when returning to the previous rules.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_keyword_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.keyword_editor.save_pending.is_some() {
            return;
        }
        self.screen_color_sampling.cancel();
        let failed_submission = self
            .keyword_editor
            .session
            .as_ref()
            .and_then(|session| session.last_submitted.as_ref().cloned());
        if let Some(submitted) = failed_submission {
            self.restore_failed_keyword_projection(&submitted, cx);
        }
        let return_rule_id = self
            .keyword_editor
            .session
            .as_ref()
            .and_then(|session| session.return_rule_id.clone());
        let current_id = self
            .keyword_editor
            .session
            .as_ref()
            .filter(|session| !session.is_new)
            .map(|session| session.draft.id.clone());
        let settings = self.settings.as_ref().map(|draft| draft.value().clone());
        let rule = settings.as_ref().and_then(|settings| {
            let rules = &settings.terminal.keyword_highlights.rules;
            current_id
                .as_deref()
                .or(return_rule_id.as_deref())
                .and_then(|id| rules.iter().find(|rule| rule.id == id))
                .or_else(|| rules.first())
                .cloned()
        });
        self.keyword_editor.session = None;
        self.keyword_editor.session = rule.map(|rule| {
            if current_id.is_some() {
                self.keyword_editor.parked_sessions.remove(&rule.id);
            }
            self.keyword_editor.session_for_rule(rule)
        });
        self.keyword_editor.error = None;
        self.keyword_editor.preset_notice = None;
        self.keyword_editor
            .editor_scroll
            .set_offset(Default::default());
        self.sync_keyword_editor_inputs(window, cx);
        cx.notify();
    }

    /// Synchronize changes to individual rule fields across three locations: the list, the currently open draft, and the temporary draft. This prevents rollback of the list operations when saving the edited draft.
    ///
    /// @author kongweiguang
    fn mutate_keyword_rule(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        apply: impl Fn(&mut TerminalKeywordHighlightRule),
    ) {
        if self.settings_controls_locked() || self.keyword_editor.save_pending.is_some() {
            return;
        }
        self.keyword_editor.preset_notice = None;
        self.edit_settings(
            |settings| {
                if let Some(rule) = settings
                    .terminal
                    .keyword_highlights
                    .rules
                    .iter_mut()
                    .find(|rule| rule.id == id)
                {
                    apply(rule);
                }
            },
            cx,
        );
        for session in self
            .keyword_editor
            .session
            .as_mut()
            .filter(|session| session.draft.id == id)
            .into_iter()
            .chain(self.keyword_editor.parked_sessions.get_mut(id))
        {
            apply(&mut session.draft);
            if let Some(base) = session.base.as_mut() {
                apply(base);
            }
        }
    }

    /// Switching the rule enablement status will synchronize the cached drafts, preventing rollbacks during the restoration of old drafts.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn toggle_keyword_rule(
        &mut self,
        id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.mutate_keyword_rule(id, cx, |rule| rule.enabled = enabled);
    }

    /// The list of actions is synchronized with the actions selected for opening or saving. This ensures that any changes made to the draft during the editing process will not overwrite the actions chosen by the user.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn set_keyword_rule_trigger(
        &mut self,
        id: &str,
        action: TerminalKeywordTriggerAction,
        cx: &mut Context<Self>,
    ) {
        self.mutate_keyword_rule(id, cx, |rule| rule.trigger_action = action);
    }

    /// During the saving process, rearrangement is prohibited to avoid overlapping of list operations with rules snapshots that need to be confirmed.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn move_keyword_rule(
        &mut self,
        id: &str,
        offset: isize,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() || self.keyword_editor.save_pending.is_some() {
            return;
        }
        self.keyword_editor.preset_notice = None;
        self.edit_settings(
            |settings| {
                let rules = &mut settings.terminal.keyword_highlights.rules;
                let Some(index) = rules.iter().position(|rule| rule.id == id) else {
                    return;
                };
                let target = index
                    .saturating_add_signed(offset)
                    .min(rules.len().saturating_sub(1));
                if target < rules.len() {
                    let rule = rules.remove(index);
                    rules.insert(target, rule);
                }
            },
            cx,
        );
    }

    /// Drag-and-drop operations are located based on the stable ID, and they follow the rules for saving the gate. They do not rely on temporary locations determined by filtering results.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn move_keyword_rule_before(
        &mut self,
        source_id: &str,
        target_id: &str,
        cx: &mut Context<Self>,
    ) {
        if source_id == target_id
            || self.settings_controls_locked()
            || self.keyword_editor.save_pending.is_some()
        {
            return;
        }
        self.keyword_editor.preset_notice = None;
        self.edit_settings(
            |settings| {
                let rules = &mut settings.terminal.keyword_highlights.rules;
                let Some(source_index) = rules.iter().position(|rule| rule.id == source_id) else {
                    return;
                };
                let Some(target_index) = rules.iter().position(|rule| rule.id == target_id) else {
                    return;
                };
                let source = rules.remove(source_index);
                let adjusted_target = if source_index < target_index {
                    target_index - 1
                } else {
                    target_index
                };
                rules.insert(adjusted_target, source);
            },
            cx,
        );
    }

    /// Deleting a file will keep its original order and current status as a draft. When canceling the operation, both will be restored to their previous states.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn delete_selected_keyword_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() || self.keyword_editor.save_pending.is_some() {
            return;
        }
        let Some(session) = self
            .keyword_editor
            .session
            .as_ref()
            .filter(|session| !session.is_new)
        else {
            return;
        };
        let id = session.draft.id.clone();
        let deleted_session = session.clone();
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        let Some(index) = settings
            .terminal
            .keyword_highlights
            .rules
            .iter()
            .position(|rule| rule.id == id)
        else {
            return;
        };
        let deleted = settings.terminal.keyword_highlights.rules[index].clone();
        let mut rules = settings.terminal.keyword_highlights.rules.clone();
        rules.remove(index);
        self.keyword_editor.preset_notice = None;
        self.edit_settings(
            |settings| settings.terminal.keyword_highlights.rules = rules.clone(),
            cx,
        );
        let next = rules.get(index.min(rules.len().saturating_sub(1))).cloned();
        self.keyword_editor.session = next.map(|rule| self.keyword_editor.session_for_rule(rule));
        self.keyword_editor.error = None;
        self.keyword_editor
            .editor_scroll
            .set_offset(Default::default());
        self.sync_keyword_editor_inputs(window, cx);
        self.keyword_editor.undo_generation = self.keyword_editor.undo_generation.wrapping_add(1);
        let generation = self.keyword_editor.undo_generation;
        self.keyword_editor.undo_receipt = Some(KeywordDeleteUndoReceipt {
            expires_at: Instant::now() + KEYWORD_DELETE_UNDO_WINDOW,
            index,
            rule: deleted,
            session: deleted_session,
            generation,
        });
        let timer_generation = generation;
        self.keyword_editor.undo_task = Some(cx.spawn(async move |panel_entity, cx| {
            cx.background_executor()
                .timer(KEYWORD_DELETE_UNDO_WINDOW)
                .await;
            let _ = panel_entity.update(cx, |panel, cx| {
                if panel.keyword_editor.undo_generation == timer_generation {
                    panel.keyword_editor.undo_receipt = None;
                    panel.keyword_editor.undo_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// The undo operation only works when the original rule ID still exists. It saves the current draft temporarily to prevent overwriting any subsequent edits.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn undo_keyword_rule_delete(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        let Some(receipt) = self.keyword_editor.undo_receipt.take() else {
            return;
        };
        // The timer may not have acquired the UI thread yet. It still uses the deadline and generation deletion checks to prevent late clicks from resurrecting old rules.
        if receipt.generation != self.keyword_editor.undo_generation
            || receipt.expires_at <= Instant::now()
        {
            self.keyword_editor.undo_task = None;
            cx.notify();
            return;
        }
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            self.keyword_editor.undo_receipt = Some(receipt);
            return;
        };
        if settings
            .terminal
            .keyword_highlights
            .rules
            .iter()
            .any(|rule| rule.id == receipt.rule.id)
        {
            self.keyword_editor.undo_task = None;
            cx.notify();
            return;
        }
        if settings.terminal.keyword_highlights.rules.len() >= KEYWORD_RULE_LIMIT {
            self.keyword_editor.undo_receipt = Some(receipt);
            self.status = Some(
                crate::locale::text(
                    format!("规则已达 {KEYWORD_RULE_LIMIT} 条，无法撤销删除。"),
                    format!("The {KEYWORD_RULE_LIMIT}-rule limit prevents restoring this rule."),
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let mut rules = settings.terminal.keyword_highlights.rules;
        rules.insert(receipt.index.min(rules.len()), receipt.rule.clone());
        self.keyword_editor.preset_notice = None;
        self.edit_settings(
            |settings| settings.terminal.keyword_highlights.rules = rules,
            cx,
        );
        self.keyword_editor.park_current_session();
        self.keyword_editor.session = Some(receipt.session);
        self.keyword_editor.undo_generation = self.keyword_editor.undo_generation.wrapping_add(1);
        self.keyword_editor.undo_task = None;
        self.keyword_editor.error = None;
        self.keyword_editor
            .editor_scroll
            .set_offset(Default::default());
        self.sync_keyword_editor_inputs(window, cx);
        cx.notify();
    }
}

/// When under heavy load, the existing clean editing baseline with predefined rules can be restored. The identity of these rules is always determined by the application constructor.
///
/// @author kongweiguang
fn existing_session(rule: TerminalKeywordHighlightRule, generation: u64) -> KeywordEditSession {
    KeywordEditSession {
        base: Some(rule.clone()),
        draft: rule,
        is_new: false,
        return_rule_id: None,
        generation,
        last_submitted: None,
    }
}

/// Only the submitted baselines are promoted; if the session has already generated updated inputs, the receipt cannot overwrite these inputs.
///
/// @author kongweiguang
fn apply_keyword_save_receipt(
    session: &mut KeywordEditSession,
    pending: &KeywordPendingSave,
    rule: &TerminalKeywordHighlightRule,
) {
    if session.draft == pending.draft {
        session.draft = rule.clone();
    }
    session.base = Some(rule.clone());
    session.is_new = false;
    session.last_submitted = None;
}

/// Trimming using Unicode characters instead of UTF-8 bytes, maintaining the same character count constraints as in the main version.
///
/// @author kongweiguang
fn truncate_chars(value: String, limit: usize) -> String {
    value.chars().take(limit).collect()
}

/// Only values in the format #RRGGBB are accepted. Please avoid submitting invalid or transparent-colored values for the terminal color mapping.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn parse_hex_color(value: &str) -> Option<gpui_kit::Hsla> {
    let digits = value.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(rgb(u32::from_str_radix(digits, 16).ok()?).into())
}

/// Eight default settings have been mapped to complete sets of foreground/background combinations for both themes.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn preset_custom_colors(
    style: TerminalKeywordHighlightStyle,
) -> TerminalKeywordHighlightCustomColors {
    use TerminalKeywordHighlightStyle as Style;
    let (light_foreground, light_background, dark_foreground, dark_background) = match style {
        Style::Red => ("#991B1B", "#FEE2E2", "#FCA5A5", "#450A0A"),
        Style::Orange => ("#9A3412", "#FFEDD5", "#FDBA74", "#431407"),
        Style::Yellow | Style::Custom => ("#854D0E", "#FEF9C3", "#FDE047", "#422006"),
        Style::Green => ("#166534", "#DCFCE7", "#86EFAC", "#052E16"),
        Style::Cyan => ("#155E75", "#CFFAFE", "#67E8F9", "#083344"),
        Style::Blue => ("#1E40AF", "#DBEAFE", "#93C5FD", "#172554"),
        Style::Purple => ("#6B21A8", "#F3E8FF", "#D8B4FE", "#3B0764"),
        Style::Pink => ("#9D174D", "#FCE7F3", "#F9A8D4", "#500724"),
    };
    TerminalKeywordHighlightCustomColors {
        light: kerminal_application::preferences::TerminalKeywordHighlightColorPair {
            foreground: Some(light_foreground.to_owned()),
            background: Some(light_background.to_owned()),
        },
        dark: kerminal_application::preferences::TerminalKeywordHighlightColorPair {
            foreground: Some(dark_foreground.to_owned()),
            background: Some(dark_background.to_owned()),
        },
    }
}

/// Before saving, verify the upper limit of rules, text length, regular expressions, and the integrity of custom colors.
///
/// @author kongweiguang
fn validate_keyword_rule(
    rule: &TerminalKeywordHighlightRule,
    stored: &[TerminalKeywordHighlightRule],
    is_new: bool,
) -> Option<String> {
    let pattern = rule.pattern.trim();
    if pattern.is_empty() || pattern.chars().count() > KEYWORD_PATTERN_LIMIT {
        return Some(
            crate::locale::text(
                "关键词不能为空且最多 256 个字符。",
                "A keyword is required and must be at most 256 characters.",
            )
            .to_string(),
        );
    }
    if rule.note.chars().count() > KEYWORD_NOTE_LIMIT {
        return Some(
            crate::locale::text(
                "备注最多 160 个字符。",
                "Notes must be at most 160 characters.",
            )
            .to_string(),
        );
    }
    if is_new && stored.len() >= KEYWORD_RULE_LIMIT {
        return Some(
            crate::locale::text(
                format!("关键词规则最多保存 {KEYWORD_RULE_LIMIT} 条。"),
                format!("At most {KEYWORD_RULE_LIMIT} keyword rules can be saved."),
            )
            .to_string(),
        );
    }
    if stored
        .iter()
        .filter(|candidate| candidate.id == rule.id)
        .count()
        > 1
    {
        return Some(
            crate::locale::text("规则 ID 冲突。", "The rule ID conflicts with another rule.")
                .to_string(),
        );
    }
    if rule.match_mode == TerminalKeywordHighlightMatchMode::Regex {
        if ["(?=", "(?!", "(?<=", "(?<!", "\\1", "\\2", "\\k"]
            .iter()
            .any(|unsupported| pattern.contains(unsupported))
        {
            return Some(
                crate::locale::text(
                    "正则不支持查找断言或回溯引用。",
                    "Regular expressions do not support lookaround or backreferences.",
                )
                .to_string(),
            );
        }
        let regex = match regex::RegexBuilder::new(pattern)
            .case_insensitive(!rule.case_sensitive)
            .size_limit(1_000_000)
            .dfa_size_limit(1_000_000)
            .build()
        {
            Ok(regex) => regex,
            Err(_) => {
                return Some(
                    crate::locale::text("正则格式无效。", "The regular expression is invalid.")
                        .to_string(),
                );
            }
        };
        if ["", "a", "0", " ", "中", "ERROR"].iter().any(|probe| {
            regex
                .find_iter(probe)
                .any(|matched| matched.start() == matched.end())
        }) {
            return Some(
                crate::locale::text(
                    "正则不能匹配空文本。",
                    "The regular expression cannot match empty text.",
                )
                .to_string(),
            );
        }
    }
    if rule.style == TerminalKeywordHighlightStyle::Custom {
        let Some(colors) = rule.custom_colors.as_ref() else {
            return Some(
                crate::locale::text(
                    "自定义色板需要配置浅色和深色主题颜色。",
                    "Custom colors are required for both light and dark themes.",
                )
                .to_string(),
            );
        };
        for pair in [&colors.light, &colors.dark] {
            for value in [&pair.foreground, &pair.background].into_iter().flatten() {
                if parse_hex_color(value).is_none() {
                    return Some(
                        crate::locale::text(
                            "颜色格式应为 #RRGGBB。",
                            "Colors must use #RRGGBB format.",
                        )
                        .to_string(),
                    );
                }
            }
        }
        if [&colors.light, &colors.dark]
            .iter()
            .any(|pair| pair.foreground.is_none() && pair.background.is_none())
        {
            return Some(
                crate::locale::text(
                    "自定义色板的浅色和深色主题均需至少设置文字或背景色。",
                    "Each theme needs at least a foreground or background color.",
                )
                .to_string(),
            );
        }
    }
    None
}

/// Before being stored in the database, the color values and sizes are standardized to avoid any meaningful differences due to case sensitivity issues with hexadecimal values.
///
/// @author kongweiguang
fn normalize_rule_colors(rule: &mut TerminalKeywordHighlightRule) {
    let Some(colors) = rule.custom_colors.as_mut() else {
        return;
    };
    for value in [
        &mut colors.light.foreground,
        &mut colors.light.background,
        &mut colors.dark.foreground,
        &mut colors.dark.background,
    ]
    .into_iter()
    .flatten()
    {
        *value = value.trim().to_ascii_uppercase();
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_suggestion_select_mapping.rs"]
mod suggestion_select_mapping_tests;
