mod container;
mod host;
mod protocol;
mod replay;
mod session;

use crate::{
    auth::{Auth, Session as Login},
    docker::terminal::Terminal,
    logs::Logs,
    random_id::uuid_v4,
};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
pub(crate) use protocol::Close;
use protocol::{ATTACH_INVALID, FirstFrame, client, first};
use serde_json::{Value, json};
use session::{Connection, Description, Packet, Session, login_tag};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const LIMIT: usize = 5;
const HANDSHAKE: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN: Close = Close(4004, "面板正在关闭，终端会话已结束");
const CREDENTIALS_CHANGED: Close = Close(4004, "面板凭据已变更，终端会话已全部结束");
const CREDENTIALS_LOST: Close = Close(4004, "面板凭据无法核验，终端会话已全部结束");
const CREDENTIALS_UNAVAILABLE: Close = Close(1011, "面板凭据不可用，无法建立终端会话");

#[derive(Clone)]
pub(crate) struct Registry(Arc<Inner>);

struct Inner {
    auth: Auth,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    stopping: CancellationToken,
    sockets: TaskTracker,
}

impl Registry {
    pub(crate) fn new(auth: Auth) -> Self {
        let registry = Self(Arc::new(Inner {
            auth,
            sessions: Mutex::new(HashMap::new()),
            stopping: CancellationToken::new(),
            sockets: TaskTracker::new(),
        }));
        let inner = Arc::downgrade(&registry.0);
        tokio::spawn(async move {
            let mut ticks = interval(CHECK_INTERVAL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let Some(inner) = inner.upgrade() else { break };
                let active = !inner.sessions.lock().unwrap().is_empty();
                if inner.stopping.is_cancelled() {
                    break;
                }
                if active {
                    let _ = tokio::task::spawn_blocking(move || {
                        let sessions = inner.sessions.lock().unwrap();
                        let epoch = inner.auth.terminal_epoch();
                        verify_epochs(&sessions, &epoch);
                    })
                    .await;
                }
            }
        });
        registry
    }

    pub(crate) fn track_socket(&self) -> impl Drop + Send + use<> {
        self.0.sockets.token()
    }

    pub(crate) fn list(&self, login: &Login) -> Value {
        let login = login_tag(&login.id);
        let sessions = self.0.sessions.lock().unwrap();
        let mut rows: Vec<_> = sessions
            .values()
            .filter_map(|session| session.list(login))
            .collect();
        rows.sort_unstable_by_key(|row| row.created_at);
        json!({ "sessions": rows })
    }

    pub(crate) async fn kill(&self, id: &str) -> io::Result<bool> {
        let Some(session) = self.0.sessions.lock().unwrap().get(id).cloned() else {
            return Ok(false);
        };
        session.end(Close::ENDED);
        if !session.ready() && !session.reaped.is_cancelled() {
            return Err(unconfirmed());
        }
        let max_wait = if session.description.container_id.is_some() {
            12
        } else {
            3
        };
        timeout(Duration::from_secs(max_wait), session.reaped.cancelled())
            .await
            .map_err(|_| unconfirmed())?;
        self.remove(&session);
        Ok(true)
    }

    pub(crate) async fn shutdown(&self) -> io::Result<()> {
        let sessions = {
            let sessions = self.0.sessions.lock().unwrap();
            for session in sessions.values() {
                session.end(SHUTDOWN);
            }
            self.0.stopping.cancel();
            sessions.values().cloned().collect::<Vec<_>>()
        };
        self.0.sockets.close();
        timeout(Duration::from_secs(3), async {
            let reaped = async {
                for session in sessions {
                    session.reaped.cancelled().await;
                }
            };
            tokio::join!(self.0.sockets.wait(), reaped);
        })
        .await
        .map_err(|_| unconfirmed())
    }

    fn remove(&self, session: &Session) {
        let mut sessions = self.0.sessions.lock().unwrap();
        if session.reaped.is_cancelled() {
            sessions.remove(&session.description.id);
        }
    }

