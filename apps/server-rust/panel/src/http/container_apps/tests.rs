use super::*;
use crate::{
    http::{Assets, Entry, Panel, Ports},
    maintenance::Maintenance,
    random_id::uuid_v4,
};
use axum::{Router, body::Body};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:48100";
const APPS: &str = "/api/container-apps";

struct Fixture {
    root: PathBuf,
    router: Router,
    cookie: String,
}

impl Fixture {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ely-apps-{}", uuid_v4().unwrap()));
        fs::create_dir(&root).unwrap();
        let router = Self::panel(&root).router(Entry::Single);
        let login = router
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/auth/login",
                "application/json",
                r#"{"username":"dev","password":"dev-elysian"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        Self {
            root,
            router,
            cookie,
        }
    }

    fn panel(root: &Path) -> Panel {
        Panel::open(
            root,
            true,
            false,
            Assets::new(&[]),
            Ports {
                frontend_port: 48100,
                backend_port: 48101,
            },
            "fixture".into(),
        )
        .unwrap()
        .with_container_apps(Arc::new(Service::new(root, &root.join("mount"))))
        .with_maintenance(Maintenance::new(root))
    }

    async fn send(&self, mut request: Request, status: StatusCode) -> Value {
        request
            .headers_mut()
            .insert(header::COOKIE, self.cookie.parse().unwrap());
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, 2 << 20).await.unwrap();
        assert_eq!(parts.status, status, "{}", String::from_utf8_lossy(&bytes));
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        }
    }

    async fn send_app(
        &self,
        method: Method,
        path: &str,
        mime: &str,
        body: &'static str,
        status: StatusCode,
    ) -> Value {
        self.send(
            request(method, &format!("{APPS}{path}"), mime, body),
            status,
        )
        .await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn request(method: Method, uri: &str, mime: &str, body: impl Into<Body>) -> Request {
    axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::CONTENT_TYPE, mime)
        .body(body.into())
        .unwrap()
}

