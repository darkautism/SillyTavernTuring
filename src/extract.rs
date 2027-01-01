//! Card in, four parts out: data, state, rules and residue.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    card::{self, Entry},
    expr::{Expr, and, lit, not, op},
    files::{self, File, Library},
    initvar,
    machine::{self, Move, Phase},
    mvu, reduce, script,
    template::{self, Act, Fate, Step, lower},
};

#[derive(Debug, Default, Serialize)]
pub struct Extraction {
    pub data: Vec<Datum>,
    pub state: Vec<State>,
    pub rules: Vec<Rule>,
    /// What its pages need and the card does not carry.
    #[serde(serialize_with = "listed")]
    pub files: BTreeMap<String, File>,
    pub residue: Vec<Residue>,
    /// Removed because it can have no effect, each with the reason.
    pub eliminated: Vec<Residue>,
    pub ledger: Ledger,
    /// The card brings scripts, which may give macros of their own a meaning.
    #[serde(skip)]
    scripted: bool,
    #[serde(skip)]
    names: Vec<Rule>,
    #[serde(skip)]
    schema: Option<script::Type>,
    /// A whole card. A loose book is used beside a card that may write the
    /// same variables, so nothing is concluded from what the book never does.
    #[serde(skip)]
    pub(crate) closed: bool,
}

fn listed<S: serde::Serializer>(files: &BTreeMap<String, File>, to: S) -> Result<S::Ok, S::Error> {
    to.collect_seq(files.values())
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
    /// What the card's schema says it may hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<script::Type>,
    /// The ranges of values the card's conditions tell apart.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<Phase>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<Move>,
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
    /// A page or script kept whole, with all it can learn of the story and
    /// all it can do to it. The host runs it where nothing else is in reach.
    View { id: String, reads: BTreeSet<String>, acts: BTreeSet<script::Act> },
    Rewrite { find: String, with: String, on: Value },
    /// The parts once for every item of `over`. `start` and `next` are the
    /// values carried from turn to turn, read as `$loop.ID.held.N`.
    Each { id: String, over: Expr, start: Expr, next: Expr, parts: Vec<Part> },
}

#[derive(Debug, Serialize)]
pub struct Part {
    pub when: Expr,
    #[serde(rename = "do")]
    pub effect: Effect,
}

impl Effect {
    /// Every expression inside, conditions of its parts included.
    pub fn exprs(&self, see: &mut dyn FnMut(&Expr)) {
        match self {
            Self::Print(value) | Self::Set { to: value, .. } => see(value),
            Self::Tell { with, .. } => with.iter().for_each(see),
            Self::Each { over, start, next, parts, .. } => {
                [over, start, next].into_iter().for_each(&mut *see);
                for part in parts {
                    see(&part.when);
                    part.effect.exprs(see);
                }
            }
            _ => {}
        }
    }

    pub fn exprs_mut(&mut self, change: &mut dyn FnMut(&mut Expr)) {
        match self {
            Self::Print(value) | Self::Set { to: value, .. } => change(value),
            Self::Tell { with, .. } => with.iter_mut().for_each(change),
            Self::Each { over, start, next, parts, .. } => {
                [over, start, next].into_iter().for_each(&mut *change);
                for part in parts {
                    change(&mut part.when);
                    part.effect.exprs_mut(change);
                }
            }
            _ => {}
        }
    }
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
    /// Pages kept whole: what they do is known, how they look is not.
    pub pages: usize,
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
    extract_with(bytes, &|_| None)
}

