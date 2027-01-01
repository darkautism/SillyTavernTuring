//! The shared tree every source language is lowered into.
//!
//! An expression is written out as an S-expression in JSON: `["var", path]`
//! reads state, any other array is an operator with its arguments, and a
//! literal array or object is `["quote", value]`.

use std::{cell::RefCell, collections::HashMap};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error, ser::SerializeSeq};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Lit(Value),
    /// The JavaScript `undefined`.
    Undefined,
    Var(String),
    Op(&'static str, Vec<Expr>),
}

impl Serialize for Expr {
    fn serialize<S: Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Lit(value @ (Value::Array(_) | Value::Object(_))) => ("quote", value).serialize(out),
            Self::Lit(value) => value.serialize(out),
            Self::Undefined => ["undefined"].serialize(out),
            Self::Var(path) => ["var", path].serialize(out),
            Self::Op(name, args) => {
                let mut seq = out.serialize_seq(Some(args.len() + 1))?;
                seq.serialize_element(name)?;
                for arg in args {
                    seq.serialize_element(arg)?;
                }
                seq.end()
            }
        }
    }
}

/// Operators an expression read back may use: those that depend on state and
/// constants alone and cannot make a text or list much larger than it was.
/// Keyword matches, chance and loops belong to the game and stay out.
const READABLE: &[&str] = &[
    "and", "or", "if", "??", "not", "bool", "===", "!==", "==", "!=", "<", "<=", ">", ">=", "+", "-", "*", "/", "%", "min", "max", "number", "parse-float", "parse-int", "floor", "ceil", "round", "abs",
    "text", "trim", "typeof", "includes", "starts-with", "ends-with", "list", "matches", "find-match", "has-key", "lower", "upper", "split", "slice", "index-of", "to-fixed", "concat", "keys", "values",
    "is-list", "size", "sum", "get", "append", "macro-false",
];
/// How deep an expression read back may go. JSON readers commonly stop at 128
/// levels, and the program around it needs some of them.
const DEEPEST: usize = 80;

impl Expr {
    /// Reads what `Serialize` writes. `None` for anything else, and for an
    /// operator that needs more than state to answer.
    pub fn read(written: &Value) -> Option<Self> {
        fn read(value: &Value, depth: usize) -> Option<Expr> {
            let Value::Array(items) = value else {
                return (!value.is_object()).then(|| Expr::Lit(value.clone()));
            };
            let name = items.first()?.as_str()?;
            match (name, &items[1..]) {
                ("quote", [value]) => Some(Expr::Lit(value.clone())),
                ("undefined", []) => Some(Expr::Undefined),
                ("var", [Value::String(path)]) => Some(Expr::Var(path.clone())),
                (_, args) if depth < DEEPEST => {
                    let name = READABLE.iter().find(|known| **known == name)?;
                    let args: Vec<_> = args.iter().map(|arg| read(arg, depth + 1)).collect::<Option<_>>()?;
                    let needed = match *name {
                        "and" | "or" | "list" => 0,
                        "if" => 3,
                        "??" => 2,
                        _ => 1,
                    };
                    (args.len() >= needed).then_some(Expr::Op(name, args))
                }
                _ => None,
            }
        }
        read(written, 0).filter(|expr| expr.fits(LARGEST))
    }
}

impl<'de> Deserialize<'de> for Expr {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        Self::read(&Value::deserialize(from)?).ok_or_else(|| D::Error::custom("not an expression on state alone"))
    }
}

/// Most parts one expression may have.
pub const LARGEST: usize = 4000;

/// What an expression is evaluated against.
pub trait World {
    /// `None` is `undefined`.
    fn read(&self, path: &str) -> Option<Value>;
    /// Operators only the game can answer: keyword matches, chance, turns.
    fn ask(&self, op: &str, args: &[Option<Value>]) -> Option<Value>;
}

/// The world as one turn of a loop sees it: `$loop.N.item`, `.at`, `.held.K`.
pub struct Inside<'w> {
    pub world: &'w dyn World,
    pub id: String,
    pub item: Value,
    pub at: usize,
    pub held: Value,
}

