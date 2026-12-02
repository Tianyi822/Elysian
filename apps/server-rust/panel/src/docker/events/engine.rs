use super::{Empty, Events, Sample, Updated};
use crate::docker::{LIST_TIMEOUT, MAX_JSON, encode_id, stats, views};
use axum::http::Method;
use futures_util::{StreamExt, stream, stream::FuturesUnordered};
use serde::Serialize;
use serde_json::Value;
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tokio_util::{
    sync::CancellationToken,
    time::{DelayQueue, delay_queue::Key},
};

const EVENTS_PATH: &str = "/events?filters=%7B%22type%22%3A%5B%22container%22%2C%22image%22%5D%7D";
const DEBOUNCE: Duration = Duration::from_millis(200);
const RECONNECT: Duration = Duration::from_secs(1);
const SAMPLE_PERIOD: Duration = Duration::from_secs(3);
const STATS_TIMEOUT: Duration = Duration::from_secs(4);
const STATS_CONCURRENCY: usize = 8;

#[derive(Clone, PartialEq, Eq, Hash)]
enum Target {
    Container(String),
    Images,
}

impl Events {
    pub(super) async fn run(&self, generation: &CancellationToken) {
        let (input, events) = mpsc::channel(64);
        tokio::join!(
            self.listen(generation, input),
            self.dispatch(generation, events),
            self.sample(generation)
        );
    }

    async fn listen(&self, generation: &CancellationToken, send: mpsc::Sender<(Target, String)>) {
        loop {
            self.read_events(&send).await;
            self.in_generation(generation, |hub| {
                hub.live = false;
                hub.broadcast(&super::CONNECTING);
            });
            // The Go hub resets its retry delay whenever it announces an open attempt.
            sleep(RECONNECT).await;
            self.in_generation(generation, |hub| hub.begin_attempt(&self.0.boot));
        }
    }

    async fn read_events(&self, send: &mpsc::Sender<(Target, String)>) {
        let Ok(mut response) = self.0.engine.open_stream(Method::GET, EVENTS_PATH).await else {
            return;
        };
        if !response.status.is_success() {
            return;
        }
        let mut line = Vec::new();
        while let Ok(Some(chunk)) = response.next_chunk().await {
            for part in chunk.split_inclusive(|byte| *byte == b'\n') {
                let complete = part.last() == Some(&b'\n');
                let content = if complete {
                    &part[..part.len() - 1]
                } else {
                    part
                };
                if line.len() + content.len() > MAX_JSON {
                    return;
                }
                line.extend_from_slice(content);
                if complete {
                    if let Some(event) = parse_line(&line)
                        && send.send(event).await.is_err()
                    {
                        return;
                    }
                    line.clear();
                }
            }
        }
        if let Some(event) = parse_line(&line) {
            let _ = send.send(event).await;
        }
    }

    async fn dispatch(
        &self,
        generation: &CancellationToken,
        mut receive: mpsc::Receiver<(Target, String)>,
    ) {
        let mut scheduled: HashMap<Target, (Key, String)> = HashMap::new();
        let mut deadlines = DelayQueue::new();
        let mut inspects = FuturesUnordered::new();
        loop {
            tokio::select! {
                event = receive.recv() => {
                    let Some((target, action)) = event else { break; };
                    if let Some((key, prior)) = scheduled.get_mut(&target) {
                        deadlines.reset(key, DEBOUNCE);
                        *prior = action;
                    } else {
                        let key = deadlines.insert(target.clone(), DEBOUNCE);
                        scheduled.insert(target, (key, action));
                    }
                }
                Some(expired) = deadlines.next(), if !deadlines.is_empty() => {
                    let target = expired.into_inner();
                    let (_, action) = scheduled.remove(&target).expect("scheduled target");
                    match (target, action.as_str()) {
                        (Target::Container(id), "destroy" | "remove") => {
                            self.emit_engine(generation, "container/removed", &Removed {
                                container_id: views::object_id(&id),
                            });
                        }
                        (Target::Container(id),
                            "create" | "start" | "die" | "kill" | "pause" | "unpause" | "restart") => {
                            inspects.push(async move {
                                self.inspect_event(generation, &id, &action).await;
                            });
                        }
                        _ => self.emit_engine(generation, "container/resync", &Empty {}),
                    }
                }
                Some(()) = inspects.next(), if !inspects.is_empty() => (),
            }
        }
    }

