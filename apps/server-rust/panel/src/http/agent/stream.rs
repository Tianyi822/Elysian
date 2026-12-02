use super::{Problem, read};
use crate::{
    auth::Auth,
    harness::{batch::pool::BatchService, model_runtime::Drafts, state::chat_timeline::Output},
};
use ::time::OffsetDateTime;
use axum::{
    http::{HeaderValue, header::CONTENT_TYPE},
    response::{IntoResponse, Response, Sse, sse::Event},
};
use futures_util::stream::unfold;
use std::{convert::Infallible, time::Duration};
use tokio::sync::watch;
use tokio::time::{self, Instant, Interval, MissedTickBehavior};

pub(super) async fn snapshot(
    service: BatchService,
    drafts: Drafts,
    id: String,
) -> Result<Output, Problem> {
    read(move || {
        let draft = drafts.snapshot(&id);
        let mut snapshot = service.store().chat_snapshot(&id)?;
        service.project_task_progress(&mut snapshot);
        Ok(snapshot.project(draft, OffsetDateTime::now_utc()))
    })
    .await
}

pub(super) async fn output(
    service: BatchService,
    drafts: Drafts,
    id: String,
    session: (Auth, String),
) -> Result<Response, Problem> {
    if service.shutdown().is_cancelled() {
        return Err(Problem::new(503, "unavailable", "任务运行服务正在关闭"));
    }
    let changes = session.0.session_changes();
    if !active(&session).await.map_err(|_| Problem::internal())? {
        return Err(Problem::new(401, "unauthorized", "登录状态已失效"));
    }
    let first = snapshot(service.clone(), drafts.clone(), id.clone()).await?;
    let start = Instant::now();
    let stream = Stream {
        done: first.done,
        previous: serde_json::to_string(&first).map_err(|_| Problem::internal())?,
        first: true,
        service,
        drafts,
        id,
        session,
        changes,
        tick: interval(start, Duration::from_millis(100)),
        verify: interval(start, Duration::from_secs(1)),
        ping: interval(start, Duration::from_secs(10)),
        deadline: start + Duration::from_secs(30),
    };
    let events = unfold(stream, |mut stream| async {
        let event = stream.next().await?;
        Some((Ok::<_, Infallible>(event), stream))
    });
    let mut response = Sse::new(events).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    Ok(response)
}

struct Stream {
    done: bool,
    previous: String,
    first: bool,
    service: BatchService,
    drafts: Drafts,
    id: String,
    session: (Auth, String),
    changes: watch::Receiver<()>,
    tick: Interval,
    verify: Interval,
    ping: Interval,
    deadline: Instant,
}

impl Stream {
    async fn next(&mut self) -> Option<Event> {
        if self.service.shutdown().is_cancelled() || !self.check_changed().await {
            return None;
        }
        if std::mem::take(&mut self.first) {
            return Some(Event::default().event("output").data(&self.previous));
        }
        while !self.done {
            tokio::select! {
                biased;
                _ = self.service.shutdown().cancelled() => return None,
                _ = time::sleep_until(self.deadline) => return None,
                result = self.changes.changed() => {
                    result.ok()?;
                    if !active(&self.session).await.unwrap_or(false) {
                        return None;
                    }
                }
                _ = self.verify.tick() => {
                    if !active(&self.session).await.unwrap_or(false) {
                        return None;
                    }
                }
                _ = self.ping.tick() => return Some(Event::default().event("ping").data("{}")),
                _ = self.tick.tick() => {
                    let current = time::timeout_at(self.deadline,
                        snapshot(self.service.clone(), self.drafts.clone(), self.id.clone())).await.ok()?.ok()?;
                    self.done = current.done;
                    let data = serde_json::to_string(&current).ok()?;
                    if data != self.previous {
                        if self.service.shutdown().is_cancelled() || !self.check_changed().await {
                            return None;
                        }
                        self.previous = data;
                        return Some(Event::default().event("output").data(&self.previous));
                    }
                }
            }
        }
        None
    }

    async fn check_changed(&mut self) -> bool {
        match self.changes.has_changed() {
            Ok(false) => true,
            Ok(true) => {
                self.changes.borrow_and_update();
                active(&self.session).await.unwrap_or(false)
            }
            Err(_) => false,
        }
    }
}

fn interval(start: Instant, period: Duration) -> Interval {
    let mut interval = time::interval_at(start + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

async fn active((auth, cookie): &(Auth, String)) -> std::io::Result<bool> {
    let (auth, cookie) = (auth.clone(), cookie.clone());
    tokio::task::spawn_blocking(move || auth.session(&cookie, false))
        .await
        .map_err(std::io::Error::other)?
        .map(|session| session.is_some())
}