impl World for Inside<'_> {
    fn read(&self, path: &str) -> Option<Value> {
        let Some(own) = path.strip_prefix(LOOP).and_then(|rest| rest.strip_prefix(&self.id)).and_then(|rest| rest.strip_prefix('.')) else {
            return self.world.read(path);
        };
        let mut keys = own.split('.');
        let start = match keys.next()? {
            "item" => self.item.clone(),
            "at" => json!(self.at),
            _ => self.held.get(keys.next()?.parse::<usize>().ok()?).filter(|value| !nothing(value))?.clone(),
        };
        keys.try_fold(start, |value, key| pure("get", &[Some(value), Some(json!(key))]).flatten())
    }

    fn ask(&self, op: &str, args: &[Option<Value>]) -> Option<Value> {
        self.world.ask(op, args)
    }
}

/// Where a loop's own values are read from.
pub const LOOP: &str = "$loop.";

/// `undefined` inside a list, which JSON cannot hold.
fn nothing(value: &Value) -> bool {
    special(value) == Some("undefined")
}

/// Whether anything in it has fields whose order could be seen.
fn unordered(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.len() > 1 || map.values().any(unordered),
        Value::Array(items) => items.iter().any(unordered),
        _ => false,
    }
}

/// As `JSON.stringify` writes it: without what is `undefined`, NaN as null.
fn written(value: Value) -> Value {
    match value {
        Value::Object(map) if special(&Value::Object(map.clone())).is_some() => Value::Null,
        Value::Object(map) => map.into_iter().filter(|(_, value)| !nothing(value)).map(|(key, value)| (key, written(value))).collect(),
        Value::Array(items) => items.into_iter().map(written).collect(),
        other => other,
    }
}

pub fn items(list: Option<Value>) -> Vec<Value> {
    match list {
        Some(Value::Array(items)) => items,
        Some(Value::String(text)) => text.chars().map(|c| json!(c.to_string())).collect(),
        _ => Vec::new(),
    }
}

pub fn lit(value: impl Into<Value>) -> Expr {
    Expr::Lit(value.into())
}

pub fn op(name: &'static str, args: Vec<Expr>) -> Expr {
    fold(Expr::Op(name, args))
}

pub fn and(a: Expr, b: Expr) -> Expr {
    op("and", vec![a, b])
}

pub fn not(a: Expr) -> Expr {
    op("not", vec![a])
}

impl Expr {
    pub fn is_true(&self) -> bool {
        *self == Self::Lit(Value::Bool(true))
    }

    pub fn is_false(&self) -> bool {
        *self == Self::Lit(Value::Bool(false))
    }

    /// The value, when it no longer depends on anything outside.
    pub fn constant(&self) -> Option<Option<Value>> {
        match self {
            Self::Lit(value) => Some(Some(value.clone())),
            Self::Undefined => Some(None),
            _ => None,
        }
    }

    pub fn walk(&self, see: &mut impl FnMut(&Expr)) {
        see(self);
        if let Self::Op(_, args) = self {
            args.iter().for_each(|arg| arg.walk(see));
        }
    }

    /// Whether it has at most `most` parts; stops counting there.
    pub fn fits(&self, most: usize) -> bool {
        fn count(expr: &Expr, left: &mut usize) -> bool {
            if *left == 0 {
                return false;
            }
            *left -= 1;
            match expr {
                Expr::Op(_, args) => args.iter().all(|arg| count(arg, left)),
                _ => true,
            }
        }
        count(self, &mut { most })
    }

    pub fn eval(&self, world: &dyn World) -> Option<Value> {
        match self {
            Self::Lit(value) => Some(value.clone()),
            Self::Undefined => None,
            Self::Var(path) => world.read(path),
            Self::Op("and", args) => {
                let mut last = Some(Value::Bool(true));
                for arg in args {
                    last = arg.eval(world);
                    if !truthy(&last) {
                        break;
                    }
                }
                last
            }
            Self::Op("or", args) => {
                let mut last = Some(Value::Bool(false));
                for arg in args {
                    last = arg.eval(world);
                    if truthy(&last) {
                        break;
                    }
                }
                last
            }
            Self::Op("??", args) => match args[0].eval(world) {
                None | Some(Value::Null) => args[1].eval(world),
                some => some,
            },
            Self::Op("if", args) => {
                if truthy(&args[0].eval(world)) { args[1].eval(world) } else { args[2].eval(world) }
            }
            Self::Op("fold", args) => {
                let mut held = args[2].eval(world)?;
                for (at, item) in items(args[1].eval(world)).into_iter().enumerate() {
                    held = args[3].eval(&Inside { world, id: to_text(&args[0].eval(world)), item, at, held: held.clone() })?;
                }
                Some(held)
            }
            Self::Op(name, args) => {
                let args: Vec<_> = args.iter().map(|arg| arg.eval(world)).collect();
                match pure(name, &args) {
                    Some(value) => value,
                    None => world.ask(name, &args),
                }
            }
        }
    }
}

