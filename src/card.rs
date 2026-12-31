//! Reads a card or world book and names every part of it.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value};

/// The JSON inside a card: a PNG with a `ccv3` or `chara` chunk, or JSON.
pub fn read(bytes: &[u8]) -> Result<Value, String> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        return serde_json::from_slice(bytes).map_err(|error| format!("not a card: {error}"));
    }
    let mut found = None;
    let mut at = 8;
    while let Some(head) = bytes.get(at..at + 8) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(body) = bytes.get(at + 8..at + 8 + size) else { break };
        if &head[4..] == b"tEXt"
            && let Some(split) = body.iter().position(|b| *b == 0)
        {
            match &body[..split] {
                b"ccv3" => {
                    found = Some(&body[split + 1..]);
                    break;
                }
                b"chara" => found = Some(&body[split + 1..]),
                _ => {}
            }
        }
        at += size + 12;
    }
    let packed = found.ok_or("the picture holds no card")?;
    let json = STANDARD.decode(packed).map_err(|error| format!("damaged card: {error}"))?;
    serde_json::from_slice(&json).map_err(|error| format!("damaged card: {error}"))
}

pub struct Parts<'v> {
    /// The card's own fields, with where they stand.
    pub card: Option<(&'static str, &'v Map<String, Value>)>,
    pub book: Option<(String, &'v Value)>,
}

pub fn parts(root: &Value) -> Result<Parts<'_>, String> {
    let data = root.get("data").and_then(Value::as_object).filter(|data| data.contains_key("name") || data.contains_key("first_mes"));
    let card = match data {
        Some(data) => Some(("/data", data)),
        None => root.as_object().filter(|map| map.contains_key("first_mes")).map(|map| ("", map)),
    };
    let book = match card {
        Some((at, card)) => card.get("character_book").filter(|book| !book.is_null()).map(|book| (format!("{at}/character_book"), book)),
        None => root.get("entries").map(|_| (String::new(), root)),
    };
    if card.is_none() && book.is_none() {
        return Err("neither a card nor a world book".into());
    }
    Ok(Parts { card, book })
}

/// One world book entry with the names both formats use brought together.
pub struct Entry<'v> {
    pub at: String,
    raw: &'v Map<String, Value>,
}

impl<'v> Entry<'v> {
    pub fn all(at: &str, book: &'v Value) -> Vec<Self> {
        let entry = |key: String, value: &'v Value| Some(Self { at: format!("{at}/entries/{key}"), raw: value.as_object()? });
        match book.get("entries") {
            Some(Value::Array(items)) => items.iter().enumerate().filter_map(|(index, item)| entry(index.to_string(), item)).collect(),
            Some(Value::Object(map)) => map.iter().filter_map(|(key, item)| entry(key.replace('~', "~0").replace('/', "~1"), item)).collect(),
            _ => Vec::new(),
        }
    }

    /// The first of these names that is set, here or under `extensions`.
    fn get(&self, names: &[&str]) -> Option<&'v Value> {
        let more = self.raw.get("extensions").and_then(Value::as_object);
        names.iter().find_map(|name| self.raw.get(*name).or_else(|| more?.get(*name)).filter(|value| !value.is_null()))
    }

    pub fn text(&self) -> &'v str {
        self.raw.get("content").and_then(Value::as_str).unwrap_or_default()
    }

    pub fn name(&self) -> String {
        self.get(&["comment", "name"]).and_then(Value::as_str).unwrap_or_default().trim().to_string()
    }

    pub fn flag(&self, names: &[&str]) -> Option<bool> {
        self.get(names).and_then(|value| value.as_bool().or_else(|| value.as_i64().map(|n| n != 0)))
    }

    pub fn number(&self, names: &[&str]) -> Option<i64> {
        self.get(names).and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|n| n as i64)))
    }

    pub fn string(&self, names: &[&str]) -> Option<&'v str> {
        self.get(names).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
    }

    /// Settings that are on, change when or how the entry is sent, and that
    /// nothing here models yet.
    pub fn unmodelled(&self) -> Vec<(&'static str, String)> {
        const NAMES: &[(&str, &[&str])] = &[
            ("exclude recursion", &["exclude_recursion", "excludeRecursion"]),
            ("prevent recursion", &["prevent_recursion", "preventRecursion"]),
            ("delay until recursion", &["delay_until_recursion", "delayUntilRecursion"]),
            ("group scoring", &["use_group_scoring", "useGroupScoring"]),
            ("triggers", &["triggers"]),
            ("character filter", &["characterFilter", "character_filter"]),
            ("automation", &["automation_id", "automationId"]),
        ];
        let set = |value: &Value| match value {
            Value::Null => false,
            Value::Bool(on) => *on,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => map.values().any(|value| value.as_array().is_some_and(|items| !items.is_empty())),
        };
        NAMES.iter().filter_map(|(label, names)| self.get(names).filter(|value| set(value)).map(|value| (*label, value.to_string()))).collect()
    }

    pub fn words(&self, names: &[&str]) -> Vec<String> {
        let list: Vec<&str> = match self.get(names) {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(line)) => line.split(',').collect(),
            _ => Vec::new(),
        };
        let mut words: Vec<String> = Vec::new();
        for word in list.into_iter().map(str::trim).filter(|word| !word.is_empty()) {
            if !words.iter().any(|known| known == word) {
                words.push(word.to_string());
            }
        }
        words
    }
}
