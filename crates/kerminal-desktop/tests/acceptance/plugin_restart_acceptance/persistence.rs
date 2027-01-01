//! Real tab drafts, cross-generation recovery, and local save evidence for three-generation restart acceptance.
//!
//! Observe only through formal workspace, NativeRenderer, GPUI pointer events, and plugin settings ports;
//! whether a new process recovered is proven by exact linkage between the previous generation's receipt and the next generation's Tab ID/draft.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use gpui_kit::{AnyWindowHandle, AsyncApp, ElementId, Entity, Role, Window};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, plugin_settings::PluginSettingsService,
};
use kerminal_domain::{identity::TabId, plugins::PluginId};
use kerminal_ui::RootView;
use serde_json::{Value, json};

use super::{
    NOTES_FIELD, POLL, SAVE_BUTTON, WAIT, active_renderer, control_evidence, inspect_capability,
    io_error, renderer_identity,
};

const NOTES_CONTENT: &str = "acme.notes/notes-editor";
const NOTES_PLUGIN: &str = "acme.notes";
const NOTES_VIEW: &str = "notes.editor";
const SEED_ALPHA: &str = "P7 恢复草稿 A 猫";
const SEED_BETA: &str = "P7 恢复草稿 B 🙂";
// Save the second tab then leave an unsaved draft, so both recovered drafts differ from the plugin global state, ruling out cross-tab fallback to the global value.
const SEED_GAMMA: &str = "P7 恢复草稿 C 猫🙂";
const SAVE_READBACK: &str = "plugin-settings-service.state_get";

/// Acceptance failure details write only to the isolated directory; attach a stable phase name to each step so public copy does not hide the real wait point.
fn stage(error: AppError, name: &'static str) -> AppError {
    let detail = super::error_chain(&error);
    error.with_source(std::io::Error::other(format!("{name}: {detail}")))
}

/// Created tabs use Tab ID as cross-process identity; viewId and instance generation are only for in-process wiring checks.
#[derive(Clone, Debug)]
struct CapturedTab {
    tab_id: String,
    draft: String,
    view_id: String,
    instance: String,
    instance_generation: u64,
    process_generation: u64,
}

impl CapturedTab {
    /// Receipt fields keep raw values; the script independently compares Tab ID/draft against the previous generation outside the hash.
    fn to_value(&self) -> Value {
        json!({
            "tabId": self.tab_id,
            "contentId": NOTES_CONTENT,
            "draft": self.draft,
            "viewId": self.view_id,
            "renderer": {
                "status": "Ready",
                "error": Value::Null,
                "plugin": NOTES_PLUGIN,
                "view": NOTES_VIEW,
                "instance": self.instance,
                "instanceGeneration": self.instance_generation,
                "processGeneration": self.process_generation
            }
        })
    }
}

/// The bootstrap generation has no plugin tabs; keep the same structure so the script must see an explicit empty collection.
pub(super) fn bootstrap_evidence() -> Value {
    json!({
        "schemaVersion": 1,
        "phase": 0,
        "mode": "not-applicable-bootstrap",
        "source": "bootstrap",
        "createdNewTabs": false,
        "notesTabCount": 0,
        "tabsBeforeActions": [],
        "tabsAfterActions": [],
        "activationPasses": [],
        "saveActions": [],
        "checks": {"bootstrap": true}
    })
}

/// Each generation completes create, recover, activate, and version actions on the formal view, returning the active snapshot and capability evidence at the end.
/// The mainline removed manual rollback; the third generation only verifies new capabilities and data recovery after upgrade, never constructing a rollback generation.
pub(super) async fn exercise_generation(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    executor: &ApplicationTaskExecutor,
    settings: &PluginSettingsService,
    phase: u8,
    version: &str,
) -> AppResult<(Value, Value, Value)> {
    match phase {
        1 => seed_two_tabs(cx, root, window, executor, settings, version).await,
        2 => restore_and_count(cx, root, window, executor, settings, version).await,
        _ => Err(AppError::invalid("标签恢复验收阶段无效")),
    }
}

