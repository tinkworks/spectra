//! An alert's useful-or-noise mark: the migration that adds it to a database with alerts, set,
//! change, clear, filter, the sample window export reads, and what pruning keeps.

use super::{TempDir, fake_clock, open_test_db_with, t};
use crate::store::{
    ALERT_WINDOW_AFTER_NANOS, ALERT_WINDOW_BEFORE_NANOS, AlertMarkRow, AlertRow, Db, Error, MARK_NOTE_MAX, Options, from_unix_nano,
    unix_nano,
};

/// The alerts table and an alert as the build before marks wrote them.
const PRE_MARK_ALERTS: &[&str] = &[
    "CREATE TABLE alerts (id TEXT PRIMARY KEY, key TEXT NOT NULL, severity TEXT NOT NULL, title TEXT NOT NULL,
        detail TEXT NOT NULL, state TEXT NOT NULL, fired_at_nano INTEGER NOT NULL, resolved_at_nano INTEGER, acked_at_nano INTEGER)",
    "INSERT INTO alerts VALUES ('old-1','load.high','warning','High load','load 9.0',  'resolved',1000,2000,1500)",
    "INSERT INTO alerts VALUES ('old-2','disk.low', 'critical','Low disk', '4 GB free','firing',  3000,NULL,NULL)",
];

/// What the build before marks runs against the table: its upsert, select and ack.
const PRE_MARK_STATEMENTS: &[&str] = &[
    "INSERT INTO alerts(id,key,severity,title,detail,state,fired_at_nano,resolved_at_nano,acked_at_nano) VALUES('old-3','load.high','warning','t','d','firing',4000,NULL,NULL) ON CONFLICT(id) DO UPDATE SET severity=excluded.severity,title=excluded.title,detail=excluded.detail,state=excluded.state,resolved_at_nano=excluded.resolved_at_nano,acked_at_nano=excluded.acked_at_nano",
    "INSERT INTO alerts(id,key,severity,title,detail,state,fired_at_nano,resolved_at_nano,acked_at_nano) VALUES('old-1','load.high','warning','High load','load 9.5','resolved',1000,2000,1500) ON CONFLICT(id) DO UPDATE SET severity=excluded.severity,title=excluded.title,detail=excluded.detail,state=excluded.state,resolved_at_nano=excluded.resolved_at_nano,acked_at_nano=excluded.acked_at_nano",
    "UPDATE alerts SET acked_at_nano=5000 WHERE id='old-2'",
];

fn legacy(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.path().join("pre-mark.db");
    let raw = rusqlite::Connection::open(&path).expect("raw");
    for s in PRE_MARK_ALERTS {
        raw.execute_batch(s).unwrap_or_else(|e| panic!("legacy setup {s}: {e}"));
    }
    path
}

fn mark(label: &str, by: &str, at: &str, note: &str) -> AlertMarkRow {
    AlertMarkRow { label: label.into(), by: by.into(), at: t(at), note: note.into() }
}

fn ids(rows: &[AlertRow]) -> Vec<&str> {
    rows.iter().map(|r| r.id.as_str()).collect()
}

#[test]
fn migration_adds_marks_to_a_table_with_alerts_and_the_previous_build_still_works() {
    let dir = TempDir::new();
    let path = legacy(&dir);
    let db = Db::open(&path).expect("open pre-mark database");
    let all = db.list_alerts("all", 0).expect("list");
    assert_eq!(ids(&all), ["old-2", "old-1"]);
    assert!(all.iter().all(|a| a.mark.is_none()), "{all:?}");
    assert_eq!(all[1].acked_at, Some(from_unix_nano(1500)));

    db.mark_alert("old-1", Some(&mark("noise", "cli", "2026-12-20T10:00:00Z", "build"))).expect("mark");
    drop(db);
    Db::open(&path).expect("reopening a migrated database is a no-op");

    // The previous build names only its own columns: its writes and reads work and keep the mark.
    let raw = rusqlite::Connection::open(&path).expect("raw");
    for s in PRE_MARK_STATEMENTS {
        raw.execute_batch(s).unwrap_or_else(|e| panic!("previous build's {s}: {e}"));
    }
    let acked: Vec<String> = raw
        .prepare("SELECT id,key,severity,title,detail,state,fired_at_nano,resolved_at_nano,acked_at_nano FROM alerts WHERE acked_at_nano IS NOT NULL ORDER BY id")
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect())
        .expect("previous build's select");
    assert_eq!(acked, ["old-1", "old-2"]);
    drop(raw);
    let db = Db::open(&path).expect("open again");
    let old1 = db.list_alerts_marked("all", "noise", 0).expect("noise");
    assert_eq!(ids(&old1), ["old-1"]);
    assert_eq!(old1[0].detail, "load 9.5", "the previous build's upsert landed");
    assert_eq!(old1[0].mark, Some(mark("noise", "cli", "2026-12-20T10:00:00Z", "build")), "and left the mark");
}

