use super::{Ingress, error, internal, json_reply, no_store, read_json, same_origin};
use crate::{
    files::{Download, Error, Files, Transfer, UPLOAD_MAX_BYTES, UploadRequest, js_whitespace},
    logs::AuditSummary,
    maintenance::Permit,
};
use axum::{
    body::Body,
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(super) async fn route(
    files: Option<&Files>,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
    session: String,
) -> Response {
    let Some(files) = files else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实文件管理仅在 Docker 容器内可用",
        );
    };
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if *method == Method::POST && path == "/downloads" {
        let body = match read_json(request).await {
            Ok(body) => body,
            Err(response) => return *response,
        };
        let Some(path) = body["path"].as_str() else {
            return error(StatusCode::BAD_REQUEST, "路径请求体无效");
        };
        return match files.transfers.prepare(session, path.into()).await {
            Ok(ticket) => no_store(json_reply(StatusCode::OK, ticket)),
            Err(cause) => reply(Err(cause)),
        };
    }
    if *method == Method::GET
        && let Some(id) = path.strip_prefix("/downloads/")
        && !id.is_empty()
        && !id.contains('/')
    {
        return match files.transfers.claim(id, &session).await {
            Ok(download) => download_response(download),
            Err(cause) => reply(Err(cause)),
        };
    }
    if *method == Method::POST && path == "/uploads/check" {
        let body = match read_json(request).await {
            Ok(body) => body,
            Err(response) => return *response,
        };
        let Some(directory) = body["dirPath"].as_str() else {
            return error(StatusCode::BAD_REQUEST, "目标目录请求体无效");
        };
        let Some(name) = body["name"].as_str() else {
            return error(StatusCode::BAD_REQUEST, "文件名请求体无效");
        };
        let Some(size) = body["sizeBytes"]
            .as_f64()
            .filter(|size| (0.0..=UPLOAD_MAX_BYTES as f64).contains(size) && size.fract() == 0.0)
        else {
            return error(StatusCode::BAD_REQUEST, "上传文件大小无效");
        };
        return match files
            .check_upload(session, directory.into(), name.into(), size as u64)
            .await
        {
            Ok(receipt) => no_store(json_reply(StatusCode::OK, receipt)),
            Err(cause) => reply(Err(cause)),
        };
    }
    if *method == Method::PUT && path == "/upload" {
        return upload(files.clone(), request, session, permit).await;
    }
    if *method == Method::POST
        && matches!(path, "/rename" | "/chmod" | "/copy" | "/move" | "/compress")
    {
        let body = match read_json(request).await {
            Ok(body) => body,
            Err(response) => return *response,
        };
        return write(files.clone(), body, path, permit).await;
    }
    let query = request.uri().query().unwrap_or("").as_bytes();
    let param = |name| {
        form_urlencoded::parse(query)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let required_path = || param("path").ok_or_else(|| Error::Invalid("缺少路径参数".into()));
    let result = match (method, path) {
        (&Method::GET, "/entries") => match required_path() {
            Ok(path) => files
                .list(&path)
                .await
                .map(|entries| json!({"entries": entries})),
            Err(error) => Err(error),
        },
        (&Method::GET, "/size") => match required_path() {
            Ok(path) => files
                .size(&path)
                .await
                .map(|total| json!({"totalBytes": total})),
            Err(error) => Err(error),
        },
        (&Method::GET, "/search") => files
            .search(&param("keyword").unwrap_or_default())
            .await
            .map(|results| json!({"results": results})),
        _ => {
            let path = if path.is_empty() { "/" } else { path };
            return error(
                StatusCode::NOT_FOUND,
                &format!("未知文件管理端点：{method} {path}"),
            );
        }
    };
    reply(result)
}

