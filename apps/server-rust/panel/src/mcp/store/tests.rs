use super::*;
use serde_json::json;

const GO_STORE: &[u8] = include_bytes!("../../../../compat/mcp-store.json");

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn opens_frozen_go_store_and_preserves_only_omitted_credentials_on_revision() {
    let scratch = Scratch(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
    fs::create_dir(&scratch.0).unwrap();
    let path = scratch.0.join("mcp.json");
    fs::write(&path, GO_STORE).unwrap();
    let store = Store::open(&path).unwrap();
    let baseline = store.list().unwrap().pop().unwrap();
    let id = &baseline.id;
    let digest = "6180e98719cc8f08a04d950b58c54f60a923da80b4e12768f9d0ae1544bd4523";
    let catalog = store.catalog(id, 1, digest).unwrap();
    assert_eq!(catalog.digest, digest);
    assert_eq!(catalog.fetched_at, "0001-01-01T00:00:00Z");
    let mut fields = json!({"name":"updated","transport":"streamable-http",
        "url":"https://example.test/mcp","active":true});
    let kept = store
        .update(id, 1, serde_json::from_value(fields.clone()).unwrap())
        .unwrap();
    assert_eq!(kept.revision, 2);
    assert!(kept.has_credential);
    assert!(
        serde_json::to_value(kept)
            .unwrap()
            .get("credential")
            .is_none()
    );
    fields["credential"] = json!("");
    let cleared = store
        .update(id, 2, serde_json::from_value(fields).unwrap())
        .unwrap();
    assert_eq!(cleared.revision, 3);
    assert!(!cleared.has_credential);
    let reopened = Store::open(&path).unwrap();
    let records = reopened.doc.lock().unwrap();
    assert_eq!(
        records.resolve(id, 1, true).unwrap().credential,
        "fixture-secret"
    );
    assert_eq!(
        records.resolve(id, 2, true).unwrap().credential,
        "fixture-secret"
    );
    assert_eq!(records.resolve(id, 3, true).unwrap().credential, "");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
