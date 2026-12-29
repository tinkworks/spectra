//! The ported sample-history tests: `jvm_samples_test.go`, `fd_samples_test.go`,
//! `nmt_samples_test.go`, `nmt_only_test.go`, `history_test.go`, `history_drift_test.go` and
//! the parts of `jvm_samples_{cancel,commit_race,discard}_test.go` a synchronous driver has.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::SignedDuration;
use spectra_base::gojson::GoTime;
use spectra_base::testpanic::{caught, raise};
use spectra_host::process::Info as ProcessInfo;
use spectra_jvm::jvm::{GcStats, Info as JvmInfo};

use super::{TempDir, fake_clock, open_test_db, open_test_db_with, t};
use crate::snapshot::history::{fd_samples_for, nmt_samples_for, samples_for};
use crate::snapshot::{FdSample, JvmSample, Snapshot};
use crate::store::samples::{AFTER_BEGIN_HOOK, proc_start_range};
use crate::store::schema::drop_duplicate_index;
use crate::store::{Db, Options, ProcessMetricRow, PruneStep};

const BASE: &str = "2026-05-08T10:00:00Z";

fn base() -> GoTime {
    t(BASE)
}

/// `BASE` plus `d`, in UTC.
fn plus(d: SignedDuration) -> GoTime {
    GoTime::utc(base().instant + d)
}

fn mins(n: i64) -> SignedDuration {
    SignedDuration::from_mins(n)
}

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

fn jvm(pid: i64, at: GoTime, old_gen_pct: f64) -> JvmSample {
    JvmSample { pid, at, old_gen_pct, ..JvmSample::default() }
}

fn fd(pid: i64, at: GoTime, open_fds: i64) -> FdSample {
    FdSample { pid, at, open_fds, ..FdSample::default() }
}

fn gc(oc: f64, ou: f64) -> Option<GcStats> {
    Some(GcStats { oc, ou, ..GcStats::default() })
}

fn proc_with(pid: i64, start: GoTime, open_fds: i64) -> ProcessInfo {
    ProcessInfo { pid, start_time: start, open_fds, ..ProcessInfo::default() }
}

