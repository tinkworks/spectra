//! A witness as the evaluator's input, so that every claim with one is replayed on the evaluator
//! rules run on before it is reported.

use std::collections::BTreeMap;

use crate::rules::cel_env::{Activation, Match, eval_bool};
use crate::rules::data::Data;

use super::compile::{Fact, Slot};
use super::model::V;
use super::schema::Schema;

/// The longest list a witness is built with.
const MAX_ELEMENTS: i64 = 100_000;

/// Whether `m` fires on the facts `values` sets; `None` when they cannot be built.
pub(crate) fn fires(m: &Match, schema: &Schema, facts: &[Fact], values: &BTreeMap<usize, V>) -> Option<bool> {
    let (vars, item) = build(schema, facts, values)?;
    Some(eval_bool(m, &Activation::new(&vars), item.as_ref()) == Some(true))
}

/// The facts as what a match is evaluated on: the variables and `item`.
pub(crate) fn build(schema: &Schema, facts: &[Fact], values: &BTreeMap<usize, V>) -> Option<(BTreeMap<String, Data>, Option<Data>)> {
    let (mut vars, mut item) = (schema.base.clone(), schema.base_item.clone());
    let mut set: Vec<(&Fact, &V)> = values.iter().map(|(n, v)| (&facts[*n], v)).collect();
    // A map's or list's contents after its size, and null last: it replaces what was set inside.
    set.sort_by_key(|(f, _)| match f.slot {
        Slot::Value | Slot::Size => 0,
        Slot::KeyValue(_) => 1,
        Slot::Key(_) | Slot::Member(_) => 2,
        Slot::Present => 3,
    });
    for (fact, v) in set {
        let (root, rest) = fact.path.split_first()?;
        let root = if root == "item" { item.as_mut()? } else { vars.get_mut(root)? };
        let at = rest.iter().try_fold(root, |d, key| if let Data::Map(m, _) = d { m.get_mut(key) } else { None })?;
        place(at, &fact.slot, v)?;
    }
    Some((vars, item))
}

fn place(at: &mut Data, slot: &Slot, v: &V) -> Option<()> {
    match (slot, v, &mut *at) {
        (Slot::Value, v, _) => *at = data(v)?,
        (Slot::Present, V::Bool(false), _) => *at = Data::Null,
        (Slot::KeyValue(k), v, Data::Map(m, _)) => {
            m.insert(k.clone(), data(v)?);
        }
        (Slot::Key(k), V::Bool(true), Data::Map(m, _)) => {
            m.entry(k.clone()).or_insert_with(|| Data::str(""));
        }
        (Slot::Key(k), V::Bool(false), Data::Map(m, _)) => {
            m.remove(k);
        }
        (Slot::Member(s), V::Bool(true), Data::List(items, _)) => items.push(Data::str(s)),
        (Slot::Size, V::Int(n), Data::List(items, _)) => {
            let len = usize::try_from(*n).ok().filter(|_| *n <= MAX_ELEMENTS)?;
            items.resize(len, Data::Null);
        }
        _ => {}
    }
    Some(())
}

fn data(v: &V) -> Option<Data> {
    Some(match v {
        V::Null => Data::Null,
        V::Bool(b) => Data::Bool(*b),
        V::Int(n) => Data::Int(*n),
        V::Uint(n) => Data::Uint(*n),
        V::Double(f) => Data::Double(*f),
        V::Str(s) => Data::String(s.clone()),
        V::Composite => return None,
    })
}
