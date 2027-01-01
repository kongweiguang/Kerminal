//! The plugin allows for restricting the projection of secret fields in the schema.
//! @author kongweiguang

use crate::{AppError, AppResult};
use kerminal_plugin_protocol::ConfigurationSchema;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use zeroize::Zeroize;

/// JSON pointers retain the slash and wildcard characters, which helps ensure that different fields are not mapped to the same vault slot.
fn pointer_child(parent: &str, child: &str) -> String {
    format!("{parent}/{}", child.replace('~', "~0").replace('/', "~1"))
}

/// Local anchors can also originate from dynamic references. It’s important to perform thorough checks on all targets with the same name, to avoid missing any critical targets.
fn local_targets<'a>(root: &'a Value, reference: &str) -> AppResult<Vec<&'a Value>> {
    let fragment = reference
        .strip_prefix('#')
        .ok_or_else(|| AppError::invalid("插件设置 schema 引用不是本地引用"))?;
    let fragment = percent_encoding::percent_decode_str(fragment)
        .decode_utf8()
        .map_err(|_| AppError::invalid("插件设置 schema 引用编码无效"))?;
    if fragment.is_empty() {
        return Ok(vec![root]);
    }
    if fragment.starts_with('/') {
        return root
            .pointer(&fragment)
            .map(|value| vec![value])
            .ok_or_else(|| AppError::invalid("插件设置 schema 引用无法解析"));
    }
    let mut pending = vec![root];
    let mut matches = Vec::new();
    while let Some(value) = pending.pop() {
        if let Some(object) = value.as_object() {
            if ["$anchor", "$dynamicAnchor"]
                .iter()
                .any(|key| object.get(*key).and_then(Value::as_str) == Some(fragment.as_ref()))
            {
                matches.push(value);
            }
            pending.extend(object.values());
        } else if let Some(array) = value.as_array() {
            pending.extend(array);
        }
    }
    if matches.is_empty() {
        return Err(AppError::invalid("插件设置 schema 锚点无法解析"));
    }
    Ok(matches)
}

/// Regular expressions and their semantics are determined by the same JSON Schema validators used in the protocol. They cannot be replaced with different validators.
fn pattern_matches(pattern: &str, name: &str) -> AppResult<bool> {
    let source = serde_json::to_vec(&serde_json::json!({"type":"string","pattern":pattern}))
        .map_err(|_| AppError::invalid("插件设置 schema 模式无效"))?;
    let schema = ConfigurationSchema::parse(&source)
        .map_err(|_| AppError::invalid("插件设置 schema 模式无效"))?;
    Ok(schema.validate(&Value::String(name.to_owned())).is_ok())
}

/// It only recognizes the secret annotations that may be applied to the schema in the current instance. It will refuse to write data when encountering references that cannot be resolved.
pub(crate) fn secret_paths(
    schema: &ConfigurationSchema,
    value: &Value,
) -> AppResult<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let mut visited = HashSet::new();
    visit_schema(
        &schema.document,
        &schema.document,
        value,
        "",
        &mut paths,
        &mut visited,
        0,
    )?;
    if paths.contains("") {
        return Err(AppError::invalid("插件设置根不能是秘密字段"));
    }
    Ok(paths)
}