fn cats(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

fn count(db: &Db, sql: &str) -> i64 {
    db.with_connection(|c| c.query_row(sql, [], |r| r.get(0))).expect("count")
}

#[test]
fn save_and_get_jvm_samples() {
    let db = open_test_db();
    db.save_jvm_samples(&[
        JvmSample { fgc: 100, fgct: 5.0, heap_mb: 190, ..jvm(1127, base(), 70.0) },
        JvmSample { fgc: 102, fgct: 5.4, ..jvm(1127, plus(mins(1)), 80.0) },
        JvmSample { fgc: 105, fgct: 5.9, ..jvm(1127, plus(mins(2)), 90.0) },
        jvm(999, plus(mins(1)), 30.0),
    ])
    .expect("save");
    let got = db.get_recent_jvm_samples(1127, GoTime::zero(), 0).expect("get");
    assert_eq!(got.iter().map(|s| s.old_gen_pct).collect::<Vec<_>>(), [70.0, 80.0, 90.0]);
    assert_eq!(got[0].heap_mb, 190);
    assert_eq!(got[0].at, base());
}

#[test]
fn get_recent_jvm_samples_limit() {
    let db = open_test_db();
    for i in 0..10 {
        db.save_jvm_samples(&[jvm(7, plus(mins(i)), (i * 10) as f64)]).expect("save");
    }
    let got = db.get_recent_jvm_samples(7, GoTime::zero(), 3).expect("get");
    assert_eq!(got.iter().map(|s| s.old_gen_pct).collect::<Vec<_>>(), [70.0, 80.0, 90.0]);
}

#[test]
fn get_recent_jvm_samples_none() {
    let db = open_test_db();
    assert!(db.get_recent_jvm_samples(12345, GoTime::zero(), 0).expect("get").is_empty());
}

#[test]
fn save_jvm_samples_idempotent() {
    let db = open_test_db();
    db.save_jvm_samples(&[jvm(1, base(), 50.0)]).expect("first");
    db.save_jvm_samples(&[jvm(1, base(), 95.0)]).expect("upsert");
    let got = db.get_recent_jvm_samples(1, GoTime::zero(), 0).expect("get");
    assert_eq!(got.iter().map(|s| s.old_gen_pct).collect::<Vec<_>>(), [95.0]);
}

#[test]
fn save_jvm_samples_sub_second_distinct() {
    let db = open_test_db();
    let us = |n: i64| plus(SignedDuration::from_micros(n));
    db.save_jvm_samples(&[jvm(1, us(100), 60.0), jvm(1, us(200), 65.0), jvm(1, us(300), 70.0)]).expect("save");
    assert_eq!(db.get_recent_jvm_samples(1, GoTime::zero(), 0).expect("get").len(), 3);
}

#[test]
fn prune_jvm_samples() {
    let db = open_test_db_with(Options { clock: Some(fake_clock(BASE)), ids: None });
    let day = SignedDuration::from_hours(24);
    db.save_jvm_samples(&[
        jvm(1, plus(-day * 30), 10.0),
        jvm(1, plus(-day * 10), 20.0),
        jvm(1, plus(SignedDuration::from_hours(-1)), 90.0),
    ])
    .expect("save");
    assert_eq!(db.prune_jvm_samples(7).expect("prune"), 2);
    let got = db.get_recent_jvm_samples(1, GoTime::zero(), 0).expect("get");
    assert_eq!(got.iter().map(|s| s.old_gen_pct).collect::<Vec<_>>(), [90.0]);
}

#[test]
fn save_and_get_fd_samples() {
    let db = open_test_db();
    db.save_fd_samples(&[fd(1127, base(), 100), fd(1127, plus(mins(1)), 130), fd(1127, plus(mins(2)), 170), fd(999, plus(mins(1)), 30)])
        .expect("save");
    let got = db.get_recent_fd_samples(1127, GoTime::zero(), 0).expect("get");
    assert_eq!(got.iter().map(|s| s.open_fds).collect::<Vec<_>>(), [100, 130, 170]);
    assert_eq!(got[0].at, base());
}

#[test]
fn get_recent_fd_samples_limit() {
    let db = open_test_db();
    for i in 0..10 {
        db.save_fd_samples(&[fd(7, plus(mins(i)), i * 10)]).expect("save");
    }
    let got = db.get_recent_fd_samples(7, GoTime::zero(), 3).expect("get");
    assert_eq!(got.iter().map(|s| s.open_fds).collect::<Vec<_>>(), [70, 80, 90]);
}

#[test]
fn get_recent_fd_samples_none() {
    let db = open_test_db();
    assert!(db.get_recent_fd_samples(12345, GoTime::zero(), 0).expect("get").is_empty());
}

#[test]
fn save_fd_samples_idempotent() {
    let db = open_test_db();
    db.save_fd_samples(&[fd(1, base(), 50)]).expect("first");
    db.save_fd_samples(&[fd(1, base(), 95)]).expect("upsert");
    assert_eq!(db.get_recent_fd_samples(1, GoTime::zero(), 0).expect("get").iter().map(|s| s.open_fds).collect::<Vec<_>>(), [95]);
}

#[test]
fn prune_fd_samples() {
    let db = open_test_db_with(Options { clock: Some(fake_clock(BASE)), ids: None });
    let day = SignedDuration::from_hours(24);
    db.save_fd_samples(&[fd(1, plus(-day * 30), 10), fd(1, plus(-day * 10), 20), fd(1, plus(SignedDuration::from_hours(-1)), 90)])
        .expect("save");
    assert_eq!(db.prune_fd_samples(7).expect("prune"), 2);
    assert_eq!(db.get_recent_fd_samples(1, GoTime::zero(), 0).expect("get").iter().map(|s| s.open_fds).collect::<Vec<_>>(), [90]);
}

#[test]
fn attach_fd_history() {
    let db = open_test_db();
    db.save_fd_samples(&[fd(42, base(), 100), fd(42, plus(mins(1)), 130)]).expect("seed");
    let mut snap = Snapshot { taken_at: plus(mins(2)), processes: vec![proc_with(42, GoTime::zero(), 170)], ..Snapshot::default() };
    db.attach_fd_history(&mut snap).expect("attach");
    let got = fd_samples_for(&snap.fd_history, 42).expect("history");
    assert_eq!(got.iter().map(|s| s.open_fds).collect::<Vec<_>>(), [100, 130, 170]);
}

#[test]
fn attach_fd_history_no_open_fds() {
    let db = open_test_db();
    let mut snap = Snapshot { taken_at: base(), processes: vec![proc_with(42, GoTime::zero(), 0)], ..Snapshot::default() };
    db.attach_fd_history(&mut snap).expect("attach");
    assert!(snap.fd_history.is_empty());
}

#[test]
fn prune_samples_uses_injected_clock() {
    let clock = fake_clock(BASE);
    let db = open_test_db_with(Options { clock: Some(clock.clone()), ids: None });
    db.save_jvm_samples(&[jvm(1, base(), 10.0)]).expect("jvm");
    db.save_fd_samples(&[fd(1, base(), 10)]).expect("fd");
    clock.advance(Duration::from_secs(6 * 24 * 3600));
    assert_eq!((db.prune_jvm_samples(7).expect("jvm"), db.prune_fd_samples(7).expect("fd")), (0, 0));
    clock.advance(Duration::from_secs(2 * 24 * 3600));
    assert_eq!((db.prune_jvm_samples(7).expect("jvm"), db.prune_fd_samples(7).expect("fd")), (1, 1));
}

#[test]
fn attach_history_zero_taken_at_uses_injected_clock() {
    let db = open_test_db_with(Options { clock: Some(fake_clock(BASE)), ids: None });
    let mut snap = Snapshot {
        jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 50.0), ..JvmInfo::default() }],
        processes: vec![proc_with(42, GoTime::zero(), 17)],
        ..Snapshot::default()
    };
    db.attach_jvm_history(&mut snap).expect("jvm");
    db.attach_fd_history(&mut snap).expect("fd");
    assert_eq!(samples_for(&snap.jvm_history, 42).expect("jvm").iter().map(|s| s.at).collect::<Vec<_>>(), [base()]);
    assert_eq!(fd_samples_for(&snap.fd_history, 42).expect("fd").iter().map(|s| s.at).collect::<Vec<_>>(), [base()]);
}