    fn connect(
        &self,
        frame: FirstFrame,
        login: &Login,
        terminal: Option<Arc<Terminal>>,
    ) -> Result<Connection, Close> {
        let identity =
            (terminal.is_none() && matches!(frame, FirstFrame::Open)).then(host::Identity::resolve);
        let mut sessions = self.0.sessions.lock().unwrap();
        if self.0.stopping.is_cancelled() {
            return Err(SHUTDOWN);
        }
        let epoch = self.0.auth.terminal_epoch();
        verify_epochs(&sessions, &epoch);
        let epoch = epoch.map_err(|_| match frame {
            FirstFrame::Open => CREDENTIALS_UNAVAILABLE,
            FirstFrame::Attach { .. } => Close::ENDED,
        })?;
        if epoch != login.pwd_epoch || !login_valid_sync(&self.0.auth, login) {
            return Err(Close::REVOKED);
        }
        let creator = login_tag(&login.id);
        if let FirstFrame::Attach { id, offset } = frame {
            if terminal.is_some() {
                return Err(Close::invalid(ATTACH_INVALID));
            }
            let session = sessions.get(&id).ok_or(Close::ENDED)?;
            return session.attach(creator, offset);
        }
        let kind = if terminal.is_some() {
            "container"
        } else {
            "host"
        };
        if sessions
            .values()
            .filter(|session| session.description.kind == kind)
            .count()
            >= LIMIT
        {
            return Err(Close(1008, "并发终端会话已达上限（5）"));
        }
        let id = uuid_v4().map_err(|_| Close(1011, "终端会话建立失败"))?;
        let (user, host_label, container_id) = if let Some(terminal) = &terminal {
            let requested = &terminal.requested;
            (
                "root".into(),
                requested[..requested.len().min(13)].into(),
                Some(requested.clone()),
            )
        } else {
            let identity = identity.as_ref().expect("open resolves host identity");
            (identity.user.clone(), identity.host_label.clone(), None)
        };
        let description = Description {
            id: id.clone(),
            kind,
            user,
            host_label,
            container_id,
        };
        let session = Session::new(description, epoch, creator);
        let opener = session.opened();
        sessions.insert(id, session.clone());
        let registry = self.clone();
        tokio::spawn(async move {
            if let Some(terminal) = terminal {
                container::run(&session, terminal).await;
            } else if let Some(identity) = identity {
                host::run(&session, identity).await;
            }
            registry.remove(&session);
        });
        Ok(opener)
    }