/// Folds one node whose arguments are already folded.
fn fold(expr: Expr) -> Expr {
    let Expr::Op(name, args) = expr else { return expr };
    match name {
        // Only boolean identities: `x && true` is `true`, not `x`, in
        // JavaScript, but both choose the same branch and guards are all
        // these are built for. Values keep the operator (see `js`).
        "and" | "or" => {
            let stop = name == "or";
            let mut kept: Vec<Expr> = Vec::new();
            for arg in args {
                match arg {
                    Expr::Op(inner, more) if inner == name => kept.extend(more),
                    arg => kept.push(arg),
                }
            }
            let mut out: Vec<Expr> = Vec::new();
            for arg in kept {
                if arg == Expr::Lit(Value::Bool(stop)) {
                    if out.is_empty() {
                        return arg;
                    }
                    out.push(arg);
                    break;
                }
                if arg != Expr::Lit(Value::Bool(!stop)) && !out.contains(&arg) {
                    out.push(arg);
                }
            }
            match out.len() {
                0 => Expr::Lit(Value::Bool(!stop)),
                1 => out.remove(0),
                _ => Expr::Op(name, out),
            }
        }
        "if" => match args[0].constant() {
            Some(value) => args[if truthy(&value) { 1 } else { 2 }].clone(),
            None if args[1] == args[2] => args[1].clone(),
            None => Expr::Op(name, args),
        },
        "??" => match args[0].constant() {
            Some(None | Some(Value::Null)) => args[1].clone(),
            Some(Some(value)) => Expr::Lit(value),
            None => Expr::Op(name, args),
        },
        _ => {
            let known: Option<Vec<_>> = args.iter().map(Expr::constant).collect();
            match known.filter(|_| name != "fold").and_then(|values| pure(name, &values)) {
                Some(Some(value)) => Expr::Lit(value),
                Some(None) => Expr::Undefined,
                None => Expr::Op(name, args),
            }
        }
    }
}

