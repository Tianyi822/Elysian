mod sample;
mod store;

use axum::{body::Bytes, http::HeaderMap};
use futures_util::{Stream, stream};
use sample::{Load, Point, Readings, now_ms};
use serde::Serialize;
use std::{
    collections::HashMap,
    convert::Infallible,
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use store::{HOUR, Store, WEEK};
use time::OffsetDateTime;
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, interval_at},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    boot_id: String,
    store: Option<Mutex<Store>>,
    hub: Mutex<Hub>,
    stop: CancellationToken,
}

#[derive(Default)]
struct Hub {
    emitted: u64,
    next_subscriber: u64,
    latest: Option<(String, Bytes)>,
    publishers: HashMap<u64, mpsc::Sender<Bytes>>,
}

#[derive(Serialize)]
struct Envelope<'a> {
    id: &'a str,
    name: &'static str,
    at: String,
    payload: Payload<'a>,
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    readings: Readings,
    load: &'a Load,
}

struct Subscriber {
    owner: Metrics,
    retry: bool,
    key: u64,
    incoming: mpsc::Receiver<Bytes>,
    heartbeat: tokio::time::Interval,
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.owner
            .0
            .hub
            .lock()
            .unwrap()
            .publishers
            .remove(&self.key);
    }
}

impl Metrics {
    pub fn start(root: &Path, stop: CancellationToken) -> io::Result<(Self, JoinHandle<()>)> {
        let path = root.join("data");
        let store = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .and_then(|()| Store::open(&path.join("metrics.sqlite")).map_err(io::Error::other));
        let store = match store {
            Ok(store) => Some(Mutex::new(store)),
            Err(error) => {
                eprintln!("指标库不可用，实时读数仍可使用：{error}");
                None
            }
        };
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
        id[6] = id[6] & 0x0f | 0x40;
        id[8] = id[8] & 0x3f | 0x80;
        let hex = id
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let boot_id = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        let owner = Self(Arc::new(Inner {
            boot_id,
            store,
            hub: Mutex::default(),
            stop,
        }));
        let running = owner.clone();
        let task = tokio::spawn(async move {
            let mut tick = interval(Duration::from_secs(5));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut prior = None;
            let mut warned = false;
            loop {
                tokio::select! {
                    biased;
                    _ = running.0.stop.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let service = running.clone();
                let result =
                    tokio::task::spawn_blocking(move || match sample::sample(prior.as_ref()) {
                        Ok((point, load, next)) => {
                            if !service.0.stop.is_cancelled() {
                                if let Some(store) = &service.0.store {
                                    let _ = store.lock().unwrap().record(point);
                                }
                                service.publish(point, &load);
                            }
                            (Some(next), None)
                        }
                        Err(error) => (prior, Some(error)),
                    })
                    .await;
                let Ok((next, error)) = result else {
                    break;
                };
                prior = next;
                if let Some(error) = error
                    && !warned
                {
                    eprintln!("资源采样失败：{error}");
                    warned = true;
                }
            }
        });
        Ok((owner, task))
    }

    fn publish(&self, point: Point, load: &Load) {
        let mut hub = self.0.hub.lock().unwrap();
        hub.emitted += 1;
        let id = format!("{}.{}", self.0.boot_id, hub.emitted);
        let at =
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(point.ts) * 1_000_000).unwrap();
        let at = format!(
            "{}T{:02}:{:02}:{:02}.{:03}Z",
            at.date(),
            at.hour(),
            at.minute(),
            at.second(),
            at.millisecond()
        );
        let payload = Payload {
            readings: point.metrics,
            load,
        };
        let data = serde_json::to_string(&Envelope {
            id: &id,
            name: "resource/sample",
            at,
            payload,
        })
        .expect("serializable sample");
        let frame = Bytes::from(format!(
            "event: resource/sample\nid: {id}\ndata: {data}\n\n"
        ));
        for receiver in hub.publishers.values() {
            let _ = receiver.try_send(frame.clone());
        }
        hub.latest = Some((id, frame));
    }

