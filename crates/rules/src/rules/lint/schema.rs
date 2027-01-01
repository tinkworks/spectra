//! What a match can read, as shapes. They are taken from the projection itself
//! ([`snapshot_activation`]) over a snapshot with one of everything, so a fact added there is a fact
//! here too.

use std::collections::BTreeMap;

use spectra_host::process::Info as ProcessInfo;
use spectra_host::toolchain::JdkInstall;
use spectra_jvm::jvm::{ClassStats, GcStats, Info as JvmInfo};
use spectra_macos::detect::Result as App;
use spectra_store::snapshot::Snapshot;

use crate::rules::cel_env::DECLARED;
use crate::rules::data::Data;
use crate::rules::projection::snapshot_activation;
use crate::rules::yaml::collection_items;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Bool,
    Int,
    Uint,
    Double,
    Str,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shape {
    Scalar(Kind),
    /// Null, or the inner shape.
    Nullable(Box<Shape>),
    /// A map that always has exactly these keys.
    Record(BTreeMap<String, Shape>),
    /// A map from any string to a string.
    StrMap,
    StrList,
    List,
    /// A raw struct.
    Opaque,
    /// A value whose possible values the lint does not know.
    Unmodelled,
}

/// What one `for_each` can read, and a sample of it to build witnesses from.
#[derive(Debug)]
pub(crate) struct Schema {
    pub for_each: String,
    pub vars: BTreeMap<String, Shape>,
    pub item: Option<Shape>,
    pub base: BTreeMap<String, Data>,
    pub base_item: Option<Data>,
}

impl Schema {
    /// The schema of a rule file's rule with this `for_each` ("" for a host-level rule).
    pub(crate) fn for_rules(for_each: &str) -> Schema {
        let base = snapshot_activation(&sample());
        let items = if for_each.is_empty() { Vec::new() } else { collection_items(&base, for_each) };
        Schema::new(for_each, base, &items)
    }

    /// `items` are samples of `item`, the fullest one first; a fact that is null in any is nullable.
    pub(crate) fn new(for_each: &str, base: BTreeMap<String, Data>, items: &[Data]) -> Schema {
        let vars = base
            .iter()
            .filter(|(k, _)| DECLARED.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), shape(k, &[v])))
            .collect::<BTreeMap<_, _>>();
        let samples: Vec<&Data> = items.iter().collect();
        let item = (!samples.is_empty()).then(|| shape("item", &samples));
        Schema { for_each: for_each.to_string(), vars, item, base, base_item: items.first().cloned() }
    }
}

fn sample() -> Snapshot {
    let mut s = Snapshot { apps: Some(vec![App::default()]), ..Snapshot::default() };
    s.processes = vec![ProcessInfo::default()];
    let full = JvmInfo { gc: Some(GcStats::default()), classes: Some(ClassStats::default()), ..JvmInfo::default() };
    s.jvms = vec![full, JvmInfo::default()];
    s.toolchains.jdks = vec![JdkInstall::default()];
    s
}

fn shape(path: &str, samples: &[&Data]) -> Shape {
    let present: Vec<&Data> = samples.iter().copied().filter(|d| **d != Data::Null).collect();
    let Some(first) = present.first() else { return Shape::Unmodelled };
    let inner = match first {
        // The embedded tracker list has one version, not any text.
        _ if path.ends_with(".trackers.dataset_version") => Shape::Unmodelled,
        Data::Null => Shape::Unmodelled,
        Data::Bool(_) => Shape::Scalar(Kind::Bool),
        Data::Int(_) | Data::Int64(_) => Shape::Scalar(Kind::Int),
        Data::Uint(_) => Shape::Scalar(Kind::Uint),
        Data::Double(_) => Shape::Scalar(Kind::Double),
        Data::String(_) => Shape::Scalar(Kind::Str),
        Data::List(_, "string") => Shape::StrList,
        Data::List(..) => Shape::List,
        Data::Map(_, "string") => Shape::StrMap,
        Data::Map(fields, _) => Shape::Record(fields.keys().map(|k| (k.clone(), field_shape(path, k, &present))).collect()),
        Data::Opaque(_) => Shape::Opaque,
    };
    if present.len() < samples.len() { Shape::Nullable(Box::new(inner)) } else { inner }
}

fn field_shape(path: &str, key: &str, records: &[&Data]) -> Shape {
    let values: Vec<&Data> = records.iter().filter_map(|d| if let Data::Map(m, _) = d { m.get(key) } else { None }).collect();
    shape(&format!("{path}.{key}"), &values)
}

/// Facts the projection computes from others (left, from any of right). The lint reads facts as
/// independent, so an assignment that sets both sides may describe no real snapshot.
pub(crate) const COMPUTED: [(&str, &[&str]); 10] = [
    ("host.ram_mb", &["host.ram_bytes"]),
    ("item.version_major", &["item.jdk_version"]),
    ("item.max_heap_mb", &["item.vm_args"]),
    ("item.gc_count", &["item.gc != null", "item.gc.ygc", "item.gc.fgc", "item.gc.young_gc_count", "item.gc.full_gc_count"]),
    ("item.gc.full_gc_count", &["item.gc.fgc"]),
    ("item.gc.full_gc_time_s", &["item.gc.fgct"]),
    ("item.gc.young_gc_count", &["item.gc.ygc"]),
    ("item.gc.gct", &["item.gc.ygct", "item.gc.fgct", "item.gc.full_gc_time_s"]),
    ("item.gc.old_gen_used_pct", &["item.gc.ou", "item.gc.oc"]),
    ("item.gc.metaspace_used_pct", &["item.gc.mu", "item.gc.mc"]),
];

/// Whether the facts named `a` and `b` are computed from one another or from the same input.
pub(crate) fn related(a: &str, b: &str) -> bool {
    let computed = |x: &str, y: &str| {
        let sized = |list: &str| y.starts_with('"') && path(y) == list;
        COMPUTED.iter().any(|(fact, from)| *fact == x && from.contains(&y))
            || x.strip_prefix("size(").and_then(|x| x.strip_suffix(')')).is_some_and(sized)
    };
    let (of_a, of_b) = (path(a), path(b));
    let both = |input: fn(&str) -> bool| input(of_a) && input(of_b);
    let trackers = |f: &str| f.starts_with("item.trackers.");
    computed(a, b)
        || computed(b, a)
        || both(|f| f.starts_with("item.history."))
        // Two endpoints are free of each other; the trackers behind them are not.
        || both(|f| f.starts_with("item.trackers.") || f.starts_with("item.network_endpoints")) && (trackers(of_a) || trackers(of_b))
}

/// The path a fact's name is about: the list of a size or a member test, else the name itself.
fn path(name: &str) -> &str {
    let member = || name.strip_prefix('"').and_then(|n| n.rsplit_once(" in ")).map(|(_, of)| of);
    name.strip_prefix("size(").and_then(|n| n.strip_suffix(')')).or_else(member).unwrap_or(name)
}
