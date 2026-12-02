//! In-memory delivery and cursor state for Docker's Web event stream.
mod engine;
#[cfg(test)]
mod tests;

use super::Engine;
use futures_util::{Stream, stream};
use hyper::body::Bytes;
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::{OffsetDateTime, macros::format_description};
use tokio::{
    sync::mpsc,
    time::{Instant, interval_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const REPLAY_SIZE: usize = 256;
const QUEUE_SIZE: usize = REPLAY_SIZE + 4;
const MAX_SUBSCRIBERS: usize = 8;
const HEARTBEAT: Duration = Duration::from_secs(15);
const RETRY: Bytes = Bytes::from_static(b"retry: 3000\n\n");
const KEEP_ALIVE: Bytes = Bytes::from_static(b": keep-alive\n\n");
const CONNECTING: Bytes = Bytes::from_static(b": status connecting\n\n");
const LIVE: Bytes = Bytes::from_static(b": status live\n\n");

#[derive(Clone)]
pub(super) struct Events(Arc<Inner>);

struct Inner {
    boot: String,
    engine: Engine,
    self_id: String,
    hub: Mutex<Hub>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Default)]
struct Hub {
    seq: u64,
    next_subscriber: u64,
    publishers: HashMap<u64, Publisher>,
    generation: Option<CancellationToken>,
    live: bool,
    recent: VecDeque<Frame>,
    sample: Option<Frame>,
    sampled: HashMap<String, Sample>,
}

struct Frame {
    seq: u64,
    bytes: Bytes,
}

#[derive(Serialize)]
struct Envelope<'a, T> {
    id: &'a str,
    name: &'static str,
    at: String,
    payload: T,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    container_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mem_mb: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Updated<'a> {
    container_id: &'a str,
    status: &'static str,
    started_at: Option<&'a str>,
}

struct Publisher {
    send: mpsc::Sender<Bytes>,
    done: CancellationToken,
}

impl Publisher {
    fn push(&self, bytes: Bytes) {
        if !self.done.is_cancelled() && self.send.try_send(bytes).is_err() {
            self.done.cancel();
        }
    }
}

struct Subscriber {
    events: Events,
    key: u64,
    receive: mpsc::Receiver<Bytes>,
    done: CancellationToken,
    heartbeat: tokio::time::Interval,
    retry: bool,
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        let mut hub = self.events.0.hub.lock().unwrap();
        hub.publishers.remove(&self.key);
        if hub.publishers.is_empty() {
            if let Some(generation) = hub.generation.take() {
                generation.cancel();
            }
            hub.live = false;
        }
    }
}

impl Events {
    pub(super) fn new(engine: Engine, self_id: String) -> io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            boot: crate::random_id::uuid_v4()?,
            engine,
            self_id,
            hub: Mutex::default(),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        })))
    }

    pub(super) fn notify_restarting(&self, id: &str, started_at: Option<&str>) {
        self.0.hub.lock().unwrap().emit(
            &self.0.boot,
            "container/updated",
            &Updated {
                container_id: id,
                status: "restarting",
                started_at,
            },
        );
    }

    pub(super) fn subscribe(
        &self,
        last: &str,
    ) -> Option<impl Stream<Item = Result<Bytes, Infallible>> + use<>> {
        let (send, receive) = mpsc::channel(QUEUE_SIZE);
        let subscriber = {
            let mut hub = self.0.hub.lock().unwrap();
            if self.0.stop.is_cancelled() || hub.publishers.len() >= MAX_SUBSCRIBERS {
                return None;
            }
            let first = hub.publishers.is_empty();
            let done = self.0.stop.child_token();
            let publisher = Publisher {
                send,
                done: done.clone(),
            };
            hub.replay(&self.0.boot, last, &publisher);
            if !first && last.is_empty() {
                publisher.push(hub.frame(&self.0.boot, "container/resync", &Empty {}).bytes);
            }
            publisher.push(if hub.live { LIVE } else { CONNECTING });
            hub.next_subscriber += 1;
            let key = hub.next_subscriber;
            hub.publishers.insert(key, publisher);
            if first {
                let generation = self.0.stop.child_token();
                hub.generation = Some(generation.clone());
                hub.begin_attempt(&self.0.boot);
                let events = self.clone();
                self.0.tasks.spawn(async move {
                    tokio::select! {
                        biased;
                        _ = generation.cancelled() => (),
                        _ = events.run(&generation) => (),
                    }
                });
            }
            Subscriber {
                events: self.clone(),
                key,
                receive,
                done,
                heartbeat: interval_at(Instant::now() + HEARTBEAT, HEARTBEAT),
                retry: true,
            }
        };
        Some(stream::unfold(subscriber, |mut sub| async move {
            let bytes = if std::mem::take(&mut sub.retry) {
                RETRY
            } else {
                tokio::select! {
                    biased;
                    _ = sub.done.cancelled() => return None,
                    message = sub.receive.recv() => message?,
                    _ = sub.heartbeat.tick() => KEEP_ALIVE,
                }
            };
            Some((Ok(bytes), sub))
        }))
    }

    pub(super) async fn close(&self) {
        {
            let _hub = self.0.hub.lock().unwrap();
            self.0.stop.cancel();
            self.0.tasks.close();
        }
        self.0.tasks.wait().await;
    }

    fn in_generation(&self, generation: &CancellationToken, update: impl FnOnce(&mut Hub)) {
        let mut hub = self.0.hub.lock().unwrap();
        if !generation.is_cancelled() && !self.0.stop.is_cancelled() {
            update(&mut hub);
        }
    }
}

