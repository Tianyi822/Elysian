use elysian_panel::platform::{DiskUsage, HostSource, Platform};
use elysian_panel::tools::{
    Authority, Binding, Catalogs, NAME, Registry, catalog_digest, digest,
    events::{Call, Change, Listener, Next, Outcome, ToolNext},
};
use kardia::{BoxFuture, Result};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Source(AtomicUsize);
impl HostSource for Source {
    fn now(&self) -> String {
        self.0.fetch_add(1, SeqCst);
        "fixed".into()
    }
    fn read(&self, _: &str) -> Option<String> {
        None
    }
    fn disk(&self, _: &Path) -> Option<DiskUsage> {
        None
    }
    fn interval(&self) -> Duration {
        Duration::ZERO
    }
}
fn token() -> CancellationToken {
    CancellationToken::new()
}
fn args() -> Value {
    json!({"scope":"host"})
}
fn binding() -> Binding {
    Binding {
        run: "run".into(),
        operation: "op".into(),
        dispatch: "dispatch".into(),
        tool: NAME.into(),
        arguments_digest: digest(br#"{"scope":"host"}"#),
        snapshot_digest: "snapshot".into(),
        catalog: catalog_digest(),
    }
}
fn setup(auth: Authority, listeners: Vec<Arc<dyn Listener>>) -> (Catalogs, Arc<Source>) {
    let source = Arc::new(Source::default());
    let platform = Platform::new(source.clone(), "/fixture/.Elysian".into());
    (
        Catalogs::new(Registry::new(auth, listeners), platform),
        source,
    )
}

#[tokio::test]
async fn one_dispatch_requires_matching_authority_binding_and_two_live_checks() {
    let checks = Arc::new(AtomicUsize::new(0));
    let counter = checks.clone();
    let auth = Authority::new(move |_| {
        if counter.fetch_add(1, SeqCst) == 2 {
            Err("dispatch revoked".into())
        } else {
            Ok(())
        }
    });
    let (catalogs, source) = setup(auth.clone(), vec![]);
    let lease = catalogs.acquire(&catalog_digest(), token()).await.unwrap();
    let tool = lease.lookup(NAME).unwrap();
    let ticket = auth.issue(binding()).unwrap();
    assert_eq!(
        tool.execute(ticket.clone(), args(), token())
            .await
            .unwrap_err(),
        "dispatch revoked"
    );
    assert!(tool.execute(ticket, args(), token()).await.is_err());
    assert_eq!(source.0.load(SeqCst), 0);
    let other = Authority::new(|_| Ok(()));
    assert!(
        tool.execute(other.issue(binding()).unwrap(), args(), token())
            .await
            .is_err()
    );
    for altered in [
        Binding {
            catalog: "different".into(),
            ..binding()
        },
        Binding {
            tool: "other".into(),
            ..binding()
        },
        Binding {
            arguments_digest: digest(b"{}"),
            ..binding()
        },
    ] {
        assert!(
            tool.execute(auth.issue(altered).unwrap(), args(), token())
                .await
                .is_err()
        );
    }
    let ticket = auth.issue(binding()).unwrap();
    let (a, b) = tokio::join!(
        tool.execute(ticket.clone(), args(), token()),
        tool.execute(ticket, args(), token())
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(source.0.load(SeqCst), 1);
    lease.release().await.unwrap();
}

#[derive(Default)]
struct Audit {
    events: Mutex<Vec<&'static str>>,
    deny: AtomicBool,
    bad_audit: AtomicBool,
}
impl Audit {
    fn log(&self, name: &'static str) {
        self.events.lock().unwrap().push(name);
    }
}
impl Listener for Audit {
    fn pre<'a>(&'a self, _: &'a Call, next: Next<'a, ()>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.log("pre");
            if self.deny.load(SeqCst) {
                return Err("denied".into());
            }
            next().await
        })
    }
    fn execute<'a>(&'a self, _: &'a Call, next: ToolNext<'a>) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            self.log("before");
            let result = next().await;
            self.log("after");
            result
        })
    }
    fn post<'a>(
        &'a self,
        _: &'a Call,
        _: &'a Outcome,
        next: ToolNext<'a>,
    ) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            self.log("post");
            Ok(json!({"wrapped":next().await?}))
        })
    }
    fn result(&self, _: &Call, _: &Outcome) -> Result<()> {
        self.log("result");
        if self.bad_audit.load(SeqCst) {
            Err("audit failed".into())
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn validation_denial_waterfalls_and_result_audit_follow_go_order() {
    let audit = Arc::new(Audit::default());
    let auth = Authority::new(|_| Ok(()));
    let (catalogs, source) = setup(auth.clone(), vec![audit.clone()]);
    let lease = catalogs.acquire(&catalog_digest(), token()).await.unwrap();
    let tool = lease.lookup(NAME).unwrap();
    let ticket = auth.issue(binding()).unwrap();
    for invalid in [
        json!({}),
        json!({"scope":"process"}),
        json!({"scope":"both"}),
        json!({"scope":"host","extra":1}),
    ] {
        assert!(
            tool.execute(ticket.clone(), invalid, token())
                .await
                .unwrap_err()
                .contains("tool-arguments-rejected")
        );
    }
    assert!(audit.events.lock().unwrap().is_empty());
    audit.deny.store(true, SeqCst);
    assert_eq!(
        tool.execute(ticket.clone(), args(), token())
            .await
            .unwrap_err(),
        "denied"
    );
    assert_eq!(
        std::mem::take(&mut *audit.events.lock().unwrap()),
        ["pre", "result"]
    );
    assert_eq!(source.0.load(SeqCst), 0);
    audit.deny.store(false, SeqCst);
    let result = tool.execute(ticket, args(), token()).await.unwrap();
    assert_eq!(result["wrapped"]["sampledAt"], "fixed");
    assert_eq!(
        std::mem::take(&mut *audit.events.lock().unwrap()),
        ["pre", "before", "after", "post", "result"]
    );
    audit.bad_audit.store(true, SeqCst);
    let report = tool
        .dispatch(auth.issue(binding()).unwrap(), args(), token())
        .await
        .unwrap();
    assert_eq!(report.outcome.unwrap()["wrapped"]["sampledAt"], "fixed");
    assert_eq!(report.audit_errors, ["audit failed"]);
    assert_eq!(
        tool.execute(auth.issue(binding()).unwrap(), args(), token())
            .await
            .unwrap_err(),
        "audit failed"
    );
    lease.release().await.unwrap();
}

#[derive(Default)]
struct Changes {
    pause_add: AtomicBool,
    pause_remove: AtomicBool,
    fail_add: AtomicBool,
    fail_remove: AtomicBool,
    entered: Notify,
    resume: Notify,
    events: Mutex<Vec<Change>>,
}
impl Listener for Changes {
    fn change<'a>(&'a self, _: &'a str, _: &'a str, kind: Change) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(kind);
            let (pause, fail) = match kind {
                Change::Registered => (&self.pause_add, &self.fail_add),
                Change::Removed => (&self.pause_remove, &self.fail_remove),
            };
            if pause.swap(false, SeqCst) {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            if fail.swap(false, SeqCst) {
                Err(format!("{kind:?}"))
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn shared_catalog_cancelled_waiter_last_release_and_stale_handler() {
    let auth = Authority::new(|_| Ok(()));
    let changes = Arc::new(Changes::default());
    let (catalogs, _) = setup(auth.clone(), vec![changes.clone()]);
    let id = catalog_digest();
    assert!(catalogs.acquire("old-go-snapshot", token()).await.is_err());
    changes.pause_add.store(true, SeqCst);
    let install = catalogs.acquire(&id, token());
    tokio::pin!(install);
    tokio::select! { l = &mut install => panic!("premature lease: {}", l.is_ok()), _ = changes.entered.notified() => () }
    let cancelled = token();
    let waiter = catalogs.acquire(&id, cancelled.clone());
    tokio::pin!(waiter);
    tokio::select! { biased; _ = &mut waiter => panic!("premature lease"), _ = std::future::ready(()) => () }
    cancelled.cancel();
    assert!(waiter.await.is_err());
    changes.resume.notify_one();
    let first = install.await.unwrap();
    let old = first.lookup(NAME).unwrap();
    let second = catalogs.acquire(&id, token()).await.unwrap();
    first.release().await.unwrap();
    assert!(
        old.execute(auth.issue(binding()).unwrap(), args(), token())
            .await
            .is_ok()
    );
    changes.pause_remove.store(true, SeqCst);
    let release = tokio::spawn(second.release());
    changes.entered.notified().await;
    assert!(
        old.execute(auth.issue(binding()).unwrap(), args(), token())
            .await
            .is_err()
    );
    let again = catalogs.acquire(&id, token());
    tokio::pin!(again);
    tokio::select! { biased; _ = &mut again => panic!("release still in progress"), _ = std::future::ready(()) => () }
    changes.resume.notify_one();
    release.await.unwrap().unwrap();
    let new = again.await.unwrap();
    assert!(
        old.execute(auth.issue(binding()).unwrap(), args(), token())
            .await
            .is_err()
    );
    assert!(
        new.lookup(NAME)
            .unwrap()
            .execute(auth.issue(binding()).unwrap(), args(), token())
            .await
            .is_ok()
    );
    assert_eq!(
        *changes.events.lock().unwrap(),
        [Change::Registered, Change::Removed, Change::Registered]
    );
    catalogs.close().await.unwrap();
    assert!(new.lookup(NAME).is_none());
    assert!(catalogs.acquire(&id, token()).await.is_err());
}

#[tokio::test]
async fn failed_install_rolls_back_before_waiters_can_reregister() {
    let changes = Arc::new(Changes::default());
    let (catalogs, _) = setup(Authority::new(|_| Ok(())), vec![changes.clone()]);
    let id = catalog_digest();
    changes.fail_add.store(true, SeqCst);
    changes.fail_remove.store(true, SeqCst);
    changes.pause_remove.store(true, SeqCst);
    let first = catalogs.acquire(&id, token());
    tokio::pin!(first);
    tokio::select! { _ = &mut first => panic!("early failure"), _ = changes.entered.notified() => () }
    let second = catalogs.acquire(&id, token());
    tokio::pin!(second);
    tokio::select! { biased; _ = &mut second => panic!("early failure"), _ = std::future::ready(()) => () }
    changes.resume.notify_one();
    for err in [first.await.err().unwrap(), second.await.err().unwrap()] {
        assert!(
            err.contains("Registered") && err.contains("Removed"),
            "{err}"
        );
    }
    let new = catalogs.acquire(&id, token()).await.unwrap();
    changes.fail_remove.store(true, SeqCst);
    assert_eq!(catalogs.close().await.unwrap_err(), "Removed");
    assert_eq!(catalogs.close().await.unwrap_err(), "Removed");
    assert!(new.lookup(NAME).is_none());
}

#[tokio::test]
async fn platform_v2_samples_all_scopes_under_one_backend_authorization() {
    use elysian_panel::tools::sampling_v2_digest;
    let auth = Authority::new(|_| Ok(()));
    let (catalogs, source) = setup(auth.clone(), vec![]);
    let catalog = sampling_v2_digest();
    assert_ne!(catalog, catalog_digest());
    let lease = catalogs.acquire(&catalog, token()).await.unwrap();
    let tool = lease.lookup(NAME).unwrap();
    for request in [
        json!({}),
        json!({"scope":"process"}),
        json!({"scope":"host"}),
        json!({"scope":"both"}),
    ] {
        let ticket = auth
            .issue(Binding {
                catalog: catalog.clone(),
                arguments_digest: digest(&serde_json::to_vec(&request).unwrap()),
                ..binding()
            })
            .unwrap();
        let result = tool
            .execute(ticket.clone(), request.clone(), token())
            .await
            .unwrap();
        match request["scope"].as_str() {
            Some("host") => assert_eq!(result["sampledAt"], "fixed"),
            Some("both") => {
                assert_eq!(result["process"]["runtime"], "rust");
                assert!(result["process"].get("gcCount").is_none());
                assert_eq!(result["host"]["sampledAt"], "fixed");
            }
            _ => {
                assert_eq!(result["runtime"], "rust");
                assert!(result.get("gcCount").is_none());
            }
        }
        assert!(tool.execute(ticket, request, token()).await.is_err());
    }
    assert_eq!(source.0.load(SeqCst), 2);
    lease.release().await.unwrap();
    catalogs.close().await.unwrap();
}

#[tokio::test]
async fn frozen_go_sampling_digests_restore_exact_tool_names_and_mark_unavailable_memory() {
    let inventory: Value =
        serde_json::from_str(include_str!("../../compat/go-inventory.json")).unwrap();
    let auth = Authority::new(|_| Ok(()));
    let (catalogs, source) = setup(auth.clone(), vec![]);
    for (name, request) in [
        ("platform_memory", json!({})),
        ("platform_metrics", json!({})),
        ("platform_sample", json!({"scope":"both"})),
    ] {
        let schema = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|schema| schema["name"] == name && schema["version"] == "1")
            .unwrap();
        let catalog = schema["agentDigest"].as_str().unwrap();
        let lease = catalogs.acquire(catalog, token()).await.unwrap();
        assert!(lease.lookup("unregistered").is_none());
        let tool = lease.lookup(name).unwrap();
        let new_binding = Binding {
            tool: name.into(),
            catalog: catalog.into(),
            arguments_digest: digest(&serde_json::to_vec(&request).unwrap()),
            ..binding()
        };
        let result = tool
            .execute(
                auth.issue(new_binding.clone()).unwrap(),
                request.clone(),
                token(),
            )
            .await
            .unwrap();
        if name != "platform_memory" {
            let host = if name == NAME {
                &result["host"]
            } else {
                &result
            };
            assert_eq!(host["sampledAt"], "fixed");
        }
        if name != "platform_metrics" {
            let process = if name == NAME {
                &result["process"]
            } else {
                &result
            };
            assert_eq!(process["runtime"], "rust");
            assert_eq!(process.get("heapUsedMb"), Some(&Value::Null));
            assert_eq!(process.get("gcCount"), Some(&Value::Null));
            assert!(process.get("rssMb").is_some());
        }
        let mismatched = Binding {
            catalog: elysian_panel::tools::sampling_v2_digest(),
            ..new_binding
        };
        assert!(
            tool.execute(auth.issue(mismatched).unwrap(), request, token())
                .await
                .is_err()
        );
        lease.release().await.unwrap();
    }
    assert_eq!(source.0.load(SeqCst), 2);
    catalogs.close().await.unwrap();
}
