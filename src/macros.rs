//! `{{…}}` macros: a small tree of their own inside plain text.

use std::ops::Range;

use serde_json::Value;

use crate::{
    expr::{Expr, lit, not, op},
    template::{Act, Env, Fail, Fate, Run, SHARED, condition_with, normal, read},
};

/// Macros that stand for something only the host knows. Alone in a text they
/// stay where they are; inside a condition they become a question to it.
pub const HOST: &[&str] = &[
    "user", "char", "group", "charifnotgroup", "groupnotmuted", "notchar", "charprompt", "charinstruction", "charjailbreak", "chardescription",
    "description", "charpersonality", "personality", "charscenario", "scenario", "persona", "mesexamplesraw", "mesexamples", "chardepthprompt",
    "charcreatornotes", "creatornotes", "charfirstmessage", "greeting", "charversion", "version", "char_version", "model", "original", "ismobile",
    "systemprompt", "defaultsystemprompt", "time", "date", "weekday", "isotime", "isodate", "datetimeformat", "idleduration", "idle_duration", "timediff",
    "lastmessage", "lastmessageid", "lastusermessage", "lastcharmessage", "firstincludedmessageid", "firstdisplayedmessageid", "lastswipeid",
    "currentswipeid", "allchatrange", "input", "maxprompt", "maxprompttokens", "maxcontext", "maxcontexttokens", "maxresponse",
    "maxresponsetokens", "lastgenerationtype", "hasextension", "outlet", "space", "newline", "noop", "trim",
];

#[derive(Debug)]
enum Node {
    Text(Range<usize>),
    Macro(Macro),
}

#[derive(Debug)]
struct Macro {
    /// The opening tag, and the closing one of a macro with a body.
    range: Range<usize>,
    close: Option<Range<usize>>,
    name: String,
    args: Vec<Vec<Node>>,
    body: Option<Vec<Node>>,
    closes: bool,
}

