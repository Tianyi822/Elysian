use super::{
    host,
    protocol::{ATTACH_INVALID, CREDIT, ClientFrame, Close, DATA_BYTES},
    replay::Replay,
};
use crate::docker::terminal;
use axum::body::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const ATTACH_LIMIT: usize = 8;
const CONTROL_LIMIT: usize = 32;
const INPUT_BLOCKS: usize = 256;
const STALL: Duration = Duration::from_secs(30);
pub(super) const INITIAL_SIZE: [u16; 2] = [100, 30];

#[derive(Clone)]
pub(super) enum Pty {
    Host(host::Pty),
    Container(terminal::Input),
}

impl Pty {
    async fn write(&self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Host(pty) => pty.write(bytes).await,
            Self::Container(pty) => pty.write(bytes).await,
        }
    }

    async fn resize(&self, size: [u16; 2]) -> io::Result<()> {
        match self {
            Self::Host(pty) => pty.resize(size).await,
            Self::Container(pty) => pty.resize(size).await,
        }
    }
}

pub(super) type LoginTag = [u8; 32];

pub(super) fn login_tag(id: &str) -> LoginTag {
    Sha256::digest(id).into()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Description {
    pub(super) id: String,
    pub(super) kind: &'static str,
    pub(super) user: String,
    pub(super) host_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) container_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Listed<'a> {
    #[serde(flatten)]
    session: &'a Description,
    pub(super) created_at: i64,
    last_activity_at: i64,
    cols: u16,
    rows: u16,
    attached: usize,
    starting: bool,
    own: bool,
}

enum Intro {
    Opening,
    Attach(Value),
}

struct Peer {
    number: u64,
    login: LoginTag,
    intro: Option<Intro>,
    prefix: Bytes,
    prefix_outstanding: usize,
    sent: u64,
    acknowledged: u64,
    replay_end: u64,
    controls: VecDeque<Value>,
    close: Option<Close>,
    stall_deadline: Option<Instant>,
}

impl Peer {
    fn outstanding(&self) -> usize {
        (self.sent - self.acknowledged) as usize + self.prefix_outstanding
    }

    fn control(&mut self, frame: Value) {
        if self.close.is_some() {
            return;
        }
        if self.controls.len() >= CONTROL_LIMIT {
            self.close = Some(Close::STALLED);
        } else {
            self.controls.push_back(frame);
        }
    }
}

struct State {
    peers: Vec<Peer>,
    next_number: u64,
    owner: Option<u64>,
    pending_input: VecDeque<Bytes>,
    input_bytes: usize,
    ring: Replay,
    size: [u16; 2],
    last_activity_at: i64,
    pty: Option<Pty>,
    ready: bool,
    close: Option<Close>,
    exit: Option<i32>,
}

pub(super) enum Packet {
    Control(Value),
    Data(Bytes),
    Exit(i32),
}

pub(super) struct Session {
    pub(super) description: Description,
    pub(super) epoch: String,
    creator: LoginTag,
    created_at: i64,
    state: Mutex<State>,
    changed: watch::Sender<()>,
    ended: CancellationToken,
    pub(super) reaped: CancellationToken,
    resizing: AsyncMutex<()>,
}

impl Session {
    pub(super) fn new(description: Description, epoch: String, creator: LoginTag) -> Arc<Self> {
        let now = now_ms();
        Arc::new(Self {
            description,
            epoch,
            creator,
            created_at: now,
            state: Mutex::new(State {
                peers: Vec::new(),
                next_number: 0,
                owner: None,
                pending_input: VecDeque::new(),
                input_bytes: 0,
                ring: Replay::new(),
                size: INITIAL_SIZE,
                last_activity_at: now,
                pty: None,
                ready: false,
                close: None,
                exit: None,
            }),
            changed: watch::channel(()).0,
            ended: CancellationToken::new(),
            reaped: CancellationToken::new(),
            resizing: AsyncMutex::new(()),
        })
    }

    pub(super) fn opened(self: &Arc<Self>) -> Connection {
        let mut state = self.state.lock().unwrap();
        let connection = self.register(&mut state, self.creator, Intro::Opening, 0, Bytes::new());
        state.owner = Some(connection.number);
        connection
    }

