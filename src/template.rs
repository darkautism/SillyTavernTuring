//! Lowers one text with EJS tags and macros into guarded steps.
//!
//! The template is run once with its state unknown: local variables are
//! carried along as expressions and disappear, and every branch leaves its
//! condition on the steps inside it. All reads in the steps refer to the
//! state before the text ran, so the steps need no order among their writes.

use std::{collections::BTreeMap, ops::Range};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator, UpdateOperator};
use serde_json::Value;

use crate::{
    expr::{Expr, and, lit, not, op, truthy},
    reduce,
};

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Show(String),
    Print(Expr),
    Set(String, Expr),
    /// Another entry's text, by name.
    Include(String),
    /// Something the host is asked to do.
    Tell(&'static str, Vec<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub guard: Expr,
    pub act: Act,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Data,
    Rules,
    Residue,
    Eliminated,
}

/// What became of each part of the text. The spans cover it without gaps.
pub struct Lowered {
    pub steps: Vec<Step>,
    pub spans: Vec<(Range<usize>, Fate)>,
    /// Parts that were not understood, with the reason.
    pub left: Vec<(Range<usize>, String)>,
    /// Names the text declares and leaves behind for texts after it in the
    /// same message: they all run as one program.
    pub names: Vec<(String, Expr)>,
}

pub(crate) type Fail<T> = Result<T, String>;
pub(crate) type Env = BTreeMap<String, Expr>;

/// Where names shared between the texts of one message are kept.
pub const SHARED: &str = "$shared.";

const LOOP_LIMIT: usize = 1000;
/// Prefix of the names under which writes to state are remembered.
const STATE: &str = "\0";

enum Piece {
    Text(Range<usize>),
    Code { range: Range<usize>, code: Range<usize>, print: bool },
    Comment(Range<usize>),
}

pub fn lower(text: &str) -> Lowered {
    lower_with(text, false)
}

/// `scripted`: a script beside the text may define macros, so an unknown one
/// is not certain to stay as it is written.
pub fn lower_with(text: &str, scripted: bool) -> Lowered {
    let mut run = Run { text, scripted, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new() };
    let pieces = split(text);
    let has_code = pieces.iter().any(|piece| matches!(piece, Piece::Code { .. }));
    if has_code {
        run.template(&pieces);
    } else {
        for piece in &pieces {
            if let Piece::Text(range) = piece {
                run.text(range.clone(), &lit(true), &mut Env::new());
            }
        }
    }
    let mut spans = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Comment(range) => spans.push((range, Fate::Eliminated)),
            Piece::Code { range, .. } => {
                let bad = run.left.iter().any(|(left, _)| overlap(left, &range));
                spans.push((range, if bad { Fate::Residue } else { Fate::Rules }));
            }
            Piece::Text(range) => {
                let mut inside: Vec<_> = run.seen.iter().filter(|(seen, _)| range.start <= seen.start && seen.end <= range.end).cloned().collect();
                inside.sort_by_key(|(seen, _)| seen.start);
                inside.dedup_by_key(|(seen, _)| seen.start);
                if !inside.is_empty() {
                    spans.extend(inside);
                } else if run.left.iter().any(|(left, _)| overlap(left, &range)) {
                    spans.push((range, Fate::Residue));
                } else if run.dead.iter().any(|dead| overlap(dead, &range)) {
                    spans.push((range, Fate::Eliminated));
                } else {
                    run.left.push((range.clone(), "never reached by the analysis".into()));
                    spans.push((range, Fate::Residue));
                }
            }
        }
    }
    for step in &mut run.steps {
        step.guard = reduce::condition(&step.guard);
    }
    Lowered { steps: run.steps, spans, left: run.left, names: run.names }
}

fn overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn split(text: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut at = 0;
    while let Some(open) = text[at..].find("<%").map(|found| at + found) {
        let Some(close) = text[open..].find("%>").map(|found| open + found) else { break };
        if open > at {
            pieces.push(Piece::Text(at..open));
        }
        let range = open..close + 2;
        let mut code = open + 2..close;
        let first = text[code.clone()].chars().next();
        if first == Some('#') {
            pieces.push(Piece::Comment(range.clone()));
        } else {
            let print = matches!(first, Some('=' | '-'));
            if print || first == Some('_') {
                code.start += 1;
            }
            if code.end > code.start && matches!(text.as_bytes()[code.end - 1], b'-' | b'_') {
                code.end -= 1;
            }
            pieces.push(Piece::Code { range: range.clone(), code, print });
        }
        at = range.end;
    }
    if at < text.len() {
        pieces.push(Piece::Text(at..text.len()));
    }
    pieces
}

