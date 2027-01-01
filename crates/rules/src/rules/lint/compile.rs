//! From a checked match expression to the reference model: names become facts, and for each fact
//! the literals it is compared with are kept, because they are what splits its values into classes
//! (`search.rs`). What the model does not cover becomes [`Ir::Open`], with a word on why.

use std::collections::BTreeMap;

use cel::IdedExpr;
use cel::common::ast::{CallExpr, Expr, LiteralValue, SelectExpr, operators};

use super::model::{Cmp, Ir, Math, Out, V, eval, integer};
use super::schema::{Kind, Schema, Shape};

/// Integers up to here are exact as doubles.
const EXACT: f64 = 9_007_199_254_740_992.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// The value at the path.
    Value,
    /// Whether the value at the path is not null.
    Present,
    /// Whether the map at the path has this key.
    Key(String),
    /// The map's value under this key.
    KeyValue(String),
    /// Whether the list at the path has this string.
    Member(String),
    /// How many elements the list at the path has.
    Size,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fact {
    /// The fact as CEL.
    pub name: String,
    pub path: Vec<String>,
    pub slot: Slot,
    pub kind: Kind,
    /// The least and greatest value of an integer fact.
    pub range: (i128, i128),
}

/// The literals one fact is compared with.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Bounds {
    pub ints: Vec<i128>,
    pub doubles: Vec<f64>,
    pub strings: Vec<String>,
    pub prefixes: Vec<String>,
}

/// A construct outside the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gap {
    pub construct: String,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Compiled {
    pub ir: Ir,
    pub bounds: BTreeMap<usize, Bounds>,
    pub gaps: Vec<Gap>,
    /// Parts that are an error for every snapshot, in words.
    pub errors: Vec<String>,
}

/// `facts` is shared by the rules of one schema, so a fact has one number in all of them.
pub(crate) fn compile(e: &IdedExpr, schema: &Schema, facts: &mut Vec<Fact>) -> Compiled {
    let mut c = Compiler { schema, facts, bounds: BTreeMap::new(), gaps: Vec::new(), errors: Vec::new() };
    let ir = c.expr(e);
    Compiled { ir, bounds: c.bounds, gaps: c.gaps, errors: c.errors }
}

struct Compiler<'a> {
    schema: &'a Schema,
    facts: &'a mut Vec<Fact>,
    bounds: BTreeMap<usize, Bounds>,
    gaps: Vec<Gap>,
    errors: Vec<String>,
}

/// What a name, field selection or constant index refers to. Reading it is an error unless every
/// fact of `guards` holds.
enum Place<'a> {
    At {
        shape: &'a Shape,
        path: Vec<String>,
        guards: Vec<usize>,
    },
    /// The value under a key of a string map.
    Key {
        path: Vec<String>,
        key: String,
        guards: Vec<usize>,
    },
    Error,
    Open,
}

impl<'a> Compiler<'a> {
    fn expr(&mut self, e: &IdedExpr) -> Ir {
        match &e.expr {
            Expr::Literal(l) => {
                literal(l).map_or_else(|| self.gap("a bytes literal", "only numbers, strings, booleans and null are"), Ir::Const)
            }
            Expr::Select(s) if s.test => self.has(s),
            Expr::Ident(_) | Expr::Select(_) => {
                let place = self.place(e);
                self.read(place)
            }
            Expr::Call(c) => self.call(c),
            Expr::Comprehension(_) => {
                self.gap("a list macro (all, exists, exists_one, filter, map)", "lists of any length are not modelled")
            }
            _ => self.gap("a list, map or message literal", "only a list on the right of `in` is modelled"),
        }
    }

    fn gap(&mut self, construct: &str, reason: &str) -> Ir {
        let gap = Gap { construct: construct.to_string(), reason: reason.to_string() };
        if !self.gaps.contains(&gap) {
            self.gaps.push(gap);
        }
        Ir::Open
    }

    fn error(&mut self, why: String) -> Ir {
        if !self.errors.contains(&why) {
            self.errors.push(why);
        }
        Ir::Error
    }

