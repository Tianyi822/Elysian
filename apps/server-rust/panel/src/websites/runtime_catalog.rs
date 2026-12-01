use super::{
    runtime_sources::fetch,
    versions::{Catalog, digits, java_normalized},
};
use crate::atomic_file::atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use time::{
    Duration, OffsetDateTime, format_description::well_known::Rfc3339, macros::format_description,
};
use tokio::sync::watch;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const TTL: Duration = Duration::hours(6);
const RETRY: Duration = Duration::minutes(1);
const STOPPED: &str = "网站运行时目录服务已停止";

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub catalog: Catalog,
    pub fetched_at: String,
    pub stale: bool,
    pub detail: Option<String>,
}

type Result = std::result::Result<Arc<Report>, String>;

#[derive(Clone)]
pub struct RuntimeCatalog(Arc<Inner>);

struct Inner {
    path: PathBuf,
    state: Mutex<State>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Default)]
struct State {
    initialized: bool,
    current: Option<Cached>,
    pending: Option<watch::Receiver<Option<Result>>>,
}

struct Cached {
    report: Arc<Report>,
    next: OffsetDateTime,
}

impl RuntimeCatalog {
    pub fn new(root: &Path) -> Self {
        Self(Arc::new(Inner {
            path: root.join("state/website-runtime-catalog.json"),
            state: Mutex::new(State::default()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    pub async fn get(&self) -> Result {
        let mut pending = {
            let mut state = self.0.state.lock().expect("runtime catalog state lock");
            if self.0.stop.is_cancelled() {
                return Err(STOPPED.into());
            }
            if let Some(cached) = &state.current
                && OffsetDateTime::now_utc() < cached.next
            {
                return Ok(cached.report.clone());
            }
            if let Some(pending) = &state.pending {
                pending.clone()
            } else {
                let (outcome, pending) = watch::channel(None);
                let service = self.0.clone();
                let initialized = state.initialized;
                state.pending = Some(pending.clone());
                self.0.tasks.spawn(async move {
                    let result = service.refresh(initialized, fetch).await;
                    let mut state = service.state.lock().expect("runtime catalog state lock");
                    state.pending = None;
                    outcome.send_replace(Some(result));
                });
                pending
            }
        };
        pending
            .wait_for(Option::is_some)
            .await
            .map_err(|_| STOPPED)?
            .as_ref()
            .expect("ready catalog")
            .clone()
    }

    pub async fn close(&self) {
        {
            let _state = self.0.state.lock().expect("runtime catalog state lock");
            self.0.stop.cancel();
            self.0.tasks.close();
        }
        self.0.tasks.wait().await;
    }
}

impl Inner {
    async fn refresh(
        &self,
        initialized: bool,
        source: impl AsyncFnOnce(time::Date) -> std::result::Result<Catalog, String>,
    ) -> Result {
        if !initialized {
            let path = self.path.clone();
            let loaded = tokio::task::spawn_blocking(move || load(&path))
                .await
                .ok()
                .flatten();
            let mut state = self.state.lock().expect("runtime catalog state lock");
            state.initialized = true;
            state.current = loaded;
            if let Some(cached) = &state.current
                && OffsetDateTime::now_utc() < cached.next
            {
                return Ok(cached.report.clone());
            }
        }

        let catalog = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(STOPPED.into()),
            result = source(OffsetDateTime::now_utc().date()) => result,
        };
        match catalog {
            Ok(catalog) => {
                let mut report = Report {
                    catalog,
                    fetched_at: OffsetDateTime::now_utc()
                        .format(format_description!(
                            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                        ))
                        .map_err(|_| "运行时版本目录时间无效")?,
                    stale: false,
                    detail: None,
                };
                let path = self.path.clone();
                let bytes = serde_json::to_vec(&report).map_err(|_| "运行时版本目录序列化失败")?;
                if !matches!(
                    tokio::task::spawn_blocking(move || atomic_write(&path, &bytes)).await,
                    Ok(Ok(()))
                ) {
                    report.detail = Some("版本目录已更新，持久缓存写入失败".into());
                }
                Ok(self.save_current(report, TTL))
            }
            Err(detail) => {
                let mut state = self.state.lock().expect("runtime catalog state lock");
                let Some(cached) = &mut state.current else {
                    return Err(format!("无法获取正式运行时版本：{detail}"));
                };
                let report = Report {
                    catalog: cached.report.catalog.clone(),
                    fetched_at: cached.report.fetched_at.clone(),
                    stale: true,
                    detail: Some(format!(
                        "版本目录更新失败，正在使用上次获取的缓存：{detail}"
                    )),
                };
                *cached = Cached::new(report, RETRY);
                Ok(cached.report.clone())
            }
        }
    }

    fn save_current(&self, report: Report, ttl: Duration) -> Arc<Report> {
        let cached = Cached::new(report, ttl);
        let report = cached.report.clone();
        self.state
            .lock()
            .expect("runtime catalog state lock")
            .current = Some(cached);
        report
    }
}

impl Cached {
    fn new(report: Report, ttl: Duration) -> Self {
        Self {
            report: Arc::new(report),
            next: OffsetDateTime::now_utc() + ttl,
        }
    }
}

fn load(path: &Path) -> Option<Cached> {
    let mut value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    value
        .get_mut("catalog")?
        .get_mut("java")?
        .as_array_mut()?
        .retain_mut(|entry| {
            let Some(version) = entry.get("version").and_then(Value::as_str) else {
                return true;
            };
            if digits(version) {
                return false;
            }
            if let Some(normalized) = java_normalized(version) {
                entry["version"] = Value::String(normalized);
            }
            true
        });
    let report: Report = serde_json::from_value(value).ok()?;
    report.catalog.validate().ok()?;
    let fetched_at = OffsetDateTime::parse(&report.fetched_at, &Rfc3339).ok()?;
    (fetched_at <= OffsetDateTime::now_utc()).then(|| Cached {
        report: Arc::new(report),
        next: fetched_at + TTL,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn fetch_failure_retains_an_older_catalog_and_delays_retry() {
        let service = RuntimeCatalog::new(Path::new("/unused-runtime-catalog-test"));
        let release = |version, image| json!({"version":version,"image":image,"maintenance":"maintained","checkedAt":"2026-10-02"});
        let report: Report = serde_json::from_value(json!({
            "catalog": {
                "java": [release("21.0.0+35", "eclipse-temurin:21_35-jre")],
                "node": [release("22.15.2", "node:22.15.2")],
                "go": [release("1.25.8", "golang:1.25.8")],
                "python": [release("3.13.1", "python:3.13.1-slim")],
            },
            "fetchedAt": "2026-10-02T06:00:00Z", "stale": false, "detail": null,
        }))
        .unwrap();
        let old = service.0.save_current(report, Duration::ZERO);
        let stale = service
            .0
            .refresh(true, async |_| Err("供应方暂不可用".into()))
            .await
            .unwrap();
        assert!(stale.stale);
        assert_eq!(stale.catalog, old.catalog);
        assert_eq!(stale.fetched_at, old.fetched_at);
        assert_eq!(
            stale.detail.as_deref(),
            Some("版本目录更新失败，正在使用上次获取的缓存：供应方暂不可用")
        );
        assert!(Arc::ptr_eq(&stale, &service.get().await.unwrap()));
        service.close().await;
        assert_eq!(service.get().await.unwrap_err(), STOPPED);
    }
}
