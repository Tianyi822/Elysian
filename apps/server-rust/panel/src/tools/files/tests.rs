use super::*;
use crate::{
    platform::{Platform, SystemSource},
    tools::{Authority, Catalogs, Lease, Registry, arguments_digest},
};
use serde::Deserialize;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

fn catalog(root: &Path, authority: &Authority, files: FileTools) -> Catalogs {
    let platform = Platform::new(Arc::new(SystemSource), root.to_owned());
    Catalogs::new_with_files(Registry::new(authority.clone(), vec![]), platform, files)
}

fn binding(tool: &str, args: &Value) -> Binding {
    Binding {
        run: "run".into(),
        operation: "operation".into(),
        dispatch: "dispatch".into(),
        tool: tool.into(),
        arguments_digest: arguments_digest(args).unwrap(),
        snapshot_digest: "fixture".into(),
        catalog: file_catalog_digest().into(),
    }
}

async fn call(lease: &Lease, auth: &Authority, tool: &str, args: Value) -> Result<Value> {
    let ticket = auth.issue(binding(tool, &args))?;
    lease
        .lookup(tool)
        .unwrap()
        .execute(ticket, args, CancellationToken::new())
        .await
}

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let mut entropy = [0; 8];
        getrandom::fill(&mut entropy).unwrap();
        let path = fs::canonicalize("/tmp").unwrap().join(format!(
            "elysian-file-test-{:016x}",
            u64::from_ne_bytes(entropy)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn descriptor_digests_match_the_go_registry_and_agent_catalog() {
    let inventory: Value =
        serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap();
    let go: Vec<_> = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["name"].as_str().unwrap().starts_with("file_"))
        .collect();
    let rust = file_descriptors();
    assert_eq!(go.len(), rust.len());
    for (reference, descriptor) in go.into_iter().zip(rust) {
        let current: Value = serde_json::from_str(descriptor.get()).unwrap();
        let actual = digest(descriptor.get().as_bytes());
        assert_eq!(current["name"], reference["name"]);
        assert_eq!(current["metadata"]["version"], reference["version"]);
        assert_eq!(actual, reference["registryDigest"]);
        assert_eq!(actual, reference["agentDigest"]);
    }
}

#[tokio::test]
async fn file_calls_recheck_the_committed_dispatch_and_require_the_same_root_identity() {
    let temp = Temp::new();
    let work = temp.0.join("work");
    fs::create_dir(&work).unwrap();
    let root = work.to_str().unwrap();
    let grant = RootGrant::configured(root.into(), true).unwrap();
    let read_only = RootGrant::configured(root.into(), false).unwrap();
    assert!(RootGrant::inspect(root.into(), true).is_err());
    let checks = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));
    let shared_checks = checks.clone();
    let shared_revocation = revoked.clone();
    let auth = Authority::new(move |binding| {
        assert_eq!(binding.dispatch, "dispatch");
        let check = shared_checks.fetch_add(1, SeqCst);
        if shared_revocation.load(SeqCst) && check == 2 {
            return Err("dispatch revoked".into());
        }
        Ok(())
    });
    let resolutions = Arc::new(AtomicUsize::new(0));
    let shared_resolutions = resolutions.clone();
    let writes = Arc::new(AtomicBool::new(true));
    let shared_writes = writes.clone();
    let files = Files::new(&temp.0, &temp.0);
    let tools = FileTools::new(files.clone(), move |binding, _, write| {
        assert_eq!(binding.operation, "operation");
        shared_resolutions.fetch_add(1, SeqCst);
        if write && !shared_writes.load(SeqCst) {
            return Ok(read_only.clone());
        }
        Ok(grant.clone())
    });
    let catalogs = catalog(&work, &auth, tools);
    let lease = catalogs
        .acquire(file_catalog_digest(), CancellationToken::new())
        .await
        .unwrap();
    let write = lease.lookup("file_write").unwrap();
    let args = json!({"root":root,"path":"new.txt","expected":"missing","content":"text"});
    let wrong = json!({"root":temp.0,"path":"new.txt","expected":"missing","content":"text"});
    let invalid = json!({"root":root,"path":"new.txt","expected":"missing","content":1});
    let token = CancellationToken::new();
    let ticket = auth.issue(binding("file_write", &args)).unwrap();
    assert!(
        write
            .execute(ticket.clone(), invalid, token.clone())
            .await
            .unwrap_err()
            .contains("tool-arguments-rejected")
    );
    assert!(
        write
            .execute(ticket.clone(), wrong.clone(), token.clone())
            .await
            .unwrap_err()
            .contains("匹配")
    );
    assert_eq!(resolutions.load(SeqCst), 0);
    assert_eq!(checks.load(SeqCst), 1);

    revoked.store(true, SeqCst);
    assert_eq!(
        write
            .execute(ticket.clone(), args.clone(), token.clone())
            .await
            .unwrap_err(),
        "dispatch revoked"
    );
    assert!(!work.join("new.txt").exists());
    assert_eq!(resolutions.load(SeqCst), 0);
    assert!(
        write
            .execute(ticket, args.clone(), token.clone())
            .await
            .unwrap_err()
            .contains("已使用")
    );
    assert_eq!(
        call(&lease, &auth, "file_write", wrong).await.unwrap_err(),
        "业务目录未授权"
    );
    writes.store(false, SeqCst);
    assert_eq!(
        call(&lease, &auth, "file_write", args.clone())
            .await
            .unwrap_err(),
        "业务目录未授权"
    );
    assert!(!work.join("new.txt").exists());

    writes.store(true, SeqCst);
    assert_eq!(
        call(&lease, &auth, "file_write", args.clone())
            .await
            .unwrap()["created"],
        true
    );
    assert_eq!(fs::read_to_string(work.join("new.txt")).unwrap(), "text");
    fs::rename(&work, temp.0.join("old")).unwrap();
    fs::create_dir(&work).unwrap();
    assert!(
        call(&lease, &auth, "file_write", args.clone())
            .await
            .unwrap_err()
            .contains("身份已变化")
    );
    assert!(!work.join("new.txt").exists());
    lease.release().await.unwrap();
    assert!(
        write
            .execute(
                auth.issue(binding("file_write", &args)).unwrap(),
                args,
                token
            )
            .await
            .unwrap_err()
            .contains("停用")
    );
    catalogs.close().await.unwrap();
    files.close_transfers().await;
}