/// Generation 1.0 really creates two tabs, types into each, and clicks Save; tab identities in receipts let later processes compare.
async fn seed_two_tabs(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    executor: &ApplicationTaskExecutor,
    settings: &PluginSettingsService,
    version: &str,
) -> AppResult<(Value, Value, Value)> {
    let first = open_notes(root, window, cx)?;
    let first_id = first.as_str().to_owned();
    wait_active_note_ready(cx, root, window, &first_id)
        .await
        .map_err(|error| stage(error, "seed:first-ready"))?;
    edit_and_wait(cx, root, window, &first_id, SEED_ALPHA)
        .await
        .map_err(|error| stage(error, "seed:first-edit"))?;
    let first_save = save_active(
        cx, root, window, executor, settings, version, &first_id, SEED_ALPHA,
    )
    .await
    .map_err(|error| stage(error, "seed:first-save"))?;

    let second = open_notes(root, window, cx)?;
    let second_id = second.as_str().to_owned();
    if second_id == first_id {
        return Err(AppError::conflict("新建第二个笔记标签复用了首个标签身份"));
    }
    wait_active_note_ready(cx, root, window, &second_id)
        .await
        .map_err(|error| stage(error, "seed:second-ready"))?;
    edit_and_wait(cx, root, window, &second_id, SEED_BETA)
        .await
        .map_err(|error| stage(error, "seed:second-edit"))?;
    let second_save = save_active(
        cx, root, window, executor, settings, version, &second_id, SEED_BETA,
    )
    .await
    .map_err(|error| stage(error, "seed:second-save"))?;
    // Keep one unsaved draft so the secondary tab's recovered value also differs from the last saved global plugin state.
    edit_and_wait(cx, root, window, &second_id, SEED_GAMMA)
        .await
        .map_err(|error| stage(error, "seed:gamma-edit"))?;

    let mut activations = Vec::new();
    let (_, activation) = activate_tab(cx, root, window, &first_id, Some(SEED_ALPHA))
        .await
        .map_err(|error| stage(error, "seed:activate-first"))?;
    activations.push(activation);
    let (_, activation) = activate_tab(cx, root, window, &second_id, Some(SEED_GAMMA))
        .await
        .map_err(|error| stage(error, "seed:activate-second"))?;
    activations.push(activation);
    let (active, activation) = activate_tab(cx, root, window, &first_id, Some(SEED_ALPHA))
        .await
        .map_err(|error| stage(error, "seed:return-first"))?;
    activations.push(activation);

    let before = capture_tabs(&active)?;
    let capability = inspect_capability(cx, root, window, &active, version)
        .await
        .map_err(|error| stage(error, "seed:capability"))?;
    let final_snapshot = wait_active_note(cx, root, window, Some(&first_id), Some(SEED_ALPHA))
        .await
        .map_err(|error| stage(error, "seed:final-wait"))?;
    let after = capture_tabs(&final_snapshot)?;
    let receipt = persistence_receipt(
        1,
        "seeded",
        "new-content-tabs",
        true,
        &before,
        &after,
        activations,
        vec![first_save, second_save],
        checks(&before, &after, None),
    )?;
    Ok((final_snapshot, receipt, capability))
}

/// Generation 1.1 forbids creating new tabs; first recover two tabs per workspace, then run a real Count on only one of them.
async fn restore_and_count(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    _executor: &ApplicationTaskExecutor,
    _settings: &PluginSettingsService,
    version: &str,
) -> AppResult<(Value, Value, Value)> {
    let restored = wait_restored_tabs(cx, root, window).await?;
    let ids = note_tab_ids(&restored)?;
    let first_id = ids[0].clone();
    let second_id = ids[1].clone();

    let mut activations = Vec::new();
    let (first_initial, activation) = activate_tab(cx, root, window, &first_id, None).await?;
    activations.push(activation);
    let first_draft = active_note_draft(&first_initial)?.to_owned();
    let (second_initial, activation) = activate_tab(cx, root, window, &second_id, None).await?;
    activations.push(activation);
    let second_draft = active_note_draft(&second_initial)?.to_owned();
    if first_draft == second_draft {
        return Err(AppError::conflict("恢复后的两个笔记标签草稿相同"));
    }
    let (active, activation) =
        activate_tab(cx, root, window, &first_id, Some(&first_draft)).await?;
    activations.push(activation);
    let before = capture_tabs(&active)?;

    let capability = inspect_capability(cx, root, window, &active, version).await?;
    if capability["behavior"]["tabId"].as_str() != Some(first_id.as_str()) {
        return Err(AppError::conflict("Count 动作不属于恢复的首个标签"));
    }
    let counted = wait_active_note(cx, root, window, Some(&first_id), None).await?;
    let counted_draft = active_note_draft(&counted)?.to_owned();
    if counted_draft == first_draft {
        return Err(AppError::conflict("Count 动作未形成可区分的新草稿"));
    }
    // Each Count input is recorded in capability receipts; the final draft must equal the last real input to bind the click result to the cross-generation recovered value.
    let last_count_input = capability["behavior"]["cases"]
        .as_array()
        .and_then(|cases| cases.last())
        .and_then(|case| case["input"].as_str())
        .filter(|input| !input.is_empty())
        .ok_or_else(|| AppError::conflict("Count 动作输入收据缺失"))?;
    if counted_draft != last_count_input {
        return Err(AppError::conflict("Count 最终输入与恢复草稿不一致"));
    }
    let (_, activation) = activate_tab(cx, root, window, &second_id, Some(&second_draft)).await?;
    activations.push(activation);
    let (final_snapshot, activation) =
        activate_tab(cx, root, window, &first_id, Some(&counted_draft)).await?;
    activations.push(activation);
    let after = capture_tabs(&final_snapshot)?;
    let receipt = persistence_receipt(
        2,
        "restored",
        "workspace-restore",
        false,
        &before,
        &after,
        activations,
        Vec::new(),
        checks(&before, &after, Some(&first_id)),
    )?;
    Ok((final_snapshot, receipt, capability))
}

