//! Card in, four parts out: data, state, rules and residue.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    card::{self, Entry},
    expr::{Expr, and, lit, not, op},
    initvar, mvu, reduce,
    template::{self, Act, Fate, Step, lower},
};

#[derive(Debug, Default, Serialize)]
pub struct Extraction {
    pub data: Vec<Datum>,
    pub state: Vec<State>,
    pub rules: Vec<Rule>,
    pub residue: Vec<Residue>,
    /// Removed because it can have no effect, each with the reason.
    pub eliminated: Vec<Residue>,
    pub ledger: Ledger,
}

/// Text that never changes.
#[derive(Debug, Serialize)]
pub struct Datum {
    pub id: String,
    /// JSON pointer into the card.
    pub from: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub text: String,
}

/// A value that lives as long as the story.
#[derive(Debug, Default, Serialize)]
pub struct State {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Kept by the host's own machinery, never named in the card.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub implicit: bool,
    pub read_by: BTreeSet<String>,
    pub written_by: BTreeSet<String>,
}

#[derive(Debug, Serialize)]
pub struct Rule {
    pub from: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub when: Expr,
    #[serde(rename = "do")]
    pub effect: Effect,
    /// Where shown text goes, and in what order.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub place: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    Show(String),
    Print(Expr),
    Set { path: String, to: Expr },
    Include(String),
    /// The model decides; the engine only knows what it may touch.
    ModelWrites(String),
    Tell { what: &'static str, with: Vec<Expr> },
    Rewrite { find: String, with: String, on: Value },
}

#[derive(Debug, Serialize)]
pub struct Residue {
    pub from: String,
    pub reason: String,
    pub text: String,
}

/// Bytes of the card's text by what became of them. They always add up.
#[derive(Debug, Default, Serialize)]
pub struct Ledger {
    pub input: usize,
    pub data: usize,
    pub state: usize,
    pub rules: usize,
    pub residue: usize,
    pub eliminated: usize,
}

/// Card fields that reach the model, in the order the host sends them.
const PROMPT_FIELDS: &[&str] = &[
    "system_prompt", "description", "personality", "scenario", "mes_example", "first_mes", "post_history_instructions",
];
/// Card fields only people and catalogues read.
const NOTES: &[&str] = &["name", "nickname", "creator_notes", "creator", "character_version"];
/// Extension keys with no effect on how the story runs.
const QUIET_EXTENSIONS: &[&str] = &["talkativeness", "fav", "chub", "pygmalion_id", "github_repo", "source_url", "backyard", "risuai", "agnai", "tags"];

pub fn extract(bytes: &[u8]) -> Result<Extraction, String> {
    let root = card::read(bytes)?;
    let parts = card::parts(&root)?;
    let mut out = Extraction::default();
    let mut model_writes = None;
    if let Some((at, card)) = parts.card {
        out.fields(at, card);
        if let Some(extensions) = card.get("extensions").and_then(Value::as_object) {
            out.extensions(&format!("{at}/extensions"), extensions, parts.book.is_some());
        }
    }
    if let Some((at, book)) = &parts.book {
        out.book(at, book, &mut model_writes);
    }
    if let Some(from) = model_writes {
        out.rules.push(Rule {
            from,
            name: "MVU".into(),
            when: Expr::Op("model-asks", vec![]),
            effect: Effect::ModelWrites("stat_data".into()),
            place: Value::Null,
        });
    }
    out.connect();
    let ledger = &out.ledger;
    assert_eq!(ledger.input, ledger.data + ledger.state + ledger.rules + ledger.residue + ledger.eliminated, "every byte is accounted for");
    Ok(out)
}

impl Extraction {
    fn count(&mut self, fate: Fate, bytes: usize) {
        self.ledger.input += bytes;
        *match fate {
            Fate::Data => &mut self.ledger.data,
            Fate::Rules => &mut self.ledger.rules,
            Fate::Residue => &mut self.ledger.residue,
            Fate::Eliminated => &mut self.ledger.eliminated,
        } += bytes;
    }