async fn upload(
    files: Files,
    request: Request,
    session: String,
    permit: Option<Permit>,
) -> Response {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok());
    if content_type.is_none_or(|value| value.essence_str() != "application/octet-stream") {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "上传文件需要 application/octet-stream 请求体",
        );
    }
    let overwrite = match request.headers().get("x-elysian-upload-overwrite") {
        None => false,
        Some(value) => match value.to_str() {
            Ok("true") => true,
            Ok("false" | "") => false,
            _ => return error(StatusCode::BAD_REQUEST, "覆盖确认参数无效"),
        },
    };
    let query = request.uri().query().unwrap_or("").as_bytes();
    let param = |name| {
        form_urlencoded::parse(query)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    };
    let input = UploadRequest {
        session,
        directory: param("dirPath"),
        name: param("name"),
        token: request
            .headers()
            .get("x-elysian-upload-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .into(),
        overwrite,
        declared_length: request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok()),
    };
    let cancel = CancellationToken::new();
    let _on_disconnect = cancel.clone().drop_guard();
    let result = tokio::spawn(async move {
        let _permit = permit;
        let body = request
            .into_body()
            .into_data_stream()
            .map(|data| data.map_err(std::io::Error::other));
        files
            .upload(input, body, cancel)
            .await
            .map(|entry| json!({"entry":entry}))
    })
    .await
    .unwrap_or(Err(Error::Internal));
    reply(result)
}

async fn write(files: Files, body: Value, endpoint: &str, permit: Option<Permit>) -> Response {
    let text = |key, message: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::Invalid(message.into()))
    };
    let parsed = (|| match endpoint {
        "/rename" => Ok(Mutation::Rename {
            path: text("path", "路径请求体无效")?,
            name: text("newName", "新名称请求体无效")?,
        }),
        "/copy" | "/move" => {
            let source = text("srcPath", "源路径请求体无效")?;
            let directory = text("destDirPath", "目标目录请求体无效")?;
            Ok(Mutation::Transfer(if endpoint == "/copy" {
                Transfer::Copy { source, directory }
            } else {
                Transfer::Move { source, directory }
            }))
        }
        "/compress" => Ok(Mutation::Transfer(Transfer::Compress {
            source: text("path", "路径请求体无效")?,
        })),
        "/chmod" => {
            let recursive = body["recursive"]
                .as_bool()
                .ok_or_else(|| Error::Invalid("递归标记需为布尔值".into()))?;
            Ok(Mutation::Chmod {
                recursive,
                mode: text("mode", "权限位请求体无效")?,
                owner: text("owner", "所有者请求体无效")?,
                path: text("path", "路径请求体无效")?,
            })
        }
        _ => unreachable!("registered file mutation"),
    })();
    let mutation = match parsed {
        Ok(mutation) => mutation,
        Err(error) => return reply(Err(error)),
    };
    let summary = mutation.summary();
    // The mutation and the maintenance permit outlive a dropped response together.
    let result = tokio::spawn(async move {
        let _permit = permit;
        match mutation {
            Mutation::Transfer(transfer) => files
                .transfer(transfer)
                .await
                .map(|entry| json!({"entry":entry})),
            Mutation::Rename { path, name } => files
                .rename(path, name)
                .await
                .map(|entry| json!({"entry":entry})),
            Mutation::Chmod {
                path,
                mode,
                owner,
                recursive,
            } => files
                .chmod(path, mode, owner, recursive)
                .await
                .map(|()| json!({"ok":true})),
        }
    })
    .await
    .unwrap_or(Err(Error::Internal));
    let mut response = reply(result);
    if let Some(summary) = summary {
        response.extensions_mut().insert(AuditSummary(summary));
    }
    response
}

enum Mutation {
    Transfer(Transfer),
    Rename {
        path: String,
        name: String,
    },
    Chmod {
        path: String,
        mode: String,
        owner: String,
        recursive: bool,
    },
}

impl Mutation {
    fn summary(&self) -> Option<String> {
        fn text(value: &str) -> Option<&str> {
            let trimmed = value.trim_matches(js_whitespace);
            (!trimmed.is_empty()).then_some(trimmed)
        }
        match self {
            Self::Transfer(
                Transfer::Copy { source, directory } | Transfer::Move { source, directory },
            ) => Some(format!("{} → {}", text(source)?, text(directory)?)),
            Self::Transfer(Transfer::Compress { source }) => text(source).map(str::to_owned),
            Self::Rename { path, name } => Some(format!("{} → {}", text(path)?, text(name)?)),
            Self::Chmod {
                path,
                mode,
                owner,
                recursive,
            } => {
                let suffix = if *recursive { "（递归）" } else { "" };
                Some(format!(
                    "{} {} {}{suffix}",
                    text(path)?,
                    text(mode)?,
                    text(owner)?
                ))
            }
        }
    }
}