#[test]
fn attach_jvm_history_reused_pid_does_not_inherit_samples() {
    let db = open_test_db();
    let dead = plus(SignedDuration::from_hours(-1));
    let new_start = plus(secs(90));
    db.save_jvm_samples(&[
        JvmSample { proc_start: dead, ..jvm(42, base(), 40.0) },
        JvmSample { proc_start: dead, ..jvm(42, plus(mins(1)), 60.0) },
    ])
    .expect("seed");
    let mut snap = Snapshot {
        taken_at: plus(mins(2)),
        processes: vec![proc_with(42, new_start, 0)],
        jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 80.0), ..JvmInfo::default() }],
        ..Snapshot::default()
    };
    db.attach_jvm_history(&mut snap).expect("attach");
    let got = samples_for(&snap.jvm_history, 42).expect("history");
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].old_gen_pct, got[0].proc_start), (80.0, new_start));
    assert_eq!(db.get_recent_jvm_samples(42, dead, 0).expect("dead").len(), 2, "the dead process's samples keep their identity");
}

#[test]
fn attach_fd_history_reused_pid_does_not_inherit_samples() {
    let db = open_test_db();
    let dead = plus(SignedDuration::from_hours(-1));
    let new_start = plus(secs(90));
    db.save_fd_samples(&[
        FdSample { proc_start: dead, ..fd(42, base(), 100) },
        FdSample { proc_start: dead, ..fd(42, plus(mins(1)), 500) },
    ])
    .expect("seed");
    let mut snap = Snapshot { taken_at: plus(mins(2)), processes: vec![proc_with(42, new_start, 20)], ..Snapshot::default() };
    db.attach_fd_history(&mut snap).expect("attach");
    let got = fd_samples_for(&snap.fd_history, 42).expect("history");
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].open_fds, got[0].proc_start), (20, new_start));
}

#[test]
fn attach_fd_history_same_process_accumulates() {
    let db = open_test_db();
    // Sub-second start precision must not split one process's history.
    let start = plus(SignedDuration::from_hours(-1) + SignedDuration::from_millis(250));
    for (i, fds) in [100, 200, 300].into_iter().enumerate() {
        let mut snap = Snapshot { taken_at: plus(mins(i as i64)), processes: vec![proc_with(42, start, fds)], ..Snapshot::default() };
        db.attach_fd_history(&mut snap).expect("attach");
        assert_eq!(fd_samples_for(&snap.fd_history, 42).map_or(0, |v| v.len()), i + 1);
    }
}

#[test]
fn attach_history_unknown_start_ignores_identified_samples() {
    let db = open_test_db();
    db.save_fd_samples(&[FdSample { proc_start: plus(SignedDuration::from_hours(-1)), ..fd(42, base(), 100) }, fd(42, plus(mins(1)), 110)])
        .expect("seed");
    let mut snap = Snapshot { taken_at: plus(mins(2)), processes: vec![proc_with(42, GoTime::zero(), 120)], ..Snapshot::default() };
    db.attach_fd_history(&mut snap).expect("attach");
    let got = fd_samples_for(&snap.fd_history, 42).expect("history");
    assert_eq!(got.iter().map(|s| s.open_fds).collect::<Vec<_>>(), [110, 120]);
}

/// Go's `sql.Open` on a raw database: builds a pre-migration schema before `Db::open`.
fn legacy_db(dir: &TempDir, name: &str, stmts: &[&str]) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let raw = rusqlite::Connection::open(&path).expect("raw");
    for s in stmts {
        raw.execute_batch(s).unwrap_or_else(|e| panic!("legacy setup {s}: {e}"));
    }
    path
}

#[test]
fn migrate_adds_proc_start_to_legacy_sample_tables() {
    let dir = TempDir::new();
    let path = legacy_db(
        &dir,
        "legacy.db",
        &[
            "CREATE TABLE jvm_samples (pid INTEGER NOT NULL, at_nano INTEGER NOT NULL,
                old_gen_pct REAL NOT NULL DEFAULT 0, fgc INTEGER NOT NULL DEFAULT 0,
                fgct REAL NOT NULL DEFAULT 0, heap_mb INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (pid, at_nano))",
            "CREATE TABLE fd_samples (pid INTEGER NOT NULL, at_nano INTEGER NOT NULL,
                open_fds INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (pid, at_nano))",
            "INSERT INTO jvm_samples (pid, at_nano, old_gen_pct) VALUES (42, 1, 50)",
            "INSERT INTO fd_samples (pid, at_nano, open_fds) VALUES (42, 1, 10)",
        ],
    );
    let db = Db::open(&path).expect("open legacy");
    let jvms = db.get_recent_jvm_samples(42, GoTime::zero(), 0).expect("jvm");
    assert!(jvms.len() == 1 && jvms[0].proc_start.is_zero(), "{jvms:?}");
    let fds = db.get_recent_fd_samples(42, GoTime::zero(), 0).expect("fd");
    assert!(fds.len() == 1 && fds[0].proc_start.is_zero(), "{fds:?}");
    assert!(db.get_recent_fd_samples(42, base(), 0).expect("identified").is_empty(), "an identified process must not see legacy rows");
    drop(db);
    Db::open(&path).expect("reopening a migrated database is a no-op");
}

