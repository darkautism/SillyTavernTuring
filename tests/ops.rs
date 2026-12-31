//! Every operation of the common plugins, one line each in `ops.tsv`: where
//! it comes from, its name, and a card part that uses it. A line without one
//! is a gap: the operation is known to exist and nothing covers it yet.

use std::collections::BTreeMap;

use serde_json::{Value, json};

fn card(source: &str, part: &str) -> Value {
    let other = json!({ "comment": "other", "constant": true, "content": "other text" });
    match source {
        "mvu-update" => json!({ "data": { "name": "t", "first_mes": part } }),
        "entry-setting" => json!({ "entries": [serde_json::from_str::<Value>(part).expect("the entry is JSON"), other] }),
        _ => json!({ "entries": [{ "comment": "t", "constant": true, "content": part.replace("\\n", "\n") }, other] }),
    }
}

#[test]
fn every_covered_operation_leaves_no_residue() {
    let mut count: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut failed = Vec::new();
    for line in include_str!("ops.tsv").lines() {
        let mut cells = line.splitn(3, '\t');
        let (source, name, part) = (cells.next().unwrap(), cells.next().unwrap(), cells.next().unwrap());
        let entry = count.entry(source).or_default();
        entry.1 += 1;
        if part.is_empty() {
            continue;
        }
        entry.0 += 1;
        let found = stt::extract(card(source, part).to_string().as_bytes()).unwrap();
        for left in &found.residue {
            failed.push(format!("{source} {name}: {} ({})", left.reason, left.text));
        }
    }
    let table: String = count.iter().map(|(source, (covered, all))| format!("| {source} | {covered} | {all} |\n")).collect();
    println!("{table}");
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(include_str!("../README.md").contains(&table), "the README's coverage table should read:\n{table}");
}
