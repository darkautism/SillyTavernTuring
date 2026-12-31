//! Looks across the whole card: what each variable can ever hold, which
//! conditions that settles, and the phases the remaining ones divide it into.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use crate::{
    expr::{Expr, lit, op},
    extract::{Effect, Extraction, Residue},
    reduce,
};

/// A range of values the card treats alike.
#[derive(Debug, Serialize)]
pub struct Phase {
    pub when: Expr,
    /// The story starts here.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
    /// Texts that need this phase and are not sent in every phase.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub shows: BTreeSet<String>,
}

/// A way from one phase to others. Phases are numbered from 0.
#[derive(Debug, PartialEq, Serialize)]
pub struct Move {
    /// The rule's place in the card, or `model`.
    pub by: String,
    pub from: BTreeSet<usize>,
    pub to: BTreeSet<usize>,
    #[serde(skip_serializing_if = "Expr::is_true")]
    pub when: Expr,
}

/// More tests than this on one variable are not a set of phases.
const MOST_PHASES: usize = 64;

pub fn solve(found: &mut Extraction) {
    // Each round can settle a condition that frees the next one.
    for _ in 0..8 {
        let before = found.rules.len();
        let derived = inline(found);
        let settled = settle(found);
        if !derived && !settled && found.rules.len() == before {
            break;
        }
    }
    phases(found);
}

/// Every value a variable can hold, when the card alone decides that. Text
/// not understood could write anything, so one residue leaves all open.
fn domains(found: &Extraction) -> BTreeMap<String, Vec<Option<Value>>> {
    let mut domains = BTreeMap::new();
    if !found.residue.is_empty() {
        return domains;
    }
    let overlaps = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."));
    for state in found.state.iter().filter(|state| !state.implicit) {
        // Without a declared start the host may already hold a value.
        let Some(initial) = &state.initial else { continue };
        let mut values = vec![Some(initial.clone())];
        let closed = found.rules.iter().all(|rule| match &rule.effect {
            Effect::ModelWrites(root) => !overlaps(root, &state.path),
            Effect::Set { path, to } if *path == state.path => match to.constant() {
                Some(value) => {
                    if !values.contains(&value) {
                        values.push(value);
                    }
                    true
                }
                None => false,
            },
            Effect::Set { path, .. } => !overlaps(path, &state.path),
            _ => true,
        });
        if closed {
            domains.insert(state.path.clone(), values);
        }
    }
    domains
}

/// Decides conditions no reachable value can change.
fn settle(found: &mut Extraction) -> bool {
    let domains = domains(found);
    let mut changed = false;
    let mut dead = Vec::new();
    for (index, rule) in found.rules.iter_mut().enumerate() {
        let mut when = rule.when.clone();
        for (path, values) in &domains {
            if let [only] = values.as_slice() {
                let value = only.clone().map_or(Expr::Undefined, Expr::Lit);
                when = replace(&when, path, &value);
                if let Effect::Print(shown) | Effect::Set { to: shown, .. } = &mut rule.effect {
                    let new = replace(shown, path, &value);
                    changed |= new != *shown;
                    *shown = new;
                }
            }
            when = reduce::within(&when, path, values);
        }
        when = reduce::condition(&when);
        if when != rule.when {
            changed = true;
            rule.when = when;
        }
        if rule.when.is_false() {
            dead.push(index);
        }
    }
    for index in dead.into_iter().rev() {
        let rule = found.rules.remove(index);
        if let Effect::Show(id) = &rule.effect
            && let Some(at) = found.data.iter().position(|datum| datum.id == *id)
        {
            let datum = found.data.remove(at);
            found.ledger.data -= datum.text.len();
            found.ledger.eliminated += datum.text.len();
            found.eliminated.push(Residue { from: rule.from, reason: "no value the card can reach shows it".into(), text: datum.text });
        }
    }
    changed
}

/// A variable that one entry works out afresh every time is only a name for
/// its formula; entries after it can use the formula itself.
fn inline(found: &mut Extraction) -> bool {
    if !found.residue.is_empty() {
        return false;
    }
    let spot = |place: &Value| Some((place.get("position")?.clone(), place.get("order")?.as_i64()?));
    let mut names = Vec::new();
    for rule in &found.rules {
        let Effect::Set { path, to } = &rule.effect else { continue };
        let writers = found.rules.iter().filter(|other| match &other.effect {
            Effect::Set { path: other, .. } => other == path || other.starts_with(&format!("{path}.")) || path.starts_with(&format!("{other}.")),
            Effect::ModelWrites(root) => path == root || path.starts_with(&format!("{root}.")),
            _ => false,
        });
        let mut own = false;
        to.walk(&mut |part| own |= matches!(part, Expr::Var(inner) if inner == path) || matches!(part, Expr::Op("random" | "random-int" | "random-of" | "pick-of" | "roll" | "chance", _)));
        // The formula has to mean the same later in the same prompt.
        let mut inputs = BTreeSet::new();
        to.walk(&mut |part| if let Expr::Var(inner) = part { inputs.insert(inner.clone()); });
        let steady = !found.rules.iter().any(|other| matches!(&other.effect, Effect::Set { path, .. } if inputs.contains(path)));
        if rule.when.is_true() && writers.count() == 1 && !own && steady && let Some(spot) = spot(&rule.place) {
            names.push((path.clone(), to.clone(), spot));
        }
    }
    let mut changed = false;
    for rule in &mut found.rules {
        let Some((position, order)) = spot(&rule.place) else { continue };
        for (path, to, (there, before)) in &names {
            if position != *there || order <= *before {
                continue;
            }
            let when = reduce::condition(&replace(&rule.when, path, to));
            changed |= when != rule.when;
            rule.when = when;
            if let Effect::Print(shown) | Effect::Set { to: shown, .. } = &mut rule.effect {
                let new = replace(shown, path, to);
                changed |= new != *shown;
                *shown = new;
            }
        }
    }
    changed
}

