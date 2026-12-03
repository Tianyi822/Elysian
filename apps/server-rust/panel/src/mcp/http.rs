use super::{
    CANCELLED, Catalog, Error, Result, VERSION,
    catalog::{Capabilities, MAX_BYTES},
    clean, protocol,
    store::StoredServer,
};
use base64::Engine;
use reqwest::{Client, Method, Response, StatusCode, header};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};
use tokio::{sync::OnceCell, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) const MESSAGE_BYTES: usize = 512 << 10;
const PROTOCOL: &str = "mcp-protocol-version";
const SESSION: &str = "mcp-session-id";
const NETWORK: Error = Error::new(502, "mcp-transport", "MCP 网络请求失败，未获得完整响应");
pub(super) const CLOSE: Error = Error::new(503, "mcp-close-unconfirmed", "MCP 会话停止结果未确认");
const CATALOG_CHANGED: Error = Error::new(
    409,
    "mcp-catalog-changed",
    "MCP 目录已变化，必须重新探测并确认执行快照",
);

pub(crate) enum CallError {
    Before(Error),
    Rejected(Error),
    Unknown,
    StopUnconfirmed,
}

impl From<Error> for CallError {
    fn from(error: Error) -> Self {
        Self::Before(error)
    }
}

pub(crate) struct CallResult {
    pub(crate) value: Value,
    pub(crate) business_error: bool,
}

async fn client() -> Result<&'static Client> {
    static CLIENT: OnceCell<Client> = OnceCell::const_new();
    CLIENT
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| {
                Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .referer(false)
                    .timeout(Duration::from_secs(60))
                    .build()
                    .map_err(|_| NETWORK)
            })
            .await
            .map_err(|_| NETWORK)?
        })
        .await
}

pub(super) async fn probe(
    server: &StoredServer,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Catalog> {
    let mut connection = Connection {
        client: client().await?,
        server,
        session: String::new(),
        changed: false,
    };
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CANCELLED),
        () = tokio::time::sleep_until(deadline) => Err(CANCELLED),
        result = connection.catalog() => result,
    };
    let closed = connection.close().await;
    closed?;
    result
}

pub(super) async fn call<P, F>(
    server: &StoredServer,
    tool: &crate::harness::mcp_tool::Tool,
    id: &str,
    arguments: Value,
    cancel: &CancellationToken,
    authorize: impl FnOnce() -> F,
) -> std::result::Result<CallResult, CallError>
where
    F: std::future::Future<Output = Result<P>>,
{
    if server.server.transport != "streamable-http" {
        return Err(super::store::unsupported_transport().into());
    }
    let mut connection = Connection {
        client: client().await?,
        server,
        session: String::new(),
        changed: false,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let catalog = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CANCELLED),
        () = tokio::time::sleep_until(deadline) => Err(CANCELLED),
        catalog = connection.catalog() => catalog.and_then(Catalog::normalized),
    };
    let (method, params) = tool.request(arguments);
    let checked = catalog.and_then(|catalog| check_call(tool, &catalog, &params));
    let checked = match checked {
        Ok(()) => authorize().await,
        Err(error) => Err(error),
    };
    // The permit contains the maintenance lease and stays live through close.
    let _permit = match checked {
        Ok(permit) => permit,
        Err(error) => {
            connection.close().await?;
            return Err(error.into());
        }
    };
    if cancel.is_cancelled() || Instant::now() >= deadline {
        connection.close().await?;
        return Err(CANCELLED.into());
    }
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        () = tokio::time::sleep_until(deadline) => None,
        result = connection.exchange_id(id, method, params) => Some(result),
    };
    if result.is_none() {
        let notification = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id,"reason":"请求上下文已取消"}});
        let _ = tokio::time::timeout(Duration::from_secs(2), connection.reply(&notification)).await;
    }
    if connection.close().await.is_err() {
        return Err(CallError::Unknown);
    }
    call_result(tool, result, std::iter::once(server.credential.as_str()))
}

pub(super) fn check_call(
    tool: &crate::harness::mcp_tool::Tool,
    catalog: &Catalog,
    params: &Value,
) -> Result<()> {
    if catalog.digest != tool.catalog_digest || !tool.matches_catalog(catalog) {
        return Err(CATALOG_CHANGED);
    }
    if params.to_string().len() + 256 > MESSAGE_BYTES {
        return Err(Error::new(
            413,
            "mcp-request-too-large",
            "MCP 请求超过允许大小",
        ));
    }
    Ok(())
}

pub(super) fn call_result<'a>(
    tool: &crate::harness::mcp_tool::Tool,
    result: Option<Result<Value>>,
    secrets: impl IntoIterator<Item = &'a str>,
) -> std::result::Result<CallResult, CallError> {
    match result {
        Some(Ok(result)) => project_result(tool, result, secrets).map_err(|_| CallError::Unknown),
        Some(Err(error)) if error.code == "mcp-remote-error" => Err(CallError::Rejected(error)),
        _ => Err(CallError::Unknown),
    }
}

