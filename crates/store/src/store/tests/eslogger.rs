//! The `eslogger` window history, and who may read the database that holds it.

#![allow(clippy::disallowed_methods)] // real files and their modes

use std::os::unix::fs::PermissionsExt;

use spectra_base::gojson::GoTime;

use super::{TempDir, fake_clock, open_test_db_with, t};
use crate::store::{Db, EsloggerWindowRow, Options};

fn row(at: &str, bytes: usize) -> EsloggerWindowRow {
    EsloggerWindowRow { at: t(at), json: vec![b'x'; bytes] }
}

fn kept(db: &Db) -> Vec<GoTime> {
    db.list_eslogger_windows(GoTime::zero(), 10).expect("list").into_iter().map(|r| r.at).collect()
}

#[test]
fn windows_are_bounded_by_size_and_age() {
    let db = open_test_db_with(Options { clock: Some(fake_clock("2026-05-08T10:00:00Z")), ids: None });
    let (old, mid, new) = ("2026-05-01T09:00:00Z", "2026-05-07T10:00:00Z", "2026-05-08T10:00:00Z");
    for at in [old, mid, new] {
        db.save_eslogger_window(&row(at, 40), 120).expect("save");
    }
    assert_eq!(kept(&db), [t(new), t(mid), t(old)], "exactly at the bound");
    assert_eq!(db.prune_eslogger_windows(0).expect("prune"), 1);
    assert_eq!(kept(&db), [t(new), t(mid)]);
    let last = "2026-05-08T10:00:30Z";
    db.save_eslogger_window(&row(last, 41), 120).expect("save");
    assert_eq!(kept(&db), [t(last), t(new)], "the oldest goes first");
}

#[test]
fn only_the_owner_can_read_the_database() {
    let dir = TempDir::new();
    let path = dir.path().join("test.db");
    let mode = |suffix: &str| {
        let file = dir.path().join(format!("test.db{suffix}"));
        std::fs::metadata(file).expect("file").permissions().mode() & 0o777
    };
    let db = Db::open(&path).expect("create");
    assert_eq!((mode(""), mode("-wal"), mode("-shm")), (0o600, 0o600, 0o600));
    // An earlier build's files.
    for suffix in ["", "-wal", "-shm"] {
        let file = dir.path().join(format!("test.db{suffix}"));
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    }
    let again = Db::open(&path).expect("reopen");
    assert_eq!((mode(""), mode("-wal"), mode("-shm")), (0o600, 0o600, 0o600));
    drop((db, again));
}

#[test]
fn a_folder_given_as_the_database_keeps_its_mode() {
    let dir = TempDir::new();
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).expect("mkdir");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(Db::open(&folder).is_err(), "a folder is not a database");
    assert_eq!(std::fs::metadata(&folder).expect("folder").permissions().mode() & 0o777, 0o755);
}