#[test]
fn a_mark_is_set_changed_cleared_and_filtered() {
    let db = open_test_db_with(Options::default());
    for (id, fired) in [("a", 1_000), ("b", 2_000), ("c", 3_000)] {
        db.upsert_alert(&AlertRow {
            id: id.into(),
            key: "load.high".into(),
            state: "firing".into(),
            fired_at: from_unix_nano(fired),
            ..AlertRow::default()
        })
        .expect("upsert");
    }
    let set = db.mark_alert("a", Some(&mark("useful", "cli", "2026-12-20T10:00:00Z", "real build stall"))).expect("set");
    assert_eq!(set.mark, Some(mark("useful", "cli", "2026-12-20T10:00:00Z", "real build stall")));
    db.mark_alert("b", Some(&mark("noise", "mcp", "2026-12-20T10:01:00Z", ""))).expect("set b");
    let changed = db.mark_alert("a", Some(&mark("noise", "agent", "2026-12-20T10:02:00Z", ""))).expect("change");
    assert_eq!(changed.mark, Some(mark("noise", "agent", "2026-12-20T10:02:00Z", "")));

    // The engine rewrites an alert on every transition; that never touches its mark.
    db.upsert_alert(&AlertRow {
        id: "a".into(),
        key: "load.high".into(),
        state: "resolved".into(),
        fired_at: from_unix_nano(1_000),
        resolved_at: Some(from_unix_nano(9_000)),
        ..AlertRow::default()
    })
    .expect("resolve");
    assert_eq!(ids(&db.list_alerts_marked("all", "noise", 0).expect("noise")), ["b", "a"]);
    assert!(db.list_alerts_marked("all", "useful", 0).expect("useful").is_empty());
    assert_eq!(ids(&db.list_alerts_marked("all", "marked", 0).expect("marked")), ["b", "a"]);
    assert_eq!(ids(&db.list_alerts_marked("all", "unmarked", 0).expect("unmarked")), ["c"]);
    assert_eq!(ids(&db.list_alerts_marked("firing", "noise", 0).expect("firing noise")), ["b"]);
    assert_eq!(ids(&db.list_alerts_marked("resolved", "", 0).expect("resolved")), ["a"]);
    assert_eq!(ids(&db.list_alerts_marked("all", "marked", 1).expect("limit")), ["b"]);

    let cleared = db.mark_alert("a", None).expect("clear");
    assert_eq!(cleared.mark, None);
    assert_eq!(ids(&db.list_alerts_marked("all", "unmarked", 0).expect("unmarked")), ["c", "a"]);
}

#[test]
fn a_mark_on_an_unknown_alert_or_with_a_bad_label_or_note_is_an_error() {
    let db = open_test_db_with(Options::default());
    assert_eq!(db.mark_alert("missing", Some(&mark("noise", "cli", "2026-12-20T10:00:00Z", ""))), Err(Error::NotFound));
    assert_eq!(db.mark_alert("missing", None), Err(Error::NotFound));
    db.upsert_alert(&AlertRow { id: "a".into(), state: "firing".into(), ..AlertRow::default() }).expect("upsert");
    assert!(db.mark_alert("a", Some(&mark("maybe", "cli", "2026-12-20T10:00:00Z", ""))).is_err());
    let long = "x".repeat(MARK_NOTE_MAX + 1);
    assert!(db.mark_alert("a", Some(&mark("noise", "cli", "2026-12-20T10:00:00Z", &long))).is_err());
    assert!(db.mark_alert("a", Some(&mark("noise", "cli", "2026-12-20T10:00:00Z", &"x".repeat(MARK_NOTE_MAX)))).is_ok());
    assert!(db.list_alerts_marked("all", "maybe", 0).is_err());
}

#[test]
fn the_sample_window_is_read_oldest_first_and_kept_from_pruning_while_marked() {
    let now = "2026-12-20T12:00:00Z";
    let db = open_test_db_with(Options { clock: Some(fake_clock(now)), ..Options::default() });
    let fired = unix_nano(t("2026-12-01T12:00:00Z").instant);
    let at = |offset: i64| from_unix_nano(fired + offset);
    let before = ALERT_WINDOW_BEFORE_NANOS;
    let after = ALERT_WINDOW_AFTER_NANOS;
    for (i, off) in [-before - 1, -before, 0, after, after + 1].into_iter().enumerate() {
        db.save_host_sample(at(off), format!("{{\"n\":{i}}}").as_bytes()).expect("sample");
    }
    let alert = AlertRow { id: "a".into(), state: "resolved".into(), fired_at: at(0), resolved_at: Some(at(1)), ..AlertRow::default() };
    db.upsert_alert(&alert).expect("upsert");
    let window: Vec<Vec<u8>> = db.alert_window_samples(&alert).expect("window").into_iter().map(|r| r.json).collect();
    assert_eq!(window, [br#"{"n":1}"#.to_vec(), br#"{"n":2}"#.to_vec(), br#"{"n":3}"#.to_vec()], "both edges in, oldest first");

    db.mark_alert("a", Some(&mark("useful", "cli", now, ""))).expect("mark");
    // 19 days old: past the 7 days samples are kept and the 1 day this prune keeps alerts.
    assert_eq!(db.prune_host_samples(7).expect("prune samples"), 2, "only the samples outside the window go");
    assert_eq!(db.alert_window_samples(&alert).expect("window").len(), 3);
    assert_eq!(db.prune_resolved_alerts(1).expect("prune alerts"), 0, "a marked alert is kept");
    db.mark_alert("a", None).expect("clear");
    assert_eq!(db.prune_host_samples(7).expect("prune again"), 3);
    assert_eq!(db.prune_resolved_alerts(1).expect("prune unmarked"), 1);
}