    fn leave(&mut self, from: &str, reason: impl Into<String>, text: &str) {
        self.residue.push(Residue { from: from.into(), reason: reason.into(), text: text.into() });
    }

    fn drop(&mut self, from: &str, reason: &str, text: &str) {
        self.count(Fate::Eliminated, text.len());
        self.eliminated.push(Residue { from: from.into(), reason: reason.into(), text: text.into() });
    }

    fn datum(&mut self, from: &str, name: &str, text: &str) -> String {
        let id = format!("d{}", self.data.len() + 1);
        self.data.push(Datum { id: id.clone(), from: from.into(), name: name.into(), text: text.into() });
        id
    }

    /// A text with whatever code is inside it, sent when `when` holds.
    fn text(&mut self, from: &str, name: &str, text: &str, when: &Expr, place: Value) {
        if text.is_empty() {
            return;
        }
        // An update block in a greeting changes state as soon as it is sent.
        let updates = if name.ends_with("_mes") || name == "alternate_greeting" { mvu::blocks(text) } else { Vec::new() };
        if !updates.is_empty() {
            let mut at = 0;
            for block in updates {
                self.text(from, "", &text[at..block.start], when, place.clone());
                let inside = &text[block.clone()];
                match mvu::changes(inside) {
                    Ok(writes) => {
                        self.count(Fate::Rules, inside.len());
                        for (path, to) in writes {
                            self.rules.push(Rule { from: from.into(), name: "MVU".into(), when: when.clone(), effect: Effect::Set { path, to }, place: Value::Null });
                        }
                    }
                    Err(reason) => {
                        self.count(Fate::Residue, inside.len());
                        self.leave(from, reason, inside);
                    }
                }
                at = block.end;
            }
            return self.text(from, "", &text[at..], when, place);
        }
        let lowered = lower(text);
        for (range, fate) in &lowered.spans {
            self.count(*fate, range.len());
            if *fate == Fate::Eliminated {
                self.eliminated.push(Residue { from: from.into(), reason: "comment or branch that never runs".into(), text: text[range.clone()].into() });
            }
        }
        for (range, reason) in lowered.left {
            self.leave(from, reason, &text[range]);
        }
        for Step { guard, act } in lowered.steps {
            let when = reduce::condition(&and(when.clone(), guard));
            if when.is_false() {
                if let Act::Show(text) = act {
                    self.ledger.data -= text.len();
                    self.ledger.eliminated += text.len();
                    self.eliminated.push(Residue { from: from.into(), reason: "its condition can never hold".into(), text });
                }
                continue;
            }
            let effect = match act {
                Act::Show(text) => Effect::Show(self.datum(from, name, &text)),
                Act::Print(value) => Effect::Print(value),
                Act::Set(path, to) => Effect::Set { path, to },
                Act::Include(entry) => Effect::Include(entry),
                Act::Tell(what, with) => Effect::Tell { what, with },
            };
            self.rules.push(Rule { from: from.into(), name: name.into(), when, effect, place: place.clone() });
        }
    }

    fn fields(&mut self, at: &str, card: &Map<String, Value>) {
        for (order, field) in PROMPT_FIELDS.iter().enumerate() {
            if let Some(text) = card.get(*field).and_then(Value::as_str) {
                let when = if *field == "first_mes" { op("===", vec![Expr::Op("greeting", vec![]), lit(0)]) } else { lit(true) };
                self.text(&format!("{at}/{field}"), field, text, &when, json!({ "slot": field, "order": order }));
            }
        }
        for (index, text) in card.get("alternate_greetings").and_then(Value::as_array).into_iter().flatten().enumerate() {
            let when = op("===", vec![Expr::Op("greeting", vec![]), lit(index + 1)]);
            self.text(&format!("{at}/alternate_greetings/{index}"), "alternate_greeting", text.as_str().unwrap_or_default(), &when, json!({ "slot": "first_mes" }));
        }
        for field in NOTES {
            if let Some(text) = card.get(*field).and_then(Value::as_str).filter(|text| !text.is_empty()) {
                self.count(Fate::Data, text.len());
                self.datum(&format!("{at}/{field}"), field, text);
            }
        }
    }