#[derive(Deserialize)]
struct Receipt {
    tool: String,
    args: Value,
    arguments_digest: String,
    result: Option<Value>,
    error: Option<String>,
}

#[tokio::test]
#[ignore = "requires the frozen Go Agent file fixtures"]
async fn frozen_go_agent_files_interop() {
    let fixture = std::env::var_os("ELYSIAN_AGENT_FILE_RECEIPTS").unwrap();
    let receipts: Vec<Receipt> = serde_json::from_slice(&fs::read(fixture).unwrap()).unwrap();
    let root = PathBuf::from(receipts[0].args["root"].as_str().unwrap());
    let panel = root.parent().unwrap();
    let files = Files::new(panel, panel);
    let grant = RootGrant::configured(root.to_str().unwrap().into(), true).unwrap();
    let auth = Authority::new(|_| Ok(()));
    let catalogs = catalog(
        &root,
        &auth,
        FileTools::new(files.clone(), move |_, _, _| Ok(grant.clone())),
    );
    let lease = catalogs
        .acquire(file_catalog_digest(), CancellationToken::new())
        .await
        .unwrap();
    let readme = root.join("readme.txt");
    let original = fs::metadata(&readme).unwrap();
    for Receipt {
        tool,
        args,
        arguments_digest: go_digest,
        result,
        error,
    } in receipts
    {
        let expected = match (result, error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("Go receipt had no outcome"),
        };
        let label = format!("{tool} {}", args["path"]);
        assert_eq!(arguments_digest(&args).unwrap(), go_digest, "{label}");
        let replaced = tool == "file_write" && args["path"] == "readme.txt" && expected.is_ok();
        assert_eq!(call(&lease, &auth, &tool, args).await, expected, "{label}");
        if replaced {
            let current = fs::metadata(&readme).unwrap();
            assert_eq!(
                (current.mode(), current.uid(), current.gid()),
                (original.mode(), original.uid(), original.gid())
            );
        }
    }
    let copy = root.join("folder/copy.txt");
    assert_eq!(fs::read_to_string(&copy).unwrap(), "新内容 <&>\u{2028}");
    assert_eq!(
        fs::metadata(copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(fs::read(root.join("new.txt")).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(root.join(".env.local")).unwrap(),
        "hidden"
    );
    for path in ["readme.txt", "moved.txt", ".env.new"] {
        assert!(!root.join(path).exists());
    }
    assert!(fs::read_dir(&root).unwrap().all(|row| {
        !row.unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".elysian-")
    }));
    lease.release().await.unwrap();
    catalogs.close().await.unwrap();
    files.close_transfers().await;
}