/// Makes every INSERT into `table` abort while reads keep working.
fn fail_inserts(db: &Db, table: &str) {
    db.with_connection(|c| {
        c.execute_batch(&format!(
            "CREATE TRIGGER fail_{table} BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'injected write failure'); END"
        ))
    })
    .expect("install trigger");
}

#[test]
fn attach_jvm_history_failed_write_skips_history() {
    let db = open_test_db();
    db.save_jvm_samples(&[jvm(42, base(), 40.0), jvm(42, plus(mins(1)), 60.0)]).expect("seed");
    fail_inserts(&db, "jvm_samples");
    let mut snap = Snapshot {
        taken_at: plus(mins(2)),
        jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 80.0), ..JvmInfo::default() }],
        jvm_history: vec![jvm(42, GoTime::zero(), 99.0)],
        ..Snapshot::default()
    };
    let err = db.attach_jvm_history(&mut snap).expect_err("failed sample write");
    assert!(err.to_string().starts_with("store: save jvm samples: store: insert jvm_samples: "), "{err}");
    assert!(snap.jvm_history.is_empty(), "history must not load after a failed write");
}

#[test]
fn attach_fd_history_failed_write_skips_history() {
    let db = open_test_db();
    db.save_fd_samples(&[fd(42, base(), 100), fd(42, plus(mins(1)), 200)]).expect("seed");
    fail_inserts(&db, "fd_samples");
    let mut snap = Snapshot {
        taken_at: plus(mins(2)),
        processes: vec![proc_with(42, GoTime::zero(), 300)],
        fd_history: vec![fd(42, GoTime::zero(), 999)],
        ..Snapshot::default()
    };
    assert!(db.attach_fd_history(&mut snap).is_err());
    assert!(snap.fd_history.is_empty());
}

#[test]
fn attach_jvm_history_start_time_jitter_keeps_history() {
    let db = open_test_db();
    let start = plus(SignedDuration::from_hours(-1));
    for (i, jitter) in [0, 1, -1].into_iter().enumerate() {
        let mut snap = Snapshot {
            taken_at: plus(mins(i as i64)),
            processes: vec![proc_with(42, GoTime::utc(start.instant + secs(jitter)), 0)],
            jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 50.0), ..JvmInfo::default() }],
            ..Snapshot::default()
        };
        db.attach_jvm_history(&mut snap).expect("attach");
        assert_eq!(samples_for(&snap.jvm_history, 42).map_or(0, |v| v.len()), i + 1);
    }
}

#[test]
fn attach_fd_history_start_time_jitter_keeps_history() {
    let db = open_test_db();
    let start = plus(SignedDuration::from_hours(-1));
    for (i, jitter) in [0, 1, -1].into_iter().enumerate() {
        let mut snap = Snapshot {
            taken_at: plus(mins(i as i64)),
            processes: vec![proc_with(42, GoTime::utc(start.instant + secs(jitter)), 10 + i as i64)],
            ..Snapshot::default()
        };
        db.attach_fd_history(&mut snap).expect("attach");
        assert_eq!(fd_samples_for(&snap.fd_history, 42).map_or(0, |v| v.len()), i + 1);
    }
}

#[test]
fn history_distinct_lifetimes_and_unknown_stay_separate() {
    let db = open_test_db();
    let a = plus(SignedDuration::from_hours(-1));
    let b = GoTime::utc(a.instant + secs(10));
    db.save_jvm_samples(&[
        JvmSample { proc_start: a, ..jvm(7, base(), 0.0) },
        JvmSample { proc_start: b, ..jvm(7, plus(mins(1)), 0.0) },
        jvm(7, plus(mins(2)), 0.0),
    ])
    .expect("jvm");
    db.save_fd_samples(&[
        FdSample { proc_start: a, ..fd(7, base(), 0) },
        FdSample { proc_start: b, ..fd(7, plus(mins(1)), 0) },
        fd(7, plus(mins(2)), 0),
    ])
    .expect("fd");
    for (name, start) in [("a", a), ("b", b), ("unknown", GoTime::zero())] {
        let j = db.get_recent_jvm_samples(7, start, 0).expect("jvm");
        assert_eq!(j.len(), 1, "jvm {name}");
        assert_eq!(j[0].proc_start, start, "jvm {name}");
        let f = db.get_recent_fd_samples(7, start, 0).expect("fd");
        assert_eq!(f.len(), 1, "fd {name}");
        assert_eq!(f[0].proc_start, start, "fd {name}");
    }
}

#[test]
fn proc_start_range_bounds() {
    assert_eq!(proc_start_range(GoTime::zero()), (0, 0));
    let u = base().instant.as_second();
    assert_eq!(proc_start_range(base()), (u - 2, u + 2));
}

#[test]
fn attach_jvm_history_nmt_round_trip() {
    let db = open_test_db();
    db.save_jvm_samples(&[
        JvmSample { nmt_committed_kib: cats(&[("Internal", 1000), ("Thread", 500)]), ..jvm(42, base(), 0.0) },
        jvm(42, plus(mins(1)), 0.0),
    ])
    .expect("seed");
    let mut snap = Snapshot {
        taken_at: plus(mins(2)),
        jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 10.0), nmt_committed_kib: cats(&[("Internal", 3000)]), ..JvmInfo::default() }],
        ..Snapshot::default()
    };
    db.attach_jvm_history(&mut snap).expect("attach");
    let got = samples_for(&snap.jvm_history, 42).expect("history");
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].nmt_committed_kib, cats(&[("Internal", 1000), ("Thread", 500)]));
    assert!(got[1].nmt_committed_kib.is_empty());
    assert_eq!(got[2].nmt_committed_kib, cats(&[("Internal", 3000)]));
}