/// The open entry is still the formal workspace transaction; the caller accepts only the returned stable Tab ID.
fn open_notes(
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> AppResult<TabId> {
    window
        .update(cx, |_, window, app| {
            root.update(app, |root, cx| {
                root.external_plugin_acceptance_open_notes(window, cx)
            })
        })
        .map_err(io_error)?
}

/// Existing tabs are activated only by clicking real tab controls; hidden instances are created on demand by the formal recovery path.
async fn activate_tab(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab_id: &str,
    expected: Option<&str>,
) -> AppResult<(Value, Value)> {
    let selector = format!("workspace-tab-label-{tab_id}");
    let control = wait_tab_control(cx, window, &selector).await?;
    crate::plugin_acceptance::click_selector(cx, window, &selector, false)
        .map_err(|error| io_error(std::io::Error::other(error.to_string())))?;
    let snapshot = wait_active_note(cx, root, window, Some(tab_id), expected).await?;
    let draft = active_note_draft(&snapshot)?.to_owned();
    let view_id = active_tab(&snapshot)
        .and_then(|tab| tab["viewId"].as_str())
        .filter(|view| !view.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AppError::conflict("激活标签缺少 viewId"))?;
    Ok((
        snapshot,
        json!({
            "tabId": tab_id,
            "selector": selector,
            "action": "gpui-pointer-dispatch",
            "activeTabId": tab_id,
            "draft": draft,
            "viewId": view_id,
            "tabControl": control
        }),
    ))
}

/// After typing, wait for renderer data and the real textarea to update together, avoiding entering save with only the projection changed.
async fn edit_and_wait(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab_id: &str,
    draft: &str,
) -> AppResult<Value> {
    crate::plugin_acceptance::edit_input(cx, window, NOTES_FIELD, draft)
        .map_err(|error| io_error(std::io::Error::other(error.to_string())))?;
    wait_active_note(cx, root, window, Some(tab_id), Some(draft)).await
}

/// Save success is judged by independent read-back from the plugin settings service, recording controls and old state before/after the action to reject untriggered clicks.
async fn save_active(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    executor: &ApplicationTaskExecutor,
    settings: &PluginSettingsService,
    version: &str,
    tab_id: &str,
    input: &str,
) -> AppResult<Value> {
    crate::plugin_acceptance::wait_selector(cx, window, SAVE_BUTTON)
        .await
        .map_err(|error| io_error(std::io::Error::other(error.to_string())))?;
    let before = read_plugin_state(executor, settings).await?;
    let before_text = before
        .as_ref()
        .and_then(|state| state["text"].as_str())
        .map(str::to_owned);
    if before_text.as_deref() == Some(input) {
        return Err(AppError::conflict("Save 动作前插件状态已经是目标文本"));
    }
    let control_before = window
        .update(cx, |_, window, _| save_control(window))
        .map_err(io_error)??;
    crate::plugin_acceptance::click_selector(cx, window, SAVE_BUTTON, false)
        .map_err(|error| io_error(std::io::Error::other(error.to_string())))?;
    let observed = wait_plugin_state(cx, window, executor, settings, input).await?;
    // Plugin state read-back may precede the host's next frame; explicitly advance drawing before recording controls so pre-click snapshots are not labeled post-action facts.
    window
        .update(cx, |_, window, app| {
            crate::plugin_acceptance::draw(window, app)
        })
        .map_err(io_error)?;
    let control_after = window
        .update(cx, |_, window, _| save_control(window))
        .map_err(io_error)??;
    let snapshot = wait_active_note(cx, root, window, Some(tab_id), Some(input)).await?;
    let identity = renderer_identity(&snapshot)?;
    if identity.tab != tab_id {
        return Err(AppError::conflict("Save 完成后活动标签身份改变"));
    }
    Ok(json!({
        "status": "confirmed",
        "version": version,
        "tabId": tab_id,
        "input": input,
        "beforeText": before_text,
        "beforeReadback": before.unwrap_or(Value::Null),
        "observedText": observed["text"].clone(),
        "readback": SAVE_READBACK,
        "controlBeforeClick": control_before,
        "controlAfterClick": control_after,
        "instance": identity.instance,
        "instanceGeneration": identity.instance_generation,
        "processGeneration": identity.process_generation
    }))
}

/// The Save button is an ordinary control and still requires role, name, clickability, and positive layout in the current drawing.
fn save_control(window: &Window) -> AppResult<Value> {
    control_evidence(window, SAVE_BUTTON)
}

/// State reads go through the shared application executor; receipts record the actually returned object, with no toast or busy-icon compensation.
async fn read_plugin_state(
    executor: &ApplicationTaskExecutor,
    settings: &PluginSettingsService,
) -> AppResult<Option<Value>> {
    let settings = settings.clone();
    let plugin = PluginId::parse(NOTES_PLUGIN).map_err(io_error)?;
    executor
        .run(move |cancel| async move { settings.state_get(&plugin, cancel).await })
        .await
}

/// Read-back must show the exact text; on timeout keep the last state and prevent later exit evidence from being counted as success.
async fn wait_plugin_state(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    executor: &ApplicationTaskExecutor,
    settings: &PluginSettingsService,
    expected: &str,
) -> AppResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let state = read_plugin_state(executor, settings).await?;
        if state
            .as_ref()
            .is_some_and(|state| state["text"] == expected)
        {
            return Ok(state.unwrap_or(Value::Null));
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("保存后插件状态回读超时").with_source(
                std::io::Error::other(state.unwrap_or(Value::Null).to_string()),
            ));
        }
        window
            .update(cx, |_, window, app| {
                crate::plugin_acceptance::draw(window, app)
            })
            .map_err(io_error)?;
        cx.background_executor().timer(POLL).await;
    }
}

