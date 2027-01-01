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
    /// The steps once for every item of a list that is only known in play.
    Each(Box<Each>),
}

/// A loop over a list. It always ends: the list is there before it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Each {
    pub id: String,
    pub over: Expr,
    /// Values carried from one turn to the next: where they start, and what
    /// each turn makes of them. Read as `$loop.ID.held.N`.
    pub start: Expr,
    pub next: Expr,
    pub steps: Vec<Step>,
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
    /// A page, kept whole for a sandbox and not taken apart.
    Page,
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

/// Set once a loop is left early.
const STOP: &str = "\0stop";

const LOOP_LIMIT: usize = 1000;
/// Prefix of the names under which writes to state are remembered.
const STATE: &str = "\0";

/// A function the card declares: its text, put in wherever it is called.
#[derive(Debug, Clone)]
struct Function {
    params: Vec<(String, Option<String>)>,
    body: String,
    /// The body is one expression.
    short: bool,
}

/// Functions and constants known by name.
#[derive(Debug, Default, Clone)]
pub struct Scope {
    functions: BTreeMap<String, Function>,
    values: Env,
}

const DEEPEST_CALL: usize = 24;

/// Putting values into one another can grow without end. One this large is
/// given up, and whatever uses it is left over.
const LARGEST: usize = 4000;

fn kept(value: Expr) -> Expr {
    if value.fits(LARGEST) { value } else { Expr::Op("tangled", Vec::new()) }
}

fn cut(source: &str, span: Span) -> String {
    source[span.start as usize..span.end as usize].to_string()
}

/// The text between a body's braces.
fn inside(source: &str, span: Span) -> String {
    let body = &source[span.start as usize..span.end as usize];
    body.strip_prefix('{').and_then(|body| body.strip_suffix('}')).unwrap_or(body).to_string()
}

fn function_of(params: &FormalParameters, body: String, short: bool, source: &str) -> Option<Function> {
    if params.rest.is_some() {
        return None;
    }
    let params = params.items.iter().map(|item| match &item.pattern {
        BindingPattern::BindingIdentifier(name) => Some((name.name.to_string(), item.initializer.as_ref().map(|value| cut(source, value.span())))),
        _ => None,
    });
    Some(Function { params: params.collect::<Option<_>>()?, body, short })
}

fn made_function(expression: &Expression, source: &str) -> Option<Function> {
    match expression {
        Expression::ParenthesizedExpression(inner) => made_function(&inner.expression, source),
        Expression::ArrowFunctionExpression(arrow) => match arrow.body.as_expression() {
            Some(value) => function_of(&arrow.params, cut(source, value.span()), true, source),
            None => function_of(&arrow.params, inside(source, arrow.body.span()), false, source),
        },
        Expression::FunctionExpression(function) if !function.generator => function_of(&function.params, inside(source, function.body.as_ref()?.span()), false, source),
        _ => None,
    }
}

impl Scope {
    pub fn define(&mut self, name: &str, value: &Expression, source: &str) {
        if let Some(function) = made_function(value, source) {
            self.functions.insert(name.into(), function);
        } else if let Ok(value) = self.value(value, source)
            && value.constant().is_some()
        {
            self.values.insert(name.into(), value);
        }
    }

    pub fn define_function(&mut self, function: &oxc_ast::ast::Function, source: &str) {
        if let (Some(name), Some(body), false) = (&function.id, &function.body, function.generator)
            && let Some(made) = function_of(&function.params, inside(source, body.span()), false, source)
        {
            self.functions.insert(name.name.to_string(), made);
        }
    }

    fn run<'t>(&self, source: &str) -> Run<'t> {
        Run { text: "", scripted: false, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new(), scope: self.clone(), source: source.into(), depth: 0, loops: 0 }
    }

    pub fn value(&self, expression: &Expression, source: &str) -> Fail<Expr> {
        self.run(source).value(expression, &self.values)
    }

