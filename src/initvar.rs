//! Initial values an MVU card declares, in JSON or YAML.

use serde_json::{Map, Value};

/// Leaves of the declared tree under `stat_data`. A leaf may be written as
/// `[value, "what it means"]`.
pub fn parse(text: &str, root: &str) -> Option<Vec<(String, Value, Option<String>)>> {
    let text = text.trim();
    let text = text.strip_prefix("```").map_or(text, |rest| {
        let rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        rest.trim_end().trim_end_matches("```")
    });
    let tree: Value = serde_json::from_str(text).ok().or_else(|| json5::from_str(text).ok()).or_else(|| serde_yaml_ng::from_str(text).ok())?;
    let mut out = Vec::new();
    leaves(root, tree.as_object()?, &mut out);
    Some(out)
}

fn leaves(path: &str, map: &Map<String, Value>, out: &mut Vec<(String, Value, Option<String>)>) {
    for (key, value) in map {
        // `$meta` and the like steer the plugin and hold no story state.
        if key.starts_with('$') {
            continue;
        }
        let path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
        match value {
            Value::Object(map) if !map.is_empty() => leaves(&path, map, out),
            Value::Array(pair) => match pair.as_slice() {
                [first, Value::String(note)] if !first.is_object() && !first.is_array() && !first.is_string() => {
                    out.push((path, first.clone(), Some(note.clone())));
                }
                [Value::String(first), Value::String(note)] if note.chars().count() > first.chars().count() => {
                    out.push((path, first.clone().into(), Some(note.clone())));
                }
                _ => out.push((path, value.clone(), None)),
            },
            _ => out.push((path, value.clone(), None)),
        }
    }
}