impl Run<'_> {
    pub(crate) fn text(&mut self, range: Range<usize>, guard: &Expr, env: &mut Env) {
        let nodes = pair(parse(self.text, range));
        self.nodes(&nodes, guard, env);
    }

    fn nodes(&mut self, nodes: &[Node], guard: &Expr, env: &mut Env) {
        let mut open: Option<Range<usize>> = None;
        for node in nodes {
            let whole = match node {
                Node::Text(range) => Some(range),
                // A placeholder stays in the sentence it stands in.
                Node::Macro(call) if call.body.is_none() && call.args.is_empty() && HOST.contains(&call.name.as_str()) => Some(&call.range),
                // The host leaves a macro nobody defined as it is written.
                Node::Macro(call) if call.body.is_none() && !self.scripted && self.nobody_knows(call, env) => Some(&call.range),
                Node::Macro(_) => None,
            };
            if let Some(range) = whole {
                match &mut open {
                    Some(open) => open.end = range.end,
                    None => open = Some(range.clone()),
                }
                continue;
            }
            self.show(open.take(), guard);
            let Node::Macro(call) = node else { continue };
            let before = self.steps.len();
            let mark = |run: &mut Self, fate: Fate| {
                run.seen.push((call.range.clone(), fate));
                run.seen.extend(call.close.clone().map(|close| (close, fate)));
            };
            match self.call_macro(call, guard, env) {
                Ok(fate) => mark(self, fate),
                Err(reason) => {
                    self.steps.truncate(before);
                    let all = call.range.start..call.close.as_ref().map_or(call.range.end, |close| close.end);
                    self.seen.retain(|(seen, _)| seen.start < all.start || seen.end > all.end);
                    self.seen.push((all.clone(), Fate::Residue));
                    self.left.push((all, reason));
                }
            }
        }
        self.show(open, guard);
    }

    fn nobody_knows(&self, call: &Macro, env: &Env) -> bool {
        const ACTS: &[&str] = &["//", "comment", "banned", "if", "setvar", "addvar", "incvar", "decvar", "deletevar", "flushvar", "setvarkey", "setvarindex"];
        if call.closes || call.name == "else" {
            return true;
        }
        !ACTS.contains(&scoped(&call.name).0) && shorthand(self.text, call).is_none() && self.macro_value(call, env).is_err_and(|reason| reason.starts_with("unknown macro"))
    }

    fn show(&mut self, range: Option<Range<usize>>, guard: &Expr) {
        if let Some(range) = range.filter(|range| !range.is_empty()) {
            self.step(guard, Act::Show(self.text[range.clone()].to_string()));
            self.seen.push((range, Fate::Data));
        }
    }

    fn call_macro(&mut self, call: &Macro, guard: &Expr, env: &mut Env) -> Fail<Fate> {
        if call.closes {
            return Err(format!("{{{{/{}}}}} closes nothing", call.name));
        }
        match call.name.as_str() {
            "//" | "comment" => return Ok(Fate::Eliminated),
            // Only tells the sampler what to avoid; it leaves no text.
            "banned" => {
                let word = self.join(call.args.first().ok_or("bans nothing")?, env)?;
                self.step(guard, Act::Tell("ban-word", vec![word]));
                return Ok(Fate::Rules);
            }
            "if" => {
                let test = self.test(call.args.first().ok_or("if without a condition")?, env)?;
                let (yes, no) = match (&call.body, call.args.get(1)) {
                    (Some(body), _) => split_else(body),
                    (None, Some(inline)) => split_else(inline),
                    (None, None) => return Err("{{if}} without its end in the same text".into()),
                };
                let empty = 0..0;
                self.fork(&test, guard, env, |run, guard, env| run.nodes(yes, guard, env), |run, guard, env| run.nodes(no.unwrap_or_default(), guard, env), span(yes).unwrap_or(empty), no.and_then(span));
                if let Some(Node::Macro(word)) = call.body.as_deref().or(call.args.get(1).map(Vec::as_slice)).and_then(|body| body.iter().find(|node| is_else(node))) {
                    self.seen.push((word.range.clone(), Fate::Rules));
                }
                return Ok(Fate::Rules);
            }
            _ => {}
        }
        if let Some((path, act, tail)) = shorthand(self.text, call) {
            let old = read(env, &path)?;
            let text = tail.trim();
            let nodes = pair(parse(self.text, offset(self.text, text)));
            let new = if text.is_empty() { lit("") } else { self.join(&nodes, env)? };
            let missing = op("===", vec![old.clone(), Expr::Undefined]);
            let falsy = op("macro-false", vec![old.clone()]);
            let (write, print) = match act {
                "" => (None, Some(shown(old))),
                "++" | "--" => {
                    let value = op("macro-add", vec![old, lit(if act == "++" { 1 } else { -1 })]);
                    (Some(value.clone()), Some(value))
                }
                "=" => (Some(numeric(new)), None),
                "+=" => (Some(op("macro-add", vec![old, new])), None),
                "-=" => (Some(op("-", vec![op("number", vec![old]), op("number", vec![new])])), None),
                "||" => (None, Some(op("if", vec![falsy, new, old]))),
                "??" => (None, Some(op("if", vec![missing, new, old]))),
                "||=" | "??=" => {
                    let value = op("if", vec![if act == "||=" { falsy } else { missing }, numeric(new), old]);
                    (Some(value.clone()), Some(value))
                }
                "==" => (None, Some(op("===", vec![op("text", vec![shown(old)]), op("text", vec![new])]))),
                "!=" => (None, Some(op("!==", vec![op("text", vec![shown(old)]), op("text", vec![new])]))),
                sign => (None, Some(op(sign, vec![op("number", vec![old]), op("number", vec![new])]))),
            };
            if let Some(value) = write {
                self.write(guard, env, path, value);
            }
            if let Some(value) = print {
                self.step(guard, Act::Print(value));
            }
            return Ok(Fate::Rules);
        }
        let (name, scope) = scoped(&call.name);
        let path = |run: &Self| -> Fail<String> {
            match run.join(call.args.first().ok_or("names no variable")?, env)? {
                Expr::Lit(name) => Ok(format!("{scope}{}", normal(&crate::expr::to_text(&Some(name))))),
                _ => Err("variable only known during play".into()),
            }
        };
        // The last argument may be written as the macro's body instead.
        let value = |run: &Self, at: usize| -> Fail<Expr> {
            match (call.args.get(at), &call.body) {
                (Some(arg), _) => run.join(arg, env),
                (None, Some(body)) => run.join(body, env),
                (None, None) => Ok(lit("")),
            }
        };
        match name {
            "setvar" => {
                let (path, value) = (path(self)?, value(self, 1)?);
                self.write(guard, env, path, numeric(value));
            }
            "addvar" => {
                let (path, value) = (path(self)?, value(self, 1)?);
                let old = read(env, &path)?;
                self.write(guard, env, path, op("macro-add", vec![old, value]));
            }
            "incvar" | "decvar" => {
                let path = path(self)?;
                let value = op("macro-add", vec![read(env, &path)?, lit(if name == "incvar" { 1 } else { -1 })]);
                self.write(guard, env, path, value.clone());
                self.step(guard, Act::Print(value));
            }
            "deletevar" | "flushvar" => {
                let path = path(self)?;
                self.write(guard, env, path, Expr::Undefined);
            }
            "setvarkey" | "setvarindex" => {
                let (path, key, value) = (path(self)?, value(self, 1)?, value(self, 2)?);
                let Expr::Lit(key) = key else { return Err("variable only known during play".into()) };
                let path = format!("{path}.{}", normal(&crate::expr::to_text(&Some(key))));
                self.write(guard, env, path, numeric(value));
            }
            _ => {
                let value = self.macro_value(call, env)?;
                self.step(guard, Act::Print(value));
            }
        }
        Ok(Fate::Rules)
    }

    /// What a macro turns into, for one that changes nothing.
    fn macro_value(&self, call: &Macro, env: &Env) -> Fail<Expr> {
        let (name, scope) = scoped(&call.name);
        let arg = |at: usize| call.args.get(at).map(|arg| self.join(arg, env)).transpose();
        let state = |path: Expr| match path {
            Expr::Lit(name) => read(env, &format!("{scope}{}", normal(&crate::expr::to_text(&Some(name))))),
            _ => Err("variable only known during play".to_string()),
        };
        let named = || arg(0)?.ok_or_else(|| "names no variable".to_string());
        if let Some((path, "", _)) = shorthand(self.text, call) {
            return Ok(shown(read(env, &path)?));
        }
        for (from, scope) in [("message", ""), ("chat", ""), ("character", "$character."), ("preset", "$preset."), ("global", "$global.")] {
            for (kind, how) in [("get", "json"), ("format", "yaml")] {
                let plain = format!("{kind}_{from}_variable");
                if name == plain || name.strip_suffix("_quoted") == Some(&plain) {
                    let Expr::Lit(path) = named()? else { return Err("variable only known during play".into()) };
                    let path = format!("{scope}{}", normal(&crate::expr::to_text(&Some(path))));
                    return Ok(op(how, vec![read(env, &path)?]));
                }
            }
        }
        Ok(match name {
            "getvar" => shown(state(named()?)?),
            "hasvar" | "varexists" => op("text", vec![op("!==", vec![state(named()?)?, Expr::Undefined])]),
            "getvarkey" | "getvarindex" => {
                let key = arg(1)?.ok_or("names no key")?;
                match (state(named()?)?, key) {
                    (Expr::Var(path), Expr::Lit(key)) => shown(read(env, &format!("{path}.{}", normal(&crate::expr::to_text(&Some(key)))))?),
                    (whole, key) => shown(op("get", vec![whole, key])),
                }
            }
            "random" | "pick" => {
                let how = if name == "random" { "random-of" } else { "pick-of" };
                let mut items = call.args.iter().map(|arg| self.join(arg, env)).collect::<Fail<Vec<_>>>()?;
                if let [Expr::Lit(Value::String(line))] = items.as_slice() {
                    items = line.split(',').map(|item| lit(item.trim())).collect();
                }
                if items.is_empty() {
                    return Err("random of nothing".into());
                }
                Expr::Op(how, items)
            }
            "roll" => Expr::Op("roll", vec![arg(0)?.ok_or("rolls nothing")?]),
            "reverse" => op("reverse", vec![match (arg(0)?, &call.body) {
                (Some(text), _) => text,
                (None, Some(body)) => self.join(body, env)?,
                (None, None) => return Err("reverses nothing".into()),
            }]),
            "trim" if call.body.is_some() => op("trim", vec![self.join(call.body.as_deref().unwrap_or_default(), env)?]),
            "space" | "newline" => {
                let times = match arg(0)? {
                    Some(Expr::Lit(times)) => crate::expr::to_text(&Some(times)).trim().parse().map_err(|_| "how many is not a number")?,
                    Some(_) => return Err("repeats a number of times only known during play".into()),
                    None => 1usize,
                };
                lit((if name == "space" { " " } else { "\n" }).repeat(times.min(1000)))
            }
            "noop" => lit(""),
            "?" => {
                // A sum or comparison; what is inside is put in by name.
                let mut inner = Env::new();
                let mut line = String::new();
                for node in call.args.first().ok_or("works out nothing")? {
                    match node {
                        Node::Text(range) => line += &self.text[range.clone()],
                        Node::Macro(call) => {
                            let name = format!("__m{}", inner.len());
                            line += &name;
                            let value = self.macro_value(call, env)?;
                            inner.insert(name, if call.name == "?" { value } else { op("number", vec![value]) });
                        }
                    }
                }
                let line = regex::Regex::new(r"([^=<>!])=([^=])").expect("the pattern is fixed").replace_all(&line, "$1==$2").into_owned();
                let line = regex::Regex::new(r"&+").expect("the pattern is fixed").replace_all(&line, "&&").into_owned();
                let line = regex::Regex::new(r"\|+").expect("the pattern is fixed").replace_all(&line, "||").into_owned();
                let value = condition_with(&line, &inner)?;
                let mut foreign = false;
                value.walk(&mut |part| foreign |= matches!(part, Expr::Var(path) if path.starts_with(SHARED)));
                if foreign {
                    return Err("sum with words in it".into());
                }
                value
            }
            name if HOST.contains(&name) => {
                let mut args = vec![lit(name)];
                for at in 0..call.args.len() {
                    args.extend(arg(at)?);
                }
                Expr::Op("host", args)
            }
            name => return Err(format!("unknown macro {}", name.chars().take(40).collect::<String>())),
        })
    }

    fn join(&self, nodes: &[Node], env: &Env) -> Fail<Expr> {
        let mut out: Option<Expr> = None;
        for node in nodes {
            let part = match node {
                Node::Text(range) => lit(&self.text[range.clone()]),
                Node::Macro(call) if matches!(call.name.as_str(), "//" | "comment") => continue,
                Node::Macro(call) => self.macro_value(call, env)?,
            };
            out = Some(match out {
                Some(before) => op("+", vec![op("text", vec![before]), op("text", vec![part])]),
                None => part,
            });
        }
        Ok(match out {
            Some(Expr::Lit(Value::String(text))) => lit(text.trim()),
            Some(value) => value,
            None => lit(""),
        })
    }

    /// `{{if}}` takes a macro's name, a variable, or any text; empty text and
    /// `off`, `false`, `0` are false.
    fn test(&self, nodes: &[Node], env: &Env) -> Fail<Expr> {
        let first = match nodes.first() {
            Some(Node::Text(range)) => self.text[range.clone()].trim_start(),
            _ => "",
        };
        let inverted = first.starts_with('!');
        let value = if nodes.len() == 1 && !first.is_empty() {
            let word = first.trim_start_matches('!').trim();
            let plain = |word: &str| word.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
            if let Some(name) = word.strip_prefix('.').filter(|name| plain(name)) {
                shown(read(env, &normal(name))?)
            } else if let Some(name) = word.strip_prefix('$').filter(|name| plain(name)) {
                shown(read(env, &format!("$global.{}", normal(name)))?)
            } else if HOST.contains(&word.to_lowercase().as_str()) {
                Expr::Op("host", vec![lit(word.to_lowercase())])
            } else {
                lit(word)
            }
        } else if inverted {
            let Some(Node::Text(range)) = nodes.first() else { unreachable!("an inverted test begins with text") };
            let at = range.end - first.trim_start_matches('!').trim_start().len();
            let mut value = (at < range.end).then(|| lit(&self.text[at..range.end]));
            for node in &nodes[1..] {
                let part = self.join(std::slice::from_ref(node), env)?;
                value = Some(match value {
                    Some(before) => op("+", vec![op("text", vec![before]), op("text", vec![part])]),
                    None => part,
                });
            }
            value.unwrap_or(lit(""))
        } else {
            self.join(nodes, env)?
        };
        let no = op("macro-false", vec![value]);
        Ok(if inverted { no } else { not(no) })
    }
}

