//! Shrinks a condition without changing when it holds.
//!
//! A value like `a && b` is lowered as a choice between its operands, which
//! repeats `a`; as a condition only its truth matters and the repeat goes.
//! Tests of one variable against constants are then compared by trying every
//! kind of value that can tell them apart: a test the others already imply
//! is dropped, and tests that exclude each other make the condition false.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::expr::{Expr, World, lit, op, truthy};

/// The same truth, smaller. Not for values: `x && true` becomes `x`.
pub fn condition(expr: &Expr) -> Expr {
    let mut parts = Vec::new();
    flatten(truth(expr, false), "and", &mut parts);
    let mut kept: Vec<Expr> = Vec::new();
    for part in parts {
        if !kept.contains(&part) {
            kept.push(part);
        }
    }
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, part) in kept.iter().enumerate() {
        if let Some(path) = subject(part) {
            groups.entry(path).or_default().push(index);
        }
    }
    let mut gone = BTreeSet::new();
    for (path, members) in groups {
        let samples = samples(members.iter().map(|index| &kept[*index]));
        let table: Vec<Vec<bool>> = members.iter().map(|index| samples.iter().map(|value| holds(&kept[*index], &path, value)).collect()).collect();
        let all = |skip: Option<usize>, gone: &BTreeSet<usize>, sample: usize| {
            members.iter().enumerate().all(|(row, index)| Some(row) == skip || gone.contains(index) || table[row][sample])
        };
        if !(0..samples.len()).any(|sample| all(None, &gone, sample)) {
            return lit(false);
        }
        // The later test is usually the closer one, so earlier ones go first.
        for (row, index) in members.iter().enumerate() {
            if (0..samples.len()).all(|sample| !all(Some(row), &gone, sample) || table[row][sample]) {
                gone.insert(*index);
            }
        }
    }
    let rest: Vec<Expr> = kept.into_iter().enumerate().filter(|(index, _)| !gone.contains(index)).map(|(_, part)| part).collect();
    op("and", rest)
}

/// Works out again everything a replaced part may have settled.
pub fn fold_all(expr: &Expr) -> Expr {
    match expr {
        Expr::Op(name, args) => op(name, args.iter().map(fold_all).collect()),
        other => other.clone(),
    }
}

/// Drops the parts of a condition that hold for every value the variable can
/// have; false when none of the values meets it.
pub fn within(expr: &Expr, path: &str, values: &[Option<Value>]) -> Expr {
    let mut parts = Vec::new();
    flatten(expr.clone(), "and", &mut parts);
    let about: Vec<bool> = parts.iter().map(|part| subject(part).is_some_and(|other| other == path)).collect();
    let meets = |value: &Option<Value>| parts.iter().zip(&about).all(|(part, about)| !about || holds(part, path, value));
    if !values.iter().any(meets) {
        return lit(false);
    }
    let rest = parts.iter().zip(&about).filter(|(part, about)| !**about || !values.iter().all(|value| holds(part, path, value)));
    op("and", rest.map(|(part, _)| part.clone()).collect())
}

fn flatten(expr: Expr, name: &str, out: &mut Vec<Expr>) {
    match expr {
        Expr::Op(inner, args) if inner == name => args.into_iter().for_each(|arg| flatten(arg, name, out)),
        other => out.push(other),
    }
}

/// `expr`, or its opposite, where only true or false matters.
fn truth(expr: &Expr, flip: bool) -> Expr {
    if let Some(value) = expr.constant() {
        return lit(truthy(&value) != flip);
    }
    let Expr::Op(name, args) = expr else {
        return if flip { op("not", vec![expr.clone()]) } else { expr.clone() };
    };
    // A test of a choice is a choice of tests, once one of them is settled.
    if let Some((at, [test, yes, no])) = args.iter().enumerate().find_map(|(at, arg)| match arg {
        Expr::Op("if", inner) if !matches!(*name, "and" | "or" | "not" | "bool" | "if" | "??") => Some((at, inner.as_slice())),
        _ => None,
    }) {
        let with = |branch: &Expr| {
            let mut args = args.clone();
            args[at] = branch.clone();
            op(name, args)
        };
        let (yes, no) = (with(yes), with(no));
        if yes.constant().is_some() || no.constant().is_some() {
            return truth(&op("if", vec![test.clone(), yes, no]), flip);
        }
    }
    let join = |name: &'static str, parts: Vec<Expr>| op(name, parts);
    match (*name, args.as_slice()) {
        ("not", [inner]) => truth(inner, !flip),
        ("bool", [inner]) => truth(inner, flip),
        ("and" | "or", args) => {
            let name = if (*name == "and") != flip { "and" } else { "or" };
            join(name, args.iter().map(|arg| truth(arg, flip)).collect())
        }
        ("if", [test, yes, no]) => {
            let (yes, no) = if yes == test { (lit(true), no.clone()) } else if no == test { (yes.clone(), lit(false)) } else { (yes.clone(), no.clone()) };
            let (yes, no) = (truth(&yes, flip), truth(&no, flip));
            if no.is_false() {
                join("and", vec![truth(test, false), yes])
            } else if yes.is_true() {
                join("or", vec![truth(test, false), no])
            } else if yes.is_false() {
                join("and", vec![truth(test, true), no])
            } else if no.is_true() {
                join("or", vec![truth(test, true), yes])
            } else {
                op("if", vec![truth(test, false), yes, no])
            }
        }
        // Exact opposites. `<` has none: neither it nor `>=` holds for text
        // that is not a number, or for nothing at all.
        ("===", _) if flip => op("!==", args.clone()),
        ("!==", _) if flip => op("===", args.clone()),
        ("==", _) if flip => op("!=", args.clone()),
        ("!=", _) if flip => op("==", args.clone()),
        _ if flip => op("not", vec![expr.clone()]),
        _ => expr.clone(),
    }
}

