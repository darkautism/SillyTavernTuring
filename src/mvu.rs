//! Changes a message makes to state in MVU's two notations: `_.set(…)` lines
//! and a JSON Patch, inside an update block.

use std::ops::Range;

use serde_json::Value;

use crate::{
    expr::{Expr, lit, op},
    template::{Fail, normal, patch},
};

const ROOT: &str = "stat_data.";

/// Update blocks in a text, tags included.
pub fn blocks(text: &str) -> Vec<Range<usize>> {
    regex::Regex::new(r"(?is)<(UpdateVariable(?:variable)?|update)\b[^>]*>.*?</(UpdateVariable(?:variable)?|update)>")
        .expect("the pattern is fixed")
        .find_iter(text)
        .map(|found| found.range())
        .collect()
}

/// The writes one block makes, all against the state before it.
pub fn changes(block: &str) -> Fail<Vec<(String, Expr)>> {
    let mut writes: Vec<(String, Expr)> = Vec::new();
    let lists = regex::Regex::new(r"(?is)<json_?patch>(.*?)</json_?patch>").expect("the pattern is fixed");
    let mut found = false;
    for list in lists.captures_iter(block) {
        found = true;
        let text = list[1].trim().trim_start_matches("```json").trim_matches('`').trim();
        let changes: Vec<Value> = serde_json::from_str(text).map_err(|_| "update that is not valid JSON")?;
        for change in &changes {
            let made = patch(std::slice::from_ref(change), ROOT, &|path| Ok(known(&writes, path)))?;
            writes.extend(made);
        }
    }
    let mut at = 0;
    while let Some(start) = block[at..].find("_.").map(|start| at + start) {
        at = start + 2;
        let Some(open) = block[at..].find('(').map(|open| at + open) else { break };
        let name = block[at..open].trim();
        if !matches!(name, "set" | "insert" | "assign" | "remove" | "unset" | "delete" | "add" | "move") {
            continue;
        }
        found = true;
        let (args, end) = arguments(block, open).ok_or("update that never closes")?;
        at = end;
        let path = |index: usize| match args.get(index) {
            Some(Value::String(path)) => Ok(format!("{ROOT}{}", normal(path)).trim_end_matches('.').to_string()),
            _ => Err("update without a path".to_string()),
        };
        let last = || args.last().cloned().map(Expr::Lit).filter(|_| args.len() > 1).ok_or("update without a value");
        match name {
            "set" => writes.push((path(0)?, last()?)),
            "add" => {
                let path = path(0)?;
                let old = known(&writes, &path);
                writes.push((path, op("+", vec![op("number", vec![old]), last()?])));
            }
            "insert" | "assign" => {
                let path = path(0)?;
                let old = known(&writes, &path);
                let key = if args.len() > 2 { lit(args[1].clone()) } else { Expr::Undefined };
                writes.push((path, op("insert", vec![old, last()?, key])));
            }
            "move" => {
                let (from, to) = (path(0)?, path(1)?);
                let value = known(&writes, &from);
                writes.push((to, value));
                writes.push((from, Expr::Undefined));
            }
            _ => match args.get(1) {
                None => writes.push((path(0)?, Expr::Undefined)),
                Some(item) => {
                    let path = path(0)?;
                    let old = known(&writes, &path);
                    writes.push((path, op("without", vec![old, lit(item.clone())])));
                }
            },
        }
    }
    if found { Ok(writes) } else { Err("update in an unknown notation".into()) }
}

fn known(writes: &[(String, Expr)], path: &str) -> Expr {
    writes.iter().rev().find(|(written, _)| written == path).map_or_else(|| Expr::Var(path.into()), |(_, value)| value.clone())
}

/// Literal arguments of the call whose `(` is at `open`, and where it ends.
fn arguments(text: &str, open: usize) -> Option<(Vec<Value>, usize)> {
    let (mut depth, mut quote, mut escaped) = (0usize, None, false);
    let mut args = Vec::new();
    let mut from = open + 1;
    for (at, c) in text[open..].char_indices().map(|(at, c)| (open + at, c)) {
        if let Some(mark) = quote {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                c if c == mark => quote = None,
                _ => {}
            }
            continue;
        }
        match c {
            '"' | '\'' | '`' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    if !text[from..at].trim().is_empty() {
                        args.push(literal(&text[from..at]));
                    }
                    return Some((args, at + 1));
                }
            }
            ',' if depth == 1 => {
                args.push(literal(&text[from..at]));
                from = at + 1;
            }
            _ => {}
        }
    }
    None
}

/// Models write values loosely; anything not JSON is kept as its text.
fn literal(text: &str) -> Value {
    let text = text.trim();
    if let Ok(value) = serde_json::from_str(text) {
        return value;
    }
    match text.chars().next() {
        Some(mark @ ('\'' | '`')) if text.len() > 1 && text.ends_with(mark) => text[1..text.len() - 1].replace("\\'", "'").into(),
        _ => serde_yaml_ng::from_str(text).unwrap_or_else(|_| text.into()),
    }
}