    fn extensions(&mut self, at: &str, extensions: &Map<String, Value>, has_book: bool) {
        for (key, value) in extensions {
            let from = format!("{at}/{key}");
            let empty = match value {
                Value::Null => true,
                Value::Bool(on) => !on,
                Value::String(text) => text.trim().is_empty(),
                Value::Array(items) => items.is_empty(),
                Value::Object(map) => map.is_empty(),
                Value::Number(_) => false,
            };
            if empty {
                continue;
            }
            match key.as_str() {
                key if QUIET_EXTENSIONS.contains(&key) => {}
                "depth_prompt" => {
                    let text = value.get("prompt").and_then(Value::as_str).unwrap_or_default();
                    let place = json!({ "slot": "depth", "depth": value.get("depth"), "role": value.get("role") });
                    self.text(&format!("{from}/prompt"), "depth_prompt", text, &lit(true), place);
                }
                "world" if has_book => {}
                "world" => {
                    let text = value.to_string();
                    self.count(Fate::Residue, text.len());
                    self.leave(&from, "names a world book that is not in the card", &text);
                }
                "regex_scripts" => {
                    for (index, script) in value.as_array().into_iter().flatten().enumerate() {
                        self.rewrite(&format!("{from}/{index}"), script);
                    }
                }
                _ if scripts_are_empty(value) => {}
                "tavern_helper" | "TavernHelper_scripts" => {
                    let text = value.to_string();
                    self.count(Fate::Residue, text.len());
                    self.leave(&from, "script (JavaScript)", &text);
                }
                _ => {
                    let text = value.to_string();
                    self.count(Fate::Residue, text.len());
                    self.leave(&from, "unknown extension", &text);
                }
            }
        }
    }

    /// A rewriting rule is already data; a page with code in it is not.
    fn rewrite(&mut self, from: &str, script: &Value) {
        let text = |key: &str| script.get(key).and_then(Value::as_str).unwrap_or_default();
        let (find, with) = (text("findRegex"), text("replaceString"));
        let whole = format!("{find}{with}");
        if whole.is_empty() {
            return;
        }
        if script.get("disabled").and_then(Value::as_bool) == Some(true) {
            return self.drop(from, "switched off", &whole);
        }
        let lower = with.to_lowercase();
        if ["<script", "<html", "<body", " onclick=", "javascript:"].iter().any(|mark| lower.contains(mark)) {
            self.count(Fate::Residue, whole.len());
            return self.leave(from, "page with code, shown by a rewrite", &whole);
        }
        self.count(Fate::Rules, whole.len());
        let on = json!({
            "placement": script.get("placement"), "prompt_only": script.get("promptOnly"), "display_only": script.get("markdownOnly"),
            "min_depth": script.get("minDepth"), "max_depth": script.get("maxDepth"), "trim": script.get("trimStrings"),
        });
        self.rules.push(Rule {
            from: from.into(),
            name: text("scriptName").into(),
            when: lit(true),
            effect: Effect::Rewrite { find: find.into(), with: with.into(), on },
            place: Value::Null,
        });
    }