/// `library` answers with what is at an address the card refers to. One it
/// does not have is asked for and left over, so calling again with everything
/// asked for gets further.
pub fn extract_with(bytes: &[u8], library: Library) -> Result<Extraction, String> {
    let root = card::read(bytes)?;
    let parts = card::parts(&root)?;
    let mut out = Extraction::default();
    let mut model_writes = None;
    if let Some((at, card)) = parts.card {
        out.scripted = card.get("extensions").and_then(Value::as_object).is_some_and(|all| {
            ["tavern_helper", "TavernHelper_scripts"].iter().any(|key| all.get(*key).is_some_and(|value| !scripts_are_empty(value)))
        });
        out.fields(at, card);
        if let Some(extensions) = card.get("extensions").and_then(Value::as_object) {
            out.extensions(&format!("{at}/extensions"), extensions, parts.book.is_some(), library);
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
    let missing: Vec<_> = out.files.values().filter(|file| file.hash.is_none() && !files::is_font(&file.address)).map(|file| (file.used_by.first().cloned().unwrap_or_default(), file.address.clone())).collect();
    for (from, address) in missing {
        out.leave(&from, format!("file that is not there: {address}"), "");
    }
    out.closed = parts.card.is_some();
    if let Some(schema) = out.schema.take() {
        out.shape("stat_data", &schema);
    }
    out.share();
    out.connect();
    machine::solve(&mut out);
    out.connect();
    let ledger = &out.ledger;
    assert_eq!(ledger.input, ledger.data + ledger.state + ledger.rules + ledger.residue + ledger.eliminated + ledger.pages, "every byte is accounted for");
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
            Fate::Page => &mut self.ledger.pages,
        } += bytes;
    }

    /// Whether everything that can write state is known.
    pub(crate) fn known(&self) -> bool {
        self.residue.is_empty() && !self.rules.iter().any(|rule| matches!(&rule.effect, Effect::View { acts, .. } if !acts.is_empty()))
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
                let start = regex::Regex::new(r"(?is)<initvar>(.*?)</initvar>").expect("the pattern is fixed");
                let declared = start.captures(inside).map(|found| initvar::parse(&found[1], "stat_data").ok_or("initial values that are neither JSON nor YAML".to_string()));
                let changes = match declared {
                    // The greeting starts the story from values of its own.
                    Some(leaves) => leaves.map(|leaves| leaves.into_iter().map(|(path, value, _)| (path, lit(value))).collect()),
                    None => mvu::changes(inside),
                };
                match changes {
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
        let lowered = template::lower_with(text, self.scripted);
        for (range, fate) in &lowered.spans {
            self.count(*fate, range.len());
            if *fate == Fate::Eliminated {
                self.eliminated.push(Residue { from: from.into(), reason: "comment or branch that never runs".into(), text: text[range.clone()].into() });
            }
        }
        for (range, reason) in lowered.left {
            self.leave(from, reason, &text[range]);
        }
        for (name, to) in lowered.names {
            self.names.push(Rule { from: from.into(), name: name.clone(), when: when.clone(), effect: Effect::Set { path: format!("{}{name}", template::SHARED), to }, place: place.clone() });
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
            let effect = self.effect(from, name, act);
            self.rules.push(Rule { from: from.into(), name: name.into(), when, effect, place: place.clone() });
        }
    }

    fn effect(&mut self, from: &str, name: &str, act: Act) -> Effect {
        match act {
            Act::Show(text) => Effect::Show(self.datum(from, name, &text)),
            Act::Print(value) => Effect::Print(value),
            Act::Set(path, to) => Effect::Set { path, to },
            Act::Include(entry) => Effect::Include(entry),
            Act::Tell(what, with) => Effect::Tell { what, with },
            Act::Each(each) => {
                let parts = each.steps.into_iter().map(|step| Part { when: reduce::condition(&step.guard), effect: self.effect(from, name, step.act) });
                let parts = parts.collect();
                Effect::Each { id: each.id, over: each.over, start: each.start, next: each.next, parts }
            }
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

    fn extensions(&mut self, at: &str, extensions: &Map<String, Value>, has_book: bool, library: Library) {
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
                        self.rewrite(&format!("{from}/{index}"), script, library);
                    }
                }
                _ if scripts_are_empty(value) => {}
                "tavern_helper" | "TavernHelper_scripts" => self.scripts(&from, value, library),
                key => {
                    // Settings of some other program. The host never reads
                    // them, so they are data unless they carry code.
                    let text = value.to_string();
                    let code = ["<%", "<script", "=>", "function(", "function ("].iter().any(|mark| text.contains(mark));
                    if code {
                        self.count(Fate::Residue, text.len());
                        self.leave(&from, "unknown extension with code in it", &text);
                    } else {
                        self.count(Fate::Data, text.len());
                        self.datum(&from, key, &text);
                    }
                }
            }
        }
    }

    /// Tavern Helper's scripts, in whichever of its layouts.
    fn scripts(&mut self, from: &str, value: &Value, library: Library) {
        match value {
            Value::Array(items) => items.iter().enumerate().for_each(|(index, item)| self.scripts(&format!("{from}/{index}"), item, library)),
            Value::Object(map) => match map.get("content").and_then(Value::as_str) {
                Some(code) => {
                    if map.get("enabled").and_then(Value::as_bool) == Some(false) {
                        return self.drop(&format!("{from}/content"), "switched off", code);
                    }
                    let name = map.get("name").and_then(Value::as_str).unwrap_or_default();
                    self.script(&format!("{from}/content"), name, code, library);
                }
                None => map.iter().for_each(|(key, item)| self.scripts(&format!("{from}/{key}"), item, library)),
            },
            _ => {}
        }
    }

    fn script(&mut self, from: &str, name: &str, code: &str, library: Library) {
        if code.trim().is_empty() {
            return;
        }
        // The library whose behaviour is modelled here, and nothing else.
        let known = regex::Regex::new(r#"^\s*import\s*\(?\s*['"]https?://[^'"]*/MagicalAstrogy/MagVarUpdate(@[^/'"]*)?/artifact/bundle(\.min)?\.js['"]\s*\)?\s*;?\s*$"#).expect("the pattern is fixed");
        if known.is_match(code) {
            self.count(Fate::Rules, code.len());
            self.rules.push(Rule { from: from.into(), name: name.into(), when: lit(true), effect: Effect::Tell { what: "library", with: vec![lit("MVU")] }, place: Value::Null });
            return;
        }
        let found = script::read(code, true).link(library);
        if let Some(schema) = &found.schema {
            self.schema = Some(schema.clone());
        }
        self.judge(from, name, "script", code, found);
    }

    /// A page is kept with what it reads and does. A script that changes the
    /// story does so unseen, and code that cannot be judged could do
    /// anything: both are left over with the reason.
    fn judge(&mut self, from: &str, name: &str, what: &'static str, code: &str, found: script::Script) {
        if found.unclear.is_empty() && (found.acts.is_empty() || what == "page") {
            self.count(Fate::Page, code.len());
            let id = self.datum(from, name, code);
            self.rules.push(Rule { from: from.into(), name: name.into(), when: lit(true), effect: Effect::View { id, reads: found.reads, acts: found.acts }, place: Value::Null });
            return;
        }
        self.count(Fate::Residue, code.len());
        for reason in &found.unclear {
            self.leave(from, format!("{what} {reason}"), "");
        }
        if !found.acts.is_empty() {
            self.leave(from, format!("{what} that changes the story: {}", found.acts.into_iter().map(|act| act.call).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")), "");
        }
        if let Some(last) = self.residue.last_mut() {
            last.text = code.into();
        }
    }

    /// Puts the declared types on the state they are about.
    fn shape(&mut self, path: &str, declared: &script::Type) {
        if declared.kind == "object" && !declared.fields.is_empty() {
            for (key, field) in &declared.fields {
                self.shape(&format!("{path}.{}", normal(key)), field);
            }
            return;
        }
        let under = format!("{path}.");
        match self.state.iter_mut().find(|state| state.path == path) {
            Some(state) => state.shape = Some(declared.clone()),
            None => {
                let inside = self.state.iter().any(|state| state.path.starts_with(&under));
                let initial = declared.default.clone().filter(|_| !inside);
                self.state.push(State { path: path.into(), initial, note: declared.note.clone(), shape: Some(declared.clone()), ..State::default() });
            }
        }
    }

    /// A rewriting rule is already data; a page with code in it is not.
    fn rewrite(&mut self, from: &str, script: &Value, library: Library) {
        let text = |key: &str| script.get(key).and_then(Value::as_str).unwrap_or_default();
        let (find, with) = (text("findRegex"), text("replaceString"));
        let whole = format!("{find}{with}");
        if whole.is_empty() {
            return;
        }
        if script.get("disabled").and_then(Value::as_bool) == Some(true) {
            return self.drop(from, "switched off", &whole);
        }
        if script.get("promptOnly").and_then(Value::as_bool) != Some(true) {
            for address in files::collect(with, find, from, library, &mut self.files) {
                self.leave(from, format!("address made up during play: {address}"), "");
            }
        }
        let lower = with.to_lowercase();
        if ["<script", "<html", "<body", " onclick=", "javascript:"].iter().any(|mark| lower.contains(mark)) {
            let found = script::page(with).link(library);
            return self.judge(from, text("scriptName"), "page", &whole, found);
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
        let recursive = book.get("recursive_scanning").and_then(Value::as_bool) != Some(false);
        let sources: Vec<Source> = if recursive { entries.iter().filter_map(Source::of).collect() } else { Vec::new() };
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
            // It runs a quick reply that is not part of the card.
            if let Some(id) = entry.raw(&["automation_id", "automationId"]) {
                self.count(Fate::Residue, id.to_string().len());
                self.leave(&entry.at, "starts a quick reply that is not in the card", &id.to_string());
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
            } else if off { Expr::Op("included", vec![lit(name.clone())]) } else { self.activation(entry, &name, &sources) };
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
                "group_scoring": entry.raw(&["use_group_scoring", "useGroupScoring"]), "group_override": entry.raw(&["group_override", "groupOverride"]),
                "ignore_budget": entry.raw(&["ignore_budget", "ignoreBudget"]), "role": entry.raw(&["role"]), "outlet": entry.string(&["outlet_name", "outletName"]),
            });
            self.text(&from, &name, text, &when, said(place));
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
    fn activation(&mut self, entry: &Entry, name: &str, sources: &[Source]) -> Expr {
        let words = |list: Vec<String>| lit(Value::Array(list.into_iter().map(Value::from).collect()));
        let mut options = json!({
            "depth": entry.number(&["scan_depth", "scanDepth"]),
            "case_sensitive": entry.flag(&["case_sensitive", "caseSensitive"]),
            "whole_words": entry.flag(&["match_whole_words", "matchWholeWords"]),
        });
        // An entry the host has sent is searched like a message. Which ones
        // can matter is settled here, so the chain is no longer hidden.
        if entry.flag(&["exclude_recursion", "excludeRecursion"]) != Some(true) {
            let keys = [entry.words(&["keys", "key"]), entry.words(&["secondary_keys", "keysecondary"])].concat();
            let from: Vec<&str> = sources.iter().filter(|source| source.at != entry.at && keys.iter().any(|key| source.holds(key))).map(|source| source.at.as_str()).collect();
            if !from.is_empty() {
                options["also_in"] = json!(from);
            }
            if let Some(level) = entry.raw(&["delay_until_recursion", "delayUntilRecursion"]) {
                options["only_after"] = level.clone();
            }
        }
        for (name, names) in [
            ("in_persona", ["match_persona_description", "matchPersonaDescription"]), ("in_character", ["match_character_description", "matchCharacterDescription"]),
            ("in_personality", ["match_character_personality", "matchCharacterPersonality"]), ("in_depth_prompt", ["match_character_depth_prompt", "matchCharacterDepthPrompt"]),
            ("in_scenario", ["match_scenario", "matchScenario"]), ("in_notes", ["match_creator_notes", "matchCreatorNotes"]),
        ] {
            if entry.flag(&names) == Some(true) {
                options[name] = json!(true);
            }
        }
        let mentions = |how: &'static str, list: Vec<String>| Expr::Op(how, vec![words(list), lit(said(options.clone()))]);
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
        if let Some(kinds) = entry.raw(&["triggers"]) {
            when = and(when, Expr::Op("generation-is", vec![lit(kinds.clone())]));
        }
        if let Some(who) = entry.raw(&["characterFilter", "character_filter"]) {
            when = and(when, Expr::Op("character-is", vec![lit(who.clone())]));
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

    /// Texts at one place run as one program, in order, so a name one of
    /// them declares is put into those after it and disappears.
    fn share(&mut self) {
        let names = std::mem::take(&mut self.names);
        let declared: BTreeSet<String> = names.iter().filter_map(|rule| if let Effect::Set { path, .. } = &rule.effect { Some(path.clone()) } else { None }).collect();
        let spot = |rule: &Rule| {
            let number = |key: &str| rule.place.get(key).and_then(Value::as_i64).unwrap_or_default();
            (format!("{:?}{:?}{:?}", rule.place.get("slot"), rule.place.get("position"), rule.place.get("depth")), number("order"))
        };
        let mut units: Vec<((String, i64), String)> = Vec::new();
        for rule in self.rules.iter().chain(&names) {
            let unit = (spot(rule), rule.from.clone());
            if !units.contains(&unit) {
                units.push(unit);
            }
        }
        units.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut now: BTreeMap<String, Expr> = BTreeMap::new();
        let mut here = String::new();
        let mut missing = BTreeSet::new();
        for ((place, order), from) in units {
            if place != here {
                here = place.clone();
                now.clear();
            }
            let mut put = |expr: &Expr| {
                let mut out = expr.clone();
                unshare(&mut out, &now, false, &mut |name| if !declared.contains(name) { missing.insert((from.clone(), name.to_string())); });
                reduce::fold_all(&out)
            };
            for rule in self.rules.iter_mut().filter(|rule| rule.from == from) {
                rule.when = put(&rule.when);
                rule.effect.exprs_mut(&mut |value| *value = put(value));
            }
            let mut next = now.clone();
            for rule in names.iter().filter(|rule| rule.from == from && spot(rule) == (place.clone(), order)) {
                let Effect::Set { path, to } = &rule.effect else { continue };
                let old = now.get(path).cloned().unwrap_or(Expr::Undefined);
                next.insert(path.clone(), op("if", vec![put(&rule.when), put(to), old]));
            }
            now = next;
        }
        for (from, name) in missing {
            self.leave(&from, "name nothing in the card declares", name.trim_start_matches(template::SHARED));
        }
    }

    /// Ties every variable to the rules that read and write it.
    fn connect(&mut self) {
        // MVU keeps `[value, note]`, so scripts read the value as `x[0]`.
        let pairs: BTreeSet<String> = self.state.iter().filter(|state| state.note.is_some() && state.shape.is_none()).map(|state| state.path.clone()).collect();
        let mut states: BTreeMap<String, State> = BTreeMap::new();
        for mut state in std::mem::take(&mut self.state) {
            state.read_by.clear();
            state.written_by.clear();
            states.entry(state.path.clone()).or_insert(state);
        }
        for rule in &mut self.rules {
            let mut reads = BTreeSet::new();
            unpair(&mut rule.when, &pairs);
            rule.when.walk(&mut |part| if let Expr::Var(path) = part { reads.insert(path.clone()); });
            rule.effect.exprs_mut(&mut |value| {
                unpair(value, &pairs);
                value.walk(&mut |part| if let Expr::Var(path) = part { reads.insert(path.clone()); });
            });
            reads.retain(|path| !path.starts_with(crate::expr::LOOP));
            if let Effect::Set { path, .. } = &mut rule.effect
                && let Some(whole) = path.strip_suffix(".0").filter(|whole| pairs.contains(*whole))
            {
                *path = whole.to_string();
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

/// Asking for the type of a name nobody declared is allowed; using it is not.
fn unshare(expr: &mut Expr, now: &BTreeMap<String, Expr>, asked: bool, missing: &mut impl FnMut(&str)) {
    match expr {
        Expr::Var(path) if path.starts_with(template::SHARED) => {
            let mut keys = path[template::SHARED.len()..].split('.');
            let name = format!("{}{}", template::SHARED, keys.next().unwrap_or_default());
            if !asked && !now.contains_key(&name) {
                missing(&name);
            }
            let start = now.get(&name).cloned().unwrap_or(Expr::Undefined);
            *expr = keys.fold(start, |value, key| match value {
                Expr::Var(path) => Expr::Var(format!("{path}.{key}")),
                value => op("get", vec![value, lit(key)]),
            });
        }
        Expr::Op(name, args) => {
            let asked = asked || *name == "typeof";
            args.iter_mut().for_each(|arg| unshare(arg, now, asked, missing));
        }
        _ => {}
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

/// Only the settings that say something.
fn said(mut place: Value) -> Value {
    if let Some(map) = place.as_object_mut() {
        map.retain(|_, value| !value.is_null());
    }
    place
}

/// An entry other entries can be found in.
struct Source {
    at: String,
    text: String,
    lower: String,
    /// It prints something only known during play, which may hold any key.
    open: bool,
}

impl Source {
    fn of(entry: &Entry) -> Option<Self> {
        if entry.flag(&["prevent_recursion", "preventRecursion"]) == Some(true) || entry.text().is_empty() {
            return None;
        }
        let steps = lower(entry.text()).steps;
        let open = steps.iter().any(|step| matches!(step.act, Act::Print(_) | Act::Include(_) | Act::Each(_)));
        let text: String = steps.iter().filter_map(|step| if let Act::Show(text) = &step.act { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
        Some(Self { at: entry.at.clone(), lower: text.to_lowercase(), text, open })
    }

    /// May be wrong only by saying yes: case and word limits are checked by
    /// whoever plays the rule.
    fn holds(&self, key: &str) -> bool {
        if self.open {
            return true;
        }
        match key.strip_prefix('/').and_then(|rest| rest.rsplit_once('/')) {
            Some((pattern, flags)) if flags.chars().all(|c| c.is_ascii_lowercase()) => {
                regex::RegexBuilder::new(pattern).case_insensitive(flags.contains('i')).build().map_or(true, |pattern| pattern.is_match(&self.text))
            }
            _ => self.lower.contains(&key.to_lowercase()),
        }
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