/// The one variable a test is about, when it only compares it with constants.
pub(crate) fn subject(expr: &Expr) -> Option<String> {
    fn see(expr: &Expr, found: &mut BTreeSet<String>) -> bool {
        match expr {
            Expr::Var(path) => {
                found.insert(path.clone());
                true
            }
            Expr::Op("and" | "or" | "not", args) => args.iter().all(|arg| see(arg, found)),
            Expr::Op(name @ ("===" | "!==" | "==" | "!=" | "<" | "<=" | ">" | ">="), args) => {
                let ordered = matches!(*name, "<" | "<=" | ">" | ">=");
                args.iter().filter(|arg| matches!(arg, Expr::Var(_))).count() == 1
                    && args.iter().all(|arg| match arg {
                        Expr::Var(_) => see(arg, found),
                        // Text sorts in a way a few samples cannot cover.
                        Expr::Lit(Value::String(_)) => !ordered,
                        Expr::Lit(Value::Number(_) | Value::Bool(_) | Value::Null) | Expr::Undefined => true,
                        _ => false,
                    })
            }
            _ => false,
        }
    }
    let mut found = BTreeSet::new();
    (see(expr, &mut found) && found.len() == 1).then(|| found.pop_first()).flatten()
}

struct One<'v>(&'v str, &'v Option<Value>);

impl World for One<'_> {
    fn read(&self, path: &str) -> Option<Value> {
        (path == self.0).then(|| self.1.clone()).flatten()
    }

    fn ask(&self, _: &str, _: &[Option<Value>]) -> Option<Value> {
        None
    }
}

pub(crate) fn holds(expr: &Expr, path: &str, value: &Option<Value>) -> bool {
    truthy(&expr.eval(&One(path, value)))
}

/// One value of every kind the tests can tell apart: each number they name
/// and one in every gap, as a number, as text and in a list, and each text.
pub(crate) fn samples<'e>(tests: impl Iterator<Item = &'e Expr>) -> Vec<Option<Value>> {
    let mut numbers = vec![0.0, 1.0];
    let mut texts: BTreeSet<String> = ["", " ", "\u{1}text"].map(String::from).into();
    for test in tests {
        test.walk(&mut |part| match part {
            Expr::Lit(Value::Number(n)) => numbers.extend(n.as_f64()),
            Expr::Lit(Value::String(text)) => {
                texts.insert(text.clone());
                numbers.extend(text.trim().parse::<f64>().ok().filter(|n| n.is_finite()));
            }
            _ => {}
        });
    }
    numbers.sort_by(f64::total_cmp);
    numbers.dedup();
    let mut all = vec![numbers[0] - 1.0];
    for pair in numbers.windows(2) {
        all.extend([pair[0], pair[0] / 2.0 + pair[1] / 2.0]);
    }
    all.extend([numbers[numbers.len() - 1], numbers[numbers.len() - 1] + 1.0]);
    let mut out = vec![None, Some(Value::Null), Some(json!(true)), Some(json!(false)), Some(json!({})), Some(json!([])), Some(json!({ "$number": "NaN" }))];
    for n in all {
        // The text is padded so that it equals no text a test names.
        out.extend([Some(json!(n)), Some(json!(format!(" {n} "))), Some(json!([n]))]);
    }
    out.extend(texts.into_iter().map(|text| Some(json!(text))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var() -> Expr {
        Expr::Var("a".into())
    }

    fn test(name: &'static str, value: impl Into<Value>) -> Expr {
        op(name, vec![var(), lit(value)])
    }

    #[test]
    fn repeated_and_implied_tests_go() {
        let both = op("if", vec![test(">=", 10), test("<", 20), test(">=", 10)]);
        assert_eq!(condition(&both), op("and", vec![test(">=", 10), test("<", 20)]));
        assert_eq!(condition(&op("and", vec![test(">", 5), test(">", 9)])), test(">", 9));
        assert_eq!(condition(&op("and", vec![test("!==", "x"), test("===", "y")])), test("===", "y"));
    }

    #[test]
    fn tests_that_exclude_each_other_are_false() {
        assert!(condition(&op("and", vec![test("<", 5), test(">", 9)])).is_false());
        assert!(condition(&op("and", vec![test("===", 1), test("===", "1")])).is_false());
    }

    #[test]
    fn a_missing_value_keeps_both_sides_of_a_comparison_apart() {
        let neither = op("and", vec![op("not", vec![test("<", 5)]), op("not", vec![test(">=", 5)])]);
        assert_eq!(condition(&neither), neither);
    }
}
