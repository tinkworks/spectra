//! Directed graphs over names: what is reachable, which nodes lie on cycles, and one short cycle.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Each node's successors. A successor need not be a key.
pub type Edges<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

/// Everything `roots` reach through `next`, themselves included.
pub fn reach<'a>(roots: impl IntoIterator<Item = &'a str>, mut next: impl FnMut(&'a str) -> Vec<&'a str>) -> BTreeSet<&'a str> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<&str> = roots.into_iter().collect();
    while let Some(node) = todo.pop() {
        if seen.insert(node) {
            todo.extend(next(node));
        }
    }
    seen
}

fn successors<'a>(edges: &Edges<'a>, node: &str) -> Vec<&'a str> {
    edges.get(node).into_iter().flatten().copied().collect()
}

/// The edges between nodes of `within` only.
pub fn restrict<'a>(edges: &Edges<'a>, within: &BTreeSet<&'a str>) -> Edges<'a> {
    edges.iter().filter(|(from, _)| within.contains(*from)).map(|(from, to)| (*from, to & within)).collect()
}

/// The strongly connected components that hold a cycle, by their smallest name (Kosaraju).
pub fn cyclic_groups<'a>(edges: &Edges<'a>) -> Vec<BTreeSet<&'a str>> {
    let mut reversed: Edges<'a> = BTreeMap::new();
    for (from, to) in edges {
        for t in to {
            reversed.entry(t).or_default().insert(from);
        }
    }
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut groups = Vec::new();
    for root in finish_order(edges).into_iter().rev() {
        if placed.contains(root) {
            continue;
        }
        let group = reach([root], |n| successors(&reversed, n).into_iter().filter(|p| !placed.contains(p)).collect());
        placed.extend(&group);
        if group.len() > 1 || edges.get(root).is_some_and(|to| to.contains(root)) {
            groups.push(group);
        }
    }
    groups.sort();
    groups
}

/// The nodes in the order a depth-first search leaves them, without recursion.
fn finish_order<'a>(edges: &Edges<'a>) -> Vec<&'a str> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut order = Vec::new();
    for root in edges.keys() {
        let mut stack = vec![(*root, false)];
        while let Some((node, left)) = stack.pop() {
            if left {
                order.push(node);
            } else if seen.insert(node) {
                stack.push((node, true));
                stack.extend(successors(edges, node).into_iter().map(|n| (n, false)));
            }
        }
    }
    order
}

/// A shortest cycle through the smallest name in `group` (a component from [`cyclic_groups`]):
/// each node has an edge to the next, and the last is the first again.
pub fn shortest_cycle<'a>(edges: &Edges<'a>, group: &BTreeSet<&'a str>) -> Vec<&'a str> {
    let Some(start) = group.first().copied() else { return Vec::new() };
    let mut came_from: BTreeMap<&str, &str> = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        for next in successors(edges, node).into_iter().filter(|n| group.contains(n)) {
            if next == start {
                return walk_back(&came_from, start, node);
            }
            if !came_from.contains_key(next) {
                came_from.insert(next, node);
                queue.push_back(next);
            }
        }
    }
    Vec::new()
}

fn walk_back<'a>(came_from: &BTreeMap<&'a str, &'a str>, start: &'a str, last: &'a str) -> Vec<&'a str> {
    let mut path = vec![start, last];
    let mut node = last;
    while node != start {
        let Some(previous) = came_from.get(node) else { break };
        node = previous;
        path.push(node);
    }
    path.reverse();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(list: &[(&'static str, &'static str)]) -> Edges<'static> {
        let mut out = Edges::new();
        for (a, b) in list {
            out.entry(a).or_default().insert(b);
        }
        out
    }

    #[test]
    fn a_graph_without_cycles_has_no_groups() {
        assert!(cyclic_groups(&edges(&[("a", "b"), ("b", "c"), ("a", "c")])).is_empty());
        assert!(cyclic_groups(&Edges::new()).is_empty());
    }

    #[test]
    fn each_cycle_is_one_group_with_its_shortest_path() {
        let e = edges(&[("a", "b"), ("b", "c"), ("c", "a"), ("b", "a"), ("x", "a"), ("y", "z"), ("z", "y"), ("s", "s")]);
        let groups = cyclic_groups(&e);
        let names: Vec<Vec<&str>> = groups.iter().map(|g| g.iter().copied().collect()).collect();
        assert_eq!(names, [vec!["a", "b", "c"], vec!["s"], vec!["y", "z"]]);
        assert_eq!(shortest_cycle(&e, &groups[0]), ["a", "b", "a"], "not the longer way through c");
        assert_eq!(shortest_cycle(&e, &groups[1]), ["s", "s"]);
        assert_eq!(shortest_cycle(&edges(&[("a", "b"), ("b", "c"), ("c", "a")]), &groups[0]), ["a", "b", "c", "a"]);
    }

    #[test]
    fn long_chains_do_not_recurse() {
        let names: Vec<String> = (0..50_000).map(|i| format!("{i:06}")).collect();
        let mut e: Edges<'_> = names.windows(2).map(|w| (w[0].as_str(), BTreeSet::from([w[1].as_str()]))).collect();
        assert!(cyclic_groups(&e).is_empty());
        e.insert(&names[49_999], BTreeSet::from([names[0].as_str()]));
        assert_eq!(cyclic_groups(&e).len(), 1);
    }
}