    pub(crate) async fn serve(
        &self,
        mut socket: WebSocket,
        login: Login,
        logs: Option<Logs>,
        terminal: Option<Arc<Terminal>>,
    ) {
        // Register the change receiver before checking the login so an event
        // between the HTTP guard and the upgraded socket cannot be lost.
        let revoked = self.watch_login(&login);
        tokio::pin!(revoked);
        let framed = tokio::select! {
            biased;
            _ = self.0.stopping.cancelled() => Err(SHUTDOWN),
            _ = &mut revoked => Err(Close::REVOKED),
            framed = timeout(HANDSHAKE, first_message(&mut socket)) => framed
                .unwrap_or(Err(Close(1008, "终端握手超时"))),
        };
        let frame = match framed {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                let _ = timeout(CLOSE_TIMEOUT, socket.flush()).await;
                return;
            }
            Err(reason) => {
                close_socket(&mut socket, reason).await;
                return;
            }
        };
        let opening = matches!(frame, FirstFrame::Open);
        let host_endpoint = terminal.is_none();
        let registry = self.clone();
        let request_login = login.clone();
        let connection =
            tokio::task::spawn_blocking(move || registry.connect(frame, &request_login, terminal))
                .await
                .unwrap_or(Err(Close(1011, "终端消息处理失败")));
        if host_endpoint && let Some(logs) = logs {
            let target = connection.as_ref().ok().map(|connection| {
                connection
                    .target()
                    .container_id
                    .as_ref()
                    .map_or_else(|| "本机".into(), |id| format!("容器 {id}"))
            });
            if opening || target.is_some() {
                let success = connection.is_ok();
                let action = if opening {
                    "打开本机终端会话"
                } else {
                    "接管终端会话"
                };
                let target = if opening { None } else { target };
                tokio::task::spawn_blocking(move || {
                    logs.terminal_operation(
                        "terminals",
                        action,
                        "/api/terminals/ws",
                        target,
                        success,
                        None,
                    );
                });
            }
        }
        let connection = match connection {
            Ok(connection) => connection,
            Err(reason) => {
                close_socket(&mut socket, reason).await;
                return;
            }
        };
        let (mut tx, mut rx) = socket.split();
        let reason = {
            let reader = async {
                while let Some(Ok(message)) = rx.next().await {
                    let outcome = match message {
                        Message::Text(text) => match client(text.as_str()) {
                            Ok(frame) => connection.control(frame).await,
                            Err(reason) => Err(reason),
                        },
                        Message::Binary(bytes) => connection.input(bytes),
                        Message::Close(_) => break,
                        Message::Ping(_) | Message::Pong(_) => continue,
                    };
                    if let Err(reason) = outcome {
                        return Some(reason);
                    }
                }
                None
            };
            let writer = async {
                let mut changes = connection.watch();
                loop {
                    let packet = match connection.next(&mut changes).await {
                        Ok(packet) => packet,
                        Err(reason) => return Some(reason),
                    };
                    let (message, exiting) = match packet {
                        Packet::Control(value) => (Message::Text(value.to_string().into()), false),
                        Packet::Data(bytes) => (Message::Binary(bytes), false),
                        Packet::Exit(code) => {
                            let frame = json!({ "type": "exit", "exitCode": code });
                            (Message::Text(frame.to_string().into()), true)
                        }
                    };
                    match timeout(WRITE_TIMEOUT, tx.send(message)).await {
                        Ok(Ok(())) if exiting => return Some(Close(1000, "")),
                        Ok(Ok(())) => {}
                        _ => return Some(Close::INTERRUPTED),
                    }
                }
            };
            tokio::select! {
                biased;
                _ = self.0.stopping.cancelled() => Some(SHUTDOWN),
                _ = &mut revoked => Some(Close::REVOKED),
                reason = connection.closed() => Some(reason),
                reason = reader => reason,
                reason = writer => reason,
            }
        };
        drop(connection);
        let mut socket = tx.reunite(rx).expect("halves of the same terminal socket");
        if let Some(reason) = reason {
            close_socket(&mut socket, reason).await;
        } else {
            let _ = timeout(CLOSE_TIMEOUT, socket.flush()).await;
        }
    }

    async fn watch_login(&self, login: &Login) {
        let mut changes = self.0.auth.session_changes();
        let mut ticks = interval(CHECK_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = changes.changed() => {}
                _ = ticks.tick() => {}
            }
            let auth = self.0.auth.clone();
            let login = login.clone();
            if !tokio::task::spawn_blocking(move || login_valid_sync(&auth, &login))
                .await
                .unwrap_or(false)
            {
                return;
            }
        }
    }
}

pub(crate) async fn close_socket(socket: &mut WebSocket, reason: Close) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        if socket.send(reason.message()).await.is_ok() {
            // An ACK or input can already be in flight. Drain it while waiting
            // for the peer's Close, after the terminal connection is detached.
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        }
    })
    .await;
}

fn verify_epochs(sessions: &HashMap<String, Arc<Session>>, epoch: &io::Result<String>) {
    for session in sessions.values() {
        match epoch {
            Err(_) => session.end(CREDENTIALS_LOST),
            Ok(epoch) if *epoch != session.epoch => session.end(CREDENTIALS_CHANGED),
            _ => {}
        }
    }
}

fn login_valid_sync(auth: &Auth, login: &Login) -> bool {
    matches!(auth.session(&login.id, false), Ok(Some(current)) if current.pwd_epoch == login.pwd_epoch)
}

async fn first_message(socket: &mut WebSocket) -> Result<Option<FirstFrame>, Close> {
    while let Some(Ok(message)) = socket.next().await {
        match message {
            Message::Text(text) => return first(text.as_str()).map(Some),
            Message::Binary(_) => return Err(Close(1008, "终端消息类型不允许")),
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
    Ok(None)
}

fn unconfirmed() -> io::Error {
    io::Error::other("终端会话已隔离，进程回收未确认")
}