    fn book(&mut self, at: &str, book: &Value, model_writes: &mut Option<String>) {
        let entries = Entry::all(at, book);
        let named: BTreeSet<String> = entries.iter().map(Entry::name).collect();
        let first_rule = self.rules.len();
        // Only a book that says no is known not to; a loose one leaves it to
        // the host's settings.
        let recursive = book.get("recursive_scanning").and_then(Value::as_bool) != Some(false);
        for entry in &entries {
            let (from, name, text) = (format!("{}/content", entry.at), entry.name(), entry.text());
            let lower = name.to_lowercase();
            let (marks, text) = marks(text);
            let marked = |name: &str| marks.iter().any(|(mark, _, _)| *mark == name);
            let lead: usize = marks.iter().map(|(_, _, line)| line.len()).sum();
            let whole = lower.contains("[initialvariables]") || marked("initial_variables");
            let root = if whole { "" } else { "stat_data" };
            if whole || lower.contains("[initvar]") || lower.contains("initvar") && initvar::parse(text, root).is_some() {
                self.count(Fate::Rules, lead);
                match initvar::parse(text, root) {
                    Some(leaves) => {
                        self.ledger.input += text.len();
                        self.ledger.state += text.len();
                        for (path, initial, note) in leaves {
                            self.state.push(State { path, initial: Some(initial), note, ..State::default() });
                        }
                    }
                    None => {
                        self.count(Fate::Residue, text.len());
                        self.leave(&from, "initial values that are neither JSON nor YAML", text);
                    }
                }
                continue;
            }
            let mut guard = lit(true);
            for (mark, argument, line) in &marks {
                let known = match *mark {
                    "if" => template::condition(argument).map(|test| guard = and(guard.clone(), test)),
                    // The page around a rendered block and when a book is
                    // read ahead change how it looks, not what it says.
                    "activate" | "dont_activate" | "message_formatting" | "generate_before" | "generate_after" | "render_before" | "render_after"
                    | "dont_preload" | "preload" | "only_preload" | "initial_variables" | "always_enabled" | "private" | "iframe" | "preprocessing" => Ok(()),
                    // The host throws away a line it does not know.
                    _ => {
                        self.drop(&from, "mark no plugin knows", line);
                        continue;
                    }
                };
                match known {
                    Ok(()) => self.count(Fate::Rules, line.len()),
                    Err(reason) => {
                        self.count(Fate::Residue, line.len());
                        self.leave(&from, reason, line);
                    }
                }
            }
            if marked("dont_activate") {
                self.drop(&from, "never activated", text);
                continue;
            }
            if text.is_empty() {
                continue;
            }
            for (label, value) in entry.unmodelled() {
                // Recursion settings mean nothing in a book that does not scan
                // its own entries.
                if label.contains("recursion") && !recursive {
                    self.drop(&entry.at, "recursion setting in a book without recursion", &value);
                } else {
                    self.count(Fate::Residue, value.len());
                    self.leave(&entry.at, format!("entry setting: {label}"), &value);
                }
            }
            // Other entries can still ask for one that is switched off, so
            // it stays, under a condition only they can meet.
            let off = entry.flag(&["disable"]).unwrap_or(false) || entry.flag(&["enabled"]) == Some(false);
            let special = ["[generate:", "[render:", "@inject"].iter().any(|mark| lower.starts_with(mark));
            let off = off && !special && !marked("always_enabled");
            if text.contains("<UpdateVariable") || text.contains("_.set(") {
                model_writes.get_or_insert_with(|| from.clone());
            }
            let when = if marked("activate") {
                lit(true)
            } else if off { Expr::Op("included", vec![lit(name.clone())]) } else { self.activation(entry, &name) };
            let when = and(when, guard);
            let phase = if special {
                json!(name.split([']', ' ']).next().map(|mark| mark.trim_start_matches(['[', '@'])))
            } else {
                json!(marks.iter().map(|(mark, _, _)| *mark).find(|mark| mark.starts_with("generate_") || mark.starts_with("render_") || *mark == "only_preload"))
            };
            let only = ["mvu_update", "mvu_plot"].iter().find(|mark| lower.contains(&format!("[{mark}]")));
            let place = json!({
                "slot": "world", "phase": phase, "only": only, "position": entry.number(&["position"]).map_or_else(|| json!(entry.string(&["position"])), |n| json!(n)),
                "depth": entry.number(&["depth"]), "order": entry.number(&["insertion_order", "order"]),
                "group": entry.string(&["group"]), "weight": entry.string(&["group"]).and(entry.number(&["group_weight", "groupWeight"])),
            });
            self.text(&from, &name, text, &when, place);
        }
        // An included entry has to exist somewhere in the card.
        let missing: Vec<_> = self.rules[first_rule..]
            .iter()
            .filter_map(|rule| match &rule.effect {
                Effect::Include(name) if !named.contains(name.trim()) => Some((rule.from.clone(), name.clone())),
                _ => None,
            })
            .collect();
        for (from, name) in missing {
            self.leave(&from, "includes an entry that is not in the card", &name);
        }
    }