    pub(super) fn attach(
        self: &Arc<Self>,
        login: LoginTag,
        offset: u64,
    ) -> Result<Connection, Close> {
        let mut state = self.state.lock().unwrap();
        if state.close.is_some() || state.exit.is_some() {
            return Err(Close::ENDED);
        }
        if state.peers.len() >= ATTACH_LIMIT {
            return Err(Close::invalid("同时接管的连接数已达上限（8）"));
        }
        if offset > state.ring.end {
            return Err(Close::invalid(ATTACH_INVALID));
        }
        let from = offset.max(state.ring.base);
        let prefix = if from > offset {
            state.ring.prefix().into()
        } else {
            Bytes::new()
        };
        let own = login == self.creator;
        let input = own && state.owner.is_none();
        let frame = json!({
            "type": "attached", "protocol": 3, "session": self.description,
            "from": from, "end": state.ring.end, "truncated": state.ring.base > 0,
            "prefixBytes": prefix.len(), "cols": state.size[0], "rows": state.size[1],
            "attached": state.peers.len() + 1, "own": own, "input": input
        });
        let connection = self.register(&mut state, login, Intro::Attach(frame), from, prefix);
        if input {
            state.owner = Some(connection.number);
        }
        state.notify_peers(Some(connection.number));
        self.update();
        Ok(connection)
    }

    fn register(
        self: &Arc<Self>,
        state: &mut State,
        login: LoginTag,
        intro: Intro,
        from: u64,
        prefix: Bytes,
    ) -> Connection {
        state.next_number += 1;
        let number = state.next_number;
        state.peers.push(Peer {
            number,
            login,
            intro: Some(intro),
            prefix,
            prefix_outstanding: 0,
            sent: from,
            acknowledged: from,
            replay_end: state.ring.end,
            controls: VecDeque::new(),
            close: None,
            stall_deadline: None,
        });
        Connection {
            session: self.clone(),
            number,
        }
    }

    pub(super) fn list(&self, viewer: LoginTag) -> Option<Listed<'_>> {
        let state = self.state.lock().unwrap();
        if state.close.is_some() || state.exit.is_some() {
            return None;
        }
        Some(Listed {
            session: &self.description,
            created_at: self.created_at,
            last_activity_at: state.last_activity_at,
            cols: state.size[0],
            rows: state.size[1],
            attached: state.peers.len(),
            starting: !state.ready,
            own: viewer == self.creator,
        })
    }

    pub(super) fn end(&self, reason: Close) {
        let mut state = self.state.lock().unwrap();
        if state.close.is_none() && state.exit.is_none() {
            state.close = Some(reason);
            state.discard_input();
            self.ended.cancel();
            self.update();
        }
    }

    pub(super) fn cancelled(&self) -> &CancellationToken {
        &self.ended
    }

    pub(super) fn ready(&self) -> bool {
        self.state.lock().unwrap().ready
    }

    pub(super) async fn install(&self, pty: Pty) -> io::Result<()> {
        let _guard = self.resizing.lock().await;
        let size = self.state.lock().unwrap().size;
        pty.resize(size).await?;
        let mut state = self.state.lock().unwrap();
        state.pty = Some(pty);
        state.ready = true;
        self.update();
        Ok(())
    }

    pub(super) fn release_io(&self) {
        self.state.lock().unwrap().pty = None;
    }

    pub(super) fn exit(&self, code: i32) {
        let mut state = self.state.lock().unwrap();
        if state.close.is_none() {
            state.exit = Some(code);
            state.discard_input();
            self.update();
        }
    }

    pub(super) fn output(&self, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if state.close.is_none() {
            state.ring.push(data);
            state.last_activity_at = now_ms();
            self.update();
        }
    }

    pub(super) async fn write_input(&self, pty: &Pty) -> io::Result<()> {
        let mut changed = self.changed.subscribe();
        loop {
            let chunk = self.state.lock().unwrap().pending_input.pop_front();
            if let Some(chunk) = chunk {
                pty.write(&chunk).await?;
                self.state.lock().unwrap().input_bytes -= chunk.len();
            } else {
                let _ = changed.changed().await;
            }
        }
    }

    async fn resize(&self, number: u64, size: [u16; 2]) -> Result<(), Close> {
        let _guard = self.resizing.lock().await;
        let (pty, prior) = {
            let mut state = self.state.lock().unwrap();
            if !state.can_control(number) {
                return Ok(());
            }
            let prior = std::mem::replace(&mut state.size, size);
            (state.pty.clone(), prior)
        };
        if size != prior
            && let Some(pty) = pty
            && pty.resize(size).await.is_err()
        {
            self.state.lock().unwrap().size = prior;
            return Err(Close(1011, "终端窗口调整失败"));
        }
        let mut state = self.state.lock().unwrap();
        for peer in state.peers.iter_mut().filter(|peer| peer.number != number) {
            peer.control(json!({ "type": "resized", "cols": size[0], "rows": size[1] }));
        }
        self.update();
        Ok(())
    }

    fn update(&self) {
        self.changed.send_replace(());
    }
}