/// Recovery wait checks only workspace identity and the two note tabs; the renderer is created on demand by the subsequent real click.
async fn wait_restored_tabs(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> AppResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = window
            .update(cx, |_, window, app| {
                crate::plugin_acceptance::checked_isolation(window).map_err(io_error)?;
                crate::plugin_acceptance::draw(window, app);
                Ok::<_, AppError>(root.update(app, |root, cx| {
                    root.external_plugin_acceptance_snapshot(window, cx)
                }))
            })
            .map_err(io_error)??;
        if snapshot["workspaceReady"] == true
            && snapshot["settingsReady"] == true
            && note_tabs(&snapshot).is_ok()
        {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("等待工作区恢复两个笔记标签")
                .with_source(std::io::Error::other(snapshot.to_string())));
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// New tabs may have an empty draft but still require active renderer, specific Tab, and textarea projections to agree.
async fn wait_active_note_ready(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab_id: &str,
) -> AppResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = window
            .update(cx, |_, window, app| {
                crate::plugin_acceptance::checked_isolation(window).map_err(io_error)?;
                crate::plugin_acceptance::draw(window, app);
                Ok::<_, AppError>(root.update(app, |root, cx| {
                    root.external_plugin_acceptance_snapshot(window, cx)
                }))
            })
            .map_err(io_error)??;
        let ready = active_tab(&snapshot).is_some_and(|tab| {
            tab["contentId"] == NOTES_CONTENT
                && snapshot["activeTabId"] == tab_id
                && active_note_draft(&snapshot).is_ok()
        });
        if ready {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("等待新建活动笔记标签")
                .with_source(std::io::Error::other(snapshot.to_string())));
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// Wait for the active note renderer's text, textarea, and version identity to stabilize together, preventing old drawings from satisfying new actions.
async fn wait_active_note(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab_id: Option<&str>,
    expected: Option<&str>,
) -> AppResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = window
            .update(cx, |_, window, app| {
                crate::plugin_acceptance::checked_isolation(window).map_err(io_error)?;
                crate::plugin_acceptance::draw(window, app);
                Ok::<_, AppError>(root.update(app, |root, cx| {
                    root.external_plugin_acceptance_snapshot(window, cx)
                }))
            })
            .map_err(io_error)??;
        let ready = active_tab(&snapshot).is_some_and(|tab| {
            let identity = renderer_identity(&snapshot).is_ok();
            let text_ready = active_note_draft(&snapshot).is_ok_and(|draft| {
                !draft.is_empty() && expected.is_none_or(|expected| draft == expected)
            });
            identity
                && text_ready
                && tab["contentId"] == NOTES_CONTENT
                && tab_id.is_none_or(|tab_id| snapshot["activeTabId"] == tab_id)
        });
        if ready {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("等待活动笔记标签草稿")
                .with_source(std::io::Error::other(snapshot.to_string())));
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// Tab controls are real Role::Tab nodes; tab names may repeat, so identity still follows the stable ID in the path.
fn tab_control_evidence(window: &Window, selector: &str) -> AppResult<Value> {
    let id: ElementId = selector.to_owned().into();
    let matches = gpui_kit::base::test_support::snapshots(window)
        .into_iter()
        .filter(|element| element.path().last() == Some(&id))
        .collect::<Vec<_>>();
    if matches.len() > 1 {
        return Err(AppError::conflict("工作区标签控件身份不唯一"));
    }
    let Some(element) = matches.first() else {
        return Ok(Value::Null);
    };
    let bounds = element.bounds();
    Ok(json!({
        "selector": selector,
        "isTab": element.role() == Some(Role::Tab),
        "role": element.role().map(|role| format!("{role:?}")),
        "accessibleName": element.label(),
        "layoutVisible": element.visible(),
        "supportsClick": element.supports_click(),
        "accessibilityDisabled": element.disabled(),
        "bounds": {
            "x": bounds.origin.x.as_f32(), "y": bounds.origin.y.as_f32(),
            "width": bounds.size.width.as_f32(), "height": bounds.size.height.as_f32()
        }
    }))
}

/// Tabs must be visible and clickable in the current drawing; missing or duplicate matches are rejected, and snapshot Tab IDs cannot replace controls.
async fn wait_tab_control(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> AppResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let control = window
            .update(cx, |_, window, app| {
                crate::plugin_acceptance::checked_isolation(window).map_err(io_error)?;
                crate::plugin_acceptance::draw(window, app);
                tab_control_evidence(window, selector)
            })
            .map_err(io_error)??;
        if valid_tab_control(&control, selector) {
            return Ok(control);
        }
        if Instant::now() >= deadline {
            // Failure receipts keep control evidence along the source chain to distinguish unmounted from off-screen clipping.
            return Err(AppError::timeout("等待可点击的工作区标签控件")
                .with_source(std::io::Error::other(control.to_string())));
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// A tab is operable only when Role::Tab, Click capability, non-disabled state, and finite positive layout all hold.
pub(super) fn valid_tab_control(value: &Value, selector: &str) -> bool {
    value["selector"] == selector
        && value["isTab"] == true
        && value["layoutVisible"] == true
        && value["supportsClick"] == true
        && matches!(
            value.get("accessibilityDisabled"),
            Some(Value::Null | Value::Bool(false))
        )
        && value["accessibleName"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
        && ["x", "y", "width", "height"].into_iter().all(|key| {
            value["bounds"][key].as_f64().is_some_and(|number| {
                number.is_finite() && (!matches!(key, "width" | "height") || number > 0.0)
            })
        })
}

/// Return only the two note content tabs in the workspace; duplicates or wrong counts fail directly, avoiding blank new tabs as substitutes.
fn note_tabs(snapshot: &Value) -> AppResult<Vec<&Value>> {
    let tabs = snapshot["tabs"]
        .as_array()
        .ok_or_else(|| AppError::conflict("工作区标签快照缺失"))?;
    let notes = tabs
        .iter()
        .filter(|tab| tab["contentId"] == NOTES_CONTENT)
        .collect::<Vec<_>>();
    if notes.len() != 2 {
        return Err(AppError::conflict("笔记标签数量不是两个"));
    }
    let mut ids = BTreeSet::new();
    for tab in &notes {
        let id = tab["tabId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::conflict("笔记标签身份缺失"))?;
        if !ids.insert(id) {
            return Err(AppError::conflict("笔记标签身份重复"));
        }
    }
    Ok(notes)
}

/// Tab ID order comes from the workspace snapshot; the script then verifies with the previous generation's set that no new tabs opened.
fn note_tab_ids(snapshot: &Value) -> AppResult<Vec<String>> {
    note_tabs(snapshot)?
        .into_iter()
        .map(|tab| {
            tab["tabId"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| AppError::conflict("笔记标签身份缺失"))
        })
        .collect()
}

/// The active tab must belong to the two notes; other content types cannot satisfy the renderer wait.
fn active_tab(snapshot: &Value) -> Option<&Value> {
    let active = snapshot["activeTabId"].as_str()?;
    snapshot["tabs"]
        .as_array()?
        .iter()
        .find(|tab| tab["tabId"] == active && tab["contentId"] == NOTES_CONTENT)
}

/// Visible draft requires data and the real textarea to agree; hidden tabs use the same criterion.
fn active_note_draft(snapshot: &Value) -> AppResult<&str> {
    let (_, renderer) = active_renderer(snapshot)?;
    let text = renderer["data"]["text"]
        .as_str()
        .ok_or_else(|| AppError::conflict("笔记 renderer 文本缺失"))?;
    let field_matches = renderer["fields"].as_array().is_some_and(|fields| {
        fields.iter().any(|field| {
            field["binding"] == "text" && field["kind"] == "textarea" && field["value"] == text
        })
    });
    if !field_matches {
        return Err(AppError::conflict("笔记投影文本与输入控件不一致"));
    }
    Ok(text)
}

/// Each tab's state is read from its own renderer; never reuse active tab data to fake isolation.
fn capture_tabs(snapshot: &Value) -> AppResult<Vec<CapturedTab>> {
    note_tabs(snapshot)?
        .into_iter()
        .map(|tab| {
            let tab_id = tab["tabId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| AppError::conflict("笔记标签身份缺失"))?
                .to_owned();
            let view_id = tab["viewId"]
                .as_str()
                .filter(|view| !view.is_empty())
                .ok_or_else(|| AppError::conflict("笔记标签缺少实例 viewId"))?
                .to_owned();
            let renderer = &tab["renderer"];
            if renderer["status"] != "Ready"
                || renderer["error"] != Value::Null
                || renderer["plugin"] != NOTES_PLUGIN
                || renderer["view"] != NOTES_VIEW
            {
                return Err(AppError::conflict("笔记标签 renderer 身份不可用"));
            }
            let instance = renderer["instance"]
                .as_str()
                .filter(|instance| !instance.is_empty())
                .ok_or_else(|| AppError::conflict("笔记标签实例身份缺失"))?
                .to_owned();
            let instance_generation = renderer["instanceGeneration"]
                .as_u64()
                .ok_or_else(|| AppError::conflict("笔记标签实例代次缺失"))?;
            let process_generation = renderer["processGeneration"]
                .as_u64()
                .filter(|generation| *generation > 0)
                .ok_or_else(|| AppError::conflict("笔记标签进程代次缺失"))?;
            let text = renderer["data"]["text"]
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or_else(|| AppError::conflict("笔记标签草稿为空"))?;
            let field_matches = renderer["fields"].as_array().is_some_and(|fields| {
                fields.iter().any(|field| {
                    field["binding"] == "text"
                        && field["kind"] == "textarea"
                        && field["value"] == text
                })
            });
            if !field_matches {
                return Err(AppError::conflict("笔记标签草稿与输入控件不一致"));
            }
            Ok(CapturedTab {
                tab_id,
                draft: text.to_owned(),
                view_id,
                instance,
                instance_generation,
                process_generation,
            })
        })
        .collect()
}

/// Isolation checks cover Tab/instance/viewId and draft; Count changes may land only on the specified tab.
fn checks(before: &[CapturedTab], after: &[CapturedTab], target: Option<&str>) -> Value {
    let unique = |values: Vec<&str>| values.into_iter().collect::<BTreeSet<_>>().len() == 2;
    let stable_views = before
        .iter()
        .zip(after)
        .all(|(before, after)| before.tab_id == after.tab_id && before.view_id == after.view_id);
    let non_target_preserved = target.is_none_or(|target| {
        after.iter().all(|after| {
            after.tab_id == target
                || before
                    .iter()
                    .find(|before| before.tab_id == after.tab_id)
                    .is_some_and(|before| before.draft == after.draft)
        })
    });
    json!({
        "distinctTabIds": unique(before.iter().map(|tab| tab.tab_id.as_str()).collect()),
        "distinctInstances": unique(before.iter().map(|tab| tab.instance.as_str()).collect()),
        "distinctViewIds": unique(before.iter().map(|tab| tab.view_id.as_str()).collect()),
        "distinctDrafts": unique(before.iter().map(|tab| tab.draft.as_str()).collect())
            && unique(after.iter().map(|tab| tab.draft.as_str()).collect()),
        "stableViewIdPerTab": stable_views,
        "nonTargetDraftsPreserved": non_target_preserved
    })
}

/// Self-check immediately after construction with the same strict criteria; tests and scripts separately cover receipt tampering and cross-generation linkage.
fn persistence_receipt(
    phase: u8,
    mode: &str,
    source: &str,
    created_new_tabs: bool,
    before: &[CapturedTab],
    after: &[CapturedTab],
    activations: Vec<Value>,
    save_actions: Vec<Value>,
    checks: Value,
) -> AppResult<Value> {
    let receipt = json!({
        "schemaVersion": 1,
        "phase": phase,
        "mode": mode,
        "source": source,
        "createdNewTabs": created_new_tabs,
        "notesTabCount": before.len(),
        "tabsBeforeActions": before.iter().map(CapturedTab::to_value).collect::<Vec<_>>(),
        "tabsAfterActions": after.iter().map(CapturedTab::to_value).collect::<Vec<_>>(),
        "activationPasses": activations,
        "saveActions": save_actions,
        "checks": checks
    });
    validate_persistence_receipt(&receipt, phase)?;
    Ok(receipt)
}

/// Receipts must be self-consistently explained by concrete Tab ID, draft, controls, and read-back; boolean summaries cannot mask array contradictions.
pub(super) fn validate_persistence_receipt(receipt: &Value, phase: u8) -> AppResult<()> {
    if receipt["schemaVersion"] != 1 || receipt["phase"] != phase {
        return Err(AppError::conflict("标签恢复收据身份不符"));
    }
    if phase == 0 {
        if receipt["mode"] != "not-applicable-bootstrap"
            || receipt["source"] != "bootstrap"
            || receipt["createdNewTabs"] != false
            || receipt["notesTabCount"] != 0
            || [
                "tabsBeforeActions",
                "tabsAfterActions",
                "activationPasses",
                "saveActions",
            ]
            .into_iter()
            .any(|key| {
                receipt[key]
                    .as_array()
                    .is_none_or(|items| !items.is_empty())
            })
        {
            return Err(AppError::conflict("bootstrap 标签恢复收据不为空"));
        }
        return Ok(());
    }
    let expected_mode = if phase == 1 { "seeded" } else { "restored" };
    let expected_source = if phase == 1 {
        "new-content-tabs"
    } else {
        "workspace-restore"
    };
    if receipt["mode"] != expected_mode
        || receipt["source"] != expected_source
        || receipt["createdNewTabs"] != (phase == 1)
        || receipt["notesTabCount"] != 2
    {
        return Err(AppError::conflict("标签恢复模式或来源与本代不符"));
    }
    let before = validated_tabs(&receipt["tabsBeforeActions"])?;
    let after = validated_tabs(&receipt["tabsAfterActions"])?;
    if before
        .iter()
        .map(|tab| tab.tab_id.as_str())
        .collect::<BTreeSet<_>>()
        != after
            .iter()
            .map(|tab| tab.tab_id.as_str())
            .collect::<BTreeSet<_>>()
    {
        return Err(AppError::conflict("跨动作前后的标签身份集合改变"));
    }
    if before.iter().any(|tab| {
        after
            .iter()
            .find(|after| after.tab_id == tab.tab_id)
            .is_none()
    }) {
        return Err(AppError::conflict("动作后丢失已恢复标签"));
    }
    if !unique_tabs(&before) || !unique_tabs(&after) {
        return Err(AppError::conflict("标签身份、实例、viewId 或草稿不唯一"));
    }
    for tab in &before {
        if after
            .iter()
            .find(|after| after.tab_id == tab.tab_id)
            .is_none_or(|after| after.view_id != tab.view_id)
        {
            return Err(AppError::conflict("标签在动作期间重建了 viewId"));
        }
    }

    let activations = receipt["activationPasses"]
        .as_array()
        .ok_or_else(|| AppError::conflict("标签点击记录缺失"))?;
    let view_by_tab = before
        .iter()
        .map(|tab| (tab.tab_id.as_str(), tab.view_id.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut activated = BTreeSet::new();
    for activation in activations {
        let tab_id = activation["tabId"]
            .as_str()
            .filter(|id| view_by_tab.contains_key(id))
            .ok_or_else(|| AppError::conflict("点击记录指向未知标签"))?;
        let selector = format!("workspace-tab-label-{tab_id}");
        if activation["selector"] != selector
            || activation["action"] != "gpui-pointer-dispatch"
            || activation["activeTabId"] != tab_id
            || activation["viewId"] != view_by_tab[tab_id]
            || activation["draft"]
                .as_str()
                .is_none_or(|draft| draft.is_empty())
            || !valid_tab_control(&activation["tabControl"], &selector)
        {
            return Err(AppError::conflict("标签点击记录与真实控件身份不符"));
        }
        activated.insert(tab_id);
    }
    if activated.len() != 2 {
        return Err(AppError::conflict("两个恢复标签未分别经过真实点击"));
    }

    let save_actions = receipt["saveActions"]
        .as_array()
        .ok_or_else(|| AppError::conflict("Save 动作记录缺失"))?;
    let before_by_id = before
        .iter()
        .map(|tab| (tab.tab_id.as_str(), tab))
        .collect::<BTreeMap<_, _>>();
    let mut saved_tabs = BTreeSet::new();
    for action in save_actions {
        let tab_id = action["tabId"]
            .as_str()
            .filter(|id| before_by_id.contains_key(id))
            .ok_or_else(|| AppError::conflict("Save 动作指向未知标签"))?;
        let input = action["input"]
            .as_str()
            .filter(|input| !input.is_empty())
            .ok_or_else(|| AppError::conflict("Save 动作输入为空"))?;
        if action["status"] != "confirmed"
            || action["version"] != "1.0.0"
            || action["observedText"] != input
            || action["readback"] != SAVE_READBACK
            || matches!(action["beforeText"].as_str(), Some(before) if before == input)
            || !super::valid_button(&action["controlBeforeClick"], &["Save", "保存"])
            || !super::valid_button(&action["controlAfterClick"], &["Save", "保存"])
        {
            return Err(AppError::conflict("Save 动作未经独立状态回读确认"));
        }
        saved_tabs.insert(tab_id);
    }
    match phase {
        1 => {
            if save_actions.len() != 2 || saved_tabs.len() != 2 {
                return Err(AppError::conflict("1.0 种子代必须分别保存两个标签"));
            }
            let inputs = save_actions
                .iter()
                .filter_map(|action| action["input"].as_str())
                .collect::<BTreeSet<_>>();
            if inputs.len() != 2 {
                return Err(AppError::conflict("1.0 两个标签必须保存不同文本"));
            }
            let final_global = save_actions
                .last()
                .and_then(|action| action["input"].as_str())
                .ok_or_else(|| AppError::conflict("1.0 最终全局保存文本缺失"))?;
            if before.iter().any(|tab| tab.draft == final_global) {
                return Err(AppError::conflict(
                    "1.0 恢复草稿与最终全局状态相同，无法区分每个标签的草稿",
                ));
            }
            if before.iter().any(|tab| {
                after
                    .iter()
                    .find(|after| after.tab_id == tab.tab_id)
                    .is_none_or(|after| after.draft != tab.draft)
            }) {
                return Err(AppError::conflict("1.0 种子代标签草稿在动作后改变"));
            }
        }
        2 => {
            if !save_actions.is_empty() {
                return Err(AppError::conflict("1.1 恢复代不应产生 Save 动作"));
            }
            let changed = before
                .iter()
                .filter(|before| {
                    after
                        .iter()
                        .find(|after| after.tab_id == before.tab_id)
                        .is_some_and(|after| after.draft != before.draft)
                })
                .map(|tab| tab.tab_id.as_str())
                .collect::<Vec<_>>();
            if changed.len() != 1 {
                return Err(AppError::conflict("1.1 恢复代必须只改变一个标签草稿"));
            }
            let target = changed[0];
            if before.iter().any(|before| {
                after
                    .iter()
                    .find(|after| after.tab_id == before.tab_id)
                    .is_some_and(|after| {
                        (before.tab_id == target && after.draft == before.draft)
                            || (before.tab_id != target && after.draft != before.draft)
                    })
            }) {
                return Err(AppError::conflict("1.1 隔离失败或 Count 目标草稿未变化"));
            }
        }
        _ => return Err(AppError::conflict("标签恢复收据阶段无效")),
    }
    for check in [
        "distinctTabIds",
        "distinctInstances",
        "distinctViewIds",
        "distinctDrafts",
        "stableViewIdPerTab",
        "nonTargetDraftsPreserved",
    ] {
        if receipt["checks"][check] != true {
            return Err(AppError::conflict("标签恢复隔离检查未满足"));
        }
    }
    Ok(())
}

/// Validate actual identity fields of array items before set comparison, avoiding empty objects passing count checks.
fn validated_tabs(value: &Value) -> AppResult<Vec<CapturedTab>> {
    let tabs = value
        .as_array()
        .filter(|tabs| tabs.len() == 2)
        .ok_or_else(|| AppError::conflict("标签恢复数组不是两个"))?;
    tabs.iter()
        .map(|tab| {
            if tab["contentId"] != NOTES_CONTENT {
                return Err(AppError::conflict("标签恢复数组包含非笔记标签"));
            }
            let renderer = &tab["renderer"];
            if renderer["status"] != "Ready"
                || renderer["error"] != Value::Null
                || renderer["plugin"] != NOTES_PLUGIN
                || renderer["view"] != NOTES_VIEW
            {
                return Err(AppError::conflict("标签恢复 renderer 身份不符"));
            }
            Ok(CapturedTab {
                tab_id: nonempty(tab, "tabId")?,
                draft: nonempty(tab, "draft")?,
                view_id: nonempty(tab, "viewId")?,
                instance: nonempty(renderer, "instance")?,
                instance_generation: renderer["instanceGeneration"]
                    .as_u64()
                    .ok_or_else(|| AppError::conflict("标签恢复实例代次缺失"))?,
                process_generation: renderer["processGeneration"]
                    .as_u64()
                    .filter(|generation| *generation > 0)
                    .ok_or_else(|| AppError::conflict("标签恢复进程代次缺失"))?,
            })
        })
        .collect()
}

/// Non-empty strings are the minimum for tab and instance identity; empty values cannot be made up by array counts.
fn nonempty(value: &Value, key: &str) -> AppResult<String> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AppError::conflict("标签恢复字段为空"))
}

/// Identity, instance, viewId, and draft are each unique; process generation is checked only for existence, without assuming cross-process monotonic increase.
fn unique_tabs(tabs: &[CapturedTab]) -> bool {
    let unique =
        |values: Vec<&str>| values.into_iter().collect::<BTreeSet<_>>().len() == tabs.len();
    unique(tabs.iter().map(|tab| tab.tab_id.as_str()).collect())
        && unique(tabs.iter().map(|tab| tab.instance.as_str()).collect())
        && unique(tabs.iter().map(|tab| tab.view_id.as_str()).collect())
        && unique(tabs.iter().map(|tab| tab.draft.as_str()).collect())
}

#[cfg(test)]
#[path = "../../support/plugin_restart_persistence_unit.rs"]
mod tests;