    /// When the host would send this entry. Timers it keeps by itself come
    /// out as state of their own.
    fn activation(&mut self, entry: &Entry, name: &str) -> Expr {
        let words = |list: Vec<String>| lit(Value::Array(list.into_iter().map(Value::from).collect()));
        let options = json!({
            "depth": entry.number(&["scan_depth", "scanDepth"]),
            "case_sensitive": entry.flag(&["case_sensitive", "caseSensitive"]),
            "whole_words": entry.flag(&["match_whole_words", "matchWholeWords"]),
        });
        let mentions = |how: &'static str, list: Vec<String>| Expr::Op(how, vec![words(list), lit(options.clone())]);
        let mut when = if entry.flag(&["constant"]) == Some(true) {
            lit(true)
        } else {
            let keys = entry.words(&["keys", "key"]);
            let more = entry.words(&["secondary_keys", "keysecondary"]);
            let first = if keys.is_empty() { lit(false) } else { mentions("mentions-any", keys) };
            if more.is_empty() || entry.flag(&["selective"]) == Some(false) {
                first
            } else {
                let second = match entry.number(&["selectiveLogic"]).unwrap_or(0) {
                    1 => not(mentions("mentions-all", more)),
                    2 => not(mentions("mentions-any", more)),
                    3 => mentions("mentions-all", more),
                    _ => mentions("mentions-any", more),
                };
                and(first, second)
            }
        };
        if when.is_false() {
            return Expr::Op("included", vec![lit(name)]);
        }
        let turn = || Expr::Op("message-count", vec![]);
        if let Some(delay) = entry.number(&["delay"]).filter(|n| *n > 0) {
            when = and(when, op(">=", vec![turn(), lit(delay)]));
        }
        if let Some(chance) = entry.number(&["probability"]).filter(|n| *n < 100 && entry.flag(&["useProbability"]) != Some(false)) {
            when = and(when, Expr::Op("chance", vec![lit(chance)]));
        }
        let sticky = entry.number(&["sticky"]).filter(|n| *n > 0);
        let cooldown = entry.number(&["cooldown"]).filter(|n| *n > 0);
        if sticky.is_none() && cooldown.is_none() {
            return when;
        }
        let mut timer = |kind: &str| {
            let path = format!("$host{}.{kind}", entry.at.replace('/', "."));
            self.state.push(State { path: path.clone(), initial: Some(json!(0)), implicit: true, ..State::default() });
            path
        };
        let stay = sticky.map(|n| (timer("stays-until"), n));
        let rest = cooldown.map(|n| (timer("rests-until"), n));
        if let Some((path, _)) = &rest {
            when = and(op(">=", vec![turn(), Expr::Var(path.clone())]), when);
        }
        let begins = match &stay {
            Some((path, _)) => and(op(">=", vec![turn(), Expr::Var(path.clone())]), when.clone()),
            None => when.clone(),
        };
        let lasts = sticky.unwrap_or(0);
        for (path, to) in stay.iter().map(|(path, n)| (path, *n)).chain(rest.iter().map(|(path, n)| (path, lasts + n))) {
            self.rules.push(Rule {
                from: entry.at.clone(),
                name: name.into(),
                when: begins.clone(),
                effect: Effect::Set { path: path.clone(), to: op("+", vec![turn(), lit(to)]) },
                place: Value::Null,
            });
        }
        match stay {
            Some((path, _)) => op("or", vec![op("<", vec![turn(), Expr::Var(path)]), when]),
            None => when,
        }
    }