pub(crate) struct Run<'t> {
    pub(crate) text: &'t str,
    pub(crate) scripted: bool,
    /// Generated program range → template range.
    parts: Vec<(Range<usize>, Range<usize>)>,
    pub(crate) steps: Vec<Step>,
    pub(crate) left: Vec<(Range<usize>, String)>,
    dead: Vec<Range<usize>>,
    names: Vec<(String, Expr)>,
    pub(crate) seen: Vec<(Range<usize>, Fate)>,
}

impl Run<'_> {
    fn template(&mut self, pieces: &[Piece]) {
        let mut source = String::from("async function template(){\n");
        for piece in pieces {
            let start = source.len();
            let range = match piece {
                Piece::Comment(_) => continue,
                Piece::Text(range) => {
                    source.push_str(&format!(";__text({},{});", range.start, range.end));
                    range
                }
                Piece::Code { code, range, print } => {
                    let code = &self.text[code.clone()];
                    if *print {
                        source.push_str(&format!(";__out({}\n);", code.trim().trim_end_matches(';')));
                    } else {
                        source.push_str(code);
                        source.push('\n');
                    }
                    range
                }
            };
            self.parts.push((start..source.len(), range.clone()));
        }
        source.push('}');
        // `if (x) { %>text<% } else {` puts a `;` where none may stand only
        // before `else`; the text call always follows a brace, so it parses.
        let memory = Allocator::default();
        let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
        let body = match parsed.program.body.first() {
            Some(Statement::FunctionDeclaration(function)) if parsed.diagnostics.is_empty() => function.body.as_ref(),
            _ => None,
        };
        let Some(body) = body else {
            self.left.push((0..self.text.len(), "the template is not valid JavaScript".into()));
            return;
        };
        let mut env = Env::new();
        self.block(&body.statements, &lit(true), &mut env);
        self.names = env.into_iter().filter(|(name, _)| !name.starts_with(STATE)).collect();
    }

    fn origin(&self, span: Span) -> Range<usize> {
        let span = span.start as usize..span.end as usize;
        let hit: Vec<_> = self.parts.iter().filter(|(made, _)| overlap(made, &span)).map(|(_, from)| from).collect();
        match (hit.first(), hit.last()) {
            (Some(first), Some(last)) => first.start..last.end,
            _ => 0..self.text.len(),
        }
    }

    pub(crate) fn step(&mut self, guard: &Expr, act: Act) {
        self.steps.push(Step { guard: guard.clone(), act });
    }

    fn block(&mut self, body: &[Statement], guard: &Expr, env: &mut Env) {
        for statement in body {
            if let Err(reason) = self.statement(statement, guard, env) {
                let range = self.origin(statement.span());
                // Whatever it might have changed is no longer known.
                let code = self.text[range.clone()].to_string();
                env.retain(|name, _| !name.starts_with(STATE) && !code.contains(name.as_str()));
                if code.contains("setvar") || code.contains("incvar") || code.contains("decvar") {
                    env.insert(format!("{STATE}lost"), Expr::Undefined);
                }
                self.left.push((range, reason));
            }
        }
    }

    fn statement(&mut self, statement: &Statement, guard: &Expr, env: &mut Env) -> Fail<()> {
        match statement {
            Statement::EmptyStatement(_) => Ok(()),
            Statement::BlockStatement(block) => {
                // `let` and `const` end with their block; `var` does not.
                let own: Vec<String> = block.body.iter().filter_map(|line| match line {
                    Statement::VariableDeclaration(line) if line.kind != VariableDeclarationKind::Var => Some(&line.declarations),
                    _ => None,
                }).flatten().filter_map(|item| match &item.id {
                    BindingPattern::BindingIdentifier(name) => Some(name.name.to_string()),
                    _ => None,
                }).collect();
                let outer: Vec<_> = own.into_iter().map(|name| (env.remove(&name), name)).collect();
                self.block(&block.body, guard, env);
                for (value, name) in outer {
                    match value {
                        Some(value) => env.insert(name, value),
                        None => env.remove(&name),
                    };
                }
                Ok(())
            }
            Statement::VariableDeclaration(declaration) => {
                for item in &declaration.declarations {
                    let BindingPattern::BindingIdentifier(name) = &item.id else { return Err("destructuring".into()) };
                    let value = match &item.init {
                        Some(value) => self.value(value, env)?,
                        None => Expr::Undefined,
                    };
                    env.insert(name.name.to_string(), value);
                }
                Ok(())
            }
            Statement::IfStatement(branch) => {
                let test = self.value(&branch.test, env)?;
                self.fork(&test, guard, env, |run, guard, env| run.block(std::slice::from_ref(&branch.consequent), guard, env), |run, guard, env| {
                    if let Some(other) = &branch.alternate {
                        run.block(std::slice::from_ref(other), guard, env);
                    }
                }, self.origin(branch.consequent.span()), branch.alternate.as_ref().map(|other| self.origin(other.span())));
                Ok(())
            }
            Statement::SwitchStatement(switch) => self.switch(switch, guard, env),
            Statement::ForOfStatement(each) => {
                let ForStatementLeft::VariableDeclaration(declared) = &each.left else { return Err("loop over an existing variable".into()) };
                let BindingPattern::BindingIdentifier(name) = &declared.declarations[0].id else { return Err("destructuring".into()) };
                let items = match self.value(&each.right, env)?.constant() {
                    Some(Some(Value::Array(items))) if items.len() <= LOOP_LIMIT => items,
                    _ => return Err("loop over something only known during play".into()),
                };
                for item in items {
                    env.insert(name.name.to_string(), lit(item));
                    self.block(std::slice::from_ref(&each.body), guard, env);
                }
                env.remove(name.name.as_str());
                Ok(())
            }
            Statement::ForStatement(_) | Statement::WhileStatement(_) | Statement::DoWhileStatement(_) | Statement::ForInStatement(_) => {
                Err("loop".into())
            }
            Statement::FunctionDeclaration(_) => Err("function".into()),
            Statement::TryStatement(_) => Err("try".into()),
            Statement::ReturnStatement(_) => Err("return".into()),
            Statement::ExpressionStatement(line) => self.effect(&line.expression, guard, env),
            _ => Err("statement".into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fork(
        &mut self,
        test: &Expr,
        guard: &Expr,
        env: &mut Env,
        yes: impl FnOnce(&mut Self, &Expr, &mut Env),
        no: impl FnOnce(&mut Self, &Expr, &mut Env),
        yes_range: Range<usize>,
        no_range: Option<Range<usize>>,
    ) {
        if let Some(known) = test.constant() {
            if truthy(&known) {
                self.dead.extend(no_range);
                yes(self, guard, env);
            } else {
                self.dead.push(yes_range);
                no(self, guard, env);
            }
            return;
        }
        let mut then_env = env.clone();
        let mut else_env = env.clone();
        yes(self, &and(guard.clone(), test.clone()), &mut then_env);
        no(self, &and(guard.clone(), not(test.clone())), &mut else_env);
        // A name only one side sets keeps, on the other, what a text before
        // this one gave it. One that was known and got lost stays unknown.
        let mut merged = Env::new();
        for name in then_env.keys().chain(else_env.keys()) {
            let before = |side: &Env| {
                side.get(name).cloned().or_else(|| match name.strip_prefix(STATE) {
                    Some(path) => Some(Expr::Var(path.into())),
                    None if env.contains_key(name) => None,
                    None => Some(Expr::Var(format!("{SHARED}{name}"))),
                })
            };
            if let (Some(a), Some(b)) = (before(&then_env), before(&else_env)) {
                merged.insert(name.clone(), op("if", vec![test.clone(), a, b]));
            }
        }
        *env = merged;
    }

    fn switch(&mut self, switch: &SwitchStatement, guard: &Expr, env: &mut Env) -> Fail<()> {
        let subject = self.value(&switch.discriminant, env)?;
        let mut rest = lit(true);
        let mut pending = lit(false);
        for (index, case) in switch.cases.iter().enumerate() {
            let hit = match &case.test {
                Some(test) => op("===", vec![subject.clone(), self.value(test, env)?]),
                None if index + 1 == switch.cases.len() => lit(true),
                None => return Err("switch with a default that is not last".into()),
            };
            pending = op("or", vec![pending, and(rest.clone(), hit)]);
            let mut body = &case.consequent[..];
            if let Some((Statement::BlockStatement(block), [])) = body.split_first() {
                body = &block.body;
            }
            if body.is_empty() {
                continue;
            }
            match body.split_last() {
                Some((Statement::BreakStatement(stop), before)) if stop.label.is_none() => body = before,
                _ if index + 1 == switch.cases.len() => {}
                _ => return Err("switch case that runs into the next".into()),
            }
            let here = std::mem::replace(&mut pending, lit(false));
            self.fork(&here, guard, env, |run, guard, env| run.block(body, guard, env), |_, _, _| {}, self.origin(case.span), None);
            rest = and(rest, not(here));
        }
        Ok(())
    }

    fn effect(&mut self, expression: &Expression, guard: &Expr, env: &mut Env) -> Fail<()> {
        match expression {
            Expression::ParenthesizedExpression(inner) => self.effect(&inner.expression, guard, env),
            Expression::AwaitExpression(inner) => self.effect(&inner.argument, guard, env),
            Expression::AssignmentExpression(assign) => {
                let AssignmentTarget::AssignmentTargetIdentifier(name) = &assign.left else { return Err("writes into an object".into()) };
                let name = name.name.to_string();
                let value = self.value(&assign.right, env)?;
                let value = match assign.operator {
                    AssignmentOperator::Assign => value,
                    other => {
                        let sign = match other {
                            AssignmentOperator::Addition => "+",
                            AssignmentOperator::Subtraction => "-",
                            AssignmentOperator::Multiplication => "*",
                            AssignmentOperator::Division => "/",
                            _ => return Err("assignment operator".into()),
                        };
                        op(sign, vec![env.get(&name).cloned().ok_or_else(|| format!("unknown name {name}"))?, value])
                    }
                };
                env.insert(name, value);
                Ok(())
            }
            Expression::UpdateExpression(update) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(name) = &update.argument else { return Err("writes into an object".into()) };
                let name = name.name.to_string();
                let old = env.get(&name).cloned().ok_or_else(|| format!("unknown name {name}"))?;
                let old = op("number", vec![old]);
                let sign = if update.operator == UpdateOperator::Increment { "+" } else { "-" };
                env.insert(name, op(sign, vec![old, lit(1)]));
                Ok(())
            }
            Expression::CallExpression(call) => {
                let name = callee(&call.callee).unwrap_or_default();
                match name.as_str() {
                    "__text" => {
                        let at = |index: usize| match call.arguments.get(index).and_then(Argument::as_expression) {
                            Some(Expression::NumericLiteral(n)) => n.value as usize,
                            _ => 0,
                        };
                        self.text(at(0)..at(1), guard, env);
                        Ok(())
                    }
                    "__out" | "print" => {
                        let argument = call.arguments.first().and_then(Argument::as_expression).ok_or("prints nothing")?;
                        if let Some(entry) = self.included(argument, env)? {
                            self.step(guard, Act::Include(entry));
                            return Ok(());
                        }
                        let value = self.value(argument, env)?;
                        self.step(guard, Act::Print(value));
                        Ok(())
                    }
                    "setvar" | "setLocalVar" | "setGlobalVar" | "setMessageVar" => {
                        let args = self.args(&call.arguments, env)?;
                        let path = place_of(&name, &args, 2)?;
                        self.write(guard, env, path, args.get(1).cloned().unwrap_or(Expr::Undefined));
                        Ok(())
                    }
                    "delvar" | "delLocalVar" | "delGlobalVar" | "delMessageVar" => {
                        let args = self.args(&call.arguments, env)?;
                        let path = place_of(&name, &args, 1)?;
                        self.write(guard, env, path, Expr::Undefined);
                        Ok(())
                    }
                    "insvar" | "insertLocalVar" | "insertGlobalVar" | "insertMessageVar" => {
                        let args = self.args(&call.arguments, env)?;
                        let path = place_of(&name, &args, 3)?;
                        let old = read(env, &path)?;
                        let value = args.get(1).cloned().ok_or("inserts nothing")?;
                        let at = args.get(2).cloned().unwrap_or(Expr::Undefined);
                        self.write(guard, env, path, op("insert", vec![old, value, at]));
                        Ok(())
                    }
                    "patchVariables" => {
                        let args = self.args(&call.arguments, env)?;
                        let Some(Expr::Lit(Value::Array(changes))) = args.iter().find(|arg| matches!(arg, Expr::Lit(Value::Array(_)))) else {
                            return Err("patch built during play".into());
                        };
                        for (path, value) in patch(changes, "", &|path| read(env, path))? {
                            self.write(guard, env, path, value);
                        }
                        Ok(())
                    }
                    "define" => {
                        let args = self.args(&call.arguments, env)?;
                        let path = format!("$define.{}", path_of(args.first())?);
                        self.write(guard, env, path, args.get(1).cloned().unwrap_or(Expr::Undefined));
                        Ok(())
                    }
                    "injectPrompt" | "activewi" | "activateWorldInfo" | "activateWorldInfoByKeywords" | "activateRegex" | "setVariableSchema" | "console.log"
                    | "console.warn" | "console.error" | "console.info" | "console.debug" | "toastr.info" | "toastr.success" | "toastr.warning"
                    | "toastr.error" | "execute" => {
                        let args = self.args(&call.arguments, env)?;
                        let what = match name.as_str() {
                            "injectPrompt" => "inject-prompt",
                            "activewi" | "activateWorldInfo" => "activate-entry",
                            "activateWorldInfoByKeywords" => "activate-by-words",
                            "activateRegex" => "activate-rewrite",
                            "setVariableSchema" => "set-schema",
                            "execute" => return Err("slash command".into()),
                            // Only the person at the keyboard sees these.
                            _ => return Ok(()),
                        };
                        self.step(guard, Act::Tell(what, args));
                        Ok(())
                    }
                    "incvar" | "decvar" | "incLocalVar" | "incGlobalVar" | "incMessageVar" | "decLocalVar" | "decGlobalVar" | "decMessageVar" => {
                        let args = self.args(&call.arguments, env)?;
                        let path = place_of(&name, &args, 2)?;
                        let by = args.get(1).cloned().unwrap_or(lit(1));
                        let old = read(env, &path)?;
                        self.write(guard, env, path, op(if name.starts_with("inc") { "+" } else { "-" }, vec![old, by]));
                        Ok(())
                    }
                    "" => Err("call of a computed function".into()),
                    name => Err(format!("call of {name}")),
                }
            }
            // `ready && setvar(…)`
            Expression::LogicalExpression(both) if both.operator == LogicalOperator::And => {
                let test = self.value(&both.left, env)?;
                let mut failed = Ok(());
                self.fork(&test, guard, env, |run, guard, env| failed = run.effect(&both.right, guard, env), |_, _, _| {}, 0..0, None);
                failed
            }
            other => self.value(other, env).map(|_| ()),
        }
    }

    pub(crate) fn write(&mut self, guard: &Expr, env: &mut Env, path: String, value: Expr) {
        // Reads of anything under or above the path would now mix old and new.
        env.retain(|name, _| {
            name.strip_prefix(STATE).is_none_or(|other| !other.starts_with(&format!("{path}.")) && !path.starts_with(&format!("{other}.")))
        });
        env.insert(format!("{STATE}{path}"), value.clone());
        self.step(guard, Act::Set(path, value));
    }

    fn included(&self, expression: &Expression, env: &Env) -> Fail<Option<String>> {
        let expression = match expression {
            Expression::AwaitExpression(inner) => &inner.argument,
            other => other,
        };
        let Expression::CallExpression(call) = expression else { return Ok(None) };
        if !matches!(callee(&call.callee).as_deref(), Some("getwi" | "getWorldInfo")) {
            return Ok(None);
        }
        let args = self.args(&call.arguments, env)?;
        // `getwi(name)` or `getwi(book, name)`.
        let name = args.iter().rev().find_map(|arg| match arg {
            Expr::Lit(Value::String(name)) => Some(name.clone()),
            _ => None,
        });
        name.map(Some).ok_or_else(|| "includes an entry only known during play".into())
    }

    fn args(&self, args: &[Argument], env: &Env) -> Fail<Vec<Expr>> {
        args.iter().map(|arg| self.value(arg.as_expression().ok_or("spread")?, env)).collect()
    }

    fn value(&self, expression: &Expression, env: &Env) -> Fail<Expr> {
        let value = |inner: &Expression| self.value(inner, env);
        Ok(match expression {
            Expression::ParenthesizedExpression(inner) => value(&inner.expression)?,
            Expression::AwaitExpression(inner) => value(&inner.argument)?,
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::CallExpression(call) => self.call(call, env)?,
                ChainElement::StaticMemberExpression(member) => member_of(value(&member.object)?, lit(member.property.name.as_str()), env)?,
                ChainElement::ComputedMemberExpression(member) => member_of(value(&member.object)?, value(&member.expression)?, env)?,
                _ => return Err("optional chain".into()),
            },
            Expression::StringLiteral(text) => lit(text.value.as_str()),
            Expression::NumericLiteral(n) if n.value.fract() == 0.0 && n.value.abs() < 9e15 => lit(n.value as i64),
            Expression::NumericLiteral(n) => lit(n.value),
            Expression::BooleanLiteral(b) => lit(b.value),
            Expression::NullLiteral(_) => lit(Value::Null),
            Expression::TemplateLiteral(template) => {
                let mut out = lit("");
                for (index, quasi) in template.quasis.iter().enumerate() {
                    let text = quasi.value.cooked.as_ref().map(|text| text.as_str()).unwrap_or_default();
                    out = op("+", vec![out, lit(text)]);
                    if let Some(inner) = template.expressions.get(index) {
                        out = op("+", vec![out, op("text", vec![value(inner)?])]);
                    }
                }
                out
            }
            Expression::ArrayExpression(array) => {
                let mut items = Vec::new();
                for item in &array.elements {
                    match value(item.as_expression().ok_or("spread")?)?.constant() {
                        Some(Some(item)) => items.push(item),
                        _ => return Err("list built during play".into()),
                    }
                }
                lit(Value::Array(items))
            }
            Expression::ObjectExpression(object) => {
                let mut map = serde_json::Map::new();
                for property in &object.properties {
                    let ObjectPropertyKind::ObjectProperty(property) = property else { return Err("spread".into()) };
                    let key = property.key.static_name().ok_or("computed key")?;
                    match value(&property.value)?.constant() {
                        Some(Some(item)) => map.insert(key.as_str().ok_or("computed key")?.to_string(), item),
                        _ => return Err("object built during play".into()),
                    };
                }
                lit(Value::Object(map))
            }
            Expression::Identifier(id) => match id.name.as_str() {
                "undefined" => Expr::Undefined,
                name if env.contains_key(name) => env[name].clone(),
                "variables" => Expr::Var(String::new()),
                "userName" | "assistantName" | "charName" | "characterId" | "userAvatar" | "charAvatar" | "groupId" | "groups" | "chatId" | "charLoreBook"
                | "userLoreBook" | "chatLoreBook" | "lastUserMessage" | "lastCharMessage" | "lastMessage" | "lastUserMessageId" | "lastCharMessageId"
                | "lastMessageId" | "model" | "generateType" | "generateBuffer" | "runType" | "runID" | "is_user" | "is_system" | "is_last" | "message_id"
                | "swipe_id" | "name" | "world_info" => Expr::Op("host", vec![lit(id.name.as_str())]),
                name => match read(env, &format!("$define.{name}"))? {
                    // Declared by a text before this one, or by nobody.
                    Expr::Var(_) => Expr::Var(format!("{SHARED}{name}")),
                    value => value,
                },
            },
            Expression::StaticMemberExpression(member) => member_of(value(&member.object)?, lit(member.property.name.as_str()), env)?,
            Expression::ComputedMemberExpression(member) => member_of(value(&member.object)?, value(&member.expression)?, env)?,
            Expression::UnaryExpression(unary) => {
                let inner = value(&unary.argument)?;
                match unary.operator {
                    UnaryOperator::LogicalNot => not(inner),
                    UnaryOperator::UnaryNegation => op("*", vec![inner, lit(-1)]),
                    UnaryOperator::UnaryPlus => op("number", vec![inner]),
                    UnaryOperator::Typeof => op("typeof", vec![inner]),
                    _ => return Err("operator".into()),
                }
            }
            Expression::BinaryExpression(binary) => {
                let sign = match binary.operator {
                    BinaryOperator::Equality => "==",
                    BinaryOperator::Inequality => "!=",
                    BinaryOperator::StrictEquality => "===",
                    BinaryOperator::StrictInequality => "!==",
                    BinaryOperator::LessThan => "<",
                    BinaryOperator::LessEqualThan => "<=",
                    BinaryOperator::GreaterThan => ">",
                    BinaryOperator::GreaterEqualThan => ">=",
                    BinaryOperator::Addition => "+",
                    BinaryOperator::Subtraction => "-",
                    BinaryOperator::Multiplication => "*",
                    BinaryOperator::Division => "/",
                    BinaryOperator::Remainder => "%",
                    _ => return Err("operator".into()),
                };
                op(sign, vec![value(&binary.left)?, value(&binary.right)?])
            }
            Expression::LogicalExpression(both) => {
                let (a, b) = (value(&both.left)?, value(&both.right)?);
                match both.operator {
                    LogicalOperator::Coalesce => op("??", vec![a, b]),
                    // `a && b` as a value is one of its operands.
                    LogicalOperator::And => op("if", vec![a.clone(), b, a]),
                    LogicalOperator::Or => op("if", vec![a.clone(), a, b]),
                }
            }
            Expression::ConditionalExpression(choice) => {
                op("if", vec![value(&choice.test)?, value(&choice.consequent)?, value(&choice.alternate)?])
            }
            Expression::CallExpression(call) => self.call(call, env)?,
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => return Err("function".into()),
            _ => return Err("expression".into()),
        })
    }

    fn call(&self, call: &CallExpression, env: &Env) -> Fail<Expr> {
        // A method of a value: `place.includes("港")`.
        if let Expression::StaticMemberExpression(member) = &call.callee {
            let method = member.property.name.as_str();
            let global = matches!(&member.object, Expression::Identifier(name) if matches!(name.name.as_str(), "Math" | "_" | "Object" | "JSON" | "Array") && !env.contains_key(name.name.as_str()));
            if !global {
                let object = self.value(&member.object, env)?;
                let mut args = self.args(&call.arguments, env)?;
                let name = match (method, args.len()) {
                    ("includes", 1) => "includes",
                    ("startsWith", 1) => "starts-with",
                    ("trim", 0) => "trim",
                    ("toString", 0) => "text",
                    ("endsWith", 1) => "ends-with",
                    ("toLowerCase", 0) => "lower",
                    ("toUpperCase", 0) => "upper",
                    ("split", 1) => "split",
                    ("join", 0 | 1) => "join",
                    ("slice", 1 | 2) => "slice",
                    ("indexOf", 1) => "index-of",
                    ("toFixed", 0 | 1) => "to-fixed",
                    ("concat", 1) => "concat",
                    ("repeat", 1) => "repeat",
                    ("replaceAll", 2) => "replace-all",
                    _ => return Err(format!("call of .{method}")),
                };
                args.insert(0, object);
                return Ok(op(name, args));
            }
        }
        let name = callee(&call.callee).ok_or("call of a computed function")?;
        let args = self.args(&call.arguments, env)?;
        let one = |name| if args.len() == 1 { Ok(op(name, args.clone())) } else { Err(format!("{name} with {} arguments", args.len())) };
        let fold_all = |name: &'static str| args.iter().cloned().reduce(|a, b| op(name, vec![a, b])).ok_or_else(|| format!("{name} of nothing"));
        Ok(match name.as_str() {
            "getvar" | "getLocalVar" | "getGlobalVar" | "getMessageVar" => {
                let found = read(env, &place_of(&name, &args, 1)?)?;
                match args.get(1) {
                    Some(Expr::Lit(Value::Object(options))) => match options.get("defaults") {
                        Some(default) => op("if", vec![op("===", vec![found.clone(), Expr::Undefined]), lit(default.clone()), found]),
                        None => found,
                    },
                    _ => found,
                }
            }
            "_.get" => {
                let mut found = args.first().cloned().ok_or("_.get of nothing")?;
                for key in path_of(args.get(1))?.split('.') {
                    found = member_of(found, lit(key), env)?;
                }
                match args.get(2) {
                    Some(default) => op("if", vec![op("===", vec![found.clone(), Expr::Undefined]), default.clone(), found]),
                    None => found,
                }
            }
            "Number" => one("number")?,
            "String" => one("text")?,
            "Boolean" => one("bool")?,
            "parseFloat" => one("parse-float")?,
            "parseInt" => op("parse-int", vec![args.first().cloned().ok_or("parseInt of nothing")?]),
            "Math.floor" => one("floor")?,
            "Math.ceil" => one("ceil")?,
            "Math.round" => one("round")?,
            "Math.abs" => one("abs")?,
            "Math.min" => fold_all("min")?,
            "Math.max" => fold_all("max")?,
            "Object.keys" | "_.keys" => one("keys")?,
            "Object.values" | "_.values" => one("values")?,
            "Object.entries" | "_.toPairs" => one("entries")?,
            "Array.isArray" | "_.isArray" => one("is-list")?,
            "JSON.stringify" => op("json-text", vec![args.first().cloned().ok_or("nothing to write out")?]),
            "JSON.parse" | "parseJSON" => one("parse-json")?,
            "_.isEmpty" => op("not", vec![op("size", vec![args.first().cloned().ok_or("empty of nothing")?])]),
            "_.size" => one("size")?,
            "_.toNumber" => one("number")?,
            "_.clamp" if args.len() == 3 => op("min", vec![op("max", vec![args[0].clone(), args[1].clone()]), args[2].clone()]),
            "_.sum" => one("sum")?,
            "_.has" => {
                let mut found = args.first().cloned().ok_or("_.has of nothing")?;
                for key in path_of(args.get(1))?.split('.') {
                    found = member_of(found, lit(key), env)?;
                }
                op("!==", vec![found, Expr::Undefined])
            }
            "jsonPatch" if matches!(args.as_slice(), [Expr::Lit(_), Expr::Lit(Value::Array(_))]) => return Err("patch of a value".into()),
            "getChatMessage" | "getChatMessages" | "matchChatMessages" | "getPromptsInjected" | "hasPromptsInjected" | "getchr" | "getchar" | "getChara" | "getprp"
            | "getpreset" | "getPresetPrompt" | "getqr" | "getQuickReply" | "getCharaData" | "getCharData" | "getWorldInfoData" | "getQuickReplyData"
            | "getWorldInfoActivatedData" | "getEnabledWorldInfoEntries" | "getEnabledLoreBooks" | "findVariables" => {
                let mut asked = vec![lit(name.as_str())];
                asked.extend(args);
                Expr::Op("host", asked)
            }
            "Math.random" => Expr::Op("random", vec![]),
            "_.random" if args.len() == 2 => Expr::Op("random-int", args),
            "_.sample" if args.len() == 1 => Expr::Op("random-of", args),
            name => return Err(format!("call of {name}")),
        })
    }
}