/// Operators that depend on nothing but their arguments, with JavaScript's
/// coercions. `None` for an operator that is not one of them.
fn pure(name: &str, args: &[Option<Value>]) -> Option<Option<Value>> {
    let a = args.first().unwrap_or(&None);
    let b = args.get(1).unwrap_or(&None);
    let compare = |test: fn(std::cmp::Ordering) -> bool| {
        let order = match (a, b) {
            (Some(Value::String(a)), Some(Value::String(b))) => Some(a.encode_utf16().cmp(b.encode_utf16())),
            _ => to_number(a).partial_cmp(&to_number(b)),
        };
        Some(json!(order.is_some_and(test)))
    };
    let math = |run: fn(f64, f64) -> f64| number(run(to_number(a), to_number(b)));
    Some(match name {
        "not" => Some(json!(!truthy(a))),
        "bool" => Some(json!(truthy(a))),
        "===" => Some(json!(strict_equal(a, b))),
        "!==" => Some(json!(!strict_equal(a, b))),
        "==" => Some(json!(loose_equal(a, b))),
        "!=" => Some(json!(!loose_equal(a, b))),
        "<" => compare(|order| order.is_lt()),
        "<=" => compare(|order| order.is_le()),
        ">" => compare(|order| order.is_gt()),
        ">=" => compare(|order| order.is_ge()),
        "+" => {
            let text = |v: &Option<Value>| matches!(v, Some(Value::String(_) | Value::Array(_) | Value::Object(_)));
            if text(a) || text(b) { Some(json!(to_text(a) + &to_text(b))) } else { math(|a, b| a + b) }
        }
        "-" => math(|a, b| a - b),
        "*" => math(|a, b| a * b),
        "/" => math(|a, b| a / b),
        "%" => math(|a, b| a % b),
        "min" => math(|a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) }),
        "max" => math(|a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) }),
        "number" => number(to_number(a)),
        "parse-float" => number(leading_number(&to_text(a), true)),
        "parse-int" => number(leading_number(&to_text(a), false)),
        "floor" => number(to_number(a).floor()),
        "ceil" => number(to_number(a).ceil()),
        "round" => number((to_number(a) + 0.5).floor()),
        "abs" => number(to_number(a).abs()),
        "text" => Some(json!(to_text(a))),
        "trim" => Some(json!(to_text(a).trim())),
        "typeof" => Some(json!(match a {
            None => "undefined",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(_) => "object",
        })),
        "includes" => Some(json!(match a {
            Some(Value::Array(items)) => items.iter().any(|item| strict_equal(&Some(item.clone()), b)),
            _ => to_text(a).contains(&to_text(b)),
        })),
        "starts-with" => Some(json!(to_text(a).starts_with(&to_text(b)))),
        "list" => Some(args.iter().map(|item| item.clone().unwrap_or_else(|| json!({ "$number": "undefined" }))).collect()),
        "object" => Some(Value::Object(args.chunks(2).filter_map(|pair| Some((to_text(&pair[0]), pair.get(1)?.clone()?))).collect())),
        "put" => match a {
            Some(Value::Object(map)) => {
                let mut map = map.clone();
                // A key set to `undefined` is still a key.
                map.insert(to_text(b), args.get(2).cloned().flatten().unwrap_or_else(|| json!({ "$number": "undefined" })));
                Some(Value::Object(map))
            }
            Some(Value::Array(list)) => {
                let mut list = list.clone();
                let at = to_number(b) as usize;
                while list.len() <= at.min(10_000) {
                    list.push(Value::Null);
                }
                if let Some(slot) = list.get_mut(at) {
                    *slot = args.get(2).cloned().flatten().unwrap_or(Value::Null);
                }
                Some(Value::Array(list))
            }
            other => other.clone(),
        },
        "append" => {
            let mut list = items(a.clone());
            list.extend(args[1..].iter().map(|item| item.clone().unwrap_or(Value::Null)));
            Some(Value::Array(list))
        }
        "matches" => Some(json!(pattern(b)?.is_match(&to_text(a)))),
        "find-match" => {
            let (pattern, text) = (pattern(b)?, to_text(a));
            if to_text(args.get(2).unwrap_or(&None)).contains('g') {
                let all: Vec<_> = pattern.find_iter(&text).map(|found| json!(found.as_str())).collect();
                if all.is_empty() { Some(Value::Null) } else { Some(Value::Array(all)) }
            } else {
                Some(pattern.captures(&text).map_or(Value::Null, |found| found.iter().map(|part| part.map_or(json!({ "$number": "undefined" }), |part| json!(part.as_str()))).collect()))
            }
        }
        "replace-match" => {
            let with = to_text(args.get(2).unwrap_or(&None)).replace("$&", "${0}");
            let with = regex::Regex::new(r"\$(\d+)").expect("the pattern is fixed").replace_all(&with, "$${$1}").into_owned();
            let (pattern, text) = (pattern(b)?, to_text(a));
            Some(json!(if to_text(args.get(3).unwrap_or(&None)).contains('g') { pattern.replace_all(&text, with.as_str()) } else { pattern.replace(&text, with.as_str()) }))
        }
        "pad-start" => {
            let (text, size) = (to_text(a), to_number(b) as usize);
            let fill = args.get(2).cloned().flatten().map_or_else(|| " ".to_string(), |fill| to_text(&Some(fill)));
            let missing = size.min(10_000).saturating_sub(text.encode_utf16().count());
            Some(json!(fill.chars().cycle().take(if fill.is_empty() { 0 } else { missing }).collect::<String>() + &text))
        }
        "has-key" => Some(json!(match a {
            Some(Value::Object(map)) => map.contains_key(&to_text(b)),
            Some(Value::Array(items)) => to_text(b).parse::<usize>().is_ok_and(|at| at < items.len()),
            _ => false,
        })),
        "in-reverse" => Some(items(a.clone()).into_iter().rev().collect()),
        "ends-with" => Some(json!(to_text(a).ends_with(&to_text(b)))),
        "lower" => Some(json!(to_text(a).to_lowercase())),
        "upper" => Some(json!(to_text(a).to_uppercase())),
        "reverse" => Some(json!(to_text(a).chars().rev().collect::<String>())),
        "repeat" => Some(json!(to_text(a).repeat((to_number(b).max(0.0) as usize).min(10_000)))),
        "replace-all" => Some(json!(to_text(a).replace(&to_text(b), &to_text(args.get(2).unwrap_or(&None))))),
        "split" => {
            let (text, by) = (to_text(a), to_text(b));
            Some(if by.is_empty() { text.chars().map(|c| json!(c.to_string())).collect() } else { text.split(&by).map(|part| json!(part)).collect() })
        }
        "join" => match a {
            Some(Value::Array(items)) => {
                let by = if b.is_none() { ",".to_string() } else { to_text(b) };
                Some(json!(items.iter().map(|item| if item.is_null() { String::new() } else { to_text(&Some(item.clone())) }).collect::<Vec<_>>().join(&by)))
            }
            _ => return None,
        },
        "slice" => {
            let end = args.get(2).unwrap_or(&None);
            let cut = |len: usize| {
                let at = |value: &Option<Value>, other: usize| match value {
                    None => other,
                    some => {
                        let n = to_number(some).trunc();
                        if n.is_nan() { 0 } else if n < 0.0 { (len as f64 + n).max(0.0) as usize } else { (n as usize).min(len) }
                    }
                };
                let (from, to) = (at(b, 0), at(end, len));
                from..to.max(from)
            };
            match a {
                Some(Value::Array(items)) => Some(json!(items[cut(items.len())])),
                _ => {
                    let units: Vec<u16> = to_text(a).encode_utf16().collect();
                    Some(json!(String::from_utf16_lossy(&units[cut(units.len())])))
                }
            }
        }
        "index-of" => Some(json!(match a {
            Some(Value::Array(items)) => items.iter().position(|item| strict_equal(&Some(item.clone()), b)).map_or(-1, |at| at as i64),
            _ => {
                let text = to_text(a);
                text.find(&to_text(b)).map_or(-1, |at| text[..at].encode_utf16().count() as i64)
            }
        })),
        "to-fixed" => Some(json!(format!("{:.*}", if b.is_none() { 0 } else { to_number(b).clamp(0.0, 20.0) as usize }, to_number(a)))),
        "concat" => match (a, b) {
            (Some(Value::Array(a)), Some(Value::Array(b))) => Some(a.iter().chain(b).cloned().collect()),
            (Some(Value::Array(a)), Some(b)) => Some(a.iter().chain([b]).cloned().collect()),
            _ => Some(json!(to_text(a) + &to_text(b))),
        },
        "keys" | "values" | "entries" | "json-text" if !cfg!(feature = "order") && a.as_ref().is_some_and(unordered) => return None,
        "keys" => Some(match a {
            Some(Value::Object(map)) => map.keys().map(|key| json!(key)).collect(),
            Some(Value::Array(items)) => (0..items.len()).map(|at| json!(at.to_string())).collect(),
            Some(Value::String(text)) => (0..text.encode_utf16().count()).map(|at| json!(at.to_string())).collect(),
            _ => json!([]),
        }),
        "values" => Some(match a {
            Some(Value::Object(map)) => map.values().cloned().collect(),
            Some(Value::Array(_) | Value::String(_)) => items(a.clone()).into(),
            _ => json!([]),
        }),
        "entries" => Some(match a {
            Some(Value::Object(map)) => map.iter().map(|(key, value)| json!([key, value])).collect(),
            Some(Value::Array(_) | Value::String(_)) => items(a.clone()).iter().enumerate().map(|(at, value)| json!([at.to_string(), value])).collect(),
            _ => json!([]),
        }),
        "is-list" => Some(json!(matches!(a, Some(Value::Array(_))))),
        "size" => Some(json!(match a {
            Some(Value::Object(map)) => map.len(),
            Some(Value::Array(items)) => items.len(),
            Some(Value::String(text)) => text.encode_utf16().count(),
            _ => 0,
        })),
        "sum" => match a {
            Some(Value::Array(items)) => number(items.iter().map(|item| to_number(&Some(item.clone()))).sum()),
            _ => Some(json!(0)),
        },
        "json-text" => a.as_ref().map(|value| json!(written(value.clone()).to_string())),
        "json" => Some(match a {
            None => json!(""),
            Some(Value::String(text)) => json!(text),
            Some(value) => json!(value.to_string()),
        }),
        "yaml" => Some(match a {
            None => json!(""),
            Some(Value::String(text)) => json!(text),
            Some(value) => json!(serde_yaml_ng::to_string(value).unwrap_or_default().trim_end()),
        }),
        "parse-json" => serde_json::from_str(&to_text(a)).ok(),
        // Into a list at a place or its end; into an object under a key.
        "insert" => {
            let at = args.get(2).unwrap_or(&None);
            match (a, b) {
                (Some(Value::Object(map)), Some(value)) => {
                    let mut map = map.clone();
                    match (at, value) {
                        (Some(key), value) => { map.insert(to_text(&Some(key.clone())), value.clone()); }
                        (None, Value::Object(more)) => map.extend(more.clone()),
                        _ => {}
                    }
                    Some(Value::Object(map))
                }
                (list, Some(value)) => {
                    let mut items = match list {
                        Some(Value::Array(items)) => items.clone(),
                        _ => Vec::new(),
                    };
                    let place = at.as_ref().map_or(items.len(), |at| (to_number(&Some(at.clone())).max(0.0) as usize).min(items.len()));
                    items.insert(place, value.clone());
                    Some(Value::Array(items))
                }
                (kept, None) => kept.clone(),
            }
        }
        // Out of a list by place or value; out of an object by key or place.
        "without" => Some(match a {
            Some(Value::Array(items)) => {
                let place = b.as_ref().and_then(Value::as_u64).map(|at| at as usize);
                let place = place.or_else(|| items.iter().position(|item| Some(item) == b.as_ref()));
                items.iter().enumerate().filter(|(at, _)| Some(*at) != place).map(|(_, item)| item.clone()).collect()
            }
            Some(Value::Object(map)) => {
                let key = b.as_ref().and_then(Value::as_u64).and_then(|at| map.keys().nth(at as usize).cloned()).unwrap_or_else(|| to_text(b));
                map.iter().filter(|(name, _)| **name != key).map(|(name, value)| (name.clone(), value.clone())).collect()
            }
            other => return Some(other.clone()),
        }),
        "macro-false" => Some(json!(matches!(to_text(a).trim().to_lowercase().as_str(), "off" | "false" | "0") || to_text(a).is_empty())),
        // Adds numbers, appends to a list, and otherwise joins text.
        "macro-add" => {
            let old = if truthy(a) { a.clone() } else { Some(json!(0)) };
            let list = match &old {
                Some(Value::Array(items)) => Some(items.clone()),
                Some(Value::String(text)) => serde_json::from_str::<Vec<Value>>(text).ok(),
                _ => None,
            };
            if let Some(mut items) = list {
                items.extend(b.clone());
                return Some(Some(json!(Value::Array(items).to_string())));
            }
            let (x, y) = (to_number(&old), to_number(b));
            if x.is_nan() || y.is_nan() { Some(json!(if truthy(a) { to_text(a) } else { String::new() } + &to_text(b))) } else { number(x + y) }
        }
        "get" => match a {
            Some(Value::Array(items)) if to_text(b) == "length" => Some(json!(items.len())),
            Some(Value::String(text)) if to_text(b) == "length" => Some(json!(text.encode_utf16().count())),
            Some(Value::Array(items)) => to_text(b).parse::<usize>().ok().and_then(|at| items.get(at).filter(|item| !nothing(item)).cloned()),
            Some(Value::Object(map)) => map.get(&to_text(b)).filter(|value| !nothing(value)).cloned(),
            Some(Value::String(text)) => to_text(b).parse::<usize>().ok().and_then(|at| text.encode_utf16().nth(at)).map(|unit| json!(String::from_utf16_lossy(&[unit]))),
            _ => None,
        },
        _ => return None,
    })
}