    pub(crate) async fn history(&self, range: i64) -> Vec<Point> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let samples = service
                .0
                .store
                .as_ref()
                .and_then(|store| store.lock().unwrap().history(range, now_ms()).ok());
            samples.unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    }

    pub(crate) fn stream(
        &self,
        headers: &HeaderMap,
        query: &str,
    ) -> Option<impl Stream<Item = Result<Bytes, Infallible>> + use<>> {
        let last = headers
            .get("last-event-id")
            .and_then(|head| head.to_str().ok())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| query_param(query, "lastEventId"))
            .unwrap_or_default();
        let sub = {
            let mut hub = self.0.hub.lock().unwrap();
            if hub.publishers.len() >= 8 {
                return None;
            }
            let (tx, rx) = mpsc::channel(32);
            if let Some((id, bytes)) = &hub.latest
                && id != &last
            {
                let _ = tx.try_send(bytes.clone());
            }
            hub.next_subscriber += 1;
            let key = hub.next_subscriber;
            hub.publishers.insert(key, tx);
            let rate = Duration::from_secs(15);
            Subscriber {
                owner: self.clone(),
                key,
                incoming: rx,
                retry: true,
                heartbeat: interval_at(Instant::now() + rate, rate),
            }
        };
        Some(stream::unfold(sub, |mut sub| async move {
            let bytes = if std::mem::take(&mut sub.retry) {
                Bytes::from_static(b"retry: 5000\n\n")
            } else {
                tokio::select! {
                    biased;
                    _ = sub.owner.0.stop.cancelled() => return None,
                    _ = sub.heartbeat.tick() => Bytes::from_static(b": keep-alive\n\n"),
                    message = sub.incoming.recv() => message?,
                }
            };
            Some((Ok(bytes), sub))
        }))
    }
}

pub(crate) fn query_param(query: &str, name: &str) -> Option<String> {
    form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

pub(crate) fn range_ms(query: &str) -> Option<i64> {
    match query_param(query, "range")?.as_str() {
        "5m" => Some(5 * 60_000),
        "30m" => Some(30 * 60_000),
        "1h" => Some(HOUR),
        "5h" => Some(5 * HOUR),
        "7d" => Some(WEEK),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{StreamExt, pin_mut};

    #[tokio::test]
    async fn streams_latest_once_with_limits_and_releases_permit_on_drop() {
        let metrics = Metrics(Arc::new(Inner {
            boot_id: "test".into(),
            store: None,
            hub: Mutex::default(),
            stop: CancellationToken::new(),
        }));
        let point = Point {
            ts: 1_000,
            metrics: Readings::default(),
        };
        metrics.publish(
            point,
            &Load {
                m1: 0.2,
                m5: 0.1,
                m15: 0.09,
            },
        );
        let headers = HeaderMap::new();
        let body = metrics.stream(&headers, "").unwrap();
        pin_mut!(body);
        assert_eq!(body.next().await.unwrap().unwrap(), "retry: 5000\n\n");
        let latest = body.next().await.unwrap().unwrap();
        let text = std::str::from_utf8(&latest).unwrap();
        assert!(text.starts_with("event: resource/sample\nid: test.1\n"));
        assert!(text.contains("\"m1\":0.2"));
        let mut resumed = HeaderMap::new();
        resumed.insert("last-event-id", "test.1".parse().unwrap());
        let body = metrics.stream(&resumed, "lastEventId=other").unwrap();
        pin_mut!(body);
        assert_eq!(body.next().await.unwrap().unwrap(), "retry: 5000\n\n");
        let readers: Vec<_> = (0..6)
            .map(|_| metrics.stream(&headers, "").unwrap())
            .collect();
        assert!(metrics.stream(&headers, "").is_none());
        drop(readers);
        assert!(metrics.stream(&headers, "").is_some());
        metrics.publish(
            point,
            &Load {
                m1: 1.0,
                m5: 0.1,
                m15: 0.09,
            },
        );
        let latest = body.next().await.unwrap().unwrap();
        assert!(
            std::str::from_utf8(&latest)
                .unwrap()
                .starts_with("event: resource/sample\nid: test.2\n")
        );
        metrics.0.stop.cancel();
        assert!(body.next().await.is_none());
    }
}