impl Hub {
    fn frame(&mut self, boot: &str, name: &'static str, payload: &impl Serialize) -> Frame {
        self.seq += 1;
        let id = format!("{boot}.{}", self.seq);
        let at = OffsetDateTime::now_utc()
            .format(format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            ))
            .expect("UTC timestamp fits the event format");
        let data = serde_json::to_string(&Envelope {
            id: &id,
            name,
            at,
            payload,
        })
        .unwrap_or_else(|_| "{}".into());
        Frame {
            seq: self.seq,
            bytes: Bytes::from(format!("event: {name}\nid: {id}\ndata: {data}\n\n")),
        }
    }

    fn broadcast(&self, bytes: &Bytes) {
        for publisher in self.publishers.values() {
            publisher.push(bytes.clone());
        }
    }

    fn emit(&mut self, boot: &str, name: &'static str, payload: &impl Serialize) {
        let frame = self.frame(boot, name, payload);
        self.broadcast(&frame.bytes);
        if name == "container/sample" {
            self.sample = Some(frame);
        } else {
            if self.recent.len() == REPLAY_SIZE {
                self.recent.pop_front();
            }
            self.recent.push_back(frame);
        }
    }

    fn begin_attempt(&mut self, boot: &str) {
        self.live = true;
        self.emit(boot, "container/resync", &Empty {});
        self.broadcast(&LIVE);
    }

    fn replay(&mut self, boot: &str, last: &str, publisher: &Publisher) {
        let oldest = self.recent.front().map(|frame| frame.seq);
        let cursor = last
            .rsplit_once('.')
            .filter(|(id, seq)| *id == boot && seq.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|(_, seq)| seq.parse::<u64>().ok());
        let sample_cursor = self
            .sample
            .as_ref()
            .filter(|sample| last == format!("{boot}.{}", sample.seq))
            .map(|sample| sample.seq);
        if !last.is_empty() {
            if let Some(sample) = &self.sample
                && sample_cursor.is_some()
                && oldest.is_none_or(|seq| seq <= sample.seq.saturating_add(1))
            {
                publisher.push(sample.bytes.clone());
                self.replay_after(sample.seq, publisher);
                return;
            }
            match cursor {
                Some(seq) if oldest.is_none_or(|oldest| seq >= oldest) => {
                    self.replay_after(seq, publisher);
                }
                _ => publisher.push(self.frame(boot, "container/resync", &Empty {}).bytes),
            }
        }
        if sample_cursor.is_none()
            && let Some(sample) = &self.sample
        {
            publisher.push(sample.bytes.clone());
        }
    }

    fn replay_after(&self, seq: u64, publisher: &Publisher) {
        for frame in self.recent.iter().filter(|frame| frame.seq > seq) {
            publisher.push(frame.bytes.clone());
        }
    }
}

#[derive(Serialize)]
struct Empty {}