/// A pattern this engine can run; one with lookaround is not folded.
/// Compiled once per thread: a condition is asked again every turn.
fn pattern(value: &Option<Value>) -> Option<regex::Regex> {
    thread_local!(static SEEN: RefCell<HashMap<String, Option<regex::Regex>>> = RefCell::default());
    let text = to_text(value);
    SEEN.with_borrow_mut(|seen| {
        if let Some(found) = seen.get(&text) {
            return found.clone();
        }
        if seen.len() >= 500 {
            seen.clear();
        }
        let made = regex::RegexBuilder::new(&text).size_limit(1 << 20).build().ok();
        seen.insert(text, made.clone());
        made
    })
}

pub fn truthy(value: &Option<Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(value) if special(value) == Some("NaN") => false,
        Some(_) => true,
    }
}

/// JSON has no NaN; it is kept as an object no card can write.
fn number(n: f64) -> Option<Value> {
    Some(if n.is_nan() {
        json!({ "$number": "NaN" })
    } else if n.is_infinite() {
        json!({ "$number": if n > 0.0 { "Infinity" } else { "-Infinity" } })
    } else if n.fract() == 0.0 && n.abs() < 9e15 {
        json!(n as i64)
    } else {
        json!(n)
    })
}

fn special(value: &Value) -> Option<&str> {
    value.as_object().filter(|map| map.len() == 1)?.get("$number")?.as_str()
}

