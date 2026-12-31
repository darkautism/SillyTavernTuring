//! Runs templates in a real JavaScript engine and as extracted steps, on the
//! same states, and compares what they print and what they change.

use std::collections::{BTreeMap, BTreeSet};

use boa_engine::{Context, Source};
use serde_json::{Value, json};
use stt::{
    expr::{Expr, Inside, World, items, to_text, truthy},
    template::{Act, Step, lower},
};

const HOST: &str = r#"
var __o = "", __s = JSON.parse(__state);
var __at = p => String(p).replace(/\[/g, ".").replace(/\]/g, "").split(".").filter(x => x);
function getvar(p, o) { let v = __at(p).reduce((v, k) => v == null ? undefined : v[k], __s); return v === undefined && o ? o.defaults : v; }
function setvar(p, v) { let k = __at(p), last = k.pop(), t = __s; for (const x of k) { if (t[x] == null || typeof t[x] != "object") t[x] = {}; t = t[x]; } t[last] = v; }
function incvar(p, n) { setvar(p, getvar(p) + (n === undefined ? 1 : n)); }
function decvar(p, n) { setvar(p, getvar(p) - (n === undefined ? 1 : n)); }
var variables = __s;
var _ = { get: (o, p, d) => { let v = __at(p).reduce((v, k) => v == null ? undefined : v[k], o); return v === undefined ? d : v; }, clamp: (x, a, b) => Math.min(Math.max(x, a), b) };
_.has = (o, p) => _.get(o, p) !== undefined;
function __out(v) { __o += v == null ? "" : String(v); }
"#;

struct State(Value);

impl World for State {
    fn read(&self, path: &str) -> Option<Value> {
        path.split('.').filter(|key| !key.is_empty()).try_fold(self.0.clone(), |value, key| match value {
            Value::Object(mut map) => map.remove(key),
            Value::Array(items) => items.get(key.parse::<usize>().ok()?).cloned(),
            _ => None,
        })
    }

    fn ask(&self, op: &str, _: &[Option<Value>]) -> Option<Value> {
        panic!("{op} has no fixed answer")
    }
}

/// The template as a program, built apart from the crate's own reading of it.
fn program(template: &str) -> String {
    let mut out = String::from("(function(){");
    let mut rest = template;
    while let Some((text, more)) = rest.split_once("<%") {
        let (code, more) = more.split_once("%>").expect("the tag closes");
        out += &format!(";__o+={};", json!(text));
        match code.chars().next() {
            Some('=' | '-') => out += &format!("__out({});", code[1..].trim_end_matches(['-', '_'])),
            Some('#') => {}
            _ => out += &format!("{}\n", code.trim_matches(['_', '-'])),
        }
        rest = more;
    }
    out + &format!(";__o+={};}})(); JSON.stringify([__o, __s])", json!(rest))
}

fn run_js(template: &str, state: &Value) -> Option<(String, Value)> {
    let mut js = Context::default();
    js.runtime_limits_mut().set_loop_iteration_limit(10_000);
    let setup = format!("var __state = {};{HOST}", json!(state.to_string()));
    js.eval(Source::from_bytes(&setup)).expect("the host code runs");
    let result = js.eval(Source::from_bytes(&program(template).replace("await ", ""))).ok()?;
    let text = result.to_string(&mut js).ok()?;
    let pair: Value = serde_json::from_str(&text.to_std_string_escaped()).ok()?;
    Some((pair[0].as_str()?.to_string(), pair[1].clone()))
}

fn put(tree: &mut Value, path: &str, value: Option<Value>) {
    let (parents, last) = path.rsplit_once('.').unwrap_or(("", path));
    let mut at = tree;
    for key in parents.split('.').filter(|key| !key.is_empty()) {
        if at.get(key).is_none_or(|next| !next.is_object()) {
            at[key] = json!({});
        }
        at = &mut at[key];
    }
    match value {
        Some(value) => at[last] = value,
        None => drop(at.as_object_mut().map(|map| map.remove(last))),
    }
}

