//! Native views describe only semantic components; the structure is static and cannot inject styles
//! or code.
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    ProtocolError, invalid,
    manifest::{valid_local_id, valid_text},
    parse_json, validate_extensions,
};

pub const VIEW_SCHEMA_VERSION: u32 = 1;
pub const MAX_VIEW_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_VIEW_NODES: usize = 512;
pub const MAX_VIEW_DEPTH: usize = 24;
pub const MAX_INLINE_ROWS: usize = 500;
/// The QR version formula is 21 + 4n; 177 corresponds to version 40, the upper limit of the current
/// specification.
pub const QR_MIN_MODULES: usize = 21;
pub const QR_MAX_MODULES: usize = 177;
/// The quiet zone does not enter the plugin matrix and is filled by the host when drawing; 4
/// modules is the minimum required by the specification.
pub const QR_QUIET_ZONE: usize = 4;
/// Only used to block abnormally large data before line-by-line scanning: reserve 2 bytes per line
/// for CRLF, plus one trailing newline, avoiding misjudging a legal CRLF matrix as over-limit.
pub const MAX_QRCODE_BYTES: usize = QR_MAX_MODULES * (QR_MAX_MODULES + 2) + 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NativeView {
    pub schema: u32,
    #[serde(default)]
    pub data: Map<String, Value>,
    pub root: NativeNode,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Gap {
    Sm,
    Md,
    Lg,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Default,
    Muted,
    Success,
    Warning,
    Danger,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CollectionSource {
    Rpc,
}

/// Host presentation appearance styles allowed for each node, replacing the former unstructured
/// `x-kerminal-appearance`.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    Header,
    StretchFirst,
    Between,
    Grouped,
    Inset,
    FlatCopyList,
    Title,
    Label,
    Caption,
    CenteredCaption,
    Value,
    Mono,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NativeNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible: Option<String>,
    #[serde(flatten)]
    pub kind: NativeNodeKind,
}

macro_rules! native_nodes {
    ($( $name:ident { required { $( $required:ident : $required_type:ty ),* $(,)? } optional { $( $optional:ident : $optional_type:ty ),* $(,)? } } ),* $(,)?) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
        #[serde(tag = "type", rename_all = "lowercase")]
        pub enum NativeNodeKind {
            $( $name {
                $( $required: $required_type, )*
                $( #[serde(default, skip_serializing_if = "Option::is_none")] $optional: Option<$optional_type>, )*
                #[serde(flatten)] extensions: BTreeMap<String, Value>,
            }, )*
        }

        impl NativeNodeKind {
            /// All nodes use the same extension field policy; unknown styles are not silently accepted.
            fn extensions(&self) -> &BTreeMap<String, Value> {
                match self { $( Self::$name { extensions, .. } => extensions, )* }
            }
        }
    };
}

native_nodes! {
    Stack { required { children: Vec<NativeNode> } optional { gap: Gap } },
    Row { required { children: Vec<NativeNode> } optional { gap: Gap, appearance: Appearance } },
    Section { required { title: String, children: Vec<NativeNode> } optional { gap: Gap, appearance: Appearance } },
    Scroll { required { child: Box<NativeNode> } optional { appearance: Appearance, action_error: String } },
    Split { required { children: Vec<NativeNode> } optional {} },
    Tabs { required { tabs: Vec<TabPane> } optional {} },
    Text { required { text: String } optional { tone: Tone, appearance: Appearance } },
    Markdown { required { text: String } optional {} },
    Badge { required { text: String } optional { tone: Tone, appearance: Appearance } },
    Icon { required { icon: String } optional {} },
    KeyValue { required { label: String, value: String } optional { copyable: bool, monospace: bool, tone: Tone } },
    Code { required { code: String } optional { language: String } },
    Progress { required { value: Value } optional { max: f64 } },
    // Carries only plugin-generated module matrices without a quiet zone; the host validates, adds
    // the quiet zone, and draws natively. SVG, URLs, or arbitrary image bytes are not accepted,
    // avoiding plugin content crossing into loaders or the network.
    Qrcode { required { matrix: String } optional { label: String } },
    Empty { required { title: String } optional { icon: String, description: String } },
    Notice { required { text: String } optional { tone: Tone, appearance: Appearance } },
    Input { required { bind: String } optional { label: String, placeholder: String, on_submit: String, select_options: String, on_change: String } },
    Textarea { required { bind: String } optional { label: String, placeholder: String } },
    Number { required { bind: String } optional { label: String, min: f64, max: f64, step: f64 } },
    Select { required { bind: String, options: Vec<SelectOption> } optional { label: String, on_change: String } },
    Switch { required { bind: String } optional { label: String } },
    Checkbox { required { bind: String } optional { label: String } },
    Path { required { bind: String } optional { label: String, mode: PickerMode } },
    Secret { required { bind: String } optional { label: String } },
    Button { required { action: String } optional { label: String, icon: String, variant: ButtonVariant, busy: String, requires_text: String } },
    Toolbar { required { children: Vec<NativeNode> } optional { gap: Gap, appearance: Appearance } },
    Menu { required { items: Vec<MenuItem> } optional {} },
    List { required { key: String, title: String } optional { items: String, source: CollectionSource, subtitle: String, on_activate: String, menu: Vec<MenuItem>, empty: EmptyState, appearance: Appearance, selected_binding: String, copied_binding: String, row_action: String } },
    Table { required { key: String, columns: Vec<TableColumn> } optional { items: String, source: CollectionSource, on_activate: String, menu: Vec<MenuItem>, empty: EmptyState } },
    Tree { required { key: String, title: String } optional { items: String, source: CollectionSource, on_activate: String, menu: Vec<MenuItem>, empty: EmptyState } },
    Form { required { schema: String } optional { bind: String } },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PickerMode {
    Open,
    Save,
    // Directory selection only: even if the platform picker supports files, a file path must not
    // be written back into a directory-semantics binding.
    Directory,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TabPane {
    pub id: String,
    pub title: String,
    pub content: Box<NativeNode>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SelectOption {
    pub label: String,
    pub value: Value,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MenuItem {
    pub label: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danger: Option<bool>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EmptyState {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TableColumn {
    pub key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sortable: Option<bool>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

/// View files are parsed separately, ensuring package checks and host loading use the same structural
/// limits.
pub fn parse_native_view(bytes: &[u8]) -> Result<NativeView, ProtocolError> {
    if bytes.len() > MAX_VIEW_BYTES {
        return Err(invalid("view", "视图文件超过大小上限"));
    }
    let value = parse_json(bytes, "view")?;
    let view: NativeView = serde_json::from_value(value).map_err(|source| ProtocolError::Json {
        location: "view".into(),
        source,
    })?;
    view.validate()?;
    Ok(view)
}

impl NativeView {
    /// Check the whole tree once before entering the renderer, sharing node and depth budgets across
    /// branches.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.schema != VIEW_SCHEMA_VERSION {
            return Err(invalid("view.schema", "不支持的视图版本"));
        }
        validate_native_extensions(&self.extensions, "view")?;
        let mut budget = MAX_VIEW_NODES;
        let mut ids = BTreeSet::new();
        self.root.validate(1, &mut budget, &mut ids, &self.data)
    }
}

impl NativeNode {
    /// Depth and count are computed over the whole tree, avoiding many sibling components bypassing
    /// the limit.
    fn validate<'a>(
        &'a self,
        depth: usize,
        budget: &mut usize,
        ids: &mut BTreeSet<&'a str>,
        data: &Map<String, Value>,
    ) -> Result<(), ProtocolError> {
        if depth > MAX_VIEW_DEPTH || *budget == 0 {
            return Err(invalid("view.root", "视图节点数量或深度超限"));
        }
        *budget -= 1;
        validate_native_extensions(self.kind.extensions(), "view.node")?;
        if !valid_appearance_for_node(&self.kind) {
            return Err(invalid("view.node.appearance", "节点不支持该外观样式"));
        }
        if let Some(id) = &self.id
            && (!valid_local_id(id) || !ids.insert(id))
        {
            return Err(invalid("view.node.id", "节点 ID 无效或重复"));
        }
        if self
            .visible
            .as_ref()
            .is_some_and(|value| !valid_binding(value, true))
        {
            return Err(invalid("view.node.visible", "visible 必须是只读绑定"));
        }
        use NativeNodeKind::*;
        let action = match &self.kind {
            Input { on_submit, .. } => on_submit.as_deref(),
            List { on_activate, .. } | Table { on_activate, .. } | Tree { on_activate, .. } => {
                on_activate.as_deref()
            }
            _ => None,
        };
        if action.is_some_and(|action| !valid_local_id(action)) {
            return Err(invalid("view.action", "动作标识无效"));
        }
        let secondary_action = match &self.kind {
            Input { on_change, .. } | Select { on_change, .. } => on_change.as_deref(),
            List { row_action, .. } => row_action.as_deref(),
            _ => None,
        };
        if secondary_action.is_some_and(|action| !valid_local_id(action)) {
            return Err(invalid("view.action", "动作标识无效"));
        }
        match &self.kind {
            Stack { children, .. }
            | Row { children, .. }
            | Toolbar { children, .. }
            | Section { children, .. }
            | Split { children, .. } => {
                if matches!(&self.kind, Split { .. }) && children.len() < 2 {
                    return Err(invalid("view.split", "分栏至少需要两个子节点"));
                }
                for child in children {
                    child.validate(depth + 1, budget, ids, data)?;
                }
            }
            Scroll {
                child,
                action_error,
                ..
            } => {
                if action_error
                    .as_deref()
                    .is_some_and(|value| !valid_binding(value, true))
                {
                    return Err(invalid(
                        "view.scroll.action_error",
                        "动作错误绑定必须是只读绑定",
                    ));
                }
                child.validate(depth + 1, budget, ids, data)?;
            }
            Tabs { tabs, .. } => {
                let mut pane_ids = BTreeSet::new();
                for tab in tabs {
                    validate_native_extensions(&tab.extensions, "view.tabs")?;
                    if !valid_local_id(&tab.id)
                        || !valid_text(&tab.title, 512)
                        || !pane_ids.insert(&tab.id)
                    {
                        return Err(invalid("view.tabs", "页签 ID 或标题无效"));
                    }
                    tab.content.validate(depth + 1, budget, ids, data)?;
                }
            }
            KeyValue { label, value, .. } => {
                if !valid_text(label, 512) || !valid_text(value, 4096) {
                    return Err(invalid("view.keyvalue", "键值对标签或内容无效"));
                }
            }
            Input {
                bind,
                select_options,
                ..
            } => {
                if !valid_binding(bind, false) {
                    return Err(invalid("view.bind", "双向绑定必须是对象键链"));
                }
                if select_options
                    .as_deref()
                    .is_some_and(|value| !valid_binding(value, true))
                {
                    return Err(invalid(
                        "view.input.select_options",
                        "下拉选项绑定必须是只读绑定",
                    ));
                }
            }
            Textarea { bind, .. }
            | Number { bind, .. }
            | Select { bind, .. }
            | Switch { bind, .. }
            | Checkbox { bind, .. }
            | Path { bind, .. }
            | Secret { bind, .. } => {
                if !valid_binding(bind, false) {
                    return Err(invalid("view.bind", "双向绑定必须是对象键链"));
                }
            }
            Button {
                action,
                label,
                icon,
                busy,
                requires_text,
                ..
            } => {
                if !valid_local_id(action)
                    || (label.is_none() && icon.is_none())
                    || busy
                        .as_ref()
                        .is_some_and(|value| !valid_binding(value, true))
                    || requires_text
                        .as_deref()
                        .is_some_and(|value| !valid_binding(value, true))
                {
                    return Err(invalid(
                        "view.button",
                        "按钮动作、名称、忙碌或文本依赖绑定无效",
                    ));
                }
            }
            Qrcode { matrix, label, .. } => {
                // The matrix must come from instance data; static literals cannot refresh with runtime
                // state and easily bypass the size budget.
                if !valid_binding(matrix, true)
                    || label
                        .as_deref()
                        .is_some_and(|label| !valid_text(label, 512))
                {
                    return Err(invalid("view.qrcode", "二维码矩阵绑定或标签无效"));
                }
            }
            Menu { items, .. } => validate_menu(items)?,
            List {
                items,
                source,
                key,
                title,
                menu,
                empty,
                selected_binding,
                copied_binding,
                ..
            } => {
                validate_collection(self.id.as_deref(), items.as_deref(), *source, key, data)?;
                if !valid_binding(title, false) {
                    return Err(invalid("view.collection.title", "集合标题字段无效"));
                }
                if selected_binding
                    .as_deref()
                    .is_some_and(|value| !valid_binding(value, true))
                    || copied_binding
                        .as_deref()
                        .is_some_and(|value| !valid_binding(value, true))
                {
                    return Err(invalid("view.list", "列表选中或复制绑定必须是只读绑定"));
                }
                validate_collection_details(menu.as_deref(), empty.as_ref())?;
            }
            Tree {
                items,
                source,
                key,
                title,
                menu,
                empty,
                ..
            } => {
                validate_collection(self.id.as_deref(), items.as_deref(), *source, key, data)?;
                if !valid_binding(title, false) {
                    return Err(invalid("view.collection.title", "集合标题字段无效"));
                }
                validate_collection_details(menu.as_deref(), empty.as_ref())?;
            }
            Table {
                items,
                source,
                key,
                columns,
                menu,
                empty,
                ..
            } => {
                validate_collection(self.id.as_deref(), items.as_deref(), *source, key, data)?;
                if columns.is_empty() {
                    return Err(invalid("view.table", "表格需要列定义"));
                }
                for column in columns {
                    validate_native_extensions(&column.extensions, "view.table.column")?;
                    if !valid_binding(&column.key, false) || !valid_text(&column.title, 512) {
                        return Err(invalid("view.table.column", "列键或标题无效"));
                    }
                }
                validate_collection_details(menu.as_deref(), empty.as_ref())?;
            }
            Form { schema, bind, .. } => {
                crate::validate_package_path(schema)?;
                if bind
                    .as_ref()
                    .is_some_and(|value| !valid_binding(value, false))
                {
                    return Err(invalid("view.form.bind", "表单绑定无效"));
                }
            }
            _ => {}
        }
        if let Select { options, .. } = &self.kind {
            for option in options {
                validate_native_extensions(&option.extensions, "view.select.option")?;
                if !valid_text(&option.label, 512) {
                    return Err(invalid("view.select.option", "选项文案无效"));
                }
            }
        }
        Ok(())
    }
}

/// Views keep only third-party `x-*` private metadata; structured `x-kerminal-*` extensions are
/// rejected at the protocol entry.
/// @author kongweiguang
fn validate_native_extensions(
    extensions: &BTreeMap<String, Value>,
    location: &str,
) -> Result<(), ProtocolError> {
    validate_extensions(extensions, location)?;
    for key in extensions.keys() {
        if key.starts_with("x-kerminal-") {
            return Err(invalid(
                location,
                format!("已移除的视图扩展 {key}，请使用结构化字段"),
            ));
        }
    }
    Ok(())
}

/// Allow only the `appearance` supported by each node variant's own semantics, preventing
/// cross-node misuse from silently failing.
/// @author kongweiguang
fn valid_appearance_for_node(kind: &NativeNodeKind) -> bool {
    use Appearance::*;
    use NativeNodeKind::*;
    match kind {
        Scroll {
            appearance: Some(appearance),
            ..
        } => matches!(appearance, Inset),
        Row {
            appearance: Some(appearance),
            ..
        } => matches!(appearance, Header | StretchFirst | Between),
        Toolbar {
            appearance: Some(appearance),
            ..
        } => matches!(appearance, Header),
        Section {
            appearance: Some(appearance),
            ..
        } => matches!(appearance, Grouped),
        Text {
            appearance: Some(appearance),
            ..
        }
        | Badge {
            appearance: Some(appearance),
            ..
        }
        | Notice {
            appearance: Some(appearance),
            ..
        } => matches!(
            appearance,
            Title | Label | Caption | CenteredCaption | Value | Mono
        ),
        List {
            appearance: Some(appearance),
            ..
        } => matches!(appearance, FlatCopyList),
        _ => true,
    }
}

/// Two-way bindings have no $, read-only bindings have $; array indices and expressions are not
/// executed.
fn valid_binding(path: &str, read_only: bool) -> bool {
    let path = if read_only {
        match path.strip_prefix('$') {
            Some(path) => path,
            None => return false,
        }
    } else {
        path
    };
    !path.is_empty()
        && path.len() <= 256
        && path.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

/// Collections must choose a single source; RPC pagination needs a stable ID, and inline initial
/// values are constrained by the row threshold.
fn validate_collection(
    id: Option<&str>,
    items: Option<&str>,
    source: Option<CollectionSource>,
    key: &str,
    data: &Map<String, Value>,
) -> Result<(), ProtocolError> {
    if !valid_binding(key, false)
        || items.is_some_and(|value| !valid_binding(value, true))
        || (source == Some(CollectionSource::Rpc) && (id.is_none() || items.is_some()))
        || (source.is_none() && items.is_none())
    {
        return Err(invalid("view.collection", "集合来源、键或分页节点 ID 无效"));
    }
    if source.is_none()
        && let Some(path) = items.and_then(|value| value.strip_prefix('$'))
    {
        let mut current = data.get(path.split('.').next().unwrap_or_default());
        for segment in path.split('.').skip(1) {
            current = current.and_then(|value| value.get(segment));
        }
        if current
            .and_then(Value::as_array)
            .is_some_and(|rows| rows.len() > MAX_INLINE_ROWS)
        {
            return Err(invalid(
                "view.collection",
                "超过 500 行的集合必须使用 RPC 分页",
            ));
        }
    }
    Ok(())
}

/// Collections and menus share the same extension and message constraints.
fn validate_collection_details(
    menu: Option<&[MenuItem]>,
    empty: Option<&EmptyState>,
) -> Result<(), ProtocolError> {
    if let Some(menu) = menu {
        validate_menu(menu)?;
    }
    if let Some(empty) = empty {
        validate_native_extensions(&empty.extensions, "view.empty")?;
        if !valid_text(&empty.title, 512) {
            return Err(invalid("view.empty", "空状态标题无效"));
        }
    }
    Ok(())
}

/// Menu actions pass only a stable identity and accept no executable script.
fn validate_menu(items: &[MenuItem]) -> Result<(), ProtocolError> {
    for item in items {
        validate_native_extensions(&item.extensions, "view.menu")?;
        if !valid_text(&item.label, 512) || !valid_local_id(&item.action) {
            return Err(invalid("view.menu", "菜单项无效"));
        }
    }
    Ok(())
}

/// Validate the QR matrix before rendering, allowing only a 0/1 square matrix without a quiet zone.
///
/// This does not perform encoding; it only verifies the output of the plugin's own encoding library,
/// avoiding the host pulling in a QR dependency. It strictly rejects empty lines, inconsistent
/// lengths, side lengths not matching a QR version, and inputs beyond version 40, preventing
/// arbitrarily long text from being treated as an image or drawing instructions and keeping the
/// context row budget predictable.
/// @author kongweiguang
pub fn validate_qr_matrix(matrix: &str) -> Result<(), ProtocolError> {
    if matrix.len() > MAX_QRCODE_BYTES {
        return Err(invalid("view.qrcode", "二维码矩阵超过大小上限"));
    }
    let rows = matrix.lines().collect::<Vec<_>>();
    let Some(side) = rows.first().map(|row| row.len()) else {
        return Err(invalid("view.qrcode", "二维码矩阵为空"));
    };
    let valid_side = (QR_MIN_MODULES..=QR_MAX_MODULES).contains(&side)
        && (side - QR_MIN_MODULES).is_multiple_of(4);
    if !valid_side
        || rows.len() != side
        || rows
            .iter()
            .any(|row| row.len() != side || !row.bytes().all(|byte| matches!(byte, b'0' | b'1')))
    {
        return Err(invalid("view.qrcode", "二维码矩阵不是合法方阵"));
    }
    Ok(())
}