    /// The function's result for an argument known only by name.
    pub fn apply(&self, function: &Expression, source: &str, argument: &str) -> Fail<Expr> {
        let made = match function {
            Expression::Identifier(name) => match name.name.as_str() {
                "Number" => return Ok(op("number", vec![Expr::Var(argument.into())])),
                "String" => return Ok(op("text", vec![Expr::Var(argument.into())])),
                "Boolean" => return Ok(op("bool", vec![Expr::Var(argument.into())])),
                name => self.functions.get(name).cloned(),
            },
            other => made_function(other, source),
        };
        self.run(source).inline(&made.ok_or("a function that cannot be read")?, vec![Expr::Var(argument.into())], &self.values)
    }
}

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
    let mut run = Run { text, scripted, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new(), scope: Scope::default(), source: String::new(), depth: 0, loops: 0 };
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

/// Whether the branch only ends this turn of a loop; true when it ends all.
fn turn_end(branch: &Statement) -> Option<bool> {
    match branch {
        Statement::ContinueStatement(end) if end.label.is_none() => Some(false),
        Statement::BreakStatement(end) if end.label.is_none() => Some(true),
        Statement::BlockStatement(block) if block.body.len() == 1 => turn_end(&block.body[0]),
        _ => None,
    }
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
    scope: Scope,
    /// The program being read, for the text of functions in it.
    source: String,
    depth: usize,
    loops: usize,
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
        self.source.clone_from(&source);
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
        for (at, statement) in body.iter().enumerate() {
            // `if (x) continue;` is the rest under `not x`.
            if let Statement::IfStatement(branch) = statement
                && branch.alternate.is_none()
                && let Some(end) = turn_end(&branch.consequent)
                && let Ok(test) = self.value(&branch.test, env)
            {
                let rest = &body[at + 1..];
                let span = rest.first().map_or(0..0, |first| self.origin(first.span()).start..self.origin(rest[rest.len() - 1].span()).end);
                self.fork(&not(test), guard, env, |run, guard, env| run.block(rest, guard, env), |_, _, env| if end { env.insert(STOP.into(), lit(true)); }, span, None);
                return;
            }
            if matches!(statement, Statement::ContinueStatement(_)) {
                return;
            }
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
                    let name = match &item.id {
                        BindingPattern::BindingIdentifier(name) => name,
                        pattern => {
                            let value = self.value(item.init.as_ref().ok_or("destructuring")?, env)?;
                            self.take_apart(pattern, value, env)?;
                            continue;
                        }
                    };
                    if let Some(function) = item.init.as_ref().and_then(|value| made_function(value, &self.source)) {
                        self.scope.functions.insert(name.name.to_string(), function);
                        continue;
                    }
                    let value = match &item.init {
                        Some(value) => self.value(value, env)?,
                        None => Expr::Undefined,
                    };
                    env.insert(name.name.to_string(), kept(value));
                }
                Ok(())
            }
            Statement::IfStatement(branch) => {
                let test = self.value(&branch.test, env)?;
                if !test.fits(LARGEST) || !guard.fits(LARGEST) {
                    return Err("value too tangled to write out".into());
                }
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
                let over = self.value(&each.right, env)?;
                let pattern = &declared.declarations[0].id;
                self.each_of(over, guard, env, |run, item, _, guard, env| {
                    run.take_apart(pattern, item, env)?;
                    run.block(std::slice::from_ref(&each.body), guard, env);
                    Ok(())
                })
            }
            Statement::ForInStatement(each) => {
                let ForStatementLeft::VariableDeclaration(declared) = &each.left else { return Err("loop over an existing variable".into()) };
                let over = op("keys", vec![self.value(&each.right, env)?]);
                let pattern = &declared.declarations[0].id;
                self.each_of(over, guard, env, |run, item, _, guard, env| {
                    run.take_apart(pattern, item, env)?;
                    run.block(std::slice::from_ref(&each.body), guard, env);
                    Ok(())
                })
            }
            Statement::ForStatement(counted) => {
                if let Some(ForStatementInit::VariableDeclaration(start)) = &counted.init {
                    for item in &start.declarations {
                        let BindingPattern::BindingIdentifier(name) = &item.id else { return Err("destructuring".into()) };
                        let value = item.init.as_ref().map_or(Ok(Expr::Undefined), |value| self.value(value, env))?;
                        env.insert(name.name.to_string(), value);
                    }
                }
                // Its length has to be settled before anything is written.
                let (mark, test) = (self.steps.len(), counted.test.as_ref().ok_or("loop without an end")?);
                let before = env.clone();
                for _ in 0..LOOP_LIMIT {
                    match self.value(test, env)?.constant() {
                        Some(value) if !truthy(&value) => return Ok(()),
                        Some(_) => {}
                        None => break,
                    }
                    self.block(std::slice::from_ref(&counted.body), guard, env);
                    if let Some(next) = &counted.update {
                        self.effect(next, guard, env)?;
                    }
                }
                self.steps.truncate(mark);
                *env = before;
                Err("loop whose length is only known during play".into())
            }
             Statement::WhileStatement(_) | Statement::DoWhileStatement(_) => {
                Err("loop".into())
            }
            Statement::FunctionDeclaration(function) => {
                let known = self.scope.functions.len();
                let source = std::mem::take(&mut self.source);
                self.scope.define_function(function, &source);
                self.source = source;
                let new = function.id.as_ref().is_some_and(|name| self.scope.functions.contains_key(name.name.as_str()));
                if new || self.scope.functions.len() > known { Ok(()) } else { Err("function".into()) }
            }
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
                merged.insert(name.clone(), kept(op("if", vec![test.clone(), a, b])));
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
                if let Some((name, keys)) = self.spot_in(&assign.left, env)? {
                    let whole = env.get(&name).cloned().ok_or_else(|| format!("unknown name {name}"))?;
                    let mut value = self.value(&assign.right, env)?;
                    let old = keys.iter().fold(whole.clone(), |value, key| op("get", vec![value, key.clone()]));
                    value = match assign.operator {
                        AssignmentOperator::Assign => value,
                        AssignmentOperator::Addition => op("+", vec![old, value]),
                        AssignmentOperator::Subtraction => op("-", vec![old, value]),
                        _ => return Err("assignment operator".into()),
                    };
                    env.insert(name, kept(put_in(whole, &keys, value)));
                    return Ok(());
                }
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
                env.insert(name, kept(value));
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
                if let Expression::StaticMemberExpression(member) = &call.callee
                    && let Expression::Identifier(list) = &member.object
                    && matches!(member.property.name.as_str(), "push" | "unshift")
                    && let Some(old) = env.get(list.name.as_str()).cloned()
                {
                    let mut args = self.args(&call.arguments, env)?;
                    let new = if member.property.name == "push" {
                        args.insert(0, old);
                        op("append", args)
                    } else {
                        op("concat", vec![op("list", args), old])
                    };
                    env.insert(list.name.to_string(), kept(new));
                    return Ok(());
                }
                // `list.forEach(item => …)` over a list that is settled.
                if let Expression::StaticMemberExpression(member) = &call.callee
                    && member.property.name == "forEach"
                    && let Some(function) = call.arguments.first().and_then(Argument::as_expression).and_then(|value| made_function(value, &self.source))
                {
                    let over = self.value(&member.object, env)?;
                    return self.each_of(over, guard, env, |run, item, at, guard, env| run.perform(&function, vec![item, at], guard, env));
                }
                let name = callee(&call.callee).unwrap_or_default();
                if let Some(function) = self.scope.functions.get(&name).cloned() {
                    let args = self.args(&call.arguments, env)?;
                    return self.perform(&function, args, guard, env);
                }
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

    /// Runs `turn` for every item: one by one when the list is settled, and
    /// otherwise once, for an item known only by name.
    fn each_of(&mut self, over: Expr, guard: &Expr, env: &mut Env, mut turn: impl FnMut(&mut Self, Expr, Expr, &Expr, &mut Env) -> Fail<()>) -> Fail<()> {
        let stopped = env.remove(STOP);
        let done = self.turns(over, guard, env, &mut turn);
        match stopped {
            Some(value) => env.insert(STOP.into(), value),
            None => env.remove(STOP),
        };
        done
    }

    fn turns(&mut self, over: Expr, guard: &Expr, env: &mut Env, turn: &mut impl FnMut(&mut Self, Expr, Expr, &Expr, &mut Env) -> Fail<()>) -> Fail<()> {
        if let Some(settled) = over.constant() {
            let items = crate::expr::items(settled);
            if items.len() > LOOP_LIMIT {
                return Err("loop over a very long list".into());
            }
            for (at, item) in items.into_iter().enumerate() {
                let going = not(env.get(STOP).cloned().unwrap_or(lit(false)));
                let mut failed = Ok(());
                self.fork(&going, guard, env, |run, guard, env| failed = turn(run, lit(item), lit(at), guard, env), |_, _, _| {}, 0..0, None);
                failed?;
            }
            return Ok(());
        }
        self.loops += 1;
        let id = self.loops.to_string();
        let own = |part: &str| Expr::Var(format!("{}{id}.{part}", crate::expr::LOOP));
        // Try once to see which outer values a turn changes, then once more
        // with those carried along.
        let mut names: Vec<String> = Vec::new();
        let mark = (self.steps.len(), self.left.len(), self.seen.len(), self.dead.len(), self.loops);
        for _ in 0..6 {
            let mut inside = env.clone();
            for (at, name) in names.iter().enumerate() {
                inside.insert(name.clone(), own(&format!("held.{at}")));
            }
            let going = match names.iter().position(|name| name == STOP) {
                Some(at) => not(own(&format!("held.{at}"))),
                None => lit(true),
            };
            let before = inside.clone();
            let mut failed = Ok(());
            self.fork(&going, &lit(true), &mut inside, |run, guard, env| failed = turn(run, own("item"), own("at"), guard, env), |_, _, _| {}, 0..0, None);
            failed?;
            let mut grown = false;
            for (name, value) in &inside {
                let old = before.get(name).cloned().or_else(|| name.strip_prefix(STATE).filter(|_| name != STOP).map(|path| Expr::Var(path.into())));
                if (env.contains_key(name) || name.starts_with(STATE)) && old.as_ref() != Some(value) && !names.contains(name) {
                    names.push(name.clone());
                    grown = true;
                }
            }
            if env.keys().any(|name| !inside.contains_key(name)) {
                return Err("loop that loses track of a value".into());
            }
            if grown {
                self.steps.truncate(mark.0);
                self.left.truncate(mark.1);
                self.seen.truncate(mark.2);
                self.dead.truncate(mark.3);
                self.loops = mark.4;
                continue;
            }
            if names.iter().any(|name| name.starts_with(STATE) && name != STOP) {
                return Err("loop that writes state every turn".into());
            }
            let start = op("list", names.iter().map(|name| env.get(name).cloned().unwrap_or(lit(false))).collect());
            let next = op("list", names.iter().map(|name| inside[name].clone()).collect());
            let steps = self.steps.split_off(mark.0);
            for (at, name) in names.iter().enumerate() {
                let whole = Expr::Op("fold", vec![lit(id.as_str()), over.clone(), start.clone(), next.clone()]);
                env.insert(name.clone(), kept(op("get", vec![whole, lit(at)])));
            }
            if !steps.is_empty() {
                self.step(guard, Act::Each(Box::new(Each { id, over, start, next, steps })));
            }
            return Ok(());
        }
        Err("loop whose turns never settle".into())
    }

    fn take_apart(&mut self, pattern: &BindingPattern, value: Expr, env: &mut Env) -> Fail<()> {
        match pattern {
            BindingPattern::BindingIdentifier(name) => {
                env.insert(name.name.to_string(), kept(value));
                Ok(())
            }
            BindingPattern::ArrayPattern(list) if list.rest.is_none() => {
                for (at, item) in list.elements.iter().enumerate() {
                    if let Some(item) = item {
                        self.take_apart(item, member_of(value.clone(), lit(at), env)?, env)?;
                    }
                }
                Ok(())
            }
            BindingPattern::ObjectPattern(object) if object.rest.is_none() => {
                for item in &object.properties {
                    let key = item.key.static_name().ok_or("destructuring")?;
                    self.take_apart(&item.value, member_of(value.clone(), lit(key.as_str().ok_or("destructuring")?), env)?, env)?;
                }
                Ok(())
            }
            BindingPattern::AssignmentPattern(either) => {
                let other = self.value(&either.right, env)?;
                self.take_apart(&either.left, op("if", vec![op("===", vec![value.clone(), Expr::Undefined]), other, value]), env)
            }
            _ => Err("destructuring".into()),
        }
    }

    /// The environment a call starts from.
    fn enter(&self, function: &Function, args: Vec<Expr>, env: &Env) -> Fail<(Run<'_>, Env)> {
        if self.depth >= DEEPEST_CALL {
            return Err("function that calls itself without end".into());
        }
        let mut inside = env.clone();
        let mut args = args.into_iter();
        for (name, default) in &function.params {
            let given = args.next().unwrap_or(Expr::Undefined);
            let value = match default {
                Some(other) => op("if", vec![op("===", vec![given.clone(), Expr::Undefined]), condition_in(other, &inside, &self.scope)?, given]),
                None => given,
            };
            inside.insert(name.clone(), kept(value));
        }
        let source = if function.short { format!("({}\n)", function.body.trim_end_matches(';')) } else { format!("async function f(){{{}\n}}", function.body) };
        let run = Run { text: self.text, scripted: self.scripted, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new(), scope: self.scope.clone(), source, depth: self.depth + 1, loops: (self.loops + 1) * 100 };
        Ok((run, inside))
    }

    /// A call for its result. The function may not change anything.
    fn inline(&self, function: &Function, args: Vec<Expr>, env: &Env) -> Fail<Expr> {
        let (mut run, mut inside) = self.enter(function, args, env)?;
        let memory = Allocator::default();
        let source = run.source.clone();
        let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
        let result = match parsed.program.body.first() {
            Some(Statement::ExpressionStatement(line)) if parsed.diagnostics.is_empty() => run.value(&line.expression, &inside)?,
            Some(Statement::FunctionDeclaration(made)) if parsed.diagnostics.is_empty() => {
                let body = made.body.as_ref().ok_or("function")?;
                run.result(&body.statements, &mut inside)?.unwrap_or(Expr::Undefined)
            }
            _ => return Err("function".into()),
        };
        if let Some((_, reason)) = run.left.into_iter().next() {
            return Err(reason);
        }
        let outer = |env: &Env| env.iter().filter(|(name, _)| name.starts_with(STATE)).map(|(name, value)| (name.clone(), value.clone())).collect::<Env>();
        if !run.steps.is_empty() || outer(env) != outer(&inside) { Err("function that both answers and changes something".into()) } else { Ok(result) }
    }

    /// A call for what it does.
    fn perform(&mut self, function: &Function, args: Vec<Expr>, guard: &Expr, env: &mut Env) -> Fail<()> {
        let (mut run, mut inside) = self.enter(function, args, env)?;
        let memory = Allocator::default();
        let source = run.source.clone();
        let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
        match parsed.program.body.first() {
            Some(Statement::ExpressionStatement(line)) if parsed.diagnostics.is_empty() => run.effect(&line.expression, guard, &mut inside)?,
            Some(Statement::FunctionDeclaration(made)) if parsed.diagnostics.is_empty() => run.block(&made.body.as_ref().ok_or("function")?.statements, guard, &mut inside),
            _ => return Err("function".into()),
        }
        let (steps, left, seen, dead) = (run.steps, run.left, run.seen, run.dead);
        if let Some((_, reason)) = left.into_iter().next() {
            return Err(reason);
        }
        self.steps.extend(steps);
        self.seen.extend(seen);
        self.dead.extend(dead);
        // Its own names end with it; names it shares may have changed.
        let own: Vec<&String> = function.params.iter().map(|(name, _)| name).collect();
        for (name, value) in inside {
            if name.starts_with(STATE) || env.contains_key(&name) && !own.contains(&&name) {
                env.insert(name, value);
            }
        }
        Ok(())
    }

    /// Runs statements up to a `return`; `None` when none is reached.
    fn result(&mut self, body: &[Statement], env: &mut Env) -> Fail<Option<Expr>> {
        for (at, statement) in body.iter().enumerate() {
            match statement {
                Statement::ReturnStatement(end) => return end.argument.as_ref().map_or(Ok(Expr::Undefined), |value| self.value(value, env)).map(Some),
                Statement::BlockStatement(block) => {
                    if let Some(value) = self.result(&block.body, env)? {
                        return Ok(Some(value));
                    }
                }
                Statement::IfStatement(branch) => {
                    let test = self.value(&branch.test, env)?;
                    let (mut yes_env, mut no_env) = (env.clone(), env.clone());
                    let known = test.constant().map(|value| truthy(&value));
                    let yes = if known == Some(false) { None } else { self.result(std::slice::from_ref(&branch.consequent), &mut yes_env)? };
                    let no = match &branch.alternate {
                        Some(other) if known != Some(true) => self.result(std::slice::from_ref(other), &mut no_env)?,
                        _ => None,
                    };
                    let rest = &body[at + 1..];
                    match (known, yes, no) {
                        (Some(true), Some(value), _) | (Some(false), _, Some(value)) => return Ok(Some(value)),
                        (Some(true), None, _) => *env = yes_env,
                        (Some(false), _, None) => *env = no_env,
                        (None, None, None) => {
                            let names: Vec<String> = yes_env.keys().filter(|name| no_env.contains_key(*name)).cloned().collect();
                            *env = names.into_iter().map(|name| { let value = op("if", vec![test.clone(), yes_env[&name].clone(), no_env[&name].clone()]); (name, value) }).collect();
                        }
                        (None, yes, no) => {
                            let yes = match yes { Some(value) => value, None => self.result(rest, &mut yes_env)?.unwrap_or(Expr::Undefined) };
                            let no = match no { Some(value) => value, None => self.result(rest, &mut no_env)?.unwrap_or(Expr::Undefined) };
                            let made = op("if", vec![test, yes, no]);
                            if !made.fits(LARGEST) {
                                return Err("value too tangled to write out".into());
                            }
                            return Ok(Some(made));
                        }
                    }
                }
                other => self.statement(other, &lit(true), env)?,
            }
        }
        Ok(None)
    }

    /// The local name and keys an assignment writes under, for `a.b[c] = …`.
    fn spot_in(&self, target: &AssignmentTarget, env: &Env) -> Fail<Option<(String, Vec<Expr>)>> {
        let mut keys = Vec::new();
        let mut at = match target {
            AssignmentTarget::StaticMemberExpression(member) => {
                keys.push(lit(member.property.name.as_str()));
                &member.object
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                keys.push(self.value(&member.expression, env)?);
                &member.object
            }
            _ => return Ok(None),
        };
        loop {
            at = match at {
                Expression::Identifier(name) => {
                    keys.reverse();
                    return Ok(Some((name.name.to_string(), keys)));
                }
                Expression::StaticMemberExpression(member) => {
                    keys.push(lit(member.property.name.as_str()));
                    &member.object
                }
                Expression::ComputedMemberExpression(member) => {
                    keys.push(self.value(&member.expression, env)?);
                    &member.object
                }
                _ => return Err("writes into an object".into()),
            }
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
                let mut out = op("list", Vec::new());
                for item in &array.elements {
                    out = match item {
                        ArrayExpressionElement::SpreadElement(more) => op("concat", vec![out, value(&more.argument)?]),
                        item => op("append", vec![out, value(item.as_expression().ok_or("gap in a list")?)?]),
                    };
                }
                out
            }
            Expression::ObjectExpression(object) => {
                let mut out = op("object", Vec::new());
                for property in &object.properties {
                    let ObjectPropertyKind::ObjectProperty(property) = property else { return Err("spread".into()) };
                    if property.method || property.kind != PropertyKind::Init {
                        return Err("method in an object".into());
                    }
                    let key = match property.key.static_name() {
                        Some(key) => lit(key.as_str().ok_or("computed key")?),
                        None => value(property.key.as_expression().ok_or("computed key")?)?,
                    };
                    out = op("put", vec![out, key, value(&property.value)?]);
                }
                out
            }
            Expression::Identifier(id) => match id.name.as_str() {
                "undefined" => Expr::Undefined,
                name if env.get(name) == Some(&Expr::Op("tangled", Vec::new())) => return Err("value too tangled to write out".into()),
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
            Expression::RegExpLiteral(_) => return Err("pattern used as a value".into()),
            _ => return Err("expression".into()),
        })
    }

    /// A list method that takes a function, over a list that is settled.
    fn each(&self, method: &str, list: Expr, function: &Function, call: &CallExpression, env: &Env) -> Fail<Expr> {
        let Some(Some(Value::Array(items))) = list.constant() else { return self.each_in_play(method, list, function, call, env) };
        if items.len() > LOOP_LIMIT {
            return Err("loop over a very long list".into());
        }
        if method == "reduce" {
            let mut items = items.into_iter().map(Expr::Lit);
            let mut so_far = match call.arguments.get(1).and_then(Argument::as_expression) {
                Some(first) => self.value(first, env)?,
                None => items.next().ok_or("reduce of nothing")?,
            };
            for item in items {
                so_far = self.inline(function, vec![so_far, item], env)?;
            }
            return Ok(so_far);
        }
        let mut results = Vec::new();
        for (at, item) in items.iter().enumerate() {
            results.push(self.inline(function, vec![lit(item.clone()), lit(at)], env)?);
        }
        Ok(match method {
            "some" => op("or", results.into_iter().map(|value| op("bool", vec![value])).collect()),
            "every" => op("and", results.into_iter().map(|value| op("bool", vec![value])).collect()),
            "find" => results.into_iter().zip(items).rev().fold(Expr::Undefined, |rest, (test, item)| op("if", vec![test, lit(item), rest])),
            "findIndex" => results.into_iter().enumerate().rev().fold(lit(-1), |rest, (at, test)| op("if", vec![test, lit(at), rest])),
            "map" | "filter" => {
                let known: Option<Vec<_>> = results.iter().map(Expr::constant).collect();
                let known = known.ok_or("list built during play")?;
                lit(Value::Array(if method == "map" {
                    known.into_iter().map(|value| value.unwrap_or(Value::Null)).collect()
                } else {
                    items.into_iter().zip(known).filter(|(_, keep)| truthy(keep)).map(|(item, _)| item).collect()
                }))
            }
            _ => return Err(format!("call of .{method}")),
        })
    }

    fn each_in_play(&self, method: &str, list: Expr, function: &Function, call: &CallExpression, env: &Env) -> Fail<Expr> {
        let id = format!("{}v{}", self.depth, call.span.start);
        let own = |part: &str| Expr::Var(format!("{}{id}.{part}", crate::expr::LOOP));
        let (item, held) = (own("item"), own("held.0"));
        let fold = |start: Expr, next: Expr| op("get", vec![Expr::Op("fold", vec![lit(id.as_str()), list.clone(), op("list", vec![start]), op("list", vec![next])]), lit(0)]);
        if method == "reduce" {
            let start = self.value(call.arguments.get(1).and_then(Argument::as_expression).ok_or("reduce without a start")?, env)?;
            return Ok(fold(start, self.inline(function, vec![held, item, own("at")], env)?));
        }
        let made = self.inline(function, vec![item.clone(), own("at"), list.clone()], env)?;
        let none = || op("list", Vec::new());
        Ok(match method {
            "map" => fold(none(), op("append", vec![held, made])),
            "filter" => fold(none(), op("if", vec![made, op("append", vec![held.clone(), item]), held])),
            "some" => fold(lit(false), op("if", vec![held, lit(true), op("bool", vec![made])])),
            "every" => fold(lit(true), op("if", vec![held, op("bool", vec![made]), lit(false)])),
            "find" => op("get", vec![fold(none(), op("if", vec![op("size", vec![held.clone()]), held.clone(), op("if", vec![made, op("append", vec![held.clone(), item]), held])])), lit(0)]),
            "flatMap" => fold(none(), op("concat", vec![held, made])),
            _ => return Err(format!("call of .{method}")),
        })
    }

    fn call(&self, call: &CallExpression, env: &Env) -> Fail<Expr> {
        // A method of a value: `place.includes("港")`.
        if let Expression::StaticMemberExpression(member) = &call.callee {
            let method = member.property.name.as_str();
            let global = matches!(&member.object, Expression::Identifier(name) if matches!(name.name.as_str(), "Math" | "_" | "Object" | "JSON" | "Array") && !env.contains_key(name.name.as_str()));
            if let (Expression::RegExpLiteral(pattern), "test") = (&member.object, method) {
                let text = self.args(&call.arguments, env)?.into_iter().next().unwrap_or(Expr::Undefined);
                return Ok(op("matches", vec![text, pattern_of(pattern).0]));
            }
            if !global {
                let object = self.value(&member.object, env)?;
                if let Some(function) = call.arguments.first().and_then(Argument::as_expression).and_then(|value| match value {
                    Expression::Identifier(name) => self.scope.functions.get(name.name.as_str()).cloned(),
                    value => made_function(value, &self.source),
                }) {
                    return self.each(method, object, &function, call, env);
                }
                // `/…/.test(text)`, `text.match(/…/)`, `text.replace(/…/, …)`
                if let Some(Expression::RegExpLiteral(pattern)) = call.arguments.first().and_then(Argument::as_expression) {
                    let (pattern, flags) = pattern_of(pattern);
                    return match (method, call.arguments.get(1).and_then(Argument::as_expression)) {
                        ("match", None) => Ok(op("find-match", vec![object, pattern, flags])),
                        ("search", None) => Err("call of .search".into()),
                        ("replace" | "replaceAll", Some(with)) if made_function(with, &self.source).is_none() => Ok(op("replace-match", vec![object, pattern, self.value(with, env)?, flags])),
                        _ => Err(format!("call of .{method} with a pattern")),
                    };
                }
                let mut args = self.args(&call.arguments, env)?;
                let name = match (method, args.len()) {
                    ("padStart", 1 | 2) => "pad-start",
                    ("hasOwnProperty", 1) => "has-key",
                    ("reverse", 0) => "in-reverse",
                    ("flat", 0) => return Err("call of .flat".into()),
                    ("at", 1) => return Err("call of .at".into()),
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
        if let Some(function) = made_function(&call.callee, &self.source) {
            return self.inline(&function, self.args(&call.arguments, env)?, env);
        }
        let name = callee(&call.callee).ok_or("call of a computed function")?;
        let args = self.args(&call.arguments, env)?;
        if let Some(function) = self.scope.functions.get(&name) {
            return self.inline(function, args, env);
        }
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

/// A pattern with its flags written the way patterns carry them inside.
fn pattern_of(literal: &RegExpLiteral) -> (Expr, Expr) {
    let flags = literal.regex.flags.to_string();
    let inside: String = flags.chars().filter(|flag| matches!(flag, 'i' | 'm' | 's')).collect();
    let text = literal.regex.pattern.text.as_str();
    (lit(if inside.is_empty() { text.to_string() } else { format!("(?{inside}){text}") }), lit(flags))
}

fn put_in(whole: Expr, keys: &[Expr], value: Expr) -> Expr {
    match keys {
        [] => value,
        [key, rest @ ..] => {
            let inner = put_in(op("get", vec![whole.clone(), key.clone()]), rest, value);
            op("put", vec![whole, key.clone(), inner])
        }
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

fn condition_in(line: &str, env: &Env, scope: &Scope) -> Fail<Expr> {
    let memory = Allocator::default();
    let source = format!("({line}\n)");
    let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
    match parsed.program.body.first() {
        Some(Statement::ExpressionStatement(body)) if parsed.diagnostics.is_empty() => scope.run(&source).value(&body.expression, env),
        _ => Err("function".into()),
    }
}

pub(crate) fn condition_with(line: &str, env: &Env) -> Fail<Expr> {
    let memory = Allocator::default();
    let source = format!("({line}\n)");
    let parsed = Parser::new(&memory, &source, SourceType::cjs()).parse();
    let run = Run { text: line, scripted: false, parts: Vec::new(), steps: Vec::new(), left: Vec::new(), dead: Vec::new(), seen: Vec::new(), names: Vec::new(), scope: Scope::default(), source: source.clone(), depth: 0, loops: 0 };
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
        // Under a key only known in play, but still under this one.
        (Expr::Var(path), key) if key.constant().is_none() => Ok(op("get", vec![read(env, &path)?, key])),
        // `length` belongs to the value, not to the state tree.
        (Expr::Var(path), Expr::Lit(key @ (Value::String(_) | Value::Number(_)))) if key != "length" => {
            let key = key.as_str().map_or_else(|| key.to_string(), str::to_string);
            let path = if path.is_empty() { key } else { format!("{path}.{key}") };
            if path.starts_with(crate::expr::LOOP) { Ok(Expr::Var(path)) } else { read(env, &path) }
        }
        (object, key) => Ok(op("get", vec![object, key])),
    }
}