/// A variable that is not set shows as nothing.
fn shown(value: Expr) -> Expr {
    op("if", vec![op("===", vec![value.clone(), Expr::Undefined]), lit(""), value])
}

/// The host stores text that reads as a number as one.
fn numeric(value: Expr) -> Expr {
    match value {
        Expr::Lit(Value::String(text)) => match text.trim().parse::<f64>() {
            Ok(n) if n.is_finite() && n.fract() == 0.0 => lit(n as i64),
            Ok(n) if n.is_finite() => lit(n),
            _ => lit(text),
        },
        value => value,
    }
}

fn scoped(name: &str) -> (&str, &'static str) {
    const GLOBAL: &[(&str, &str)] = &[
        ("setglobalvar", "setvar"), ("addglobalvar", "addvar"), ("incglobalvar", "incvar"), ("decglobalvar", "decvar"), ("getglobalvar", "getvar"),
        ("hasglobalvar", "hasvar"), ("globalvarexists", "hasvar"), ("deleteglobalvar", "deletevar"), ("flushglobalvar", "deletevar"),
        ("setglobalvarkey", "setvarkey"), ("setglobalvarindex", "setvarkey"), ("getglobalvarkey", "getvarkey"), ("getglobalvarindex", "getvarkey"),
    ];
    GLOBAL.iter().find(|(global, _)| *global == name).map_or((name, ""), |(_, local)| (local, "$global."))
}