#[test]
fn save_jvm_samples_nmt_upsert_and_clear() {
    let db = open_test_db();
    let save = |c: BTreeMap<String, i64>| db.save_jvm_samples(&[JvmSample { nmt_committed_kib: c, ..jvm(7, base(), 0.0) }]).expect("save");
    let load = || {
        let mut got = db.get_recent_jvm_samples(7, GoTime::zero(), 0).expect("get");
        assert_eq!(got.len(), 1);
        db.load_nmt_samples(7, &mut got).expect("nmt");
        got.remove(0).nmt_committed_kib
    };
    save(cats(&[("Class", 1)]));
    save(cats(&[("Class", 2)]));
    assert_eq!(load(), cats(&[("Class", 2)]));
    save(BTreeMap::new());
    assert!(load().is_empty());
}

#[test]
fn prune_jvm_samples_removes_nmt_rows() {
    let db = open_test_db_with(Options { clock: Some(fake_clock(BASE)), ids: None });
    let old = plus(SignedDuration::from_hours(-24 * 30));
    db.save_jvm_samples(&[
        JvmSample { nmt_committed_kib: cats(&[("Class", 1)]), ..jvm(1, old, 0.0) },
        JvmSample { nmt_committed_kib: cats(&[("Class", 2)]), ..jvm(1, base(), 0.0) },
    ])
    .expect("save");
    db.prune_jvm_samples(7).expect("prune");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM jvm_nmt_samples"), 1);
}

#[test]
fn migrate_adds_nmt_samples_table() {
    let dir = TempDir::new();
    let path = legacy_db(
        &dir,
        "pre-nmt.db",
        &[
            "CREATE TABLE jvm_samples (pid INTEGER NOT NULL, proc_start_unix INTEGER NOT NULL DEFAULT 0,
                at_nano INTEGER NOT NULL, old_gen_pct REAL NOT NULL DEFAULT 0, fgc INTEGER NOT NULL DEFAULT 0,
                fgct REAL NOT NULL DEFAULT 0, heap_mb INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (pid, at_nano))",
            "INSERT INTO jvm_samples (pid, at_nano, old_gen_pct) VALUES (42, 1, 50)",
        ],
    );
    for pass in 0..2 {
        let db = Db::open(&path).unwrap_or_else(|e| panic!("open pass {pass}: {e}"));
        let mut got = db.get_recent_jvm_samples(42, GoTime::zero(), 0).expect("legacy rows");
        assert_eq!(got.len(), 1, "pass {pass}");
        db.load_nmt_samples(42, &mut got).expect("nmt");
        assert!(got[0].nmt_committed_kib.is_empty(), "pass {pass}");
    }
}

#[test]
fn attach_jvm_history_nmt_only_when_gc_unavailable() {
    let db = open_test_db();
    for i in 0..3_i64 {
        let mut snap = Snapshot {
            taken_at: plus(mins(i * 10)),
            jvms: vec![JvmInfo { pid: 42, nmt_committed_kib: cats(&[("Internal", 1000 * (i + 1))]), ..JvmInfo::default() }],
            ..Snapshot::default()
        };
        db.attach_jvm_history(&mut snap).expect("attach");
        if i < 2 {
            continue;
        }
        let got = nmt_samples_for(&snap.jvm_history, 42);
        assert_eq!(got.len(), 3);
        for (k, sm) in got.iter().enumerate() {
            assert!(sm.nmt_only && sm.nmt_committed_kib["Internal"] == 1000 * (k as i64 + 1), "sample {k}: {sm:?}");
        }
        assert!(samples_for(&snap.jvm_history, 42).is_none(), "GC trend samples exclude NMT-only");
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM jvm_samples"), 0, "no zero GC rows");
}

#[test]
fn load_nmt_only_samples_tolerates_start_jitter() {
    let db = open_test_db();
    let start = plus(SignedDuration::from_hours(-1));
    for (i, jitter) in [0, 1, -1].into_iter().enumerate() {
        db.save_jvm_samples(&[JvmSample {
            proc_start: GoTime::utc(start.instant + secs(jitter)),
            nmt_only: true,
            nmt_committed_kib: cats(&[("Other", i as i64 + 1)]),
            ..jvm(42, plus(mins(i as i64)), 0.0)
        }])
        .expect("save");
    }
    assert_eq!(db.load_nmt_only_samples(42, GoTime::utc(start.instant + secs(1)), i64::MAX).expect("jitter").len(), 3);
    assert!(db.load_nmt_only_samples(42, GoTime::utc(start.instant + mins(10)), i64::MAX).expect("far").is_empty());
    assert!(db.load_nmt_only_samples(42, GoTime::zero(), i64::MAX).expect("unknown").is_empty());
}

#[test]
fn load_nmt_only_samples_isolated_by_process_lifetime() {
    let db = open_test_db();
    let start = plus(SignedDuration::from_hours(-1));
    db.save_jvm_samples(&[JvmSample {
        proc_start: start,
        nmt_only: true,
        nmt_committed_kib: cats(&[("Other", 5)]),
        ..jvm(42, base(), 0.0)
    }])
    .expect("save");
    assert_eq!(db.load_nmt_only_samples(42, start, i64::MAX).expect("own").len(), 1);
    assert!(db.load_nmt_only_samples(42, plus(SignedDuration::from_hours(-2)), i64::MAX).expect("other").is_empty());
}

/// Go's `TestSaveJVMSamples_PanicRollsBackAndPoolStaysUsable`: a panic inside the open
/// transaction rolls it back and leaves the connection usable.
#[test]
fn save_jvm_samples_panic_rolls_back_and_connection_stays_usable() {
    let db = open_test_db();
    AFTER_BEGIN_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(|| raise("boom"))));
    let message = caught(|| db.save_jvm_samples(&[jvm(1, t("1970-01-01T00:00:01Z"), 0.0)]));
    AFTER_BEGIN_HOOK.with(|h| *h.borrow_mut() = None);
    assert_eq!(message, "boom");
    assert!(db.with_connection(|c| c.is_autocommit()), "connection left inside a transaction");
    db.save_jvm_samples(&[jvm(2, t("1970-01-01T00:00:02Z"), 1.0)]).expect("save after panic");
    // The one connection keeps its per-connection pragmas (Go re-checks them on a replacement).
    assert_eq!((count(&db, "PRAGMA foreign_keys"), count(&db, "PRAGMA synchronous")), (1, 1));
}