    async fn inspect_event(&self, generation: &CancellationToken, id: &str, action: &str) {
        let path = format!("/containers/{}/json", encode_id(id));
        let Ok(Ok(response)) = timeout(LIST_TIMEOUT, self.0.engine.json(&path, MAX_JSON)).await
        else {
            return;
        };
        if !response.status.is_success() {
            return;
        }
        let Ok(container) = views::container(&response.value, &response.body, &self.0.self_id)
        else {
            return;
        };
        if action == "create" {
            self.emit_engine(generation, "container/created", &Created { container });
        } else {
            self.emit_engine(
                generation,
                "container/updated",
                &Updated {
                    container_id: &container.id,
                    status: container.status,
                    started_at: (!container.started_at.is_empty())
                        .then_some(container.started_at.as_str()),
                },
            );
        }
    }

    fn emit_engine(
        &self,
        generation: &CancellationToken,
        name: &'static str,
        data: &impl Serialize,
    ) {
        self.in_generation(generation, |hub| hub.emit(&self.0.boot, name, data));
    }

    async fn sample(&self, generation: &CancellationToken) {
        let mut ticks = interval(SAMPLE_PERIOD);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let reading = self.read_samples();
            tokio::pin!(reading);
            let samples = loop {
                tokio::select! {
                    biased;
                    _ = ticks.tick() => (),
                    value = &mut reading => break value,
                }
            };
            if let Some(samples) = samples {
                self.in_generation(generation, |hub| {
                    let mut next = HashMap::with_capacity(samples.len());
                    let mut valid = Vec::with_capacity(samples.len());
                    for mut sample in samples {
                        if let Some(prior) = hub.sampled.get(&sample.container_id) {
                            sample.cpu_percent = sample.cpu_percent.or(prior.cpu_percent);
                            sample.mem_mb = sample.mem_mb.or(prior.mem_mb);
                        }
                        if sample.cpu_percent.is_some() || sample.mem_mb.is_some() {
                            next.insert(sample.container_id.clone(), sample.clone());
                            valid.push(sample);
                        }
                    }
                    hub.sampled = next;
                    hub.emit(
                        &self.0.boot,
                        "container/sample",
                        &Samples { samples: valid },
                    );
                });
            }
        }
    }

    async fn read_samples(&self) -> Option<Vec<Sample>> {
        let response = timeout(
            LIST_TIMEOUT,
            self.0.engine.json("/containers/json?all=1", MAX_JSON),
        )
        .await
        .ok()?
        .ok()?;
        if !response.status.is_success() {
            return None;
        }
        let mut ids = Vec::new();
        for entry in response.value.as_array()? {
            if entry["State"] == "running"
                && let Some(id) = entry["Id"].as_str()
            {
                ids.push(id.to_owned());
            }
        }
        Some(
            stream::iter(ids)
                .map(|id| async move { self.read_sample(&id).await })
                .buffered(STATS_CONCURRENCY)
                .collect()
                .await,
        )
    }

    async fn read_sample(&self, id: &str) -> Sample {
        let path = format!("/containers/{}/stats?stream=0", encode_id(id));
        let raw = timeout(STATS_TIMEOUT, self.0.engine.json(&path, MAX_JSON))
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|response| response.status.is_success())
            .map(|response| response.value);
        Sample {
            container_id: views::object_id(id).into(),
            cpu_percent: raw.as_ref().and_then(stats::cpu_percent),
            mem_mb: raw.as_ref().and_then(stats::memory_mib),
        }
    }
}

fn parse_line(line: &[u8]) -> Option<(Target, String)> {
    if line.is_empty() {
        return None;
    }
    let repaired = elysian_go_compat::repair_json(line);
    let event: Value = serde_json::from_slice(&repaired).ok()?;
    let action = event["Action"].as_str()?;
    let target = match event["Type"].as_str()? {
        "image" if matches!(action, "pull" | "tag" | "untag" | "delete") => Target::Images,
        "container" => Target::Container(event["id"].as_str()?.into()),
        _ => return None,
    };
    Some((target, action.into()))
}

#[derive(Serialize)]
struct Created {
    container: views::Container,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Removed<'a> {
    container_id: &'a str,
}

#[derive(Serialize)]
struct Samples {
    samples: Vec<Sample>,
}