    fn fact(&mut self, path: &[String], slot: Slot, kind: Kind) -> usize {
        let p = path.join(".");
        let name = match &slot {
            Slot::Value => p,
            Slot::Present => format!("{p} != null"),
            Slot::Key(k) | Slot::Member(k) => format!("{k:?} in {p}"),
            Slot::KeyValue(k) => format!("{p}[{k:?}]"),
            Slot::Size => format!("size({p})"),
        };
        if let Some(n) = self.facts.iter().position(|f| f.name == name) {
            return n;
        }
        let range = range(&name, kind, &self.schema.for_each);
        self.facts.push(Fact { name, path: path.to_vec(), slot, kind, range });
        self.facts.len() - 1
    }

    // Names.

    fn place(&mut self, e: &IdedExpr) -> Place<'a> {
        match &e.expr {
            Expr::Ident(name) => self.root(name),
            Expr::Select(s) if !s.test => {
                let of = self.place(&s.operand);
                self.field(of, &s.field)
            }
            Expr::Call(c) if c.func_name == operators::INDEX && c.args.len() == 2 => match self.expr(&c.args[1]) {
                Ir::Const(V::Str(key)) => {
                    let of = self.place(&c.args[0]);
                    self.field(of, &key)
                }
                _ => self.open_place("an index that is not a string literal", "which element it reads depends on the list"),
            },
            _ => self.open_place("a field of a computed value", "only fields of facts are modelled"),
        }
    }

    fn open_place(&mut self, construct: &str, reason: &str) -> Place<'a> {
        self.gap(construct, reason);
        Place::Open
    }

    fn error_place(&mut self, why: String) -> Place<'a> {
        self.error(why);
        Place::Error
    }

    fn root(&mut self, name: &str) -> Place<'a> {
        let schema = self.schema;
        let shape = if name == "item" { schema.item.as_ref() } else { schema.vars.get(name) };
        match shape {
            Some(Shape::Opaque) => self.error_place(format!("a match cannot read `{name}`")),
            Some(shape) => Place::At { shape, path: vec![name.to_string()], guards: Vec::new() },
            None if name == "item" => self.error_place("`item` needs a for_each".into()),
            None => self.open_place(&format!("the name `{name}`"), "it is not a fact"),
        }
    }

    /// A nullable shape's inner one, with the guard that it is not null.
    fn not_null(&mut self, shape: &'a Shape, path: &[String], mut guards: Vec<usize>) -> (&'a Shape, Vec<usize>) {
        let Shape::Nullable(inner) = shape else { return (shape, guards) };
        guards.push(self.fact(path, Slot::Present, Kind::Bool));
        (inner, guards)
    }

    fn field(&mut self, of: Place<'a>, field: &str) -> Place<'a> {
        let (shape, mut path, guards) = match of {
            Place::At { shape, path, guards } => (shape, path, guards),
            Place::Key { .. } => return self.open_place("a field of a string", "a string has no fields"),
            other => return other,
        };
        let (shape, guards) = self.not_null(shape, &path, guards);
        match shape {
            Shape::Record(fields) => match fields.get(field) {
                Some(shape) => {
                    path.push(field.to_string());
                    Place::At { shape, path, guards }
                }
                None => self.error_place(format!("`{}` has no field `{field}`", path.join("."))),
            },
            Shape::StrMap => Place::Key { path, key: field.to_string(), guards },
            _ => self.open_place(&format!("a field of `{}`", path.join(".")), "it is not a map the lint models"),
        }
    }

    fn read(&mut self, place: Place<'a>) -> Ir {
        match place {
            Place::Error => Ir::Error,
            Place::Open => Ir::Open,
            Place::Key { path, key, mut guards } => {
                guards.push(self.fact(&path, Slot::Key(key.clone()), Kind::Bool));
                let value = self.fact(&path, Slot::KeyValue(key), Kind::Str);
                guarded(&guards, Ir::Fact(value))
            }
            Place::At { shape, path, guards } => {
                let value = match shape {
                    Shape::Nullable(inner) => {
                        let present = self.fact(&path, Slot::Present, Kind::Bool);
                        let inner = self.value(inner, &path);
                        Ir::When(present, Box::new(inner), Box::new(Ir::Const(V::Null)))
                    }
                    _ => self.value(shape, &path),
                };
                guarded(&guards, value)
            }
        }
    }

    fn value(&mut self, shape: &Shape, path: &[String]) -> Ir {
        match shape {
            Shape::Scalar(kind) => Ir::Fact(self.fact(path, Slot::Value, *kind)),
            Shape::Unmodelled | Shape::Nullable(_) => self.gap(&format!("`{}`", path.join(".")), "its possible values are not modelled"),
            _ => Ir::Const(V::Composite),
        }
    }

    fn has(&mut self, s: &SelectExpr) -> Ir {
        let of = self.place(&s.operand);
        let (shape, path, guards) = match of {
            Place::At { shape, path, guards } => (shape, path, guards),
            Place::Error => return Ir::Error,
            _ => return self.gap("has() on a value that is not a map", "only fields of facts are modelled"),
        };
        let (shape, guards) = self.not_null(shape, &path, guards);
        self.contains(shape, &path, &guards, &s.field)
    }

    /// Whether the map or list at `path` has `key`.
    fn contains(&mut self, shape: &Shape, path: &[String], guards: &[usize], key: &str) -> Ir {
        let found = match shape {
            Shape::Record(fields) => Ir::Const(V::Bool(fields.contains_key(key))),
            Shape::StrMap => Ir::Fact(self.fact(path, Slot::Key(key.to_string()), Kind::Bool)),
            _ => return self.gap(&format!("a key test on `{}`", path.join(".")), "it is not a map the lint models"),
        };
        guarded(guards, found)
    }

    // Operators.

    fn call(&mut self, c: &CallExpr) -> Ir {
        let args = c.args.as_slice();
        match (c.func_name.as_str(), args) {
            (operators::LOGICAL_NOT, [a]) => Ir::Not(Box::new(self.expr(a))),
            (operators::LOGICAL_AND, [a, b]) => Ir::And(Box::new(self.expr(a)), Box::new(self.expr(b))),
            (operators::LOGICAL_OR, [a, b]) => Ir::Or(Box::new(self.expr(a)), Box::new(self.expr(b))),
            (operators::CONDITIONAL, [c, a, b]) => Ir::Cond(Box::new(self.expr(c)), Box::new(self.expr(a)), Box::new(self.expr(b))),
            (operators::INDEX, [list, key]) => {
                let place = self.place(&IdedExpr {
                    id: 0,
                    expr: Expr::Call(CallExpr { func_name: c.func_name.clone(), target: None, args: vec![list.clone(), key.clone()] }),
                });
                self.read(place)
            }
            (operators::IN, [a, list]) => self.within(a, list),
            (operators::NEGATE, [a]) => self.negate(a),
            ("size", []) => c.target.as_deref().map_or(Ir::Open, |list| self.size(list)),
            ("size", [list]) if c.target.is_none() => self.size(list),
            ("startsWith", [prefix]) => c.target.as_deref().map_or(Ir::Open, |s| self.starts_with(s, prefix)),
            (name, [a, b]) if comparison(name).is_some() => {
                let (a, b) = (self.expr(a), self.expr(b));
                self.compare(comparison(name).unwrap_or(Cmp::Eq), a, b)
            }
            (name, [a, b]) if arithmetic(name).is_some() => {
                let (a, b) = (self.expr(a), self.expr(b));
                self.math(arithmetic(name).unwrap_or(Math::Add), a, b)
            }
            (name, _) => self.gap(&format!("the function {name}()"), "only size() of a list and startsWith() are modelled"),
        }
    }

    fn compare(&mut self, op: Cmp, a: Ir, b: Ir) -> Ir {
        if may_be_composite(&a) && may_be_composite(&b) {
            return self.gap("comparing two maps or lists", "only numbers, strings, booleans and null are compared");
        }
        let modelled = match (&a, &b) {
            (Ir::Error, _) | (_, Ir::Error) => return Ir::Error,
            (Ir::Open, _) | (_, Ir::Open) => return Ir::Open,
            (Ir::Const(c), x) | (x, Ir::Const(c)) => self.admit(x, op, c),
            _ => return self.gap("comparing two facts", "a fact is compared with literals only"),
        };
        if !modelled {
            return self.gap(
                "a comparison outside the fragment",
                "strings are compared with == and != only, and a double with literals up to 2^53",
            );
        }
        fold(Ir::Cmp(op, Box::new(a), Box::new(b)))
    }

    /// Records that `x` is compared with `c`; false when the classes that makes are not modelled.
    fn admit(&mut self, x: &Ir, op: Cmp, c: &V) -> bool {
        match x {
            Ir::When(_, a, b) | Ir::Cond(_, a, b) => self.admit(a, op, c) && self.admit(b, op, c),
            Ir::Fact(n) if self.facts[*n].kind == Kind::Str => self.admit_string(*n, op, c),
            Ir::Fact(n) if self.facts[*n].kind == Kind::Double => self.admit_double(*n, c),
            Ir::Fact(n) if self.facts[*n].kind == Kind::Bool => true,
            Ir::Fact(_) | Ir::Math(..) => self.admit_integer(x, c),
            _ => true,
        }
    }

    fn admit_string(&mut self, fact: usize, op: Cmp, c: &V) -> bool {
        let V::Str(s) = c else { return true };
        self.bounds.entry(fact).or_default().strings.push(s.clone());
        matches!(op, Cmp::Eq | Cmp::Ne)
    }

    fn admit_double(&mut self, fact: usize, c: &V) -> bool {
        let bound = match (c, integer(c)) {
            (V::Double(f), _) if f.is_finite() => *f,
            (V::Double(_), _) => return false,
            (_, Some(n)) if (n as f64).abs() <= EXACT => n as f64,
            (_, n) => return n.is_none(),
        };
        self.bounds.entry(fact).or_default().doubles.push(bound);
        true
    }

    fn admit_integer(&mut self, x: &Ir, c: &V) -> bool {
        let Some(line) = self.line(x) else { return false };
        let at: Vec<i128> = match (c, integer(c)) {
            (V::Double(f), _) if f.abs() < EXACT => vec![f.floor() as i128, f.ceil() as i128],
            (V::Double(_), _) => return false,
            (_, Some(n)) => vec![n],
            _ => Vec::new(),
        };
        let bounds = &mut self.bounds.entry(line.fact).or_default().ints;
        bounds.extend(at.into_iter().map(|t| line.solve(t)));
        bounds.extend(line.overflows);
        true
    }

    /// `x` as `sign * fact + offset`.
    fn line(&self, x: &Ir) -> Option<Line> {
        match x {
            Ir::Fact(n) => match self.facts[*n].kind {
                Kind::Int => Some(Line { fact: *n, sign: 1, offset: 0, limits: (i64::MIN.into(), i64::MAX.into()), overflows: Vec::new() }),
                Kind::Uint => Some(Line { fact: *n, sign: 1, offset: 0, limits: (0, u64::MAX.into()), overflows: Vec::new() }),
                _ => None,
            },
            Ir::When(_, a, b) if **b == Ir::Error => self.line(a),
            Ir::Math(op, a, b) => match (op, a.as_ref(), b.as_ref()) {
                (Math::Add, Ir::Const(k), x) | (Math::Add, x, Ir::Const(k)) => Some(self.line(x)?.then(1, integer(k)?)),
                (Math::Sub, x, Ir::Const(k)) => Some(self.line(x)?.then(1, -integer(k)?)),
                (Math::Sub, Ir::Const(k), x) => Some(self.line(x)?.then(-1, integer(k)?)),
                _ => None,
            },
            _ => None,
        }
    }

    fn math(&mut self, op: Math, a: Ir, b: Ir) -> Ir {
        match (&a, &b) {
            (Ir::Error, _) | (_, Ir::Error) => return Ir::Error,
            (Ir::Open, _) | (_, Ir::Open) => return Ir::Open,
            (Ir::Const(_), Ir::Const(_)) => return fold(Ir::Math(op, Box::new(a), Box::new(b))),
            _ => {}
        }
        if let (Some(x), Some(y)) = (self.number(&a), self.number(&b))
            && x != y
        {
            return self.error(format!("arithmetic on {} and {} is an error: convert one with double()", type_name(x), type_name(y)));
        }
        let ir = Ir::Math(op, Box::new(a), Box::new(b));
        if self.line(&ir).is_some() {
            return ir;
        }
        self.gap("arithmetic other than an integer fact + or - a literal", "its results are not modelled")
    }

    /// The type of `x` if it is a number whenever it has a value.
    fn number(&self, x: &Ir) -> Option<Kind> {
        match x {
            Ir::Const(V::Int(_)) => Some(Kind::Int),
            Ir::Const(V::Uint(_)) => Some(Kind::Uint),
            Ir::Const(V::Double(_)) => Some(Kind::Double),
            Ir::Fact(n) => Some(self.facts[*n].kind).filter(|k| matches!(k, Kind::Int | Kind::Uint | Kind::Double)),
            Ir::When(_, a, b) if **b == Ir::Error => self.number(a),
            Ir::Math(_, a, _) => self.number(a),
            _ => None,
        }
    }

    fn negate(&mut self, a: &IdedExpr) -> Ir {
        match self.expr(a) {
            Ir::Const(V::Int(n)) => n.checked_neg().map_or(Ir::Error, |n| Ir::Const(V::Int(n))),
            Ir::Const(V::Double(f)) => Ir::Const(V::Double(-f)),
            Ir::Error => Ir::Error,
            Ir::Open => Ir::Open,
            _ => self.gap("negating a fact", "its results are not modelled"),
        }
    }

    fn within(&mut self, a: &IdedExpr, list: &IdedExpr) -> Ir {
        let a = self.expr(a);
        if let Expr::List(list) = &list.expr {
            return self.within_literals(a, &list.elements);
        }
        let key = match a {
            Ir::Const(V::Str(key)) => key,
            Ir::Const(_) => return self.gap("`in` with a left side that is not a string", "only a string is looked for in a fact"),
            _ => return self.gap("`in` with a computed left side", "only a literal is looked for in a fact"),
        };
        let (shape, path, guards) = match self.place(list) {
            Place::At { shape, path, guards } => (shape, path, guards),
            Place::Error => return Ir::Error,
            _ => return self.gap("`in` on a value that is not a list or map", "only facts are modelled"),
        };
        let (shape, guards) = self.not_null(shape, &path, guards);
        if *shape == Shape::StrList {
            return guarded(&guards, Ir::Fact(self.fact(&path, Slot::Member(key), Kind::Bool)));
        }
        self.contains(shape, &path, &guards, &key)
    }

    fn within_literals(&mut self, a: Ir, elements: &[IdedExpr]) -> Ir {
        let mut list = Vec::new();
        for e in elements {
            match self.expr(e) {
                Ir::Const(v) if v != V::Composite => list.push(v),
                Ir::Error => return Ir::Error,
                _ => return self.gap("`in` with a list that is not all literals", "its elements are not known"),
            }
        }
        if matches!(a, Ir::Error | Ir::Open) {
            return a;
        }
        if !list.iter().all(|v| self.admit(&a, Cmp::Eq, v)) {
            return self.gap("a comparison outside the fragment", "a double is compared with literals up to 2^53");
        }
        fold(Ir::In(Box::new(a), list))
    }

    fn size(&mut self, list: &IdedExpr) -> Ir {
        let (shape, path, guards) = match self.place(list) {
            Place::At { shape, path, guards } => (shape, path, guards),
            Place::Error => return Ir::Error,
            Place::Key { path, key, .. } => {
                return self.gap(&format!("the size of `{}[{key:?}]`", path.join(".")), "only a list's size is modelled");
            }
            // `place` has named the gap.
            Place::Open => return Ir::Open,
        };
        let (shape, guards) = self.not_null(shape, &path, guards);
        match shape {
            Shape::List | Shape::StrList => guarded(&guards, Ir::Fact(self.fact(&path, Slot::Size, Kind::Int))),
            _ => self.gap(&format!("the size of `{}`", path.join(".")), "only a list's size is modelled"),
        }
    }

    fn starts_with(&mut self, s: &IdedExpr, prefix: &IdedExpr) -> Ir {
        let s = self.expr(s);
        let Ir::Const(V::Str(prefix)) = self.expr(prefix) else {
            return self.gap("startsWith() with a computed prefix", "only a literal prefix is modelled");
        };
        if !self.admit_prefix(&s, &prefix) {
            return self.gap("startsWith() on a computed value", "only a fact's prefix is modelled");
        }
        fold(Ir::StartsWith(Box::new(s), prefix))
    }

    fn admit_prefix(&mut self, x: &Ir, prefix: &str) -> bool {
        match x {
            Ir::When(_, a, b) => self.admit_prefix(a, prefix) && self.admit_prefix(b, prefix),
            Ir::Fact(n) => {
                self.bounds.entry(*n).or_default().prefixes.push(prefix.to_string());
                true
            }
            _ => matches!(x, Ir::Const(_) | Ir::Error | Ir::Open),
        }
    }
}

