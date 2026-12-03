use super::*;
use crate::http::{
    Entry, Ingress,
    agent::{Agent, route},
};
use axum::body::Body;
use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

struct Fixture {
    root: PathBuf,
    mount: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(crate::random_id::uuid_v4().unwrap());
        let mount = root.join("business");
        fs::create_dir_all(mount.join("project")).unwrap();
        let path = root.join("config/agent/execution.json");
        Self { root, mount, path }
    }

    fn store(&self) -> Arc<Store> {
        Arc::new(Store::open(&self.path, &self.mount).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn request(
    store: &Arc<Store>,
    method: Method,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .uri(uri)
        .method(method)
        .header(header::HOST, "127.0.0.1:48100")
        .header(header::ORIGIN, "http://127.0.0.1:48100")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let reply = route(
        Agent {
            execution: Some(store.clone()),
            ..Default::default()
        },
        request,
        uri.split('?').next().unwrap(),
        Ingress {
            entry: Entry::Public,
            frontend_port: 48100,
        },
        None,
    )
    .await;
    let status = reply.status();
    let bytes = to_bytes(reply.into_body(), 64 << 10).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn revisioned_execution_routes_reopen_and_reject_stale_writes() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let input = json!({
        "expectedRevision":0,"name":" 工具 ","enabled":true,"runtime":"python",
        "image":format!("docker.io/library/python@sha256:{}", "a".repeat(64))
    });
    let (status, created) =
        request(&store, Method::POST, "/execution-profiles", input.clone()).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["name"], "工具");
    assert_eq!(created["command"], json!(["python3"]));
    assert_eq!(created["memoryBytes"], 512 << 20);
    assert_eq!(created["revision"], 1);
    let item = format!("/execution-profiles/{}", created["id"].as_str().unwrap());
    let toggle = format!("{item}/enabled");
    let concurrent = fixture.store();
    let disable = json!({"expectedRevision":1, "enabled":false});
    let (left, right) = tokio::join!(
        request(&store, Method::PUT, &toggle, disable.clone()),
        request(&concurrent, Method::PUT, &toggle, disable),
    );
    let (winner, loser) = if left.0 == 200 {
        (left, right)
    } else {
        (right, left)
    };
    assert_eq!(winner.0, 200, "{}", winner.1);
    assert_eq!(winner.1["revision"], 2);
    assert_eq!(winner.1["enabled"], false);
    assert_eq!(loser.0, 409, "{}", loser.1);
    assert_eq!(loser.1["code"], "execution_revision_conflict");

    let reopened = fixture.store();
    assert_eq!(
        request(
            &reopened,
            Method::GET,
            &format!("{item}?revision=1"),
            Value::Null
        )
        .await,
        (StatusCode::OK, created),
    );
    assert_eq!(
        request(&reopened, Method::GET, "/execution-profiles", Value::Null).await,
        (StatusCode::OK, json!([winner.1])),
    );
    let (_, invalid) = request(
        &reopened,
        Method::GET,
        &format!("{item}?revision=01"),
        Value::Null,
    )
    .await;
    assert_eq!(invalid["code"], "invalid-revision");
    let mut input = input;
    input["unexpected"] = Value::Null;
    assert_eq!(
        request(&reopened, Method::POST, "/execution-profiles", input)
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn grants_keep_history_and_recheck_directory_before_reenabling() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let directory = fixture.mount.join("project");
    let input = json!({
        "name":"部署", "enabled":true, "directories":[{"path":directory,"access":"ro"}],
        "network":[{"scheme":"https","host":"Example.test","port":443}],
        "privateCidrs":["192.168.4.0/24"], "resources":[{"domain":"website","id":"site-1","access":"read"}]
    });
    let (status, created) = request(&store, Method::POST, "/grants", input.clone()).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["network"][0]["host"], "example.test");
    let item = format!("/grants/{}", created["id"].as_str().unwrap());
    let toggle = format!("{item}/enabled");
    fs::rename(&directory, fixture.mount.join("renamed")).unwrap();
    symlink(fixture.mount.join("renamed"), directory).unwrap();
    assert_eq!(
        request(
            &store,
            Method::PUT,
            &toggle,
            json!({"expectedRevision":1,"enabled":false})
        )
        .await
        .0,
        200,
    );
    let (status, error) = request(
        &store,
        Method::PUT,
        &toggle,
        json!({"expectedRevision":2,"enabled":true}),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["code"], "execution_unsafe_directory");
    assert_eq!(
        request(
            &store,
            Method::GET,
            &format!("{item}?revision=1"),
            Value::Null
        )
        .await,
        (StatusCode::OK, created),
    );
    let mut invalid = input;
    invalid["privateCidrs"] = json!(["fd00:ec2::/32"]);
    let (_, error) = request(&store, Method::POST, "/grants", invalid).await;
    assert_eq!(error["code"], "execution_invalid_cidr");
}

#[test]
fn replaced_lock_prevents_writes_through_an_open_store() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let lock = fixture.path.with_extension("json.lock");
    fs::rename(&lock, lock.with_extension("old")).unwrap();
    let replacement = fixture.store();
    assert!(replacement.list::<Grant>().unwrap().is_empty());
    assert_eq!(
        store.list::<Grant>().err().unwrap().code,
        "execution_config_lock_changed"
    );
}

#[test]
fn production_store_resolves_the_installer_config_directory() {
    let fixture = Fixture::new();
    let config = fixture.root.join("panel/config/agent");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::create_dir_all(fixture.path.parent().unwrap()).unwrap();
    symlink(fixture.path.parent().unwrap(), &config).unwrap();
    let store = Store::open_in_panel(&fixture.root.join("panel"), &fixture.mount).unwrap();
    assert!(store.list::<Grant>().unwrap().is_empty());
    assert!(fixture.path.with_extension("json.lock").is_file());
}

#[test]
#[ignore = "requires the frozen Go execution-config test executable"]
fn frozen_go_execution_config_interop() {
    let fixture = Fixture::new();
    let binary = std::env::var_os("ELYSIAN_GO_EXECUTION_CONFIG").unwrap();
    let go = |step| {
        let output = std::process::Command::new(&binary)
            .arg("-test.run=^TestRustExecutionConfigInterop$")
            .env("ELYSIAN_INTEROP_EXECUTION_PATH", &fixture.path)
            .env("ELYSIAN_INTEROP_MOUNT_ROOT", &fixture.mount)
            .env("ELYSIAN_INTEROP_EXECUTION_STEP", step)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    go("seed");
    let store = fixture.store();
    let profiles = serde_json::to_value(store.list::<Profile>().unwrap()).unwrap();
    let grants = serde_json::to_value(store.list::<Grant>().unwrap()).unwrap();
    assert_eq!(profiles[0]["name"], "frozen Go");
    assert_eq!(grants[0]["name"], "frozen Go");
    store
        .set_enabled::<Profile>(profiles[0]["id"].as_str().unwrap(), 1, false)
        .unwrap();
    let id = grants[0]["id"].as_str().unwrap();
    store.set_enabled::<Grant>(id, 1, false).unwrap();
    go("verify");
    let grant = serde_json::to_value(store.get::<Grant>(id, 0).unwrap()).unwrap();
    assert_eq!(grant["revision"], 3);
    assert_eq!(grant["enabled"], true);
}