fn to_number(value: &Option<Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) if s.trim().is_empty() => 0.0,
        Some(Value::String(s)) => {
            let s = s.trim();
            // Rust also reads "inf" and "nan", which JavaScript does not.
            if s.bytes().any(|b| b.is_ascii_alphabetic() && !matches!(b, b'e' | b'E')) { f64::NAN } else { s.parse().unwrap_or(f64::NAN) }
        }
        Some(other) => match special(other) {
            Some("Infinity") => f64::INFINITY,
            Some("-Infinity") => f64::NEG_INFINITY,
            Some(_) => f64::NAN,
            None => to_number(&Some(json!(to_text(&Some(other.clone()))))),
        },
    }
}

fn leading_number(text: &str, fraction: bool) -> f64 {
    let pattern = if fraction { r"^[+-]?(\d+\.?\d*([eE][+-]?\d+)?|\.\d+)" } else { r"^[+-]?\d+" };
    regex::Regex::new(pattern)
        .expect("the pattern is fixed")
        .find(text.trim_start())
        .and_then(|found| found.as_str().parse().ok())
        .unwrap_or(f64::NAN)
}

pub fn to_text(value: &Option<Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { to_text(&Some(item.clone())) })
            .collect::<Vec<_>>()
            .join(","),
        Some(other @ Value::Object(_)) => special(other).unwrap_or("[object Object]").into(),
        Some(other) => other.to_string(),
    }
}

