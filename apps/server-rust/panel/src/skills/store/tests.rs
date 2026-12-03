use super::*;
use serde_json::json;

#[tokio::test]
async fn queued_import_cancel_and_close_preserve_distinct_terminal_receipts() {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = disk::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(
        std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(fs::id("skill-test-").unwrap()),
    );
    let config = scratch.0.join("skills.json");
    let packages = scratch.0.join("data");
    let store = Arc::new(Store::open(&config, &packages).unwrap());
    let permit = store.slot.acquire().await.unwrap();
    let start = |request_id| {
        let input = serde_json::from_value(json!({
            "requestId":request_id,"source":{"kind":"directory","path":"/fixture/source"},"enabled":true
        })).unwrap();
        store
            .start(input, None, CancellationToken::new())
            .unwrap()
            .0
    };
    let cancel = start("cancel-skill");
    let interrupted = start("interrupt-skill");
    let receipt = store.cancel_import(cancel.id()).unwrap();
    assert!(receipt.state == State::Cancelled);
    assert!(!receipt.cancel_requested_at.is_empty());
    assert!(!receipt.ended_at.is_empty());
    assert!(
        matches!(store.delete_import(interrupted.id()), Err(error) if error.code == "import-not-finished")
    );
    tokio::time::timeout(Duration::from_secs(5), store.close())
        .await
        .unwrap();
    drop(permit);

    let reopened = Store::open(&config, &packages).unwrap();
    assert!(reopened.get_import(cancel.id()).unwrap().state == State::Cancelled);
    let receipt = reopened.get_import(interrupted.id()).unwrap();
    assert!(receipt.state == State::Interrupted);
    assert_eq!(receipt.error.unwrap().code, "import-interrupted");
    assert!(
        disk::read_dir(packages.join(".staging"))
            .unwrap()
            .next()
            .is_none()
    );
}