fn plain(value: Option<Value>) -> Option<Value> {
    // JSON.stringify writes NaN as null.
    value.map(|value| if value.get("$number").is_some() { Value::Null } else { value })
}

/// States worth trying: every variable at every value it is compared with,
/// just beside it, and missing.
fn states(steps: &[stt::template::Step]) -> Vec<Value> {
    let (mut paths, mut values) = (BTreeSet::new(), vec![json!(0), json!(1), json!(7.5), json!("x"), json!(""), json!("12abc"), json!(true)]);
    let mut see = |expr: &Expr| expr.walk(&mut |part| match part {
        Expr::Var(path) if !path.is_empty() && !path.starts_with('$') => drop(paths.insert(path.clone())),
        Expr::Lit(value @ (Value::String(_) | Value::Number(_))) => {
            values.push(value.clone());
            if let Some(n) = value.as_i64() {
                values.extend([json!(n + 1), json!(n - 1)]);
            }
        }
        _ => {}
    });
    fn all(steps: &[Step], see: &mut dyn FnMut(&Expr)) {
        for step in steps {
            see(&step.guard);
            match &step.act {
                Act::Print(value) | Act::Set(_, value) => see(value),
                Act::Each(each) => {
                    [&each.over, &each.start, &each.next].into_iter().for_each(&mut *see);
                    all(&each.steps, see);
                }
                _ => {}
            }
        }
    }
    all(steps, &mut see);
    let named: Vec<String> = values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect();
    values.extend([json!([]), json!(["x", 3, "y"]), json!({ "a": 1, "b": "x" }), json!([{ "a": 1 }, { "a": 2 }]), json!({ "k": { "a": 5 }, "l": { "a": "x" } })]);
    if named.len() > 3 {
        values.push(named.iter().rev().take(12).map(|key| (key.clone(), json!(1))).collect());
        values.push(json!([named.iter().rev().take(12).map(|key| (key.clone(), json!("x"))).collect::<serde_json::Map<_, _>>()]));
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    (0..60)
        .map(|round| {
            let mut state = json!({});
            for path in &paths {
                let pick = next(values.len() + 1);
                if round > 0 && pick < values.len() {
                    put(&mut state, path, Some(values[pick].clone()));
                }
            }
            state
        })
        .collect()
}

fn settled(steps: &[Step], fixed: &mut bool) {
    for step in steps {
        let mut see = |expr: &Expr| expr.walk(&mut |part| if let Expr::Op("host" | "random" | "random-int" | "random-of", _) = part { *fixed = false });
        see(&step.guard);
        match &step.act {
            Act::Print(value) => see(value),
            Act::Set(path, value) if !path.starts_with('$') => see(value),
            Act::Show(_) => {}
            Act::Each(each) => {
                [&each.over, &each.start, &each.next].into_iter().for_each(see);
                settled(&each.steps, fixed);
            }
            _ => *fixed = false,
        }
    }
}

fn play(steps: &[Step], world: &dyn World, shown: &mut String, changed: &mut Value) {
    for step in steps {
        if !truthy(&step.guard.eval(world)) {
            continue;
        }
        match &step.act {
            Act::Show(text) => *shown += text,
            Act::Print(value) => match value.eval(world) {
                None | Some(Value::Null) => {}
                value => *shown += &to_text(&value),
            },
            Act::Set(path, value) => put(changed, path, plain(value.eval(world))),
            Act::Each(each) => {
                let mut held = each.start.eval(world).unwrap();
                for (at, item) in items(each.over.eval(world)).into_iter().enumerate() {
                    let inside = Inside { world, id: each.id.clone(), item, at, held: held.clone() };
                    play(&each.steps, &inside, shown, changed);
                    held = each.next.eval(&inside).unwrap();
                }
            }
            _ => unreachable!("only settled steps get here"),
        }
    }
}

/// How many states were compared; an error says where the two disagree.
fn compare(template: &str) -> Result<usize, String> {
    let found = lower(template);
    if !found.left.is_empty() || template.contains("{{") {
        return Ok(0);
    }
    let mut fixed = true;
    settled(&found.steps, &mut fixed);
    if !fixed {
        return Ok(0);
    }
    let mut compared = 0;
    for state in states(&found.steps) {
        let Some((text, after)) = run_js(template, &state) else { continue };
        let world = State(state.clone());
        let (mut ours, mut changed) = (String::new(), state.clone());
        play(&found.steps, &world, &mut ours, &mut changed);
        let number = |text: &Value| serde_json::from_str::<BTreeMap<String, Value>>(&text.to_string().replace(".0,", ",").replace(".0}", "}")).ok();
        if ours != text || number(&changed) != number(&after) {
            return Err(format!("{template}\nstate {state}\nJavaScript {text:?} {after}\nextracted  {ours:?} {changed}"));
        }
        compared += 1;
    }
    Ok(compared)
}

#[test]
fn templates_and_their_extracted_steps_agree() {
    let own = [
        r#"<% let mood = "calm"; if (getvar("hp") < 5) { mood = "afraid"; } else if (getvar("hp") > 9) { mood = "bold"; } %>She is <%= mood %>.<% if (mood === "afraid") { %> She hides.<% } %>"#,
        r#"<% setvar("n", 1); if (getvar("n") === 1) { incvar("n", 2); } %><%= getvar("n") %>"#,
        r#"<% if (getvar("a")) { setvar("b", getvar("a")); } %>[<%= getvar("b") %>]<% decvar("c") %>"#,
        r#"<% const a = getvar("a") || 3, b = getvar("b") && "yes"; %><%= a %>/<%= b %>/<%= a + 1 %>"#,
        r#"<% switch (getvar("a")) { case 1: case 2: %>low<% break; case "x": %>text<% break; default: %>other<% } %>"#,
        r#"<% for (const d of [1, 2, 3]) { if (getvar("a") >= d) { %><%= d %>,<% } } %>"#,
    ];
    let listed = include_str!("ops.tsv").lines().filter(|line| line.starts_with("ejs-") || line.starts_with("js-") || line.starts_with("lodash"));
    let (mut templates, mut states) = (0, 0);
    let mut wrong = Vec::new();
    for template in own.into_iter().chain(listed.filter_map(|line| line.splitn(3, '\t').nth(2))) {
        match compare(template) {
            Ok(0) => {}
            Ok(compared) => { templates += 1; states += compared; }
            Err(error) => wrong.push(error),
        }
    }
    println!("{templates} templates agree on {states} states");
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    assert!(templates > 50);
}

/// Real cards stay on the machine they are on: point STT_CORPUS at a folder.
#[test]
fn real_templates_agree_too() {
    let Ok(folder) = std::env::var("STT_CORPUS") else { return };
    let (mut templates, mut states) = (0, 0);
    let mut wrong = Vec::new();
    for file in std::fs::read_dir(folder).unwrap().flatten() {
        let Ok(root) = std::fs::read(file.path()).map_err(|e| e.to_string()).and_then(|bytes| stt::card::read(&bytes)) else { continue };
        let Ok(parts) = stt::card::parts(&root) else { continue };
        let Some((at, book)) = parts.book else { continue };
        for entry in stt::card::Entry::all(&at, book).iter().filter(|entry| entry.text().contains("<%")) {
            match compare(entry.text()) {
                Ok(0) => {}
                Ok(compared) => { templates += 1; states += compared; }
                Err(error) => wrong.push(format!("{} {}\n{error}", file.path().display(), entry.at)),
            }
        }
    }
    println!("{templates} real templates agree on {states} states");
    assert!(wrong.is_empty(), "{} disagree\n{}", wrong.len(), wrong.join("\n\n"));
}