fn strict_equal(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(Value::Number(a)), Some(Value::Number(b))) => a.as_f64() == b.as_f64(),
        (Some(a), Some(b)) if special(a) == Some("NaN") || special(b) == Some("NaN") => false,
        // Two objects written in different places are never the same one.
        (Some(Value::Array(_) | Value::Object(_)), Some(Value::Array(_) | Value::Object(_))) => false,
        _ => a == b,
    }
}

fn loose_equal(a: &Option<Value>, b: &Option<Value>) -> bool {
    let empty = |v: &Option<Value>| matches!(v, None | Some(Value::Null));
    if empty(a) || empty(b) {
        return empty(a) && empty(b);
    }
    match (a, b) {
        (Some(Value::String(a)), Some(Value::String(b))) => a == b,
        (Some(Value::Array(_) | Value::Object(_)), Some(Value::Array(_) | Value::Object(_))) => strict_equal(a, b),
        _ => to_number(a) == to_number(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_of_fields_is_the_card_s_or_is_not_answered() {
        let object: Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
        let keys = pure("keys", &[Some(object)]);
        if cfg!(feature = "order") { assert_eq!(keys, Some(Some(json!(["b", "a"])))) } else { assert_eq!(keys, None) }
        assert_eq!(pure("keys", &[Some(json!({ "a": 1 }))]), Some(Some(json!(["a"]))));
    }

    #[test]
    fn a_condition_reads_back_as_it_was_written() {
        let condition = and(Expr::Op(">=", vec![Expr::Op("number", vec![Expr::Var("stat_data.a".into())]), lit(5)]), Expr::Op("!==", vec![Expr::Var("b".into()), Expr::Undefined]));
        let written = serde_json::to_value(&condition).unwrap();
        assert_eq!(Expr::read(&written), Some(condition));
        assert_eq!(Expr::read(&json!(["quote", ["var", "x"]])), Some(Expr::Lit(json!(["var", "x"]))));
        for bad in [json!(["mentions-any", ["quote", []]]), json!(["repeat", "a", 9]), json!(["if", true]), json!([]), json!({ "a": 1 }), json!(["nonsense", 1])] {
            assert_eq!(Expr::read(&bad), None, "{bad}");
        }
        let mut deep = json!(true);
        for _ in 0..DEEPEST + 1 {
            deep = json!(["not", deep]);
        }
        assert_eq!(Expr::read(&deep), None);
    }
}