/// An integer expression `sign * fact + offset`, and the fact's values around which computing it
/// starts to overflow.
struct Line {
    fact: usize,
    sign: i128,
    offset: i128,
    limits: (i128, i128),
    overflows: Vec<i128>,
}

impl Line {
    /// `sign * self + offset`.
    fn then(mut self, sign: i128, offset: i128) -> Line {
        self.sign *= sign;
        self.offset = self.offset * sign + offset;
        let edges = [self.solve(self.limits.0), self.solve(self.limits.1)];
        self.overflows.extend(edges);
        self
    }

    /// The fact's value at which the line is `t`.
    fn solve(&self, t: i128) -> i128 {
        self.sign * (t - self.offset)
    }
}

fn literal(l: &LiteralValue) -> Option<V> {
    Some(match l {
        LiteralValue::Boolean(b) => V::Bool(*b.inner()),
        LiteralValue::Double(f) => V::Double(*f.inner()),
        LiteralValue::Int(n) => V::Int(*n.inner()),
        LiteralValue::UInt(n) => V::Uint(*n.inner()),
        LiteralValue::String(s) => V::Str(s.inner().to_string()),
        LiteralValue::Null => V::Null,
        LiteralValue::Bytes(_) => return None,
    })
}

fn comparison(name: &str) -> Option<Cmp> {
    Some(match name {
        operators::EQUALS => Cmp::Eq,
        operators::NOT_EQUALS => Cmp::Ne,
        operators::LESS => Cmp::Lt,
        operators::LESS_EQUALS => Cmp::Le,
        operators::GREATER => Cmp::Gt,
        operators::GREATER_EQUALS => Cmp::Ge,
        _ => return None,
    })
}

