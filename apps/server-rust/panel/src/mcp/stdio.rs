use super::{
    CANCELLED, Catalog, Error, Result, clean,
    http::{
        CLOSE, CallError, CallResult, CatalogPeer, MESSAGE_BYTES, call_result, check_call, parse,
        response_for,
    },
    protocol,
};
use crate::harness::mcp_tool::Tool;
use elysian_execution::engine::runtime::{Environment, Error as RuntimeError, Progress};
use elysian_execution::engine::{Engine, FailureKind, Output, Process, Request};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const LOST: Error = Error::new(502, "mcp-stdio-lost", "MCP 容器通道已中断");

pub(crate) async fn prepare<F, G>(
    engine: &Engine,
    environment: &Environment,
    verify_only: bool,
    cancel: &CancellationToken,
    recheck: &(impl Fn() -> F + Sync),
    report: &(impl Fn(Progress) -> G + Sync),
) -> std::result::Result<(), RuntimeError>
where
    F: Future<Output = Result<()>> + Send,
    G: Future<Output = Result<()>> + Send,
{
    recheck().await.map_err(|_| RuntimeError::Progress)?;
    if verify_only {
        let installed = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(RuntimeError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(30), engine.inspect_runtime(environment)) =>
                matches!(result, Ok(Ok(true))),
        };
        if !installed {
            return Err(RuntimeError::PullUnknown);
        }
        recheck().await.map_err(|_| RuntimeError::Progress)?;
        return report(Progress {
            state: "ready",
            current: 0,
            total: 0,
        })
        .await
        .map_err(|_| RuntimeError::Progress);
    }
    let stop = cancel.child_token();
    let mut last: Option<(Progress, Instant)> = None;
    let preparation = engine.ensure_runtime(environment, &stop, |progress| {
        let now = Instant::now();
        let publish = last.is_none_or(|(previous, at)| {
            previous.state != progress.state
                || (progress != previous
                    && (previous.total == 0 || now.duration_since(at) >= Duration::from_secs(1)))
        });
        if publish {
            last = Some((progress, now));
        }
        async move {
            if publish {
                recheck().await.map_err(|_| RuntimeError::Progress)?;
                report(progress).await.map_err(|_| RuntimeError::Progress)?;
                recheck().await.map_err(|_| RuntimeError::Progress)?;
            }
            Ok(())
        }
    });
    tokio::pin!(preparation);
    let result = tokio::select! {
        result = &mut preparation => result,
        () = async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if recheck().await.is_err() {
                    break;
                }
            }
        } => {
            stop.cancel();
            preparation.await
        }
    };
    result
}

pub(crate) async fn probe_container(
    engine: &Engine,
    request: Request,
    cancel: &CancellationToken,
) -> Result<Catalog> {
    let process = engine
        .open(request, cancel)
        .await
        .map_err(|failure| match failure.kind {
            FailureKind::StopUnconfirmed => CLOSE,
            FailureKind::Cancelled | FailureKind::Timeout => CANCELLED,
            _ => LOST,
        })?;
    let mut peer = Peer::new(process);
    let catalog = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CANCELLED),
        result = peer.catalog() => result,
    };
    peer.process.stop().await.map_err(|_| CLOSE)?;
    catalog
}

pub(super) async fn call<F>(
    engine: &Engine,
    request: Request,
    tool: &Tool,
    id: &str,
    arguments: Value,
    cancel: &CancellationToken,
    recheck: impl Fn() -> F + Sync,
) -> std::result::Result<CallResult, CallError>
where
    F: Future<Output = Result<()>> + Send,
{
    let secrets = request.environment.values().cloned().collect::<Vec<_>>();
    let (method, params) = tool.request(arguments);
    let stop = cancel.child_token();
    let call = async {
        let process = engine
            .open(request, &stop)
            .await
            .map_err(|failure| match failure.kind {
                FailureKind::StopUnconfirmed => CallError::StopUnconfirmed,
                FailureKind::Cancelled | FailureKind::Timeout => CANCELLED.into(),
                _ => LOST.into(),
            })?;
        let mut peer = Peer::new(process);
        let result = exchange(&mut peer, method, params, tool, id, &stop, &recheck).await;
        peer.process
            .stop()
            .await
            .map_err(|_| CallError::StopUnconfirmed)?;
        call_result(tool, result?, secrets.iter().map(String::as_str))
    };
    tokio::pin!(call);
    tokio::select! {
        result = &mut call => result,
        () = async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if recheck().await.is_err() {
                    break;
                }
            }
        } => {
            stop.cancel();
            call.await
        }
    }
}

async fn exchange<F>(
    peer: &mut (impl CatalogPeer + Send),
    method: &str,
    params: Value,
    tool: &Tool,
    id: &str,
    stop: &CancellationToken,
    recheck: impl Fn() -> F,
) -> Result<Option<Result<Value>>>
where
    F: Future<Output = Result<()>> + Send,
{
    let live = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(CANCELLED),
        result = peer.catalog() => result?.normalized()?,
    };
    check_call(tool, &live, &params)?;
    recheck().await?;
    if stop.is_cancelled() {
        return Err(CANCELLED);
    }
    let result = tokio::select! {
        biased;
        () = stop.cancelled() => None,
        result = peer.request_with_id(id, method, params) => Some(result),
    };
    if result.is_none() {
        let cancelled = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id,"reason":"请求上下文已取消"}});
        let _ = tokio::time::timeout(Duration::from_secs(2), peer.notify(&cancelled)).await;
    }
    Ok(result)
}

struct Peer {
    process: Process,
    pending: Vec<u8>,
    changed: bool,
}

impl Peer {
    fn new(process: Process) -> Self {
        Self {
            process,
            pending: Vec::new(),
            changed: false,
        }
    }