/// Persist to disk the secret annotations of the combined schema, and handle all branches carefully to prevent hidden fields from being stored as plaintext.
fn visit_schema<'a>(
    root: &'a Value,
    schema: &'a Value,
    value: &Value,
    path: &str,
    paths: &mut BTreeSet<String>,
    visited: &mut HashSet<(usize, String)>,
    depth: usize,
) -> AppResult<()> {
    if depth > 128 {
        return Err(AppError::invalid("插件设置 schema 嵌套过深"));
    }
    if !visited.insert((schema as *const Value as usize, path.to_owned())) {
        return Ok(());
    }
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    if object.get("x-secret") == Some(&Value::Bool(true)) {
        paths.insert(path.to_owned());
        return Ok(());
    }
    for key in ["$ref", "$dynamicRef", "$recursiveRef"] {
        if let Some(reference) = object.get(key).and_then(Value::as_str) {
            for target in local_targets(root, reference)? {
                visit_schema(root, target, value, path, paths, visited, depth + 1)?;
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = object.get(key).and_then(Value::as_array) {
            for branch in branches {
                visit_schema(root, branch, value, path, paths, visited, depth + 1)?;
            }
        }
    }
    for key in ["if", "then", "else", "not"] {
        if let Some(branch) = object.get(key) {
            visit_schema(root, branch, value, path, paths, visited, depth + 1)?;
        }
    }
    if let Some(fields) = value.as_object() {
        let properties = object.get("properties").and_then(Value::as_object);
        let patterns = object.get("patternProperties").and_then(Value::as_object);
        for (name, field) in fields {
            let child_path = pointer_child(path, name);
            if let Some(property_schema) = object.get("propertyNames") {
                let mut key_secrets = BTreeSet::new();
                let mut key_visited = HashSet::new();
                visit_schema(
                    root,
                    property_schema,
                    &Value::String(name.clone()),
                    &child_path,
                    &mut key_secrets,
                    &mut key_visited,
                    depth + 1,
                )?;
                if !key_secrets.is_empty() {
                    return Err(AppError::invalid("插件设置字段名不能是秘密"));
                }
            }
            let mut matched = false;
            if let Some(child) = properties.and_then(|properties| properties.get(name)) {
                matched = true;
                visit_schema(root, child, field, &child_path, paths, visited, depth + 1)?;
            }
            if let Some(patterns) = patterns {
                for (pattern, child) in patterns {
                    if pattern_matches(pattern, name)? {
                        matched = true;
                        visit_schema(root, child, field, &child_path, paths, visited, depth + 1)?;
                    }
                }
            }
            if !matched {
                for key in ["additionalProperties", "unevaluatedProperties"] {
                    if let Some(child) = object.get(key) {
                        visit_schema(root, child, field, &child_path, paths, visited, depth + 1)?;
                    }
                }
            }
        }
        for dependency_key in ["dependentSchemas", "dependencies"] {
            if let Some(dependencies) = object.get(dependency_key).and_then(Value::as_object) {
                for (name, child) in dependencies {
                    if fields.contains_key(name) && !child.is_array() {
                        visit_schema(root, child, value, path, paths, visited, depth + 1)?;
                    }
                }
            }
        }
    }
    if let Some(items) = value.as_array() {
        let prefix = object.get("prefixItems").and_then(Value::as_array);
        for (index, item) in items.iter().enumerate() {
            let child_path = pointer_child(path, &index.to_string());
            if let Some(child) = prefix.and_then(|prefix| prefix.get(index)) {
                visit_schema(root, child, item, &child_path, paths, visited, depth + 1)?;
            } else if let Some(child) = object.get("items") {
                if let Some(tuple) = child.as_array() {
                    if let Some(child) = tuple.get(index).or_else(|| object.get("additionalItems"))
                    {
                        visit_schema(root, child, item, &child_path, paths, visited, depth + 1)?;
                    }
                } else {
                    visit_schema(root, child, item, &child_path, paths, visited, depth + 1)?;
                }
            }
            for key in ["contains", "unevaluatedItems"] {
                if let Some(child) = object.get(key) {
                    visit_schema(root, child, item, &child_path, paths, visited, depth + 1)?;
                }
            }
        }
    }
    Ok(())
}

/// The original field must exist; otherwise, unexpected objects may be created during the saving process due to incorrect paths.
pub(crate) fn set_pointer(value: &mut Value, pointer: &str, replacement: Value) -> AppResult<()> {
    let target = value
        .pointer_mut(pointer)
        .ok_or_else(|| AppError::invalid("插件设置字段路径无效"))?;
    *target = replacement;
    Ok(())
}

/// Deletion is only supported for object fields. Deleting elements from an array will change the status of subsequent slots; therefore, it’s necessary to edit the entire array first.
pub(crate) fn remove_pointer(value: &mut Value, pointer: &str) -> AppResult<()> {
    let (parent, leaf) = pointer
        .rsplit_once('/')
        .ok_or_else(|| AppError::invalid("插件设置字段路径无效"))?;
    let leaf = leaf.replace("~1", "/").replace("~0", "~");
    value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::invalid("数组秘密字段不能单独删除"))?
        .remove(&leaf);
    Ok(())
}

/// Explicitly clear the plaintext data in the temporary JSON file, to prevent the draft state from retaining the original strings after verification.
pub(crate) fn clear_secret_values(value: &mut Value, paths: &BTreeSet<String>) {
    for path in paths {
        if let Some(target) = value.pointer_mut(path) {
            if let Value::String(secret) = target {
                secret.zeroize();
            }
            *target = Value::Null;
        }
    }
}
