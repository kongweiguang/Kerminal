//! Only the settings fields that are supported by the patch application will be retained. Comments in the files, unknown keys, and the old rendererType will not be preserved.
//!
//! @author kongweiguang

use toml_edit::{ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use kerminal_application::AppResult;

use super::{KeybindingPreference, SettingsSnapshot};

/// Merge the verified snapshots into the original document to prevent the full rewriting by serde from damaging user annotations and extended fields.
///
/// @author kongweiguang
pub(super) fn apply_settings_snapshot(
    document: &mut DocumentMut,
    settings: &SettingsSnapshot,
) -> AppResult<()> {
    let mut projected = super::serialize_settings_document(settings)?;
    let projected_bindings = projected.as_table_mut().remove("keybindings");
    expand_projected_inline_tables(projected.as_table_mut());
    if settings.terminal.legacy_color_scheme_missing
        && let Some(terminal) = projected.get_mut("terminal").and_then(Item::as_table_mut)
    {
        // When there is no window-related context, the old settings should be retained. It’s important to avoid accidentally using the default decoding values instead of those selected by the user.
        terminal.remove("colorScheme");
    }
    merge_table(document.as_table_mut(), projected.as_table());

    if let Some(projected_bindings) = projected_bindings {
        merge_keybindings(
            &mut document["keybindings"],
            &projected_bindings,
            &settings.keybindings,
        );
    }
    Ok(())
}

/// To recursively patch the user’s existing standard tables while preserving their comments, it is necessary to expand the nested inline tables within the Serde projections.
fn expand_projected_inline_tables(table: &mut Table) {
    let keys = table
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect::<Vec<_>>();
    for key in keys {
        let Some(item) = table.get_mut(&key) else {
            continue;
        };
        if let Item::Value(Value::InlineTable(inline)) = item {
            let mut nested = std::mem::take(inline).into_table();
            expand_projected_inline_tables(&mut nested);
            *item = Item::Table(nested);
        }
        match item {
            Item::Table(nested) => expand_projected_inline_tables(nested),
            Item::ArrayOfTables(rows) => {
                for row in rows.iter_mut() {
                    expand_projected_inline_tables(row);
                }
            }
            _ => {}
        }
    }
}

/// Recursively updates known nested tables; scalar values replace those in inline comments and formatting decorations that retain their original values.
fn merge_table(existing: &mut Table, projected: &Table) {
    let fields = projected
        .iter()
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect::<Vec<_>>();
    for (key, incoming) in fields {
        match existing.get_mut(&key) {
            Some(current) => merge_item(current, incoming),
            None => {
                existing.insert(&key, incoming);
            }
        }
    }
}

/// Local merges are performed based on the node type defined in TOML; unknown items remain in the existing documents.
fn merge_item(existing: &mut Item, mut projected: Item) {
    if projected.as_table().is_some() && matches!(existing, Item::Value(Value::InlineTable(_))) {
        expand_existing_inline_table(existing);
    }
    match (existing, &mut projected) {
        (Item::Table(current), Item::Table(incoming)) => merge_table(current, incoming),
        (Item::ArrayOfTables(current), Item::ArrayOfTables(incoming)) => {
            merge_array_of_tables(current, incoming)
        }
        (Item::Value(current), Item::Value(incoming)) => {
            preserve_value_decor(current, incoming);
            preserve_array_value_decor(current, incoming);
            *current = incoming.clone();
        }
        (current, _) => *current = projected,
    }
}

/// It only converts to a regular table when the user originally configured the sub-documents to be updated recursively as inline tables. Any unknown keys and values remain intact.
fn expand_existing_inline_table(item: &mut Item) {
    let expanded = match item {
        Item::Value(Value::InlineTable(inline)) => {
            Some(Item::Table(std::mem::take(inline).into_table()))
        }
        _ => None,
    };
    if let Some(expanded) = expanded {
        *item = expanded;
    }
}

/// When aligning the array table, keep rows with the same ID and their unknown fields/comments, and follow the array order specified in the snapshot.
fn merge_array_of_tables(existing: &mut ArrayOfTables, projected: &ArrayOfTables) {
    let mut merged = Vec::with_capacity(projected.len());
    for incoming in projected.iter() {
        let identity = table_identity(incoming);
        let previous = identity.and_then(|identity| {
            existing
                .iter()
                .find(|table| table_identity(table) == Some(identity))
        });
        if let Some(previous) = previous {
            let mut table = previous.clone();
            merge_table(&mut table, incoming);
            merged.push(table);
        } else {
            merged.push(incoming.clone());
        }
    }
    existing.clear();
    existing.extend(merged);
}

/// Read the stable row IDs associated with keybindings or keyword rules, without relying on the order of fields in the array.
fn table_identity(table: &Table) -> Option<&str> {
    table
        .get("action")
        .and_then(Item::as_value)
        .and_then(Value::as_str)
        .or_else(|| {
            table
                .get("id")
                .and_then(Item::as_value)
                .and_then(Value::as_str)
        })
}

/// The shortcut key only applies to patchable binding fields. “None” means retaining the default state of the old TOML configuration and maintaining compatibility with previous versions of the system.
///
/// @author kongweiguang
fn merge_keybindings(existing: &mut Item, projected: &Item, bindings: &[KeybindingPreference]) {
    if let Some(existing_rows) = existing.as_array_of_tables_mut() {
        for binding in bindings {
            if let Some(current) = existing_rows
                .iter_mut()
                .find(|row| table_identity(row) == Some(binding.action.as_str()))
            {
                merge_keybinding_table(current, binding);
            } else if let Some(incoming) = projected_keybinding_table(projected, &binding.action) {
                existing_rows.push(incoming);
            }
        }
        return;
    }

    if let Some(existing_rows) = existing.as_value_mut().and_then(Value::as_array_mut) {
        for binding in bindings {
            if let Some(current) = existing_rows.iter_mut().find_map(|row| {
                let inline = row.as_inline_table_mut()?;
                (inline_table_identity(inline) == Some(binding.action.as_str())).then_some(inline)
            }) {
                merge_keybinding_inline_table(current, binding);
            } else if let Some(incoming) = projected_keybinding_value(projected, &binding.action) {
                existing_rows.push(incoming);
            }
        }
        return;
    }

    *existing = projected.clone();
}

/// Keep the original row’s key, label, description, user annotations, and extended metadata. Only the shortcut key values will be updated.
fn merge_keybinding_table(row: &mut Table, binding: &KeybindingPreference) {
    for (key, value) in keybinding_values(binding) {
        let incoming = toml_edit::value(value.to_owned());
        match row.get_mut(key) {
            Some(existing) => merge_item(existing, incoming),
            None => {
                row.insert(key, incoming);
            }
        }
    }
}

/// Update the bound fields in the inline table, and reuse the original TOML decorations for each value.
fn merge_keybinding_inline_table(row: &mut InlineTable, binding: &KeybindingPreference) {
    for (key, value) in keybinding_values(binding) {
        let mut incoming = Value::from(value.to_owned());
        match row.get_mut(key) {
            Some(existing) => {
                preserve_value_decor(existing, &mut incoming);
                *existing = incoming;
            }
            None => {
                row.insert(key, incoming);
            }
        }
    }
}

/// Both TOML table structures reuse the same list of fields. The “None” value indicates that no fields are written, thereby preserving the semantic meaning of those fields that were not included in the old configuration.
///
/// @author kongweiguang
fn keybinding_values(binding: &KeybindingPreference) -> Vec<(&'static str, &str)> {
    let mut values: Vec<(&'static str, &str)> = vec![
        ("binding", binding.binding.as_str()),
        ("windowsBinding", binding.windows_binding.as_str()),
        ("macBinding", binding.mac_binding.as_str()),
    ];
    if let Some(value) = binding.linux_binding.as_deref() {
        values.push(("linuxBinding", value));
    }
    values
}

/// Extract the new actions from the two array structures generated by serde. The original decorations remain intact in existing rows.
fn projected_keybinding_table(projected: &Item, action: &str) -> Option<Table> {
    if let Some(rows) = projected.as_array_of_tables() {
        return rows
            .iter()
            .find(|row| table_identity(row) == Some(action))
            .cloned();
    }
    projected.as_value()?.as_array()?.iter().find_map(|value| {
        let inline = value.as_inline_table()?;
        (inline_table_identity(inline) == Some(action)).then(|| inline.clone().into_table())
    })
}

/// Extract the inline row from the new snapshot, ensuring that the original inline structure remains unchanged when new actions are added.
fn projected_keybinding_value(projected: &Item, action: &str) -> Option<Value> {
    if let Some(rows) = projected.as_value().and_then(Value::as_array) {
        return rows
            .iter()
            .find(|value| {
                value
                    .as_inline_table()
                    .is_some_and(|inline| inline_table_identity(inline) == Some(action))
            })
            .cloned();
    }
    projected
        .as_array_of_tables()?
        .iter()
        .find(|row| table_identity(row) == Some(action))
        .map(|row| Value::InlineTable(row.clone().into_inline_table()))
}

/// Read the stable action/id of the inline row, which is consistent with the array table identity parsing.
fn inline_table_identity(table: &InlineTable) -> Option<&str> {
    table
        .get("action")
        .and_then(Value::as_str)
        .or_else(|| table.get("id").and_then(Value::as_str))
}

/// Copy the decoration on the outer layer of the value or array, to avoid losing any trailing comments or whitespace formats when updating the value.
fn preserve_value_decor(existing: &Value, projected: &mut Value) {
    *projected.decor_mut() = existing.decor().clone();
}

/// Reuse the original elements of a regular array based on their values. This ensures that comments remain intact, along with unchanged enumeration/digital options.
fn preserve_array_value_decor(existing: &Value, projected: &mut Value) {
    let (Some(old_array), Some(new_array)) = (existing.as_array(), projected.as_array_mut()) else {
        return;
    };
    let old_values = old_array.iter().collect::<Vec<_>>();
    for new_value in new_array.iter_mut() {
        let Some(old_value) = old_values
            .iter()
            .find(|old_value| old_value.to_string() == new_value.to_string())
        else {
            continue;
        };
        *new_value.decor_mut() = old_value.decor().clone();
    }
}
