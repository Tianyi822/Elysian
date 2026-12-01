use elysian_panel::platform::{DiskUsage, HostSource, Platform};
use elysian_panel::tools::{Authority, Binding, Catalogs, NAME, Registry, catalog_digest, digest};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    expected: Value,
}
type DiskTuple = (u64, u64, u64, String);
#[derive(Deserialize)]
struct Input {
    memory: Option<String>,
    first: Option<String>,
    second: Option<String>,
    load: Option<String>,
    root: Option<DiskTuple>,
    data: Option<DiskTuple>,
}
struct Source {
    input: Input,
    cpu_reads: AtomicUsize,
}

impl HostSource for Source {
    fn now(&self) -> String {
        "2026-10-17T02:00:00Z".into()
    }
    fn read(&self, path: &str) -> Option<String> {
        match path {
            "/proc/stat" if self.cpu_reads.fetch_add(1, Ordering::Relaxed) == 0 => {
                self.input.first.clone()
            }
            "/proc/stat" => self.input.second.clone(),
            "/proc/meminfo" => self.input.memory.clone(),
            "/proc/loadavg" => self.input.load.clone(),
            _ => panic!("unexpected path {path}"),
        }
    }
    fn disk(&self, path: &Path) -> Option<DiskUsage> {
        let mount = match path.to_str()? {
            "/" => &self.input.root,
            "/fixture/.Elysian" => &self.input.data,
            _ => panic!("unexpected mount"),
        };
        mount.as_ref().map(|(total, used, free, device)| DiskUsage {
            total: *total,
            used: *used,
            free: *free,
            device: device.clone(),
        })
    }
    fn interval(&self) -> Duration {
        Duration::ZERO
    }
}

// JSON has a single number type. Compare numbers by value and every other node exactly.
fn same_json(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|w| same_json(v, w)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same_json(v, w))
        }
        _ => left == right,
    }
}

#[tokio::test]
async fn host_receipts_match_frozen_go() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../compat/host.json")).unwrap();
    for case in cases {
        let id = catalog_digest();
        let binding = Binding {
            run: "r".into(),
            operation: "o".into(),
            dispatch: "d".into(),
            tool: NAME.into(),
            arguments_digest: digest(br#"{"scope":"host"}"#),
            snapshot_digest: "snapshot".into(),
            catalog: id.clone(),
        };
        let saved = binding.clone();
        let auth = Authority::new(move |candidate| {
            if *candidate == saved {
                Ok(())
            } else {
                Err("binding".into())
            }
        });
        let platform = Platform::new(
            Arc::new(Source {
                input: case.input,
                cpu_reads: 0.into(),
            }),
            "/fixture/.Elysian".into(),
        );
        let catalogs = Catalogs::new(Registry::new(auth.clone(), vec![]), platform);
        let lease = catalogs
            .acquire(&id, CancellationToken::new())
            .await
            .unwrap();
        let result = lease
            .lookup(NAME)
            .unwrap()
            .execute(
                auth.issue(binding).unwrap(),
                json!({"scope":"host"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            same_json(&result, &case.expected),
            "{}: {result}",
            case.name
        );
        println!("host-receipt {} {result}", case.name);
        lease.release().await.unwrap();
        catalogs.close().await.unwrap();
    }
}