    async fn next_message(&mut self) -> Result<Value> {
        loop {
            if let Some(index) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line = &self.pending[..index];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.len() > MESSAGE_BYTES {
                    return Err(protocol());
                }
                let message = (!line.is_empty()).then(|| parse(line));
                self.pending.drain(..=index);
                if let Some(message) = message {
                    return message;
                }
                continue;
            }
            if self.pending.len() > MESSAGE_BYTES + 1 {
                return Err(protocol());
            }
            match self.process.next().await.ok_or(LOST)? {
                Output::Stdout(bytes) => self.pending.extend(bytes),
                Output::Stderr(_) => continue,
                Output::Workspace(_) => return Err(protocol()),
            }
        }
    }
}

impl CatalogPeer for Peer {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = crate::random_id::uuid_v4().map_err(|_| LOST)?;
        self.request_with_id(&id, method, params).await
    }

    async fn request_with_id(&mut self, id: &str, method: &str, params: Value) -> Result<Value> {
        self.notify(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut message = self.next_message().await?;
            let Some(method) = message.get("method") else {
                return response_for(&mut message, id);
            };
            let method = method
                .as_str()
                .filter(|value| clean(value, 256))
                .ok_or_else(protocol)?;
            if message.get("result").is_some()
                || message.get("error").is_some()
                || message
                    .get("params")
                    .is_some_and(|value| !value.is_object())
            {
                return Err(protocol());
            }
            if let Some(id) = message.get("id") {
                if !matches!(id, Value::String(value) if clean(value, 200))
                    && !matches!(id, Value::Number(value) if value.to_string().len() <= 200)
                {
                    return Err(protocol());
                }
                self.notify(&json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"客户端不支持服务器发起的请求"}}))
                    .await?;
            } else if matches!(
                method,
                "notifications/tools/list_changed"
                    | "notifications/resources/list_changed"
                    | "notifications/prompts/list_changed"
            ) {
                self.changed = true;
            }
        }
    }

    async fn notify(&mut self, message: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(message).map_err(|_| protocol())?;
        if bytes.len() > MESSAGE_BYTES {
            return Err(protocol());
        }
        bytes.push(b'\n');
        self.process.input().write(&bytes).await.map_err(|_| LOST)
    }

    fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        harness::state::chat::RevisionRef,
        mcp::{Server, catalog::Capabilities},
    };

    #[derive(Default)]
    struct Fixture {
        live: String,
        requests: Vec<(String, String, Value)>,
    }

    fn definition(name: &str) -> Value {
        json!({"name":name,"inputSchema":{"type":"object"}})
    }

    impl CatalogPeer for Fixture {
        async fn request(&mut self, method: &str, _: Value) -> Result<Value> {
            match method {
                "initialize" => Ok(json!({"protocolVersion":crate::mcp::VERSION,
                    "serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{}}})),
                "tools/list" => Ok(json!({"tools":[definition(&self.live)]})),
                _ => panic!("unexpected method: {method}"),
            }
        }
        async fn request_with_id(
            &mut self,
            id: &str,
            method: &str,
            params: Value,
        ) -> Result<Value> {
            self.requests.push((id.into(), method.into(), params));
            Ok(
                json!({"content":[{"type":"text","text":"prefix secret-longer other-secret"}],
                "structuredContent":{"secret-longer":"other-secret","number":17}}),
            )
        }
        async fn notify(&mut self, _: &Value) -> Result<()> {
            Ok(())
        }
        fn take_changed(&mut self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn tool_uses_fixed_catalog_dispatch_identity_and_redacts_environment() {
        let mut catalog = Catalog::new(Capabilities {
            tools: true,
            resources: false,
            prompts: false,
        })
        .unwrap();
        catalog
            .append("tools", json!([definition("lookup")]))
            .unwrap();
        let catalog = catalog.normalized().unwrap();
        let server: Server = serde_json::from_value(json!({"id":"mcp-fixture",
            "revision":1,"name":"Fixture","transport":"stdio","active":true,"revoked":false}))
        .unwrap();
        let reference = RevisionRef {
            id: server.id.clone(),
            revision: 1,
            digest: catalog.digest.clone(),
        };
        let tool = Tool::new(&server, &reference, &catalog.tools()[0], false);
        let token = CancellationToken::new();
        let mut peer = Fixture {
            live: "changed".into(),
            ..Fixture::default()
        };
        let (method, params) = tool.request(json!({"id":17}));
        let changed = exchange(
            &mut peer,
            method,
            params.clone(),
            &tool,
            "dispatch-1",
            &token,
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap_err();
        assert_eq!(changed.code, "mcp-catalog-changed");
        assert!(peer.requests.is_empty());

        peer.live = "lookup".into();
        let denied = exchange(
            &mut peer,
            method,
            params.clone(),
            &tool,
            "dispatch-1",
            &token,
            || std::future::ready(Err(Error::new(409, "capability-revoked", "已撤销"))),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.code, "capability-revoked");
        assert!(peer.requests.is_empty());

        let result = exchange(
            &mut peer,
            method,
            params.clone(),
            &tool,
            "dispatch-1",
            &token,
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap();
        assert_eq!(
            peer.requests,
            [("dispatch-1".into(), "tools/call".into(), params)]
        );
        let result = match call_result(&tool, result, ["secret", "secret-longer", "other-secret"]) {
            Ok(result) => result,
            Err(_) => panic!("MCP 回执应有效"),
        };
        assert_eq!(
            result.value["content"][0]["text"],
            "prefix [凭据已隐藏] [凭据已隐藏]"
        );
        assert_eq!(
            result.value["structuredContent"]["[凭据已隐藏]"],
            "[凭据已隐藏]"
        );
        assert_eq!(result.value["structuredContent"]["number"], 17);
    }
}