fn reply(result: Result<Value, Error>) -> Response {
    match result {
        Ok(body) => json_reply(StatusCode::OK, body),
        Err(Error::Invalid(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(Error::Transfer(status, message)) => {
            error(StatusCode::from_u16(status).expect("known status"), message)
        }
        Err(Error::Failed(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        Err(Error::Internal) => internal(),
    }
}

fn download_response(download: Download) -> Response {
    let content_type = if download.archive {
        "application/gzip"
    } else {
        "application/octet-stream"
    };
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, download.ticket.size())
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition(download.ticket.name()),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(download.stream()))
        .expect("download headers are encoded")
}

fn content_disposition(name: &str) -> String {
    fn token(byte: u8) -> bool {
        byte > b' ' && byte < 127 && !b"()<>@,;:\\\"/[]?=".contains(&byte)
    }
    if name.bytes().any(|byte| !(b' '..127).contains(&byte)) {
        use std::fmt::Write as _;
        let mut header = String::from("attachment; filename*=utf-8''");
        for byte in name.bytes() {
            if token(byte) && !b"*'%".contains(&byte) {
                header.push(char::from(byte));
            } else {
                write!(header, "%{byte:02X}").expect("write to string");
            }
        }
        return header;
    }
    if name.bytes().all(token) {
        return format!("attachment; filename={name}");
    }
    let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("attachment; filename=\"{quoted}\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::{Assets, Entry, Panel, Ports},
        logs::Logs,
        maintenance::Maintenance,
    };
    use axum::body::to_bytes;
    use serde::Deserialize;
    use serde_json::Value;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
    };
    use tower::ServiceExt;

    #[derive(Deserialize)]
    struct Receipt {
        method: String,
        uri: String,
        origin: String,
        available: bool,
        status: u16,
        body: Value,
        input: Option<Value>,
    }

    fn signed_panel(panel_root: &Path) -> Panel {
        let config = panel_root.join("config");
        let state = panel_root.join("state");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&state).unwrap();
        let epoch = "2026-10-02T06:00:00.000Z";
        let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        for (path, document) in [
            (
                config.join("panel-credentials.json"),
                json!({
                    "version":1, "username":"fixture", "passwordHash":"unused", "passwordChangedAt":epoch
                }),
            ),
            (
                state.join("panel-sessions.json"),
                json!({
                    "version": 1, "sessions":[
                        {"id":"file-fixture","createdAt":now,"lastUsedAt":now,"pwdEpoch":epoch},
                        {"id":"other","createdAt":now,"lastUsedAt":now,"pwdEpoch":epoch,"client":"cli"}
                    ]
                }),
            ),
        ] {
            fs::write(&path, document.to_string()).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        Panel::open(
            panel_root,
            false,
            false,
            Assets::new(&[]),
            Ports {
                frontend_port: 48100,
                backend_port: 48101,
            },
            "fixture".into(),
        )
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires expected HTTP receipts generated by frozen Go in the same Linux container"]
    async fn frozen_go_file_interop() {
        let receipt = PathBuf::from(std::env::var_os("ELYSIAN_FILES_RECEIPT").unwrap());
        let rows: Vec<Receipt> = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let panel_root = receipt.parent().unwrap().join("rust-panel");
        let state = panel_root.join("state");
        let panel = signed_panel(&panel_root);
        let demo = panel.router(Entry::Single);
        let ready = panel
            .with_files(Files::new(receipt.parent().unwrap(), &panel_root))
            .with_logs(Logs::open(&panel_root))
            .with_maintenance(Maintenance::new(&panel_root))
            .router(Entry::Single);
        assert_eq!(
            ready
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/files/size?path=/")
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        for row in rows {
            let mut request = Request::builder()
                .method(row.method.as_str())
                .uri(&row.uri)
                .header("cookie", "elysian_session=file-fixture")
                .header("host", "127.0.0.1:48101");
            if !row.origin.is_empty() {
                request = request.header("origin", row.origin);
            }
            let body = if let Some(body) = row.input {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            } else {
                Body::empty()
            };
            let router = if row.available { &ready } else { &demo };
            let response = router
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status().as_u16(),
                row.status,
                "{} {}",
                row.method,
                row.uri
            );
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let mut actual: Value = serde_json::from_slice(&bytes).unwrap();
            if row.uri == "/api/files/compress" && row.status == 200 {
                assert!(actual["entry"]["modifiedAt"].as_str().is_some());
                actual["entry"]
                    .as_object_mut()
                    .unwrap()
                    .remove("modifiedAt");
            }
            assert_eq!(actual, row.body, "{} {}", row.method, row.uri);
        }
        let root = receipt.parent().unwrap();
        let project = root.join("work + 中文");
        let destination = root.join("destination");
        let other = PathBuf::from(std::env::var_os("ELYSIAN_FILES_OTHER").unwrap());
        assert_ne!(
            project.metadata().unwrap().dev(),
            other.metadata().unwrap().dev()
        );
        assert_eq!(fs::read(other.join("README.txt 副本")).unwrap(), b"hello");
        assert_eq!(
            fs::read(project.join("README.txt 副本 2")).unwrap(),
            b"hello"
        );
        assert!(!destination.join("directory").exists());
        assert!(
            destination
                .join("README.txt")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        let copied = other.join("directory/one.txt");
        let twin = other.join("directory/twin.txt");
        assert_eq!(fs::read(&copied).unwrap(), b"abc");
        assert_eq!(
            copied.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            copied.metadata().unwrap().ino(),
            twin.metadata().unwrap().ino()
        );
        assert_eq!(
            fs::read_link(other.join("directory/link.txt")).unwrap(),
            PathBuf::from("one.txt")
        );
        let archive = std::process::Command::new("tar")
            .arg("-xOf")
            .arg(project.join("README.txt.tar.gz"))
            .arg("--")
            .arg("README.txt")
            .output()
            .unwrap();
        assert!(archive.status.success(), "{:?}", archive.stderr);
        assert_eq!(archive.stdout, b"hello");
        let request = |uri| {
            Request::builder()
                .uri(uri)
                .header("cookie", "elysian_session=file-fixture")
                .header("host", "127.0.0.1:48101")
        };
        let unreadable = project.join("unreadable.txt");
        fs::write(&unreadable, "private").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let unsuccessful = ready
            .clone()
            .oneshot(
                request("/api/files/copy")
                    .method(Method::POST)
                    .header("origin", "http://127.0.0.1:48101")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"srcPath":unreadable,"destDirPath":destination}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unsuccessful.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(unreadable.exists());
        assert!(!destination.join("unreadable.txt").exists());
        for path in [&project, &destination, &other] {
            assert!(path.read_dir().unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".elysian-staging-")
            }));
        }
        let result = ready
            .clone()
            .oneshot(
                request("/api/logs/operation?category=files")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let data: Value =
            serde_json::from_slice(&to_bytes(result.into_body(), 1 << 20).await.unwrap()).unwrap();
        let items = data["entries"].as_array().expect("operation receipts");
        assert!(items.iter().any(|item| {
            item["action"] == "重命名"
                && item["result"] == "success"
                && item["summary"]
                    .as_str()
                    .is_some_and(|summary| summary.ends_with("README.txt → 说明.txt"))
        }));
        assert!(items.iter().any(|item| {
            item["action"] == "修改权限"
                && item["result"] == "success"
                && item["summary"]
                    .as_str()
                    .is_some_and(|summary| summary.ends_with("（递归）"))
        }));
        let id = "0123456789abcdef0123456789abcdef";
        let tasks = state.join("panel-maintenance");
        fs::write(
            tasks.join(format!("{id}.json")),
            json!({
                "id": id, "kind": "update", "state": "running",
                "oldPorts":{"frontendPort":48100,"backendPort":48101},
                "newPorts":{"frontendPort":48100,"backendPort":48101}
            })
            .to_string(),
        )
        .unwrap();
        let source = receipt.parent().unwrap().join("work + 中文/说明.txt");
        let result = ready
            .oneshot(
                request("/api/files/rename")
                    .method(Method::POST)
                    .header("origin", "http://127.0.0.1:48101")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"path":source,"newName":"blocked.txt"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::CONFLICT);
        assert!(source.exists());
        assert!(!source.with_file_name("blocked.txt").exists());
    }

    #[tokio::test]
    #[ignore = "requires Go HTTP download receipts from the same isolated Linux fixture"]
    async fn frozen_go_download_interop() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use std::collections::BTreeMap;
        use tokio::net::TcpListener;
        use tokio_util::sync::CancellationToken;

        #[derive(Deserialize)]
        struct Receipt {
            path: String,
            name: String,
            headers: BTreeMap<String, String>,
            body: String,
        }
        let receipt = PathBuf::from(std::env::var_os("ELYSIAN_DOWNLOAD_RECEIPT").unwrap());
        let rows: Vec<Receipt> = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let root = receipt.parent().unwrap();
        let panel_root = root.join("rust-panel");
        let files = Files::new(root, &panel_root);
        let ready = signed_panel(&panel_root)
            .with_files(files.clone())
            .router(Entry::Single);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let stop = CancellationToken::new();
        let server = tokio::spawn(crate::gateway::serve(listener, ready, stop.clone()));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for row in rows {
            let prepare = client
                .post(format!("{endpoint}/api/files/downloads"))
                .header("cookie", "elysian_session=file-fixture")
                .header("origin", &endpoint)
                .header("content-type", "application/json")
                .body(json!({"path":row.path}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(prepare.status(), StatusCode::OK);
            assert_eq!(prepare.headers()[header::CACHE_CONTROL], "no-store");
            let ticket: Value = serde_json::from_slice(&prepare.bytes().await.unwrap()).unwrap();
            assert_eq!(ticket["name"], row.name);
            let id = ticket["id"].as_str().unwrap();
            assert_eq!(id.len(), 48);
            assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
            let url = format!("{endpoint}/api/files/downloads/{id}");
            let wrong = client
                .get(&url)
                .header("cookie", "elysian_session=other")
                .send()
                .await
                .unwrap();
            assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
            let download = client
                .get(&url)
                .header("cookie", "elysian_session=file-fixture")
                .send()
                .await
                .unwrap();
            assert_eq!(download.status(), StatusCode::OK);
            for (name, expected) in &row.headers {
                assert_eq!(download.headers()[name].to_str().unwrap(), expected);
            }
            assert_eq!(download.content_length(), ticket["sizeBytes"].as_u64());
            let payload = download.bytes().await.unwrap();
            let expected = STANDARD.decode(row.body).unwrap();
            if row.headers["content-type"] == "application/gzip" {
                assert_eq!(archive_members(&payload), archive_members(&expected));
            } else {
                assert_eq!(payload.as_ref(), expected);
            }
            let reused = client
                .get(&url)
                .header("cookie", "elysian_session=file-fixture")
                .send()
                .await
                .unwrap();
            assert_eq!(reused.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(
            fs::read_dir(panel_root.join("tmp/files-downloads"))
                .unwrap()
                .count(),
            0
        );
        files.close_transfers().await;
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Go HTTP upload receipts from the same isolated Linux fixture"]
    async fn frozen_go_upload_interop() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use hyper::body::Bytes;
        use std::{collections::HashMap, convert::Infallible};

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Receipt {
            method: String,
            uri: String,
            session: String,
            headers: HashMap<String, String>,
            input: String,
            save_token: Option<String>,
            use_token: Option<String>,
            without_size: bool,
            change_target: bool,
            status: u16,
            body: Value,
        }
        let receipt = PathBuf::from(std::env::var_os("ELYSIAN_UPLOAD_RECEIPT").unwrap());
        let rows: Vec<Receipt> = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let root = receipt.parent().unwrap();
        let panel_root = root.join("rust-panel");
        let dest = root.join("drop + 中文");
        let files = Files::new(root, &panel_root);
        let ready = signed_panel(&panel_root)
            .with_files(files.clone())
            .with_logs(Logs::open(&panel_root))
            .with_maintenance(Maintenance::new(&panel_root))
            .router(Entry::Single);
        let mut tokens = HashMap::new();
        for row in rows {
            let mut req = Request::builder()
                .method(row.method.as_str())
                .uri(format!("/api/files{}", row.uri))
                .header("cookie", format!("elysian_session={}", row.session))
                .header("origin", "http://127.0.0.1:48101")
                .header("host", "127.0.0.1:48101");
            for (key, value) in row.headers {
                req = req.header(key, value);
            }
            if let Some(key) = row.use_token {
                req = req.header("x-elysian-upload-token", tokens.get(&key).unwrap());
            }
            let data = STANDARD.decode(row.input).unwrap();
            if !row.without_size {
                req = req.header("content-length", data.len());
            }
            if row.change_target {
                fs::write(dest.join("changed"), "edited outside").unwrap();
            }
            let chunks: Vec<_> = data
                .chunks(2)
                .map(Bytes::copy_from_slice)
                .map(Ok::<_, Infallible>)
                .collect();
            let response = ready
                .clone()
                .oneshot(
                    req.body(Body::from_stream(futures_util::stream::iter(chunks)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status().as_u16(),
                row.status,
                "{} {}",
                row.method,
                row.uri
            );
            let no_store =
                response.headers().get(header::CACHE_CONTROL) == Some(&"no-store".parse().unwrap());
            let mut actual: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap())
                    .unwrap();
            if let Some(key) = row.save_token {
                assert!(no_store);
                let out = actual.as_object_mut().unwrap();
                let token = out.remove("token").unwrap().as_str().unwrap().to_owned();
                assert_eq!(token.len(), 48);
                let expires = out.remove("expiresAt").unwrap();
                assert!(
                    time::OffsetDateTime::parse(
                        expires.as_str().unwrap(),
                        &time::format_description::well_known::Rfc3339
                    )
                    .unwrap()
                        > time::OffsetDateTime::now_utc()
                );
                tokens.insert(key, token);
            }
            for key in ["entry", "existing"] {
                if let Some(entry) = actual.get_mut(key) {
                    assert!(
                        entry
                            .as_object_mut()
                            .unwrap()
                            .remove("modifiedAt")
                            .unwrap()
                            .is_string()
                    );
                }
            }
            assert_eq!(actual, row.body, "{} {}", row.method, row.uri);
        }
        assert_eq!(
            fs::read(dest.join(" 样本 +.bin ")).unwrap(),
            [0, 1, 2, 0xff, 7]
        );
        let replaced = dest.join("keep-mode");
        assert_eq!(fs::read(&replaced).unwrap(), b"new");
        assert_eq!(replaced.metadata().unwrap().mode() & 0o7777, 0o640);
        assert_eq!(fs::read(dest.join("empty")).unwrap(), b"");
        assert_eq!(fs::read(dest.join("changed")).unwrap(), b"edited outside");
        assert!(!dest.join("short").exists());
        assert!(dest.read_dir().unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".elysian-staging-")
        }));
        let log = ready
            .oneshot(
                Request::builder()
                    .uri("/api/logs/operation?category=files")
                    .header("cookie", "elysian_session=file-fixture")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let log: Value =
            serde_json::from_slice(&to_bytes(log.into_body(), 65536).await.unwrap()).unwrap();
        assert!(log["entries"].as_array().unwrap().iter().any(|entry| {
            entry["action"] == "上传文件" && entry["summary"] == "" && entry["httpStatus"] == 200
        }));
        files.close_transfers().await;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ArchiveMember {
        kind: u8,
        mode: u32,
        link: Option<Vec<u8>>,
        contents: Vec<u8>,
    }

    fn archive_members(bytes: &[u8]) -> std::collections::BTreeMap<Vec<u8>, ArchiveMember> {
        use std::io::Read;
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        tar.entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = entry.path_bytes();
                let name = name.strip_suffix(b"/").unwrap_or(&name).to_vec();
                let kind = entry.header().entry_type().as_byte();
                let mode = entry.header().mode().unwrap();
                let link = entry.link_name_bytes().map(|link| link.into_owned());
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).unwrap();
                (
                    name,
                    ArchiveMember {
                        kind,
                        mode,
                        link,
                        contents,
                    },
                )
            })
            .collect()
    }
}