fn replace(expr: &Expr, path: &str, with: &Expr) -> Expr {
    match expr {
        Expr::Var(inner) if inner == path => with.clone(),
        Expr::Op(name, args) => op(name, args.iter().map(|arg| replace(arg, path, with)).collect()),
        other => other.clone(),
    }
}

fn phases(found: &mut Extraction) {
    let mut tests: BTreeMap<String, Vec<Expr>> = BTreeMap::new();
    for rule in &found.rules {
        rule.when.walk(&mut |part| {
            if matches!(part, Expr::Op(name, _) if !matches!(*name, "and" | "or" | "not"))
                && let Some(path) = reduce::subject(part)
            {
                let list = tests.entry(path).or_default();
                if !list.contains(part) {
                    list.push(part.clone());
                }
            }
        });
    }
    for state in found.state.iter_mut().filter(|state| !state.implicit) {
        let here = state.path.clone();
        let Some(tests) = tests.get(&here) else { continue };
        let mut moves: Vec<Move> = Vec::new();
        let mut push = |step: Move| if !moves.contains(&step) { moves.push(step) };
        let samples = reduce::samples(tests.iter());
        let mut kinds: Vec<(Vec<bool>, Vec<Option<Value>>)> = Vec::new();
        for sample in samples {
            let marks: Vec<bool> = tests.iter().map(|test| reduce::holds(test, &here, &sample)).collect();
            match kinds.iter_mut().find(|(known, _)| *known == marks) {
                Some((_, members)) => members.push(sample),
                None => kinds.push((marks, vec![sample])),
            }
        }
        if kinds.len() < 2 || kinds.len() > MOST_PHASES {
            continue;
        }
        // In the order of their numbers, the kind without any last.
        kinds.sort_by(|(_, a), (_, b)| lowest(a).total_cmp(&lowest(b)));
        state.phases = kinds
            .iter()
            .map(|(marks, _)| {
                let parts = tests.iter().zip(marks).map(|(test, holds)| if *holds { test.clone() } else { op("not", vec![test.clone()]) });
                Phase { when: reduce::condition(&op("and", parts.collect())), first: false, shows: BTreeSet::new() }
            })
            .collect();
        let at = |value: &Option<Value>| {
            let marks: Vec<bool> = tests.iter().map(|test| reduce::holds(test, &here, value)).collect();
            kinds.iter().position(|(known, _)| *known == marks)
        };
        if let Some(first) = state.initial.clone().and_then(|value| at(&Some(value))) {
            state.phases[first].first = true;
        }
        let open = |when: &Expr| -> BTreeSet<usize> {
            (0..kinds.len()).filter(|kind| kinds[*kind].1.iter().any(|sample| !reduce::condition(&replace_all(when, &here, sample)).is_false())).collect()
        };
        for rule in &found.rules {
            match &rule.effect {
                Effect::Show(id) => {
                    let open = open(&rule.when);
                    if open.len() < kinds.len() {
                        for kind in open {
                            state.phases[kind].shows.insert(id.clone());
                        }
                    }
                }
                Effect::Set { path, to } if *path == here => {
                    let from = open(&rule.when);
                    let reach = |kind: &usize| kinds[*kind].1.iter().map(|sample| replace_all(to, &here, sample));
                    let mut into = BTreeSet::new();
                    let mut known = true;
                    for value in from.iter().flat_map(reach) {
                        match value.constant() {
                            Some(value) => into.extend(at(&value)),
                            None => known = false,
                        }
                    }
                    // A step from one sample may not show every phase a
                    // step can reach, so sums are left open.
                    if !known || to.constant().is_none() {
                        into = (0..kinds.len()).collect();
                    }
                    push(Move { by: rule.from.clone(), from, to: into, when: rule.when.clone() });
                }
                Effect::ModelWrites(root) if here.starts_with(&format!("{root}.")) => {
                    let all: BTreeSet<usize> = (0..kinds.len()).collect();
                    push(Move { by: "model".into(), from: all.clone(), to: all, when: lit(true) });
                }
                _ => {}
            }
        }
        state.moves = moves;
    }
}

fn replace_all(expr: &Expr, path: &str, value: &Option<Value>) -> Expr {
    replace(expr, path, &value.clone().map_or(Expr::Undefined, Expr::Lit))
}

fn lowest(members: &[Option<Value>]) -> f64 {
    members.iter().flatten().filter_map(Value::as_f64).fold(f64::INFINITY, f64::min)
}