/// Go's `TestSaveJVMSamples_CommitWaitsForReaderThenSucceeds`: a commit delayed by another
/// connection's read succeeds once the reader finishes, and busy_timeout is left as set.
#[test]
fn save_jvm_samples_commit_waits_for_reader_then_succeeds() {
    let dir = TempDir::new();
    let path = dir.path().join("spectra.db");
    let db = Db::open(&path).expect("open");
    db.with_connection(|c| c.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=60000")).expect("pragmas");
    let reader = rusqlite::Connection::open(&path).expect("reader");
    reader.execute_batch("BEGIN").expect("begin");
    let _: i64 = reader.query_row("SELECT count(*) FROM jvm_samples", [], |r| r.get(0)).expect("select");
    let release = std::thread::spawn(move || {
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(Duration::from_millis(200));
        reader.execute_batch("ROLLBACK").expect("rollback");
    });
    db.save_jvm_samples(&[jvm(1, t("1970-01-01T00:00:01Z"), 1.0)]).expect("save");
    release.join().expect("reader thread");
    assert_eq!(count(&db, "PRAGMA busy_timeout"), 60000);
    assert_eq!(count(&db, "SELECT count(*) FROM jvm_samples"), 1);
}

#[test]
fn rows_dated_after_now_come_after_the_newest_ones() {
    let clock = fake_clock(BASE);
    let db = open_test_db_with(Options { clock: Some(clock.clone()), ids: None });
    // Three minutes before now, then two an hour ahead: the clock was set back an hour.
    let minutes = [-3, -2, -1, 60, 61];
    for m in minutes {
        let row = ProcessMetricRow { pid: 1, minute_at: plus(mins(m)), sample_count: 1, ..ProcessMetricRow::default() };
        db.save_process_metrics(&[row.clone(), ProcessMetricRow { pid: 2, ..row }]).expect("save");
        db.save_host_sample(plus(mins(m)), b"{}").expect("save");
    }
    let of = |at: GoTime| at.instant.duration_since(base().instant).as_mins();
    let one = |limit| db.get_process_metrics(1, limit).expect("rows").iter().map(|r| of(r.minute_at)).collect::<Vec<_>>();
    let all = |limit| db.get_all_process_metrics(limit).expect("rows").iter().map(|r| of(r.minute_at)).collect::<Vec<_>>();
    let host = |limit| db.list_host_samples(GoTime::zero(), limit).expect("rows").iter().map(|r| of(r.at)).collect::<Vec<_>>();
    assert_eq!((one(2), one(4), one(0)), (vec![-1, -2], vec![-1, -2, -3, 61], vec![-1, -2, -3, 61, 60]));
    assert_eq!((all(3), all(7)), (vec![-1, -1, -2], vec![-1, -1, -2, -2, -3, -3, 61]));
    assert_eq!((host(2), host(0)), (vec![-1, -2], vec![-1, -2, -3, 61, 60]));
    clock.advance(std::time::Duration::from_secs(2 * 3600));
    assert_eq!(one(2), [61, 60], "the clock has caught up");
}

#[test]
fn a_trend_ends_at_the_snapshot() {
    let db = open_test_db();
    // From before the clock was set back: more than one trend holds, all later than the snapshot.
    for m in 600..670 {
        db.save_jvm_samples(&[jvm(42, plus(mins(m)), 90.0)]).expect("jvm");
        db.save_fd_samples(&[fd(42, plus(mins(m)), 900)]).expect("fd");
    }
    db.save_jvm_samples(&[jvm(42, base(), 40.0)]).expect("jvm");
    db.save_fd_samples(&[fd(42, base(), 100)]).expect("fd");
    let mut snap = Snapshot {
        taken_at: plus(mins(1)),
        jvms: vec![JvmInfo { pid: 42, gc: gc(100.0, 50.0), ..JvmInfo::default() }],
        processes: vec![proc_with(42, GoTime::zero(), 110)],
        ..Snapshot::default()
    };
    db.attach_jvm_history(&mut snap).expect("jvm");
    db.attach_fd_history(&mut snap).expect("fd");
    let jvms = samples_for(&snap.jvm_history, 42).expect("jvm");
    assert_eq!(jvms.iter().map(|s| s.old_gen_pct).collect::<Vec<_>>(), [40.0, 50.0]);
    let fds = fd_samples_for(&snap.fd_history, 42).expect("fd");
    assert_eq!(fds.iter().map(|s| s.open_fds).collect::<Vec<_>>(), [100, 110]);
}

/// Saves a row of `pid` at each of these minutes after [`BASE`], in this order.
fn save_minutes(db: &Db, pid: i64, minutes: impl IntoIterator<Item = i64>) {
    let row = |m| ProcessMetricRow { pid, minute_at: plus(mins(m)), sample_count: 1, ..ProcessMetricRow::default() };
    db.save_process_metrics(&minutes.into_iter().map(row).collect::<Vec<_>>()).expect("save");
}

/// The stored minutes after [`BASE`], in the order they were written.
fn stored_minutes(db: &Db) -> Vec<i64> {
    db.with_connection(|c| {
        let mut st = c.prepare("SELECT CAST(minute_at AS TEXT) FROM process_metrics ORDER BY rowid").expect("prepare");
        let rows = st.query_map([], |r| r.get::<_, String>(0)).expect("query");
        rows.map(|r| t(&r.expect("row")).instant.duration_since(base().instant).as_mins()).collect()
    })
}

/// One pass in batches of `batch`: what each step deleted.
fn prune_pass(db: &Db, batch: i64) -> Vec<i64> {
    let (mut after, mut deleted) = (0, Vec::new());
    loop {
        let step = db.prune_process_metrics(7, after, batch).expect("prune");
        deleted.push(step.deleted);
        assert!(deleted.len() < 1000, "the pass does not end");
        match step.next {
            Some(next) => after = next,
            None => return deleted,
        }
    }
}

const WEEK: i64 = 7 * 24 * 60;

#[test]
fn process_rows_older_than_seven_days_go_and_the_others_stay() {
    let clock = fake_clock(BASE);
    let db = open_test_db_with(Options { clock: Some(clock.clone()), ids: None });
    save_minutes(&db, 1, [-WEEK - 2, -WEEK - 1, -WEEK, -WEEK + 1, 0]);
    assert_eq!(prune_pass(&db, 100), [2]);
    assert_eq!(stored_minutes(&db), [-WEEK, -WEEK + 1, 0], "seven days exactly stays");
    assert_eq!(prune_pass(&db, 100), [0]);
    clock.advance(Duration::from_secs(60));
    assert_eq!(db.prune_process_metrics(0, 0, 100).expect("prune"), PruneStep { deleted: 1, next: None }, "0 keeps 7 days");
}

#[test]
fn a_backlog_goes_in_batches_and_the_pass_stops_at_the_rows_kept() {
    let db = open_test_db_with(Options { clock: Some(fake_clock(BASE)), ids: None });
    save_minutes(&db, 1, -WEEK - 25..-WEEK + 100);
    assert_eq!(prune_pass(&db, 10), [10, 10, 5, 0], "it does not read the days kept to the end");
    assert_eq!(stored_minutes(&db), (-WEEK..-WEEK + 100).collect::<Vec<_>>());
}

#[test]
fn a_pass_given_up_is_finished_by_the_next_daemon() {
    let dir = TempDir::new();
    let path = dir.path().join("spectra.db");
    let open = || Db::open_with_options(&path, Options { clock: Some(fake_clock(BASE)), ids: None }).expect("open");
    let db = open();
    save_minutes(&db, 1, -WEEK - 25..-WEEK + 5);
    assert_eq!(db.prune_process_metrics(7, 0, 10).expect("prune").deleted, 10);
    drop(db);
    let db = open();
    assert_eq!(count(&db, "SELECT count(*) FROM process_metrics"), 20);
    save_minutes(&db, 1, [0]);
    assert_eq!(prune_pass(&db, 10), [10, 5, 0]);
    assert_eq!(stored_minutes(&db), [-WEEK, -WEEK + 1, -WEEK + 2, -WEEK + 3, -WEEK + 4, 0]);
}

#[test]
fn process_rows_dated_after_now_stay_and_hide_no_old_ones() {
    let clock = fake_clock(BASE);
    let db = open_test_db_with(Options { clock: Some(clock.clone()), ids: None });
    // The clock was a year ahead for longer than a batch, then right, then ten days behind.
    let ahead = 365 * 24 * 60;
    save_minutes(&db, 1, ahead..ahead + 25);
    save_minutes(&db, 1, -WEEK - 5..-WEEK + 2);
    save_minutes(&db, 1, -WEEK - 4000..-WEEK - 3996);
    assert_eq!(prune_pass(&db, 10).iter().sum::<i64>(), 9);
    let mut want: Vec<i64> = (ahead..ahead + 25).collect();
    want.extend([-WEEK, -WEEK + 1]);
    assert_eq!(stored_minutes(&db), want);
    clock.advance(Duration::from_secs(u64::try_from((ahead + WEEK + 25) * 60).expect("positive")));
    prune_pass(&db, 10);
    assert!(stored_minutes(&db).is_empty(), "seven days after the clock has passed them");
}

#[test]
fn the_prune_waits_while_a_long_read_holds_the_write_ahead_log() {
    let dir = TempDir::new();
    let path = dir.path().join("spectra.db");
    let db = Db::open_with_options(&path, Options { clock: Some(fake_clock(BASE)), ids: None }).expect("open");
    save_minutes(&db, 1, [-WEEK - 2, -WEEK - 1]);
    let reader = rusqlite::Connection::open(&path).expect("reader");
    reader.execute_batch("BEGIN").expect("begin");
    let _: i64 = reader.query_row("SELECT count(*) FROM process_metrics", [], |r| r.get(0)).expect("select");
    assert_eq!(db.prune_process_metrics(7, 0, 1).expect("prune"), PruneStep { deleted: 1, next: Some(1) }, "a short log is no reason");
    db.save_host_sample(base(), &vec![7; 80 << 20]).expect("80 MB in the log");
    assert_eq!(db.prune_process_metrics(7, 1, 10).expect("prune"), PruneStep { deleted: 0, next: Some(1) });
    reader.execute_batch("COMMIT").expect("commit");
    assert_eq!(db.prune_process_metrics(7, 1, 10).expect("prune"), PruneStep { deleted: 1, next: None });
}

/// A build that knows nothing of the prune, or of these tables' later columns, reads and writes a
/// pruned database: pruning adds nothing to the schema.
#[test]
fn pruning_leaves_the_schema_and_an_older_database_alike() {
    let schema = |db: &Db| {
        db.with_connection(|c| {
            let mut st = c.prepare("SELECT name || ifnull(sql, '') FROM sqlite_schema ORDER BY name").expect("prepare");
            st.query_map([], |r| r.get::<_, String>(0)).expect("query").map(|r| r.expect("row")).collect::<Vec<_>>()
        })
    };
    let dir = TempDir::new();
    let path = dir.path().join("spectra.db");
    let old = rusqlite::Connection::open(&path).expect("old");
    old.execute_batch(
        "CREATE TABLE process_metrics (pid INTEGER NOT NULL, minute_at DATETIME NOT NULL, avg_rss_kib INTEGER NOT NULL DEFAULT 0,
             max_rss_kib INTEGER NOT NULL DEFAULT 0, avg_cpu_pct REAL NOT NULL DEFAULT 0, max_cpu_pct REAL NOT NULL DEFAULT 0,
             sample_count INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (pid, minute_at));
         INSERT INTO process_metrics(pid, minute_at) VALUES (1, '2026-01-01T00:00:00Z'), (1, '2026-05-08T09:00:00Z');",
    )
    .expect("old schema");
    drop(old);
    let db = Db::open_with_options(&path, Options { clock: Some(fake_clock(BASE)), ids: None }).expect("open");
    let before = schema(&db);
    assert_eq!(prune_pass(&db, 100), [1]);
    assert_eq!((stored_minutes(&db), schema(&db)), (vec![-60], before));
}