impl State {
    fn notify_peers(&mut self, except: Option<u64>) {
        let frame = json!({ "type": "peers", "attached": self.peers.len() });
        for peer in &mut self.peers {
            if Some(peer.number) != except {
                peer.control(frame.clone());
            }
        }
    }

    fn discard_input(&mut self) {
        self.input_bytes -= self
            .pending_input
            .drain(..)
            .map(|chunk| chunk.len())
            .sum::<usize>();
    }

    fn can_control(&self, number: u64) -> bool {
        self.close.is_none()
            && self.exit.is_none()
            && self.owner == Some(number)
            && self
                .peers
                .iter()
                .any(|peer| peer.number == number && peer.close.is_none())
    }
}

pub(super) struct Connection {
    session: Arc<Session>,
    number: u64,
}

impl Connection {
    pub(super) fn target(&self) -> &Description {
        &self.session.description
    }

    pub(super) async fn control(&self, frame: ClientFrame) -> Result<(), Close> {
        if let ClientFrame::Resize(size) = frame {
            let session = self.session.clone();
            let number = self.number;
            // Complete a dispatched resize even if this socket is revoked.
            return tokio::spawn(async move { session.resize(number, size).await })
                .await
                .unwrap_or(Err(Close::INTERRUPTED));
        }
        let mut state = self.session.state.lock().unwrap();
        let Some(index) = state
            .peers
            .iter()
            .position(|peer| peer.number == self.number)
        else {
            return Err(Close::INTERRUPTED);
        };
        match frame {
            ClientFrame::Ping => state.peers[index].control(json!({ "type": "pong" })),
            ClientFrame::Ack(mut bytes) => {
                let peer = &mut state.peers[index];
                if bytes > peer.outstanding() {
                    return Err(Close::invalid("终端输出确认无效"));
                }
                let prefix = bytes.min(peer.prefix_outstanding);
                peer.prefix_outstanding -= prefix;
                bytes -= prefix;
                peer.acknowledged += bytes as u64;
                peer.stall_deadline = None;
            }
            ClientFrame::Claim
                if state.close.is_none()
                    && state.exit.is_none()
                    && state.owner != Some(self.number)
                    && state.peers[index].close.is_none() =>
            {
                state.discard_input();
                let old = state.owner.replace(self.number);
                if let Some(peer) = state.peers.iter_mut().find(|peer| Some(peer.number) == old) {
                    peer.control(json!({ "type": "control", "input": false }));
                }
                state.peers[index].control(json!({ "type": "control", "input": true }));
            }
            ClientFrame::Resize(_) | ClientFrame::Claim => {}
        }
        self.session.update();
        Ok(())
    }

    pub(super) fn input(&self, bytes: Bytes) -> Result<(), Close> {
        if bytes.len() > DATA_BYTES {
            return Err(Close::invalid("终端输入过大"));
        }
        let mut state = self.session.state.lock().unwrap();
        if bytes.is_empty() || !state.can_control(self.number) {
            return Ok(());
        }
        if state.pending_input.len() >= INPUT_BLOCKS || state.input_bytes + bytes.len() > CREDIT {
            return Err(Close::invalid("终端输入缓冲超限"));
        }
        state.input_bytes += bytes.len();
        state.last_activity_at = now_ms();
        state.pending_input.push_back(bytes);
        self.session.update();
        Ok(())
    }

    pub(super) async fn next(&self, changed: &mut watch::Receiver<()>) -> Result<Packet, Close> {
        loop {
            let deadline = match self.prepare()? {
                Ok(packet) => return Ok(packet),
                Err(deadline) => deadline,
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    _ = changed.changed() => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                let _ = changed.changed().await;
            }
        }
    }

    pub(super) fn watch(&self) -> watch::Receiver<()> {
        self.session.changed.subscribe()
    }

