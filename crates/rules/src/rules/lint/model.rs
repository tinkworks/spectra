//! A small reference model of CEL over the part of the language the lint covers: booleans,
//! comparisons, integer `+` and `-`, `in`, `has()` and `startsWith`. It is written from the
//! language definition and shares no code with the evaluator rules run on; `tests.rs` checks that
//! the two agree.
//!
//! Evaluation takes a partial assignment: what rests on a fact without a value, or on something
//! outside the model, is [`Out::Open`], and `&&`, `||` and `?:` decide without it where they can.

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum V {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Str(String),
    /// A map, list or struct: never equal to a scalar, and without order.
    Composite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Math {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// A match expression with its facts numbered.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Ir {
    Const(V),
    /// Evaluates to an error whatever the facts are.
    Error,
    /// Outside the model.
    Open,
    Fact(usize),
    /// The second where the boolean fact holds, else the third.
    When(usize, Box<Ir>, Box<Ir>),
    Not(Box<Ir>),
    And(Box<Ir>, Box<Ir>),
    Or(Box<Ir>, Box<Ir>),
    Cond(Box<Ir>, Box<Ir>, Box<Ir>),
    Cmp(Cmp, Box<Ir>, Box<Ir>),
    Math(Math, Box<Ir>, Box<Ir>),
    In(Box<Ir>, Vec<V>),
    StartsWith(Box<Ir>, String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Out {
    Val(V),
    Err,
    /// Not decided: waiting for this fact, or (`None`) outside the model.
    Open(Option<usize>),
}

impl Out {
    fn bool(b: bool) -> Out {
        Out::Val(V::Bool(b))
    }

    /// As an operand of a boolean operator, where anything but a bool is an error.
    fn as_bool(&self) -> Result<bool, Option<Option<usize>>> {
        match self {
            Out::Val(V::Bool(b)) => Ok(*b),
            Out::Open(on) => Err(Some(*on)),
            _ => Err(None),
        }
    }
}

/// The values of the facts, by number.
pub(crate) type Facts = [Option<V>];

pub(crate) fn eval(ir: &Ir, facts: &Facts) -> Out {
    match ir {
        Ir::Const(v) => Out::Val(v.clone()),
        Ir::Error => Out::Err,
        Ir::Open => Out::Open(None),
        Ir::Fact(n) => facts[*n].clone().map_or(Out::Open(Some(*n)), Out::Val),
        Ir::When(n, then, other) => match &facts[*n] {
            None => Out::Open(Some(*n)),
            Some(v) => eval(if *v == V::Bool(true) { then } else { other }, facts),
        },
        Ir::Not(a) => match eval(a, facts).as_bool() {
            Ok(b) => Out::bool(!b),
            Err(Some(on)) => Out::Open(on),
            Err(None) => Out::Err,
        },
        Ir::And(a, b) => junction(false, &eval(a, facts), || eval(b, facts)),
        Ir::Or(a, b) => junction(true, &eval(a, facts), || eval(b, facts)),
        Ir::Cond(c, then, other) => match eval(c, facts).as_bool() {
            Ok(b) => eval(if b { then } else { other }, facts),
            Err(Some(on)) => Out::Open(on),
            Err(None) => Out::Err,
        },
        Ir::Cmp(op, a, b) => strict(eval(a, facts), eval(b, facts), |a, b| compare(*op, a, b)),
        Ir::Math(op, a, b) => strict(eval(a, facts), eval(b, facts), |a, b| math(*op, a, b)),
        Ir::In(a, list) => strict(eval(a, facts), Out::Val(V::Null), |a, _| Some(V::Bool(list.iter().any(|v| equal(a, v))))),
        Ir::StartsWith(a, prefix) => strict(eval(a, facts), Out::Val(V::Null), |a, _| match a {
            V::Str(s) => Some(V::Bool(s.starts_with(prefix.as_str()))),
            _ => None,
        }),
    }
}

/// `&&` (`decides` false) and `||` (`decides` true): one operand with that value decides, even
/// next to an error.
fn junction(decides: bool, left: &Out, right: impl FnOnce() -> Out) -> Out {
    let left = left.as_bool();
    if left == Ok(decides) {
        return Out::bool(decides);
    }
    match (left, right().as_bool()) {
        (_, Ok(r)) if r == decides => Out::bool(decides),
        (Ok(_), Ok(_)) => Out::bool(!decides),
        // A fact first: giving it a value may decide without the part outside the model.
        (Err(Some(a)), Err(Some(b))) => Out::Open(a.or(b)),
        (Err(Some(on)), _) | (_, Err(Some(on))) => Out::Open(on),
        _ => Out::Err,
    }
}

/// An operator that needs both operands; `f` is `None` for an error.
fn strict(a: Out, b: Out, f: impl FnOnce(&V, &V) -> Option<V>) -> Out {
    match (a, b) {
        (Out::Err, _) | (_, Out::Err) => Out::Err,
        (Out::Open(a), Out::Open(b)) => Out::Open(a.or(b)),
        (Out::Open(on), _) | (_, Out::Open(on)) => Out::Open(on),
        (Out::Val(a), Out::Val(b)) => f(&a, &b).map_or(Out::Err, Out::Val),
    }
}

fn equal(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Null, V::Null) => true,
        (V::Bool(a), V::Bool(b)) => a == b,
        (V::Str(a), V::Str(b)) => a == b,
        _ => numbers(a, b).flatten() == Some(Ordering::Equal),
    }
}

/// `None` for an error: values of types that have no order between them.
fn compare(op: Cmp, a: &V, b: &V) -> Option<V> {
    let holds = |o: Option<Ordering>| match op {
        Cmp::Lt => o == Some(Ordering::Less),
        Cmp::Le => matches!(o, Some(Ordering::Less | Ordering::Equal)),
        Cmp::Gt => o == Some(Ordering::Greater),
        _ => matches!(o, Some(Ordering::Greater | Ordering::Equal)),
    };
    Some(V::Bool(match op {
        Cmp::Eq => equal(a, b),
        Cmp::Ne => !equal(a, b),
        _ => holds(match (a, b) {
            (V::Bool(a), V::Bool(b)) => Some(a.cmp(b)),
            (V::Str(a), V::Str(b)) => Some(a.cmp(b)),
            _ => numbers(a, b)?,
        }),
    }))
}

/// How two numbers of any types order: `None` when one is not a number, `Some(None)` with a NaN.
fn numbers(a: &V, b: &V) -> Option<Option<Ordering>> {
    if let (Some(a), Some(b)) = (integer(a), integer(b)) {
        return Some(Some(a.cmp(&b)));
    }
    Some(float(a)?.partial_cmp(&float(b)?))
}

pub(crate) fn integer(v: &V) -> Option<i128> {
    match v {
        V::Int(n) => Some((*n).into()),
        V::Uint(n) => Some((*n).into()),
        _ => None,
    }
}

fn float(v: &V) -> Option<f64> {
    match v {
        V::Int(n) => Some(*n as f64),
        V::Uint(n) => Some(*n as f64),
        V::Double(f) => Some(*f),
        _ => None,
    }
}

/// `None` for an error: operands of different types, overflow, a zero divisor.
fn math(op: Math, a: &V, b: &V) -> Option<V> {
    match (a, b) {
        (V::Int(a), V::Int(b)) => match op {
            Math::Add => a.checked_add(*b),
            Math::Sub => a.checked_sub(*b),
            Math::Mul => a.checked_mul(*b),
            Math::Div => a.checked_div(*b),
            Math::Rem => a.checked_rem(*b),
        }
        .map(V::Int),
        (V::Uint(a), V::Uint(b)) => match op {
            Math::Add => a.checked_add(*b),
            Math::Sub => a.checked_sub(*b),
            Math::Mul => a.checked_mul(*b),
            Math::Div => a.checked_div(*b),
            Math::Rem => a.checked_rem(*b),
        }
        .map(V::Uint),
        (V::Double(a), V::Double(b)) => match op {
            Math::Add => Some(a + b),
            Math::Sub => Some(a - b),
            Math::Mul => Some(a * b),
            Math::Div => Some(a / b),
            Math::Rem => None,
        }
        .map(V::Double),
        _ => None,
    }
}