    /// Ties every variable to the rules that read and write it.
    fn connect(&mut self) {
        // MVU keeps `[value, note]`, so scripts read the value as `x[0]`.
        let pairs: BTreeSet<String> = self.state.iter().filter(|state| state.note.is_some()).map(|state| state.path.clone()).collect();
        let mut states: BTreeMap<String, State> = BTreeMap::new();
        for state in std::mem::take(&mut self.state) {
            states.entry(state.path.clone()).or_insert(state);
        }
        for rule in &mut self.rules {
            let mut reads = BTreeSet::new();
            unpair(&mut rule.when, &pairs);
            rule.when.walk(&mut |part| if let Expr::Var(path) = part { reads.insert(path.clone()); });
            if let Effect::Tell { with, .. } = &mut rule.effect {
                for value in with {
                    unpair(value, &pairs);
                    value.walk(&mut |part| if let Expr::Var(path) = part { reads.insert(path.clone()); });
                }
            }
            if let Effect::Print(value) | Effect::Set { to: value, .. } = &mut rule.effect {
                unpair(value, &pairs);
                value.walk(&mut |part| if let Expr::Var(path) = part { reads.insert(path.clone()); });
            }
            for path in reads {
                // Reading a branch of the tree reads every value under it.
                let under = format!("{path}.");
                let mut inside = false;
                for state in states.values_mut().filter(|state| path.is_empty() || state.path.starts_with(&under)) {
                    state.read_by.insert(rule.from.clone());
                    inside = true;
                }
                if inside && !states.contains_key(&path) {
                    continue;
                }
                states.entry(path.clone()).or_insert_with(|| State { path, ..State::default() }).read_by.insert(rule.from.clone());
            }
            match &rule.effect {
                Effect::Set { path, .. } => {
                    states.entry(path.clone()).or_insert_with(|| State { path: path.clone(), ..State::default() }).written_by.insert(rule.from.clone());
                }
                Effect::ModelWrites(top) => {
                    for state in states.values_mut().filter(|state| state.path.starts_with(&format!("{top}."))) {
                        state.written_by.insert("model".into());
                    }
                }
                _ => {}
            }
        }
        self.state = states.into_values().collect();
    }
}

fn unpair(expr: &mut Expr, pairs: &BTreeSet<String>) {
    match expr {
        Expr::Var(path) => {
            if let Some(whole) = path.strip_suffix(".0").filter(|whole| pairs.contains(*whole)) {
                *path = whole.to_string();
            }
        }
        Expr::Op(_, args) => args.iter_mut().for_each(|arg| unpair(arg, pairs)),
        _ => {}
    }
}

/// `@@name argument` lines at the head of an entry, and the text after them.
fn marks(text: &str) -> (Vec<(&str, &str, &str)>, &str) {
    let mut marks = Vec::new();
    let mut rest = text;
    while rest.starts_with("@@") && !rest.starts_with("@@@") {
        let end = rest.find('\n').map_or(rest.len(), |at| at + 1);
        let (line, after) = rest.split_at(end);
        let (name, argument) = line[2..].trim_end().split_once(' ').unwrap_or((line[2..].trim_end(), ""));
        marks.push((name, argument.trim(), line));
        rest = after;
    }
    (marks, rest)
}

/// Settings a plugin leaves behind when it holds no script at all.
fn scripts_are_empty(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().all(scripts_are_empty),
        Value::Object(map) => map.values().all(scripts_are_empty),
        Value::String(text) => matches!(text.trim(), "" | "scripts" | "variables"),
        _ => true,
    }
}

pub use template::normal;
