use super::*;
use std::{cell::RefCell, os::unix::fs::PermissionsExt};

const ID: &str = "0123456789abcdef0123456789abcdef";
const OLD: Ports = Ports {
    frontend_port: 48100,
    backend_port: 48101,
};
const NEW: Ports = Ports {
    frontend_port: 49100,
    backend_port: 49101,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "ely-maintenance-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn runner(&self) -> Recovery<'_> {
        Recovery {
            root: &self.0,
            install: &self.0,
            cli: &self.0,
            maintenance: Maintenance::new(&self.0),
        }
    }

    fn persist(&self, extra: Value) -> PathBuf {
        let file = self.runner().maintenance.dir.join(format!("{ID}.json"));
        let mut record = json!({
            "id":ID,"kind":"update","state":"running","phase":"activating",
            "oldPorts":OLD,"newPorts":NEW,"createdAt":"2026-12-01T00:00:00Z",
            "targetCommit":"previous-go-target","requestId":"request-1234",
            "opaqueFuture": {"answer":42},
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        write_durable(&file, &record).unwrap();
        file
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn capture_copies_panel_data_and_skips_the_live_maintenance_ledger() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    for (name, bytes) in [
        ("config/panel-network.json", "ports"),
        ("data/harness.sqlite", "database"),
        ("data/harness.sqlite-wal", "wal"),
        ("state/panel-maintenance/job.json", "maintenance"),
        ("state/websites-old.json", "website"),
    ] {
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    let backup = root.join("backups/panel-maintenance/job");
    snapshot::capture(root, &backup).unwrap();
    assert_eq!(
        fs::read(backup.join("config/panel-network.json")).unwrap(),
        b"ports"
    );
    assert_eq!(
        fs::read(backup.join("data/harness.sqlite")).unwrap(),
        b"database"
    );
    assert_eq!(
        fs::read(backup.join("data/harness.sqlite-wal")).unwrap(),
        b"wal"
    );
    assert_eq!(
        fs::read(backup.join("state/websites-old.json")).unwrap(),
        b"website"
    );
    assert!(!backup.join("state/panel-maintenance").exists());
    assert!(snapshot::capture(root, &backup).is_err());
    assert!(backup.join("data/harness.sqlite").is_file());
}

#[tokio::test]
async fn a_port_rollback_preserves_new_agent_data_without_creating_a_workflow_fence() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let recovery = fixture.runner();
    let backup = root.join("backups/panel-maintenance").join(ID);
    let network = root.join("config/panel-network.json");
    let facts = root.join("data/agent-records/fixture");
    fs::create_dir_all(facts.parent().unwrap()).unwrap();
    fs::write(&facts, "old-facts").unwrap();
    write_durable(&network, &OLD).unwrap();
    snapshot::capture(root, &backup).unwrap();
    write_durable(&network, &NEW).unwrap();
    fs::write(&facts, "new-facts").unwrap();
    let record = fixture.persist(json!({
        "kind": "ports", "activated": true, "snapshotReady": true, "snapshot": backup
    }));
    let task = Journal::read(&recovery.maintenance, ID).unwrap();
    recovery
        .finish(task, true, &Stub::new(Worker::Dead))
        .await
        .unwrap();
    assert!(crate::startup::network::read_ports(root).unwrap() == OLD);
    assert_eq!(fs::read(facts).unwrap(), b"new-facts");
    assert!(
        !recovery
            .maintenance
            .dir
            .join(crate::maintenance::workflow_fence::FILENAME)
            .exists()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(record).unwrap()).unwrap()["state"],
        "rolled-back"
    );
}

struct Stub {
    state: Worker,
    events: RefCell<Vec<&'static str>>,
}

impl Stub {
    fn new(state: Worker) -> Self {
        Self {
            state,
            events: RefCell::default(),
        }
    }
}

impl Host for Stub {
    async fn recover_execution(&self, _: &Path) -> io::Result<()> {
        self.events.borrow_mut().push("execution");
        Ok(())
    }

    async fn resource(&self, _: &resources::Stop) -> io::Result<()> {
        panic!("unexpected resource action")
    }
    async fn probe(&self, _: &str) -> Worker {
        self.events.borrow_mut().push("probe");
        self.state
    }

    async fn firewall(&self, ports: &[Ports], rules: &[String]) -> io::Result<()> {
        assert!(ports == [OLD, NEW]);
        assert_eq!(rules, ["test fixture rule"]);
        self.events.borrow_mut().push("ufw");
        Ok(())
    }

    async fn service(&self, action: &str) -> io::Result<()> {
        self.events.borrow_mut().push(match action {
            "start" => "start",
            "stop" => "stop",
            _ => panic!("unexpected action"),
        });
        Ok(())
    }

    async fn healthy(&self, _: Ports, _: &str) -> io::Result<()> {
        self.events.borrow_mut().push("healthy");
        Ok(())
    }
}

#[test]
fn probe_requires_explicit_systemd_evidence() {
    assert_eq!(
        worker_status("LoadState=not-found\nActiveState=inactive\n", false),
        Worker::Dead
    );
    assert_eq!(
        worker_status("ActiveState=deactivating\nLoadState=loaded\n", true),
        Worker::Alive
    );
    for text in [
        "LoadState=loaded\nActiveState=inactive",
        "LoadState=not-found\nActiveState=active",
        "LoadState=not-found\nActiveState=inactive\nLoadState=not-found",
        "ActiveState=failed",
        "not-found",
    ] {
        assert_eq!(worker_status(text, false), Worker::Unknown, "{text}");
    }
}

#[tokio::test]
async fn exec_start_pre_waits_for_proof_and_leaves_a_running_worker_alone() {
    let fixture = Fixture::new();
    let path =
        fixture.persist(json!({"firewallCaptured":true,"firewallBefore":["test fixture rule"]}));
    let original = fs::read(&path).unwrap();
    for status in [Worker::Alive, Worker::Unknown] {
        let host = Stub::new(status);
        assert_eq!(
            fixture.runner().startup(&host).await.is_ok(),
            status == Worker::Alive
        );
        assert_eq!(*host.events.borrow(), ["probe"]);
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    let host = Stub::new(Worker::Dead);
    fixture.runner().startup(&host).await.unwrap();
    assert_eq!(*host.events.borrow(), ["probe", "ufw"]);
    let row: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(row["state"], "rolled-back");
    assert_eq!(row["phase"], "finished");
    assert_eq!(row["opaqueFuture"], json!({"answer":42}));
    assert_eq!(row["requestId"], "request-1234");
}

#[tokio::test]
async fn startup_recovers_committed_state_without_switching_binary_or_starting_services() {
    let fixture = Fixture::new();
    let path = fixture.persist(json!({"committed":true,"panelStopIntent":true,"activated":true,"previousBinary":"/missing","firewallCaptured":true}));
    let host = Stub::new(Worker::Unknown);
    fixture.runner().startup(&host).await.unwrap();
    assert!(host.events.borrow().is_empty());
    let row: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(row["state"], "succeeded");
    assert_eq!(row["panelRestored"], true);
    assert_eq!(row["committed"], true);
}

#[tokio::test]
async fn finalizer_restores_ports_release_and_cli_without_probing_its_own_unit() {
    let fixture = Fixture::new();
    let backup = fixture.0.join("backups/panel-maintenance").join(ID);
    fs::create_dir_all(backup.join("config")).unwrap();
    fs::create_dir_all(fixture.0.join("config")).unwrap();
    fs::write(
        backup.join("config/panel-network.json"),
        serde_json::to_vec(&OLD).unwrap(),
    )
    .unwrap();
    let current = fixture.0.join("config/panel-network.json");
    fs::write(&current, serde_json::to_vec(&NEW).unwrap()).unwrap();
    let old_release = fixture.0.join("releases/go");
    fs::create_dir_all(&old_release).unwrap();
    let old_binary = old_release.join("elysian");
    fs::write(&old_binary, "fixture go").unwrap();
    let current_link = fixture.0.join("current");
    symlink("releases/rust", &current_link).unwrap();
    let cli = fixture.0.join("ely");
    symlink(fixture.0.join("current/elysian"), &cli).unwrap();
    let path = fixture.persist(json!({"activated":true,"panelStopIntent":true,"snapshotReady":true,"snapshot":backup,
        "previousBinary":old_binary,"firewallCaptured":true,"firewallBefore":["test fixture rule"],"cliCreated":true}));
    let host = Stub::new(Worker::Alive);
    let recovery = Recovery {
        cli: &cli,
        ..fixture.runner()
    };
    recovery
        .finish(
            Journal::read(&recovery.maintenance, ID).unwrap(),
            true,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(
        *host.events.borrow(),
        ["stop", "execution", "ufw", "start", "healthy"]
    );
    assert_eq!(
        fs::read_link(current_link).unwrap(),
        fs::canonicalize(old_release).unwrap()
    );
    assert!(fs::symlink_metadata(cli).is_err());
    assert!(serde_json::from_slice::<Ports>(&fs::read(current).unwrap()).unwrap() == OLD);
    let row: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(row["state"], "rolled-back");
    assert_eq!(row["panelRestored"], true);
}

#[test]
fn snapshot_restore_retains_current_agent_facts_and_reuses_the_fence() {
    let fixture = Fixture::new();
    let maintenance = fixture.runner().maintenance;
    let root = &fixture.0;
    let backup = root.join("backups/panel-maintenance").join(ID);
    for path in [
        root.join("data/agent-records"),
        root.join("config/agent"),
        backup.join("data/agent-records"),
        backup.join("config"),
        maintenance.dir.clone(),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    let db = root.join("data/harness.sqlite");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("PRAGMA user_version=2; CREATE TABLE receipt(value TEXT); INSERT INTO receipt VALUES ('latest');").unwrap();
    drop(connection);
    fs::write(backup.join("data/harness.sqlite"), b"old sqlite data").unwrap();
    fs::write(backup.join("data/value"), b"old").unwrap();
    fs::set_permissions(backup.join("data/value"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(root.join("data/value"), b"current").unwrap();
    fs::write(root.join("data/stale"), b"remove me").unwrap();
    fs::write(
        root.join("data/agent-records/latest.jsonl"),
        b"current receipt",
    )
    .unwrap();
    fs::write(root.join("config/agent/runtime.json"), b"current setting").unwrap();
    let original_db = fs::read(&db).unwrap();
    let mark = maintenance.dir.join("agent-workflow-recovery.json");
    let mut original_mark = None;
    for _ in 0..2 {
        snapshot::restore(root, &backup, &maintenance, &SqliteInspector).unwrap();
        assert_eq!(fs::read(&db).unwrap(), original_db);
        assert_eq!(
            fs::read(root.join("data/agent-records/latest.jsonl")).unwrap(),
            b"current receipt"
        );
        assert_eq!(
            fs::read(root.join("config/agent/runtime.json")).unwrap(),
            b"current setting"
        );
        assert_eq!(fs::read(root.join("data/value")).unwrap(), b"old");
        assert_eq!(
            fs::metadata(root.join("data/value"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert!(!root.join("data/stale").exists());
        let marked = fs::read(&mark).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&marked).unwrap()["reason"],
            "panel-rollback"
        );
        assert_eq!(original_mark.get_or_insert_with(|| marked.clone()), &marked);
    }
}

#[test]
fn malformed_snapshot_is_rejected_before_live_configuration_is_modified() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let backup = root.join("backups/panel-maintenance").join(ID);
    for path in [
        root.join("config"),
        backup.join("config"),
        backup.join("data"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(root.join("config/panel-network.json"), b"current").unwrap();
    fs::write(backup.join("config/panel-network.json"), b"old").unwrap();
    symlink("/etc/passwd", backup.join("data/unsafe")).unwrap();
    assert!(
        snapshot::restore(
            root,
            &backup,
            &fixture.runner().maintenance,
            &SqliteInspector
        )
        .is_err()
    );
    assert_eq!(
        fs::read(root.join("config/panel-network.json")).unwrap(),
        b"current"
    );
}