/// The indexes of `process_metrics`, by name.
fn metric_indexes(db: &Db) -> i64 {
    count(db, "SELECT count(*) FROM sqlite_master WHERE type='index' AND tbl_name='process_metrics'")
}

const OLD_INDEX: &str = "CREATE INDEX idx_process_metrics_pid ON process_metrics(pid, minute_at DESC)";

#[test]
fn the_duplicate_index_is_dropped_on_opening_unless_the_database_is_locked() {
    let dir = TempDir::new();
    let path = dir.path().join("spectra.db");
    let db = Db::open(&path).expect("open");
    assert_eq!(metric_indexes(&db), 1, "a new database has the primary key's only");
    db.with_connection(|c| c.execute_batch(OLD_INDEX)).expect("an earlier version's index");
    drop(db);

    let writer = rusqlite::Connection::open(&path).expect("writer");
    writer.execute_batch("BEGIN IMMEDIATE").expect("begin");
    let db = Db::open(&path).expect("open beside a writer");
    assert_eq!(metric_indexes(&db), 2);
    writer.execute_batch("ROLLBACK").expect("rollback");
    drop(db);

    assert_eq!(metric_indexes(&Db::open(&path).expect("open again")), 1);
}

#[test]
fn a_large_table_keeps_the_duplicate_index_until_it_is_small() {
    let db = open_test_db();
    let rows = [1, 2, 3].map(|pid| ProcessMetricRow { pid, minute_at: base(), sample_count: 1, ..ProcessMetricRow::default() });
    db.save_process_metrics(&rows).expect("save");
    db.with_connection(|c| {
        c.execute_batch(OLD_INDEX).expect("index");
        drop_duplicate_index(c, 2);
    });
    assert_eq!(metric_indexes(&db), 2);
    db.with_connection(|c| {
        c.execute_batch("DELETE FROM process_metrics WHERE pid=1").expect("prune");
        drop_duplicate_index(c, 2);
    });
    assert_eq!(metric_indexes(&db), 1);
}