fn arithmetic(name: &str) -> Option<Math> {
    Some(match name {
        operators::ADD => Math::Add,
        operators::SUBSTRACT => Math::Sub,
        operators::MULTIPLY => Math::Mul,
        operators::DIVIDE => Math::Div,
        operators::MODULO => Math::Rem,
        _ => return None,
    })
}

fn type_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool => "bool",
        Kind::Int => "int",
        Kind::Uint => "uint",
        Kind::Double => "double",
        Kind::Str => "string",
    }
}

fn guarded(guards: &[usize], ir: Ir) -> Ir {
    guards.iter().rev().fold(ir, |ir, g| Ir::When(*g, Box::new(ir), Box::new(Ir::Error)))
}

fn may_be_composite(ir: &Ir) -> bool {
    match ir {
        Ir::Const(V::Composite) => true,
        Ir::When(_, a, b) | Ir::Cond(_, a, b) => may_be_composite(a) || may_be_composite(b),
        _ => false,
    }
}

/// `ir` as a constant when it reads no fact.
fn fold(ir: Ir) -> Ir {
    let constant = match &ir {
        Ir::Cmp(_, a, b) | Ir::Math(_, a, b) => matches!((a.as_ref(), b.as_ref()), (Ir::Const(_), Ir::Const(_))),
        Ir::In(a, _) | Ir::StartsWith(a, _) => matches!(a.as_ref(), Ir::Const(_)),
        _ => false,
    };
    match constant.then(|| eval(&ir, &[])) {
        Some(Out::Val(v)) => Ir::Const(v),
        Some(Out::Err) => Ir::Error,
        _ => ir,
    }
}

/// The values an integer fact can have. Only what the projection guarantees narrows its type:
/// lengths, tracker counts, and whole MiB of a byte count.
fn range(name: &str, kind: Kind, for_each: &str) -> (i128, i128) {
    let count = name.starts_with("size(") || name == "item.history.sample_count" || name.starts_with("item.trackers.");
    match kind {
        // A rule with an item has at least that one in its collection.
        Kind::Int if name.strip_prefix("size(").and_then(|n| n.strip_suffix(')')) == Some(for_each) => (1, i64::MAX.into()),
        Kind::Int if count => (0, i64::MAX.into()),
        Kind::Uint if name == "host.ram_mb" => (0, i128::from(u64::MAX) / 1024 / 1024),
        Kind::Uint => (0, u64::MAX.into()),
        _ => (i64::MIN.into(), i64::MAX.into()),
    }
}