struct Connection<'a> {
    client: &'a Client,
    server: &'a StoredServer,
    session: String,
    changed: bool,
}

impl Connection<'_> {
    fn request(&self, method: Method) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .request(method, &self.server.server.url)
            .header(PROTOCOL, VERSION);
        if !self.session.is_empty() {
            request = request.header(SESSION, &self.session);
        }
        if !self.server.credential.is_empty() {
            request = request.bearer_auth(&self.server.credential);
        }
        request
    }

    async fn send(&self, body: &Value) -> Result<Response> {
        let response = self
            .request(Method::POST)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(body).map_err(|_| protocol())?)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if response.status().is_redirection() {
            return Err(Error::new(
                502,
                "mcp-redirect-refused",
                "MCP 服务要求跳转，已阻止请求",
            ));
        }
        Ok(response)
    }

    fn negotiate(&mut self, response: &Response, initialize: bool) -> Result<()> {
        let get = |key| {
            let mut values = response.headers().get_all(key).iter();
            let first = values
                .next()
                .map(|value| value.to_str().map_err(|_| protocol()))
                .transpose()?;
            if values.next().is_some() {
                return Err(protocol());
            }
            Ok(first.unwrap_or_default())
        };
        let session = get(SESSION)?;
        let version = get(PROTOCOL)?;
        if session.len() > 256
            || !session.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
            || (!version.is_empty() && version != VERSION)
        {
            return Err(protocol());
        }
        if initialize {
            self.session = session.into();
        } else if !session.is_empty() && session != self.session {
            return Err(protocol());
        }
        Ok(())
    }

    async fn reply(&mut self, body: &Value) -> Result<()> {
        let response = self.send(body).await?;
        if response.status() != StatusCode::ACCEPTED {
            return Err(protocol());
        }
        self.negotiate(&response, false)
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = crate::random_id::uuid_v4().map_err(|_| NETWORK)?;
        self.exchange_id(&id, method, params).await
    }

    async fn exchange_id(&mut self, id: &str, method: &str, params: Value) -> Result<Value> {
        let mut response = self
            .send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        if response.status() != StatusCode::OK {
            return Err(Error::new(502, "mcp-http-status", "MCP 服务返回异常状态"));
        }
        self.negotiate(&response, method == "initialize")?;
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            });
        match media.as_deref() {
            Some("application/json") => {
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| protocol())? {
                    if body.len() + chunk.len() > MESSAGE_BYTES {
                        return Err(protocol());
                    }
                    body.extend(chunk);
                }
                response_for(&mut parse(&body)?, id)
            }
            Some("text/event-stream") => self.sse(response, id).await,
            _ => Err(protocol()),
        }
    }

    async fn sse(&mut self, mut response: Response, id: &str) -> Result<Value> {
        let mut pending = Vec::new();
        let mut data = Vec::new();
        let mut total = 0;
        let mut events = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| protocol())? {
            total += chunk.len();
            if total > MESSAGE_BYTES {
                return Err(protocol());
            }
            pending.extend(chunk);
            let mut start = 0;
            while let Some(relative) = pending[start..].iter().position(|&byte| byte == b'\n') {
                let next = start + relative;
                let raw = &pending[start..next];
                start = next + 1;
                let line = raw.strip_suffix(b"\r").unwrap_or(raw);
                if !line.is_empty() {
                    if let Some(value) = line
                        .strip_prefix(b"data:")
                        .or_else(|| (line == b"data").then_some(&[][..]))
                    {
                        data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                        data.push(b'\n');
                    }
                    continue;
                }
                if data.is_empty() {
                    continue;
                }
                events += 1;
                if events > 128 {
                    return Err(protocol());
                }
                let mut message = parse(&data[..data.len() - 1])?;
                data.clear();
                if let Some(method) = message.get("method") {
                    let method = method
                        .as_str()
                        .filter(|value| clean(value, 256))
                        .ok_or_else(protocol)?;
                    if message.get("result").is_some()
                        || message.get("error").is_some()
                        || message.get("params").is_some_and(|p| !p.is_object())
                    {
                        return Err(protocol());
                    }
                    if let Some(id) = message.get("id") {
                        if !matches!(id, Value::String(value) if clean(value, 200))
                            && !matches!(id, Value::Number(value) if value.to_string().len() <= 200)
                        {
                            return Err(protocol());
                        }
                        self.reply(&json!({"jsonrpc":"2.0", "id":id,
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
                } else {
                    return response_for(&mut message, id);
                }
            }
            pending.drain(..start);
        }
        Err(protocol())
    }

    async fn close(&self) -> Result<()> {
        if self.session.is_empty() {
            return Ok(());
        }
        let response = self
            .request(Method::DELETE)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| CLOSE)?;
        if !matches!(
            response.status(),
            StatusCode::OK
                | StatusCode::ACCEPTED
                | StatusCode::NO_CONTENT
                | StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Err(CLOSE);
        }
        Ok(())
    }
}

pub(super) trait CatalogPeer {
    fn request(
        &mut self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value>> + Send;
    fn request_with_id(
        &mut self,
        id: &str,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value>> + Send;
    fn notify(&mut self, message: &Value) -> impl Future<Output = Result<()>> + Send;
    fn take_changed(&mut self) -> bool;

    fn catalog(&mut self) -> impl Future<Output = Result<Catalog>> + Send
    where
        Self: Send,
    {
        collect_catalog(self)
    }
}

impl CatalogPeer for Connection<'_> {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.exchange(method, params).await
    }
    async fn request_with_id(&mut self, id: &str, method: &str, params: Value) -> Result<Value> {
        self.exchange_id(id, method, params).await
    }
    async fn notify(&mut self, message: &Value) -> Result<()> {
        self.reply(message).await
    }
    fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
}

async fn collect_catalog(peer: &mut (impl CatalogPeer + Send + ?Sized)) -> Result<Catalog> {
    let initialized = peer.request("initialize", json!({
        "protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"Elysian","version":"1"}
    })).await?;
    let supported = initialized["capabilities"]
        .as_object()
        .ok_or_else(protocol)?;
    if initialized["protocolVersion"] != VERSION || !initialized["serverInfo"].is_object() {
        return Err(protocol());
    }
    let capability = |name| match supported.get(name) {
        None => Ok(false),
        Some(value) if value.is_object() => Ok(true),
        _ => Err(protocol()),
    };
    let caps = Capabilities {
        tools: capability("tools")?,
        resources: capability("resources")?,
        prompts: capability("prompts")?,
    };
    peer.notify(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await?;
    peer.take_changed();
    let mut catalog = Catalog::new(caps)?;
    let mut total = 0;
    for (field, method, enabled) in [
        ("tools", "tools/list", caps.tools),
        ("resources", "resources/list", caps.resources),
        ("prompts", "prompts/list", caps.prompts),
    ] {
        if !enabled {
            continue;
        }
        let mut params = json!({});
        let mut cursors = HashSet::new();
        for page in 1..=64 {
            let mut result = peer.request(method, params).await?;
            total += result.to_string().len();
            if total > MAX_BYTES {
                return Err(protocol());
            }
            catalog.append(field, result.get_mut(field).ok_or_else(protocol)?.take())?;
            let Some(cursor) = result.get("nextCursor") else {
                break;
            };
            let cursor = cursor
                .as_str()
                .filter(|value| clean(value, 4096))
                .ok_or_else(protocol)?;
            if page == 64 || !cursors.insert(cursor.to_owned()) {
                return Err(protocol());
            }
            params = json!({"cursor":cursor});
        }
    }
    if peer.take_changed() {
        return Err(CATALOG_CHANGED);
    }
    Ok(catalog)
}

fn project_result<'a>(
    tool: &crate::harness::mcp_tool::Tool,
    result: Value,
    secrets: impl IntoIterator<Item = &'a str>,
) -> Result<CallResult> {
    use crate::harness::mcp_tool::Kind;
    let mut result = match tool.kind {
        Kind::Tool => project_tool(result, tool.output_schema.as_deref())?,
        Kind::Resource => {
            let contents = blocks(&result, "contents")?
                .iter()
                .map(|resource| {
                    validate_resource(resource)?;
                    Ok(if let Some(text) = resource.get("text") {
                        json!({"type":"text","text":text,"uri":resource["uri"]})
                    } else {
                        json!({"type":"","status":"unread"})
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            CallResult {
                value: json!({"contents":contents}),
                business_error: false,
            }
        }
        Kind::Prompt => {
            let description = result.get("description").map_or(Ok(""), |value| {
                value
                    .as_str()
                    .filter(|text| text.len() <= 32768)
                    .ok_or_else(protocol)
            })?;
            let materials = blocks(&result, "messages")?
                .iter()
                .map(|message| {
                    let role = message["role"]
                        .as_str()
                        .filter(|role| matches!(*role, "user" | "assistant"))
                        .ok_or_else(protocol)?;
                    Ok(json!({"sourceRole":role,"content":[readable_block(&message["content"])?]}))
                })
                .collect::<Result<Vec<_>>>()?;
            CallResult {
                value: json!({"description":description,"templateMaterials":materials}),
                business_error: false,
            }
        }
    };
    let mut secrets: Vec<_> = secrets
        .into_iter()
        .filter(|secret| !secret.is_empty())
        .collect();
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    if !secrets.is_empty() {
        let pattern = secrets
            .into_iter()
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join("|");
        let secrets = regex::Regex::new(&pattern).map_err(|_| protocol())?;
        redact(&mut result.value, &secrets)?;
    }
    Ok(result)
}

fn blocks<'a>(result: &'a Value, field: &str) -> Result<&'a [Value]> {
    result[field]
        .as_array()
        .filter(|items| items.len() <= 128)
        .map(Vec::as_slice)
        .ok_or_else(protocol)
}

fn project_tool(result: Value, schema: Option<&serde_json::value::RawValue>) -> Result<CallResult> {
    let business_error = result
        .get("isError")
        .map_or(Ok(false), |value| value.as_bool().ok_or_else(protocol))?;
    let structured = result.get("structuredContent");
    if structured.is_some_and(|value| !value.is_object()) {
        return Err(protocol());
    }
    if !business_error && let Some(schema) = schema {
        let raw = serde_json::value::to_raw_value(structured.ok_or_else(protocol)?)
            .map_err(|_| protocol())?;
        crate::harness::schema::check(schema, &raw).map_err(|_| protocol())?;
    }
    let content = blocks(&result, "content")?
        .iter()
        .map(readable_block)
        .collect::<Result<Vec<_>>>()?;
    let value = json!({"content":content,"structuredContent":structured,"isError":business_error});
    Ok(CallResult {
        value,
        business_error,
    })
}

fn encoded(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        base64::engine::general_purpose::STANDARD
            .decode(text.replace(['\n', '\r'], ""))
            .is_ok()
    })
}

fn validate_resource(resource: &Value) -> Result<()> {
    if !resource["uri"].as_str().is_some_and(|uri| clean(uri, 4096))
        || resource
            .get("mimeType")
            .is_some_and(|value| !value.as_str().is_some_and(|mime| clean(mime, 256)))
        || !match (resource.get("text"), resource.get("blob")) {
            (Some(text), None) => text.is_string(),
            (None, Some(blob)) => encoded(blob),
            _ => false,
        }
    {
        return Err(protocol());
    }
    Ok(())
}

fn readable_block(block: &Value) -> Result<Value> {
    let field = |name: &str, limit| {
        block[name]
            .as_str()
            .is_some_and(|value| clean(value, limit))
    };
    let kind = block["type"].as_str().ok_or_else(protocol)?;
    match kind {
        "text" if block["text"].is_string() => {
            return Ok(json!({"type":"text","text":block["text"],"uri":block["uri"]}));
        }
        "image" | "audio" if field("mimeType", 256) && encoded(&block["data"]) => {}
        "resource_link" if field("uri", 4096) && field("name", 256) => {}
        "resource" => validate_resource(&block["resource"])?,
        _ => return Err(protocol()),
    }
    Ok(json!({"type":kind,"status":"unread"}))
}

fn redact(value: &mut Value, secrets: &regex::Regex) -> Result<()> {
    let redact_text = |text: &str| {
        let mut result = String::with_capacity(text.len());
        let mut last = 0;
        for found in secrets.find_iter(text) {
            result.push_str(&text[last..found.start()]);
            result.push_str("[凭据已隐藏]");
            last = found.end();
            if result.len() > MESSAGE_BYTES {
                return Err(protocol());
            }
        }
        result.push_str(&text[last..]);
        Ok(result)
    };
    match value {
        Value::String(text) => *text = redact_text(text)?,
        Value::Array(items) => {
            for item in items {
                redact(item, secrets)?;
            }
        }
        Value::Object(fields) => {
            for (key, mut item) in std::mem::take(fields) {
                redact(&mut item, secrets)?;
                if fields.insert(redact_text(&key)?, item).is_some() {
                    return Err(protocol());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn parse(bytes: &[u8]) -> Result<Value> {
    let parsed = elysian_go_compat::json::parse(bytes).map_err(|_| protocol())?;
    let value: Value = serde_json::from_str(&parsed.encode()).map_err(|_| protocol())?;
    if value["jsonrpc"] != "2.0" {
        return Err(protocol());
    }
    Ok(value)
}

pub(super) fn response_for(value: &mut Value, id: &str) -> Result<Value> {
    if value["id"] != id
        || value.get("method").is_some()
        || value.get("result").is_some() == value.get("error").is_some()
    {
        return Err(protocol());
    }
    if let Some(error) = value.get("error") {
        if !error["message"].is_string() || error["code"].as_i64().is_none() {
            return Err(protocol());
        }
        return Err(Error::new(
            502,
            "mcp-remote-error",
            "MCP 服务拒绝了请求，错误正文未公开",
        ));
    }
    if !value["result"].is_object() {
        return Err(protocol());
    }
    Ok(value["result"].take())
}