/// `{{.name}}`, `{{$name += 2}}`: variable, operator, operand.
fn shorthand<'t>(text: &'t str, call: &Macro) -> Option<(String, &'static str, &'t str)> {
    let body = text[call.range.start + 2..call.range.end - 2].trim();
    let (scope, rest) = match body.chars().next()? {
        '.' => ("", &body[1..]),
        '$' => ("$global.", &body[1..]),
        _ => return None,
    };
    let rest = rest.trim_start();
    let mut end = rest.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-'))).unwrap_or(rest.len());
    while rest[..end].ends_with('-') {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let tail = rest[end..].trim_start();
    let act = ["++", "--", "??=", "??", "||=", "||", "+=", "-=", "==", "!=", ">=", "<=", ">", "<", "="].into_iter().find(|act| tail.starts_with(act)).unwrap_or("");
    if act.is_empty() && !tail.is_empty() {
        return None;
    }
    Some((format!("{scope}{}", &rest[..end]), act, &tail[act.len()..]))
}

fn offset(whole: &str, part: &str) -> Range<usize> {
    if part.is_empty() {
        return 0..0;
    }
    let at = part.as_ptr() as usize - whole.as_ptr() as usize;
    at..at + part.len()
}

fn span(nodes: &[Node]) -> Option<Range<usize>> {
    let edge = |node: &Node| match node {
        Node::Text(range) => range.clone(),
        Node::Macro(call) => call.range.start..call.close.as_ref().map_or(call.range.end, |close| close.end),
    };
    Some(edge(nodes.first()?).start..edge(nodes.last()?).end)
}

fn is_else(node: &Node) -> bool {
    matches!(node, Node::Macro(call) if call.name == "else")
}

fn split_else(nodes: &[Node]) -> (&[Node], Option<&[Node]>) {
    match nodes.iter().position(is_else) {
        Some(at) => (&nodes[..at], Some(&nodes[at + 1..])),
        None => (nodes, None),
    }
}

fn parse(text: &str, range: Range<usize>) -> Vec<Node> {
    let mut nodes = Vec::new();
    let (mut from, mut at) = (range.start, range.start);
    while let Some(open) = text[at..range.end].find("{{").map(|found| at + found) {
        let Some(end) = close_of(&text[..range.end], open) else { break };
        if open > from {
            nodes.push(Node::Text(from..open));
        }
        nodes.push(Node::Macro(read_macro(text, open..end)));
        from = end;
        at = end;
    }
    if from < range.end {
        nodes.push(Node::Text(from..range.end));
    }
    nodes
}

fn read_macro(text: &str, range: Range<usize>) -> Macro {
    let inside = range.start + 2..range.end - 2;
    let raw = &text[inside.clone()];
    let mut at = inside.start + raw.len() - raw.trim_start().len();
    let mut closes = false;
    let make = |name: String, args, closes| Macro { range: range.clone(), close: None, name, args, body: None, closes };
    if text[at..inside.end].starts_with("//") {
        return make("//".into(), Vec::new(), false);
    }
    if let Some(sum) = text[at..inside.end].strip_prefix("? ") {
        return make("?".into(), vec![pair(parse(text, inside.end - sum.len()..inside.end))], false);
    }
    while let Some(flag) = text[at..inside.end].chars().next().filter(|c| matches!(c, '!' | '?' | '~' | '>' | '/' | '#') || c.is_whitespace()) {
        closes |= flag == '/';
        at += flag.len_utf8();
    }
    let rest = &text[at..inside.end];
    let end = rest.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-'))).unwrap_or(rest.len());
    let name = rest[..end].trim_end_matches('-').to_lowercase();
    let mut from = at + end;
    let gap = &text[from..inside.end];
    if let Some(rest) = gap.trim_start().strip_prefix("::").or_else(|| gap.trim_start().strip_prefix(':')) {
        from = inside.end - rest.len();
    } else {
        from += gap.len() - gap.trim_start().len();
    }
    let mut args = Vec::new();
    if from < inside.end {
        // Split on `::` outside macros nested in the arguments.
        let (mut depth, mut start, mut cursor) = (0usize, from, from);
        while cursor < inside.end {
            let rest = &text[cursor..inside.end];
            if rest.starts_with("{{") {
                depth += 1;
                cursor += 2;
            } else if rest.starts_with("}}") {
                depth = depth.saturating_sub(1);
                cursor += 2;
            } else if depth == 0 && rest.starts_with("::") {
                args.push(pair(parse(text, start..cursor)));
                cursor += 2;
                start = cursor;
            } else {
                cursor += rest.chars().next().map_or(1, char::len_utf8);
            }
        }
        args.push(pair(parse(text, start..inside.end)));
    }
    make(name, args, closes)
}

/// Gives every `{{/name}}` to the nearest open `{{name}}` before it.
fn pair(flat: Vec<Node>) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    for node in flat {
        if let Node::Macro(end) = &node
            && end.closes
            && let Some(at) = out.iter().rposition(|node| matches!(node, Node::Macro(call) if call.name == end.name && call.body.is_none() && !call.closes))
        {
            let body = out.split_off(at + 1);
            if let Some(Node::Macro(call)) = out.last_mut() {
                call.body = Some(body);
                call.close = Some(end.range.clone());
            }
            continue;
        }
        out.push(node);
    }
    out
}

/// Past the `}}` that closes the macro opened at `open`.
fn close_of(text: &str, open: usize) -> Option<usize> {
    let (mut depth, mut at) = (0usize, open);
    loop {
        let rest = &text[at..];
        let next = rest.find("}}")?;
        match rest.find("{{") {
            Some(inner) if inner < next => {
                depth += 1;
                at += inner + 2;
            }
            _ => {
                depth -= 1;
                at += next + 2;
                if depth == 0 {
                    return Some(at);
                }
            }
        }
    }
}