    pub(super) async fn closed(&self) -> Close {
        let mut changes = self.watch();
        loop {
            let (reason, deadline) = {
                let state = self.session.state.lock().unwrap();
                let peer = state.peers.iter().find(|peer| peer.number == self.number);
                (
                    state.close.or_else(|| peer.and_then(|peer| peer.close)),
                    peer.and_then(|peer| peer.stall_deadline),
                )
            };
            if let Some(reason) = reason {
                return reason;
            }
            if let Some(deadline) = deadline {
                if deadline <= Instant::now() {
                    return Close::STALLED;
                }
                tokio::select! {
                    _ = changes.changed() => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                let _ = changes.changed().await;
            }
        }
    }

    fn prepare(&self) -> Result<Result<Packet, Option<Instant>>, Close> {
        let mut state = self.session.state.lock().unwrap();
        if let Some(reason) = state.close {
            return Err(reason);
        }
        let State {
            peers,
            ring,
            ready,
            size,
            owner,
            exit,
            ..
        } = &mut *state;
        let attached = peers.len();
        let peer = peers
            .iter_mut()
            .find(|peer| peer.number == self.number)
            .ok_or(Close::INTERRUPTED)?;
        if let Some(reason) = peer.close {
            return Err(reason);
        }
        if matches!(peer.intro, Some(Intro::Opening)) && !*ready {
            return Ok(Err(None));
        }
        if let Some(intro) = peer.intro.take() {
            let frame = match intro {
                Intro::Opening => json!({
                    "type": "ready", "protocol": 3, "session": self.session.description,
                    "cols": size[0], "rows": size[1], "attached": attached,
                    "own": true, "input": *owner == Some(self.number)
                }),
                Intro::Attach(frame) => frame,
            };
            return Ok(Ok(Packet::Control(frame)));
        }
        if !peer.prefix.is_empty() {
            peer.prefix_outstanding = peer.prefix.len();
            return Ok(Ok(Packet::Data(std::mem::take(&mut peer.prefix))));
        }
        let deadline = peer.stall_deadline;
        if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            return Err(Close::STALLED);
        }
        if let Some(control) = peer.controls.pop_front() {
            return Ok(Ok(Packet::Control(control)));
        }
        if ring.base > peer.sent {
            return Err(Close::STALLED);
        }
        if peer.sent == ring.end {
            return Ok(match *exit {
                Some(code) => Ok(Packet::Exit(code)),
                None => Err(deadline),
            });
        }
        let mut available = ring.end - peer.sent;
        if peer.sent < peer.replay_end {
            available = available.min(peer.replay_end - peer.sent);
        }
        let len = (available.min(DATA_BYTES as u64) as usize).min(CREDIT - peer.outstanding());
        if len == 0 {
            return Ok(Err(deadline));
        }
        let bytes = ring.read(peer.sent, len);
        peer.sent += len as u64;
        if peer.outstanding() == CREDIT {
            peer.stall_deadline = Some(Instant::now() + STALL);
        }
        Ok(Ok(Packet::Data(bytes.into())))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.session.state.lock().unwrap();
        state.peers.retain(|peer| peer.number != self.number);
        if state.owner == Some(self.number) {
            state.discard_input();
            let owner = state
                .peers
                .iter_mut()
                .rev()
                .find(|peer| peer.login == self.session.creator && peer.close.is_none());
            state.owner = owner.map(|peer| {
                peer.control(json!({ "type": "control", "input": true }));
                peer.number
            });
        }
        if state.close.is_none() {
            state.notify_peers(None);
        }
        self.session.update();
    }
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_peer_uses_its_own_credit_and_isolated_replay_window() {
        let session = Session::new(
            Description {
                id: "terminal-id".into(),
                kind: "host",
                user: "root".into(),
                host_label: "host".into(),
                container_id: None,
            },
            "none".into(),
            login_tag("creator"),
        );
        let slow = session.attach(login_tag("other"), 0).unwrap();
        assert!(matches!(slow.prepare(), Ok(Ok(Packet::Control(_)))));
        for _ in 0..10 {
            session.output(&[b'a'; DATA_BYTES]);
        }
        for _ in 0..CREDIT / DATA_BYTES {
            assert!(
                matches!(slow.prepare(), Ok(Ok(Packet::Data(data))) if data.len() == DATA_BYTES)
            );
        }
        assert!(matches!(slow.prepare(), Ok(Err(Some(_)))));
        assert_eq!(
            slow.control(ClientFrame::Ack(CREDIT + 1))
                .await
                .unwrap_err()
                .0,
            1008
        );
        slow.control(ClientFrame::Ack(DATA_BYTES)).await.unwrap();
        assert!(matches!(slow.prepare(), Ok(Ok(Packet::Data(data))) if data.len() == DATA_BYTES));

        let current_offset = session.state.lock().unwrap().ring.end;
        let fast = session
            .attach(login_tag("creator"), current_offset)
            .unwrap();
        assert!(matches!(fast.prepare(), Ok(Ok(Packet::Control(frame))) if frame["input"] == true));
        for _ in 0..17 {
            session.output(&[b'b'; DATA_BYTES]);
            let packet = fast.prepare().unwrap();
            assert!(matches!(packet, Ok(Packet::Data(data)) if data.len() == DATA_BYTES));
            fast.control(ClientFrame::Ack(DATA_BYTES)).await.unwrap();
        }
        let packet = slow.prepare();
        assert!(matches!(packet, Ok(Ok(Packet::Control(_)))));
        assert!(matches!(slow.prepare(), Err(Close(4001, _))));
        assert!(matches!(fast.prepare(), Ok(Err(None))));
    }
}
