use elysian_panel::harness::sessionstore::{Inspector, sqlite::SqliteInspector};
use rusqlite::Connection;
use std::{
    env, fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).unwrap();
        let root = env::temp_dir().join(format!(
            "elysian-harness-inspector-{:016x}",
            u64::from_be_bytes(bytes)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn path(&self) -> PathBuf {
        self.0.join("harness.sqlite")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn absent_corrupt_or_unconfirmed_files_remain_distinct() {
    let fixture = Fixture::new();
    let file = fixture.path();
    let cancel = CancellationToken::new();
    let read = || SqliteInspector.preserve_facts(&file, &cancel);
    assert!(!read().unwrap());
    assert!(!file.exists());
    let sidecar = fixture.0.join("harness.sqlite-wal");
    fs::write(&sidecar, b"orphan").unwrap();
    assert!(read().is_err());
    fs::remove_file(sidecar).unwrap();

    let link_target = fixture.0.join("elsewhere");
    symlink(link_target, &file).unwrap();
    assert!(read().is_err());
    assert!(SqliteInspector.active_runs(&file, &cancel).is_err());
    fs::remove_file(&file).unwrap();

    fs::write(&file, b"corrupt").unwrap();
    assert!(read().is_err());
    fs::remove_file(&file).unwrap();

    let db = Connection::open(&file).unwrap();
    assert!(read().is_err());
    db.execute_batch("PRAGMA user_version=2;").unwrap();
    assert!(!read().unwrap());
    db.execute_batch("PRAGMA user_version=3;").unwrap();
    assert!(read().is_err());
    db.execute_batch(
        "CREATE TABLE execution_barriers(state TEXT);
         INSERT INTO execution_barriers VALUES('dispatched');",
    )
    .unwrap();
    assert!(read().unwrap());
    db.execute_batch("PRAGMA user_version=5;").unwrap();
    assert!(
        read().is_err(),
        "a barrier does not excuse a missing lease table"
    );
}

#[test]
fn reads_committed_wal_and_counts_only_active_chat_runs() {
    let fixture = Fixture::new();
    let file = fixture.path();
    let db = Connection::open(&file).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         PRAGMA user_version=12;
         CREATE TABLE runs(state TEXT, document TEXT);
         CREATE TABLE execution_barriers(state TEXT);
         CREATE TABLE resource_leases(state TEXT);
         INSERT INTO runs VALUES
           ('waiting-model','{\"sessionId\":\"chat\"}'),
           ('succeeded','{\"sessionId\":\"chat\"}'),
           ('running','{\"sessionId\":\"\"}'),
           ('queued','{}');
         INSERT INTO execution_barriers VALUES('confirmed');
         INSERT INTO resource_leases VALUES('held');",
    )
    .unwrap();

    let cancel = CancellationToken::new();
    let read = || SqliteInspector.preserve_facts(&file, &cancel);
    assert!(read().unwrap());
    assert_eq!(SqliteInspector.active_runs(&file, &cancel).unwrap(), 1);
    db.execute_batch(
        "BEGIN;
         UPDATE resource_leases SET state='released';
         INSERT INTO runs VALUES('queued','{\"sessionId\":\"late-chat\"}');",
    )
    .unwrap();
    assert!(read().unwrap());
    assert_eq!(SqliteInspector.active_runs(&file, &cancel).unwrap(), 1);
    db.execute_batch("COMMIT;").unwrap();
    assert!(!read().unwrap());
    assert_eq!(SqliteInspector.active_runs(&file, &cancel).unwrap(), 2);
    cancel.cancel();
    assert_eq!(read().unwrap_err().kind(), std::io::ErrorKind::Interrupted);
}

#[test]
#[ignore = "requires the frozen Go harness fixture"]
fn go_v12_inspection() {
    let file = env::var_os("ELYSIAN_TEST_HARNESS_GO_FILE").unwrap();
    let file = Path::new(&file);
    let before = fs::read(file).unwrap();
    let wal = file.with_file_name("harness.sqlite-wal");
    let wal_before = fs::read(&wal).unwrap();
    let cancel = CancellationToken::new();
    assert!(SqliteInspector.preserve_facts(file, &cancel).unwrap());
    assert_eq!(SqliteInspector.active_runs(file, &cancel).unwrap(), 2);
    assert_eq!(fs::read(file).unwrap(), before);
    assert_eq!(fs::read(wal).unwrap(), wal_before);
}