fn callee(expression: &Expression) -> Option<String> {
    match expression {
        Expression::Identifier(name) => Some(name.name.to_string()),
        Expression::StaticMemberExpression(member) => match &member.object {
            Expression::Identifier(object) => Some(format!("{}.{}", object.name, member.property.name)),
            _ => None,
        },
        _ => None,
    }
}

fn path_of(path: Option<&Expr>) -> Fail<String> {
    match path {
        Some(Expr::Lit(Value::String(path))) => Ok(normal(path)),
        _ => Err("variable only known during play".into()),
    }
}

/// The variable a function names, under the store it belongs to. Message and
/// chat variables are one store here: templates read them merged.
fn place_of(function: &str, args: &[Expr], options: usize) -> Fail<String> {
    let path = path_of(args.first())?;
    let scope = match args.get(options) {
        Some(Expr::Lit(Value::Object(options))) => options.get("scope").and_then(Value::as_str).unwrap_or_default(),
        _ => "",
    };
    Ok(if function.contains("Global") || scope == "global" { format!("$global.{path}") } else { path })
}

/// The writes a JSON Patch makes, with MVU's `delta` and `insert`.
pub(crate) fn patch(changes: &[Value], under: &str, now: &dyn Fn(&str) -> Fail<Expr>) -> Fail<Vec<(String, Expr)>> {
    let mut writes = Vec::new();
    for change in changes {
        let path = |key: &str| -> Fail<String> {
            let path = change.get(key).and_then(Value::as_str).ok_or("change without a path")?;
            let path = path.trim_start_matches('/').split('/').map(|part| part.replace("~1", "/").replace("~0", "~")).collect::<Vec<_>>().join(".");
            Ok(format!("{under}{}", normal(&path)))
        };
        let value = || change.get("value").or_else(|| change.get("delta")).cloned().map(Expr::Lit).ok_or("change without a value");
        match change.get("op").and_then(Value::as_str).unwrap_or_default() {
            "replace" => writes.push((path("path")?, value()?)),
            "add" | "insert" => {
                let path = path("path")?;
                match path.strip_suffix(".-") {
                    Some(list) => writes.push((list.to_string(), op("insert", vec![now(list)?, value()?, Expr::Undefined]))),
                    None => writes.push((path, value()?)),
                }
            }
            "delta" => {
                let path = path("path")?;
                let old = now(&path)?;
                writes.push((path, op("+", vec![op("number", vec![old]), value()?])));
            }
            "remove" => writes.push((path("path")?, Expr::Undefined)),
            "move" | "copy" => {
                let from = path("from")?;
                let to = if change.get("to").is_some() { path("to")? } else { path("path")? };
                writes.push((to, now(&from)?));
                if change.get("op").and_then(Value::as_str) == Some("move") {
                    writes.push((from, Expr::Undefined));
                }
            }
            "test" => return Err("patch that tests first".into()),
            other => return Err(format!("change {other}")),
        }
    }
    Ok(writes)
}