#[tokio::test]
async fn build_uploads_the_validated_tar_and_preserves_uncertainty_on_cancel() {
    use crate::docker::{Docker, Mode, Policy};
    use axum::body::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::{convert::Infallible, io::Read, time::Duration};
    use tokio::{net::UnixListener, sync::Notify};

    let mut fixture = Fixture::new().await;
    let socket_path = fixture.root.join("engine.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let reached = Arc::new(Notify::new());
    let engine = tokio::spawn({
        let reached = reached.clone();
        async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let reached = reached.clone();
                        connections.spawn(async move {
                            let serve = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                                let reached = reached.clone();
                                async move {
                                    let path = request.uri().path();
                                    let body = if path.ends_with("/version") {
                                        r#"{"ApiVersion":"1.47"}"#
                                    } else if path.ends_with("/containers/json") || path.ends_with("/images/json") {
                                        "[]"
                                    } else if path.ends_with("/build") {
                                        assert_eq!(request.method(), Method::POST);
                                        assert_eq!(request.headers()[header::CONTENT_TYPE], "application/x-tar");
                                        let query: Vec<_> = form_urlencoded::parse(request.uri().query().unwrap().as_bytes()).into_owned().collect();
                                        assert!(query.contains(&("version".into(), "1".into())));
                                        assert!(query.contains(&("dockerfile".into(), "Buildfile".into())));
                                        let tags: Vec<_> = query.iter().filter(|(key, _)| key == "t").map(|(_, value)| value.as_str()).collect();
                                        assert_eq!(tags.len(), 2);
                                        let cancel = tags[1] == "elysian/app/cancel:latest";
                                        let bytes = request.into_body().collect().await.unwrap().to_bytes();
                                        {
                                            let mut tar = tar::Archive::new(bytes.as_ref());
                                            let mut entries = tar.entries().unwrap();
                                            let mut entry = entries.next().unwrap().unwrap();
                                            assert_eq!(entry.path().unwrap().as_ref(), Path::new("Buildfile"));
                                            let mut content = String::new();
                                            entry.read_to_string(&mut content).unwrap();
                                            assert_eq!(content, "FROM scratch\n");
                                            assert!(entries.next().is_none());
                                        }
                                        if cancel {
                                            reached.notify_one();
                                            std::future::pending::<()>().await;
                                        }
                                        "{\"stream\":\"Step 1/1\\n\"}\n"
                                    } else {
                                        assert!(path.contains("/images/elysian/app/app:") && path.ends_with("/json"), "{path}");
                                        r#"{"Id":"sha256:verified-image"}"#
                                    };
                                    Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from_static(body.as_bytes()))))
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(socket), serve).await;
                        });
                    }
                }
            }
        }
    });
    let docker = Docker::discover(
        Mode::Host,
        socket_path,
        Policy {
            mount_root: fixture.root.join("mount").to_string_lossy().into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let service = Arc::new(Service::new(&fixture.root, &fixture.root.join("mount")));
    fixture.router = Fixture::panel(&fixture.root)
        .with_docker(docker)
        .with_container_apps(service.clone())
        .router(Entry::Single);
    fixture
        .send_app(
            Method::POST,
            "",
            "application/json",
            r#"{"slug":"app"}"#,
            StatusCode::CREATED,
        )
        .await;
    fixture
        .send_app(
            Method::PUT,
            "/app/content?path=src%2FBuildfile",
            "text/plain",
            "FROM scratch\n",
            StatusCode::OK,
        )
        .await;
    let submit = r#"{"mode":"dockerfile","requestId":"01234567-89ab-4cde-8fab-abcdef012345","context":"src","dockerfile":"src/Buildfile"}"#;
    let row = fixture
        .send_app(
            Method::POST,
            "/app/builds",
            "application/json",
            submit,
            StatusCode::ACCEPTED,
        )
        .await;
    assert_eq!(row["state"], "queued");
    assert_eq!(row["input"]["target"], "app");
    let id = row["id"].as_str().unwrap();
    let result = await_terminal_build(&fixture, id).await;
    assert_eq!(result["state"], "succeeded", "{result}");
    assert_eq!(result["results"][0]["imageId"], "sha256:verified-image");
    assert_eq!(result["dispatchStatus"], "finished");
    let repeated = fixture
        .send_app(
            Method::POST,
            "/app/builds",
            "application/json",
            submit,
            StatusCode::ACCEPTED,
        )
        .await;
    assert_eq!(repeated["id"], id);
    let log = fixture
        .send_app(
            Method::GET,
            &format!("/app/builds/{id}/logs?offset=0"),
            "",
            "",
            StatusCode::OK,
        )
        .await;
    assert!(
        log["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line == "Step 1/1")
    );

    let row = fixture.send_app(Method::POST, "/app/builds", "application/json",
        r#"{"mode":"dockerfile","requestId":"fedcba98-7654-4321-8abc-0123456789ab","target":"cancel","context":"src","dockerfile":"src/Buildfile"}"#,
        StatusCode::ACCEPTED).await;
    let cancelled = row["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(3), reached.notified())
        .await
        .unwrap();
    fixture
        .send_app(
            Method::POST,
            &format!("/app/builds/{cancelled}/cancel"),
            "",
            "",
            StatusCode::ACCEPTED,
        )
        .await;
    let result = await_terminal_build(&fixture, cancelled).await;
    assert_eq!(result["state"], "interrupted");
    assert_eq!(result["mayStillRun"], true);
    assert_eq!(result["dispatchStatus"], "dispatched");
    service.close_builds().await;
    assert_eq!(
        fs::read_dir(fixture.root.join("tmp/container-app-builds"))
            .unwrap()
            .count(),
        0
    );
    let recovered = Arc::new(Service::new(&fixture.root, &fixture.root.join("mount")));
    recovered
        .recover_builds(crate::logs::Logs::open(&fixture.root))
        .await
        .unwrap();
    let result = recovered.get_build("app", cancelled).unwrap();
    assert_eq!(result["mayStillRun"], true);
    assert!(recovered.lock_editable("app").await.is_err());
    recovered.close_builds().await;
    engine.abort();
    let _ = engine.await;
}

async fn await_terminal_build(fixture: &Fixture, id: &str) -> Value {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let result = fixture
                .send_app(
                    Method::GET,
                    &format!("/app/builds/{id}"),
                    "",
                    "",
                    StatusCode::OK,
                )
                .await;
            if !matches!(result["state"].as_str(), Some("queued" | "building")) {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn previews_and_reads_build_history_through_panel_routes() {
    use crate::docker::{Docker, Mode, Policy};
    use axum::body::Bytes;
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use tokio::net::UnixListener;

    let mut fixture = Fixture::new().await;
    let socket = fixture.root.join("docker.sock");
    let engine = UnixListener::bind(&socket).unwrap();
    let engine = tokio::spawn(async move {
        while let Ok((socket, _)) = engine.accept().await {
            let service = service_fn(
                |request: hyper::Request<hyper::body::Incoming>| async move {
                    let body = if request.uri().path().ends_with("/version") {
                        json!({"ApiVersion":"1.47"})
                    } else if request.uri().path().ends_with("/containers/json") {
                        json!([])
                    } else {
                        assert_eq!(request.method(), Method::GET);
                        assert!(request.uri().path().ends_with("/images/json"));
                        let (_, filters) =
                            form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
                                .find(|(key, _)| key == "filters")
                                .unwrap();
                        let filters: Value = serde_json::from_str(&filters).unwrap();
                        let repository = filters["reference"][0].as_str().unwrap();
                        assert!(matches!(
                            repository,
                            "elysian/app/app" | "elysian/app/web" | "elysian/app/mirror"
                        ));
                        json!([
                            {"RepoTags":[format!("{repository}-unrelated:latest")], "Labels":null},
                            {"RepoTags":[format!("{repository}:latest")], "Labels":{
                                "elysian.managed": if repository.ends_with("/app") { "false" } else { "true" }
                            }}
                        ])
                    };
                    Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from(
                        body.to_string(),
                    ))))
                },
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service)
                .await;
        }
    });
    let docker = Docker::discover(
        Mode::Host,
        socket,
        Policy {
            mount_root: fixture.root.join("mount").to_string_lossy().into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    assert!(docker.service().is_some());
    fixture.router = Fixture::panel(&fixture.root)
        .with_docker(docker)
        .router(Entry::Single);
    fixture
        .send_app(
            Method::POST,
            "",
            "application/json",
            r#"{"slug":"app"}"#,
            StatusCode::CREATED,
        )
        .await;
    let content = "ARG BASE=alpine:3\nFROM ${BASE}\nFROM $UNSET\n";
    fixture
        .send_app(
            Method::PUT,
            "/app/content?path=stack%2FDockerfile",
            "text/plain",
            content,
            StatusCode::OK,
        )
        .await;
    let mut preview = fixture
        .send_app(
            Method::POST,
            "/app/builds/preview",
            "application/json",
            r#"{"mode":"dockerfile","context":"./stack","dockerfile":"stack/Dockerfile"}"#,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        preview,
        json!({
            "mode":"dockerfile", "slug":"app", "target":"app", "context":"stack", "dockerfile":"stack/Dockerfile",
            "imageRepository":"elysian/app/app", "contextFiles":1, "contextBytes":content.len(),
            "repositoryOccupied":true,
            "warnings":[
                "第 3 行 FROM 含未解析变量，面板未校验其镜像源",
                "镜像 elysian/app/app 已被非面板构建的镜像占用，构建将被拒绝"
            ]
        })
    );
    fixture.send_app(Method::PUT, "/app/content?path=compose.yml", "text/plain",
        "services:\n  Web:\n    build: &builder {context: ./stack, pull: true, args: {BASE: docker.io/alpine:3}}\n  mirror: {build: *builder}\n  db: {image: mariadb:11, build: null}\n",
        StatusCode::OK).await;
    preview = fixture
        .send_app(
            Method::POST,
            "/app/builds/preview",
            "application/json",
            r#"{"mode":"compose","compose":"compose.yml"}"#,
            StatusCode::OK,
        )
        .await;
    assert_eq!(preview["compose"], "compose.yml");
    assert_eq!(
        preview["services"][0],
        json!({
            "service":"Web", "hasBuild":true, "target":"web", "context":"stack", "dockerfile":"stack/Dockerfile",
            "imageRepository":"elysian/app/web", "contextFiles":1, "contextBytes":content.len(),
            "imageNameInCompose":"", "repositoryOccupied":false,
            "warnings":["服务 Web 的 build.pull 面板暂不处理，已忽略", "第 3 行 FROM 含未解析变量，面板未校验其镜像源"]
        })
    );
    assert_eq!(preview["services"][1]["service"], "mirror");
    assert_eq!(preview["services"][1]["hasBuild"], true);
    assert_eq!(preview["services"][2]["imageNameInCompose"], "mariadb:11");
    assert_eq!(preview["services"][2]["hasBuild"], false);
    fixture
        .send_app(
            Method::POST,
            "/app/builds/preview",
            "application/json",
            r#"{"mode":"dockerfile","requestId":"belongs-to-submit"}"#,
            StatusCode::BAD_REQUEST,
        )
        .await;
    let tasks = fixture.root.join("state/container-app-builds");
    fs::create_dir(&tasks).unwrap();
    fs::set_permissions(&tasks, fs::Permissions::from_mode(0o700)).unwrap();
    let id = "01234567-89ab-4cde-8fab-abcdef012345";
    let task_file = tasks.join(format!("{id}.json"));
    let mut task = json!({
        "id":id, "slug":"app", "mode":"dockerfile", "requestId":"fedcba98-7654-4321-8abc-0123456789ab",
        "state":"interrupted", "stage":"构建停止结果未确认，资源保持占用",
        "createdAt":"2026-10-04T08:00:00Z", "updatedAt":"2026-10-04T08:00:01Z",
        "input":{"mode":"dockerfile","target":"app"}, "results":[], "mayStillRun":true,
        "dispatchStatus":"dispatched","error":"面板重启中断，未自动重新构建"
    });
    fs::write(&task_file, task.to_string()).unwrap();
    fs::set_permissions(&task_file, fs::Permissions::from_mode(0o600)).unwrap();
    let builds = fixture
        .send_app(Method::GET, "/app/builds", "", "", StatusCode::OK)
        .await;
    assert_eq!(builds["builds"][0]["id"], id);
    assert!(builds["builds"][0]["results"].is_null());
    let path = format!("/app/builds/{id}");
    let build = fixture
        .send_app(Method::GET, &path, "", "", StatusCode::OK)
        .await;
    assert_eq!(build, builds["builds"][0]);

    let logs = fixture.root.join("logs/container-app-builds");
    fs::create_dir_all(&logs).unwrap();
    let output = "pulling\r\n构建\npartial";
    fs::write(logs.join(format!("{id}.log")), output).unwrap();
    let page = fixture
        .send_app(
            Method::GET,
            &format!("{path}/logs?offset=0"),
            "",
            "",
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        page,
        json!({"lines":["pulling","构建"],"next":16,"total":output.len()})
    );
    fixture
        .send_app(
            Method::GET,
            &format!("{path}/logs?offset=-1"),
            "",
            "",
            StatusCode::BAD_REQUEST,
        )
        .await;
    fixture
        .send_app(
            Method::PUT,
            "/app/content?path=refused",
            "text/plain",
            "payload",
            StatusCode::CONFLICT,
        )
        .await;
    task["mayStillRun"] = json!(false);
    task["dispatchStatus"] = json!("finished");
    fs::write(&task_file, task.to_string()).unwrap();
    fixture
        .send_app(
            Method::PUT,
            "/app/content?path=allowed",
            "text/plain",
            "payload",
            StatusCode::OK,
        )
        .await;
    engine.abort();
    let _ = engine.await;
}

#[tokio::test]
async fn reads_go_registration_and_exercises_workspace_lifecycle_and_compose() {
    let fixture = Fixture::new().await;
    let old = fixture.root.join("mount/elysian/apps/z-go");
    fs::create_dir_all(&old).unwrap();
    let registry = fixture.root.join("config/container-apps.json");
    fs::create_dir_all(registry.parent().unwrap()).unwrap();
    fs::write(
        &registry,
        serde_json::to_vec(&json!([{
            "slug": "z-go", "displayName": "Go 工作区", "createdAt": "2026-10-04T08:00:00Z",
            "directory": "/legacy/mount/elysian/apps/z-go",
        }]))
        .unwrap(),
    )
    .unwrap();

    let created = fixture
        .send_app(
            Method::POST,
            "",
            "application/json",
            r#"{"slug":"app","displayName":"监控栈"}"#,
            StatusCode::CREATED,
        )
        .await;
    let directory = fixture.root.join("mount/elysian/apps/app");
    assert_eq!(created["directory"], json!(directory));
    assert_eq!(created["files"], json!([]));
    let listed = fixture
        .send_app(Method::GET, "/", "", "", StatusCode::OK)
        .await;
    assert_eq!(listed["apps"][0], created);
    assert_eq!(
        listed["apps"][1],
        json!({
            "slug": "z-go", "displayName": "Go 工作区", "createdAt": "2026-10-04T08:00:00Z",
            "directory": old, "files": [],
        })
    );
    let compose = "services:\n  app:\n    env_file:\n      - ./real.env\n      - ./missing.env\n      - /abs/path\n    volumes:\n      - './real.env:/inside:ro' # inline\n      - type: bind\n        source: ./real.env\n        target: /other\n      - ./dynamic/${TAG}:/inside\n    build:\n      context: .\n";
    fixture
        .send_app(
            Method::PUT,
            "/app/content?path=nested%2Fcompose.yml",
            "text/plain; charset=utf-8",
            compose,
            StatusCode::OK,
        )
        .await;
    fixture
        .send_app(
            Method::PUT,
            "/app/files?path=nested%2Freal.env",
            "application/octet-stream",
            "A=1\n",
            StatusCode::OK,
        )
        .await;
    let result = fixture
        .send_app(
            Method::GET,
            "/app/compose-check?path=nested%2Fcompose.yml",
            "",
            "",
            StatusCode::OK,
        )
        .await;
    assert_eq!(result["composePath"], "nested/compose.yml");
    assert_eq!(result["composeDir"], json!(directory.join("nested")));
    assert_eq!(
        result["references"],
        json!([
            {"raw":"./real.env","kind":"env_file","line":4,"path":"nested/real.env","scope":directory,"exists":true},
            {"raw":"./missing.env","kind":"env_file","line":5,"path":"nested/missing.env","scope":directory,"exists":false},
            {"raw":"./real.env:/inside:ro","kind":"volume","line":8,"path":"nested/real.env","scope":directory,"exists":true},
            {"raw":"./real.env","kind":"volume","line":10,"path":"nested/real.env","scope":directory,"exists":true}
        ])
    );
    assert_eq!(
        result["undetermined"],
        json!([
            "第 6 行：/abs/path（指向工作区之外或上级路径，面板不判定）",
            "第 12 行：./dynamic/${TAG}:/inside",
            "第 13 行：build:（build 段由构建任务解析，自检不判定）"
        ])
    );
    let result = fixture
        .send_app(
            Method::GET,
            "/app/content?path=nested%2Fcompose.yml",
            "",
            "",
            StatusCode::OK,
        )
        .await;
    assert_eq!(result["content"], compose);
    fixture
        .send_app(
            Method::DELETE,
            "/app/files?path=nested%2Freal.env",
            "",
            "",
            StatusCode::NO_CONTENT,
        )
        .await;
    fixture
        .send_app(
            Method::GET,
            "/app/content?path=nested%2Freal.env",
            "",
            "",
            StatusCode::NOT_FOUND,
        )
        .await;
    fixture
        .send_app(Method::DELETE, "/app/", "", "", StatusCode::NO_CONTENT)
        .await;
    assert!(!directory.exists());
    let saved: Value = serde_json::from_slice(&fs::read(registry).unwrap()).unwrap();
    assert_eq!(saved[0]["slug"], "z-go");
    assert_eq!(saved[0]["directory"], "/legacy/mount/elysian/apps/z-go");
}

#[tokio::test]
async fn rejects_unsafe_edits_and_cleans_failed_uploads() {
    let fixture = Fixture::new().await;
    assert_eq!(
        fixture
            .router
            .clone()
            .oneshot(request(Method::GET, APPS, "", ""))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    fixture
        .send_app(
            Method::POST,
            "",
            "application/json",
            r#"{"slug":"app","extra":true}"#,
            StatusCode::BAD_REQUEST,
        )
        .await;
    let mut foreign = request(Method::POST, APPS, "application/json", r#"{"slug":"app"}"#);
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "http://foreign.test".parse().unwrap());
    fixture.send(foreign, StatusCode::FORBIDDEN).await;
    fixture
        .send_app(
            Method::POST,
            "",
            "application/json",
            r#"{"slug":"app"}"#,
            StatusCode::CREATED,
        )
        .await;
    fixture
        .send_app(
            Method::PUT,
            "/app/files?path=..%2Foutside",
            "application/octet-stream",
            "x",
            StatusCode::BAD_REQUEST,
        )
        .await;
    fixture
        .send_app(
            Method::PUT,
            "/app/files?path=a",
            "text/plain",
            "x",
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        )
        .await;
    let directory = fixture.root.join("mount/elysian/apps/app");
    let target = fixture.root.join("outside");
    fs::write(&target, "private").unwrap();
    symlink(&target, directory.join("outside")).unwrap();
    fixture
        .send_app(
            Method::GET,
            "/app/content?path=outside",
            "",
            "",
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
    let file = directory.join("large");
    fs::File::create(&file)
        .unwrap()
        .set_len((128 << 20) - 1)
        .unwrap();
    let quota = fixture
        .send_app(
            Method::PUT,
            "/app/files?path=new",
            "application/octet-stream",
            "xx",
            StatusCode::PAYLOAD_TOO_LARGE,
        )
        .await;
    assert_eq!(quota["error"], "超过大小上限 128 MiB");
    let mut short = request(
        Method::PUT,
        "/api/container-apps/app/files?path=short",
        "application/octet-stream",
        "x",
    );
    short
        .headers_mut()
        .insert(header::CONTENT_LENGTH, "2".parse().unwrap());
    fixture.send(short, StatusCode::BAD_REQUEST).await;
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
    assert_eq!(fs::read_to_string(target).unwrap(), "private");
    let maintenance = fixture.root.join("state/panel-maintenance");
    fs::create_dir_all(&maintenance).unwrap();
    fs::write(maintenance.join("0123456789abcdef0123456789abcdef.json"), r#"{
        "id":"0123456789abcdef0123456789abcdef","kind":"update","state":"running",
        "oldPorts":{"frontendPort":48100,"backendPort":48101},"newPorts":{"frontendPort":48100,"backendPort":48101}
    }"#).unwrap();
    fixture
        .send_app(Method::DELETE, "/app/", "", "", StatusCode::CONFLICT)
        .await;
    fixture
        .send_app(Method::GET, "/", "", "", StatusCode::OK)
        .await;
    fixture
        .send_app(
            Method::GET,
            "/app/builds",
            "",
            "",
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
    assert!(directory.exists());
}