/// One line of JavaScript as a condition.
pub fn condition(line: &str) -> Fail<Expr> {
    condition_with(line, &Env::new())
}

pub(crate) fn condition_with(line: &str, env: &Env) -> Fail<Expr> {
    let memory = Allocator::default();
    let source = format!("({line}\n)");
    let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
    let run = Run { text: line, scripted: false, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new() };
    match parsed.program.body.first() {
        Some(Statement::ExpressionStatement(body)) if parsed.diagnostics.is_empty() => run.value(&body.expression, env),
        _ => Err("the condition is not valid JavaScript".into()),
    }
}

/// `a[0]["b"].c` → `a.0.b.c`
pub fn normal(path: &str) -> String {
    path.replace(['[', ']'], ".").replace(['"', '\''], "").split('.').map(str::trim).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(".")
}

pub(crate) fn read(env: &Env, path: &str) -> Fail<Expr> {
    if env.contains_key(&format!("{STATE}lost")) {
        return Err("reads state after code that was not understood".into());
    }
    if let Some(value) = env.get(&format!("{STATE}{path}")) {
        return Ok(value.clone());
    }
    let mixed = env.keys().filter_map(|name| name.strip_prefix(STATE)).any(|other| {
        path.is_empty() || other.starts_with(&format!("{path}.")) || path.starts_with(&format!("{other}."))
    });
    if mixed { Err("reads part of a value just written".into()) } else { Ok(Expr::Var(path.into())) }
}

fn member_of(object: Expr, key: Expr, env: &Env) -> Fail<Expr> {
    match (object, key) {
        // `length` belongs to the value, not to the state tree.
        (Expr::Var(path), Expr::Lit(key @ (Value::String(_) | Value::Number(_)))) if key != "length" => {
            let key = key.as_str().map_or_else(|| key.to_string(), str::to_string);
            read(env, &if path.is_empty() { key } else { format!("{path}.{key}") })
        }
        (Expr::Var(_), key) if key.constant().is_none() => Err("variable only known during play".into()),
        (object, key) => Ok(op("get", vec![object, key])),
    }
}
