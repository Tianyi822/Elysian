use super::*;
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::Stdio,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const WAIT: Duration = Duration::from_secs(12);

fn write_fixture(root: &Path, path: &str, value: Value) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(value.to_string().as_bytes())
        .unwrap();
}

fn seed(root: &Fixture, provider: &TcpListener) -> Fixture {
    seed_catalog(root, provider, tool_execution::snapshot())
}

fn seed_catalog(root: &Fixture, provider: &TcpListener, snapshot: Value) -> Fixture {
    let fixture = Fixture(root.0.join("data"));
    fs::create_dir(&fixture.0).unwrap();
    let url = format!("http://{}", provider.local_addr().unwrap());
    let (store, profiles) = fixture.seed(
        &url,
        json!({
            "snapshot":snapshot,"runNumber":1,"input":"采样并说明读数",
            "limits":{"modelTimeoutSeconds":20,"modelResponseBytes":65536,"resultBytes":4096,"queueCapacity":8}
        }),
    );
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    drop(profiles);
    fs::rename(fixture.0.join("models.json"), config.join("models.json")).unwrap();
    drop(store);
    fixture
}

fn discovery_snapshot() -> Value {
    let mut snapshot = tool_execution::snapshot();
    snapshot.as_object_mut().unwrap().remove("eagerTools");
    snapshot["loadingBudget"] = json!({
        "estimator":"local-text/v1","toolDefinitionTokens":1024,
        "skillIndexTokens":512,"skillBodyTokens":2048
    });
    snapshot["tools"].as_array_mut().unwrap().push(json!({
        "name":"tool_search",
        "description":"按任务关键词、领域或精确工具名搜索并加载已授权工具。支持中文和英文，如容器列表、数据库、文件、日志、网站、技能、MCP、Bash。每次最多 5 项，匹配工具从下一次模型请求起可调用；搜索不执行实际操作。同一子目标最多连续搜索两次；无匹配或结果不适用时按目录摘要的 notes 能力边界判断，不要反复换词，用 nextOffset 继续分页。",
        "parameters":{"type":"object","properties":{
            "query":{"type":"string","minLength":1,"maxLength":256},
            "limit":{"type":"integer","minimum":1,"maximum":5},
            "offset":{"type":"integer","minimum":0,"maximum":512}
        },"required":["query"],"additionalProperties":false},
        "source":"tool-discovery","ref":{"id":"","revision":0},"readOnly":true,
        "metadata":{"domain":"tools","action":"search","effect":"read",
            "exposure":"agent","backend":"store","version":"1","readOnly":true}
    }));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

async fn start(root: &Fixture) -> (Child, String) {
    start_with_engine(root, &root.0.join("missing-docker.sock")).await
}

async fn start_with_engine(root: &Fixture, engine: &Path) -> (Child, String) {
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let mut child = Command::new(binary)
        .arg(&root.0)
        .args(["0", "0"])
        .env("HOME", &root.0)
        .env("ELYSIAN_BARE_METAL", "1")
        .env_remove("ELYSIAN_DOCKER")
        .env("ELYSIAN_DOCKER_SOCKET", engine)
        .env("ELYSIAN_CADDY_SOCKET", root.0.join("missing-caddy.sock"))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let address = tokio::time::timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(rest) = line.strip_prefix("Rust 候选服务 public=") {
                return rest.split_whitespace().next().unwrap().to_owned();
            }
        }
        panic!("候选面板没有进入服务状态");
    })
    .await
    .unwrap();
    tokio::spawn(async move { while lines.next_line().await.is_ok_and(|line| line.is_some()) {} });
    (child, format!("http://{address}"))
}

async fn stop(child: &mut Child) {
    let pid = nix::unistd::Pid::from_raw(child.id().unwrap().try_into().unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn state(db: &Connection, status: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let raw: String = db
                .query_row("SELECT document FROM runs WHERE id=?", [RUN], |row| {
                    row.get(0)
                })
                .unwrap();
            let run: Value = serde_json::from_str(&raw).unwrap();
            if run["status"] == status {
                return run;
            }
            if matches!(
                run["status"].as_str(),
                Some("failed" | "cancelled" | "succeeded" | "interrupted")
            ) {
                panic!("expected {status}, got {}", run);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn candidate_restores_discovery_then_retries_pinned_inference_after_restart() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let snapshot = discovery_snapshot();
    let fixture = seed_catalog(&root, &provider, snapshot.clone());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            async move {
                assert_eq!(
                    request.headers()[header::AUTHORIZATION],
                    "Bearer frozen-key"
                );
                let n = requests.fetch_add(1, Ordering::SeqCst);
                let payload = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                let names: Vec<_> = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect();
                if n == 0 {
                    assert_eq!(names, ["tool_search"]);
                } else {
                    assert_eq!(names, ["tool_search", "platform_sample"]);
                }
                match n {
                    0 => Json(proposals(vec![proposal(
                        "find",
                        "tool_search",
                        r#"{"query":"查看面板内存"}"#,
                    )]))
                    .into_response(),
                    1 => (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "900")],
                        "retry",
                    )
                        .into_response(),
                    2 => {
                        let tool = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|m| m["role"] == "tool")
                            .unwrap();
                        let receipt: Value =
                            serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                        assert_eq!(receipt["result"]["retained"], json!(["platform_sample"]));
                        Json(proposals(vec![proposal(
                            "sample",
                            "platform_sample",
                            r#"{"scope":"host"}"#,
                        )]))
                        .into_response()
                    }
                    3 => {
                        let tool = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .rfind(|m| m["role"] == "tool")
                            .unwrap();
                        let receipt: Value =
                            serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                        assert!(receipt["result"]["sampledAt"].is_string());
                        Json(response(false)).into_response()
                    }
                    _ => panic!("unexpected extra model request"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let waiting = state(&db, "waiting-model").await;
    let wait = &waiting["wait"];
    assert_eq!(wait["attempts"], 1);
    assert_eq!(wait["reason"]["retryAfterSeconds"], 900);
    let logical_id = wait["requestId"].as_str().unwrap();
    stop(&mut child).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let search: String = db
        .query_row(
            "SELECT document FROM calls WHERE run_id=? AND document->>'$.tool'='tool_search'",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    let search: Value = serde_json::from_str(&search).unwrap();
    assert_eq!(search["status"], "succeeded");
    assert_eq!(search["result"]["snapshotDigest"], snapshot["digest"]);
    assert_eq!(search["result"]["loaded"], json!(["platform_sample"]));
    assert_eq!(search["result"]["retained"], json!(["platform_sample"]));
    assert_eq!(search["result"]["version"], "on-demand/v2");
    assert_eq!(search["result"]["total"], 1);
    assert!(search["modelContent"].is_string());
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.wait.nextAt',?) WHERE id=?",
        params![AT, RUN],
    )
    .unwrap();
    let (mut child, _) = start(&root).await;
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 2);
    assert_eq!(done["usage"]["modelRequests"], 4);
    stop(&mut child).await;
    upstream.abort();
    let mut rows = db
        .prepare("SELECT document FROM model_requests WHERE run_id=? ORDER BY request_index")
        .unwrap();
    let records: Vec<Value> = rows
        .query_map([RUN], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    assert_eq!(records[1]["logicalId"], logical_id);
    assert_eq!(records[2]["logicalId"], logical_id);
    assert_eq!(records[2]["attempt"], 2);
    assert_ne!(records[3]["logicalId"], logical_id);
    assert_eq!(records[3]["attempt"], 1);
}

fn proposals(calls: Vec<Value>) -> Value {
    json!({"choices":[{"message":{"role":"assistant","tool_calls":calls},
        "finish_reason":"tool_calls"}],"usage":{"total_tokens":23}})
}

fn proposal(id: &str, name: &str, arguments: &str) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}})
}

#[tokio::test]
async fn candidate_dispatches_frozen_docker_reads() {
    const WEB_ID: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_path = root.0.join("docker.sock");
    let engine = tokio::net::UnixListener::bind(&engine_path).unwrap();
    let reads = [
        (
            "docker_containers_list",
            "列出容器摘要，最多 200 条；超限时标记截断",
        ),
        (
            "docker_images_list",
            "列出镜像摘要，最多 200 条；超限时标记截断",
        ),
        (
            "docker_context_view",
            "返回面板 Docker 运行上下文事实：挂载根、保留端口与面板自身所在容器 ID（未识别时 identified 为 false）",
        ),
        ("docker_policy_view", "返回挂载根与保留端口这两条策略事实"),
        (
            "docker_self_container",
            "返回面板自身所在容器的 ID，未识别时 identified 为 false",
        ),
        (
            "docker_networks_list",
            "只读列出本机网络、网段和关联容器，结果有界",
        ),
        ("docker_volumes_list", "只读列出本机卷及引用容器，结果有界"),
    ];
    let inventory: Value =
        serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
    let mut snapshot = tool_execution::snapshot();
    snapshot["tools"] = json!(reads.map(|(name, description)| {
        let descriptor = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|schema| schema["name"] == name)
            .unwrap();
        let action = match name {
            "docker_networks_list" => "networks_list",
            "docker_volumes_list" => "volumes_list",
            _ => name,
        };
        json!({"name":name,"description":description,"source":"builtin",
            "ref":{"id":"","revision":0},"readOnly":true,"catalogDigest":descriptor["agentDigest"],
            "parameters":{"additionalProperties":false,"properties":{},"type":"object"},
            "metadata":{"domain":"docker","action":action,"effect":"read","exposure":"agent",
                "backend":"domain","version":"1","readOnly":true,"default":true}})
    }));
    snapshot["eagerTools"] = json!(reads.map(|(name, _)| name));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    let fixture = seed_catalog(&root, &provider, snapshot);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();

    let engine = tokio::spawn(async move {
        let volume_reads = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback(move |request: HttpRequest| {
            let volume_reads = volume_reads.clone();
            async move {
            assert_eq!(request.method(), "GET");
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                "/v1.41/containers/json" => {
                    assert_eq!(request.uri().query(), Some("all=1"));
                    Json(json!([{"Id":WEB_ID,"Names":["/web"],
                        "NetworkSettings":{"Networks":{"edge":{"NetworkID":"net"}}},
                        "Mounts":[{"Type":"volume","Name":"config"}]}]))
                }
                path if path
                    .strip_prefix("/v1.41/containers/")
                    .and_then(|id| id.strip_suffix("/json"))
                    == Some(WEB_ID) =>
                {
                    Json(json!({"Id":WEB_ID,"Name":"/web",
                    "Created":"2026-11-30T12:34:56Z","Mounts":[],
                    "State":{"Status":"running"},"Config":{"Env":["API_TOKEN=fixture-secret"]},
                    "HostConfig":{},"Image":"sha256:image"}))
                }
                "/v1.41/images/json" => Json(json!([{"Id":"small"},{"Id":"large"}])),
                "/v1.41/images/small/json" => {
                    Json(json!({"Id":"small","Size":1000000,"RepoTags":["demo:v1"]}))
                }
                "/v1.41/images/large/json" => Json(json!({"Id":"large","Size":1000000,
                    "RepoTags":[format!("fixture/{}:v1", "a".repeat(5000))]})),
                "/v1.41/networks" => Json(json!([{"Id":"net","Name":"edge","Driver":"bridge",
                    "IPAM":{"Config":[{"Subnet":"10.0.0.0/24"}]}}])),
                "/v1.41/volumes" => match volume_reads.fetch_add(1, Ordering::SeqCst) {
                    0 => Json(json!({"Volumes":[{"Name":"config","Driver":"local",
                        "Labels":{"com.docker.compose.project":"app"},"Mountpoint":"/private-mount",
                        "Options":{"password":"fixture-secret"}}]})),
                    1 => Json(json!({"Volumes":{"message":"internal-engine-detail"}})),
                    _ => panic!("unexpected extra volume request"),
                },
                _ => panic!("unexpected Docker request: {}", request.uri()),
            }
            }
        });
        axum::serve(engine, router).await.unwrap();
    });
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            async move {
                let payload = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                match requests.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        let names: Vec<_> = body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|tool| tool["function"]["name"].as_str().unwrap())
                            .collect();
                        assert_eq!(names, reads.map(|(name, _)| name));
                        Json(proposals(
                            reads
                                .into_iter()
                                .map(|(name, _)| proposal(name, name, "{}"))
                                .collect(),
                        ))
                    }
                    1 => {
                        let receipts: Vec<Value> = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|message| message["role"] == "tool")
                            .map(|message| {
                                serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
                            })
                            .collect();
                        assert_eq!(receipts.len(), reads.len());
                        assert_eq!(receipts[0]["result"][0]["id"], WEB_ID, "{}", receipts[0]);
                        assert!(!receipts[0].to_string().contains("fixture-secret"));
                        assert_eq!(receipts[1]["result"].as_array().unwrap().len(), 1);
                        assert_eq!(receipts[1]["result"][0]["id"], "small");
                        let context = &receipts[2]["result"];
                        let note = match context["panel_runtime"].as_str() {
                            Some("host") => "面板直接运行在宿主机，没有自身容器 ID",
                            Some("unknown") => "面板运行位置未能确认，扩展容器路径暂不可用",
                            _ => panic!("unexpected runtime: {context}"),
                        };
                        assert_eq!(context["runtime_note"], note);
                        assert_eq!(
                            receipts[3]["result"]["reserved_ports"],
                            receipts[2]["result"]["reserved_ports"]
                        );
                        assert_eq!(receipts[4]["result"], json!({"id":"","identified":false}));
                        let known = context["panel_runtime"] == "host";
                        let expected_members = if known {
                            json!([{"id":WEB_ID,"name":"web"}])
                        } else {
                            json!([])
                        };
                        let networks = &receipts[5]["result"];
                        assert_eq!(networks["membershipAvailable"], known);
                        assert_eq!(
                            networks["items"][0]["subnets"],
                            json!([{"subnet":"10.0.0.0/24"}])
                        );
                        assert_eq!(networks["items"][0]["containers"], expected_members);
                        let volumes = &receipts[6]["result"];
                        assert_eq!(volumes["membershipAvailable"], known);
                        assert_eq!(volumes["items"][0]["usedBy"], expected_members);
                        assert_eq!(volumes["items"][0]["compose"], json!({"project":"app"}));
                        assert!(!volumes.to_string().contains("fixture-secret"));
                        Json(proposals(vec![proposal("bad-inventory", "docker_volumes_list", "{}")]))
                    }
                    2 => {
                        let last = body["messages"].as_array().unwrap().iter()
                            .rfind(|message| message["role"] == "tool").unwrap();
                        let content = last["content"].as_str().unwrap();
                        let failure: Value = serde_json::from_str(content).unwrap();
                        assert_eq!(failure["error"]["code"], "docker-observation-failed");
                        assert_eq!(failure["error"]["message"], "Docker 卷清单响应格式无效");
                        assert!(!content.contains("internal-engine-detail"));
                        Json(response(false))
                    }
                    _ => panic!("unexpected extra model request"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start_with_engine(&root, &engine_path).await;
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], reads.len() + 1);
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
    let facts: (i64, i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM calls WHERE run_id=?1 AND state='succeeded'
                 AND document->>'$.result' IS NOT NULL AND document NOT LIKE '%fixture-secret%'),
                (SELECT count(*) FROM operations WHERE run_id=?1 AND state='completed'
                 AND document->>'$.decisionSource'='trusted-read-only'),
                (SELECT count(*) FROM resource_leases WHERE run_id=?1 AND state='released'),
                (SELECT count(*) FROM calls WHERE run_id=?1 AND state='failed'
                 AND document->>'$.error.code'='docker-observation-failed'
                 AND document->>'$.error.message'='Docker 卷清单响应格式无效')",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let count = i64::try_from(reads.len()).unwrap();
    assert_eq!(facts, (count, count + 1, count + 1, 1));
    let records = fs::read_to_string(fixture.replica()).unwrap();
    assert!(records.contains("docker_containers_list"));
    assert!(records.contains("docker_volumes_list"));
    assert!(!records.contains("fixture-secret"));
    assert!(!records.contains("internal-engine-detail"));
}

fn local_descriptor(
    name: &str,
    source: &str,
    action: &str,
    description: &str,
    parameters: Value,
) -> Value {
    json!({"name":name,"source":source,"description":description,"parameters":parameters,
            "ref":{"id":"","revision":0},"readOnly":true,"metadata":{
                "domain":"agent","action":action,"effect":"read","exposure":"agent",
                "version":"1","readOnly":true}})
}

fn local_tool_snapshot() -> Value {
    let plan = local_descriptor(
        "update_plan",
        "task-plan",
        "update-plan",
        "规划并更新当前轮复杂任务的进度。提交完整的有序步骤列表，保留仍属同一步骤的稳定 ID；状态为 pending、in_progress 或 completed，最多一个进行中。问答、只读查询和单一交付目标的简单任务无需计划；只有 3 个及以上可独立检查的步骤、跨多个领域或要依据中间结果决策时才使用。根据新发现可增删或调整步骤，开始执行及确认完成时更新；只有结果已确认才标记完成，最终答复前核对。计划不授予执行权限。",
        json!({"type":"object","properties":{"steps":{"type":"array","minItems":1,"maxItems":20,
            "items":{"type":"object","properties":{
                "id":{"type":"string","minLength":1,"maxLength":64},
                "title":{"type":"string","minLength":1,"maxLength":200},
                "status":{"type":"string","enum":["pending","in_progress","completed"]}
            },"required":["id","title","status"],"additionalProperties":false}
        }},"required":["steps"],"additionalProperties":false}),
    );
    let history = local_descriptor(
        "task_history",
        "task-history",
        "task-history",
        "只读检索当前任务的持久事件、工具回执和模型回复。支持证据引用 runId:eventSeq、关键词和增量游标；每次最多20项、16KiB。长记录按原引用与 nextOffset 分段读取。用于压缩后追溯原始事实，不能读取其他任务，不授予执行权限。",
        json!({"type":"object","properties":{
            "reference":{"type":"string","maxLength":200},
            "keyword":{"type":"string","maxLength":200},
            "cursor":{"type":"string","maxLength":32},
            "offset":{"type":"integer","minimum":0}
        },"additionalProperties":false}),
    );
    let mut snapshot = json!({"digest":"","environment":{"sessionId":SESSION},
        "toolLoading":"on-demand/v2","tools":[plan,history],
        "loadingBudget":{"estimator":"local-text/v1","toolDefinitionTokens":1024,"skillIndexTokens":512,"skillBodyTokens":2048}});
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

fn input_snapshot() -> Value {
    let mut snapshot = local_tool_snapshot();
    snapshot["tools"].as_array_mut().unwrap().push(local_descriptor(
        "request_user_input", "user-input", "request-user-input",
        "缺少会影响结论或操作的目标、范围或偏好时，请用户选择后继续原任务。一次 1–3 题，每题 2–3 个单选项，用户也可自行填写。必须单独调用，不能与其他工具混批；已有明确默认值、可通过工具查询的信息和模型服务错误不应提问。用户回答不授予额外执行权限。",
        json!({"type":"object","properties":{"questions":{"type":"array","minItems":1,"maxItems":3,"items":{
            "type":"object","properties":{
                "id":{"type":"string","minLength":1,"maxLength":64},
                "header":{"type":"string","minLength":1,"maxLength":40},
                "question":{"type":"string","minLength":1,"maxLength":1000},
                "recommendedOptionId":{"type":"string","maxLength":64},
                "options":{"type":"array","minItems":2,"maxItems":3,"items":{"type":"object","properties":{
                    "id":{"type":"string","minLength":1,"maxLength":64},
                    "label":{"type":"string","minLength":1,"maxLength":100},
                    "description":{"type":"string","minLength":1,"maxLength":300}
                },"required":["id","label","description"],"additionalProperties":false}}
            },"required":["id","header","question","options"],"additionalProperties":false
        }}},"required":["questions"],"additionalProperties":false}),
    ));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

#[tokio::test]
async fn candidate_suspends_for_input_and_resumes_after_restart_and_http_answer() {
    const QUESTIONS: &str = r#"{"questions":[{"id":"scope","header":"范围","question":"选择检查范围","recommendedOptionId":"host","options":[
        {"id":"host","label":"主机","description":"读取主机指标"},
        {"id":"process","label":"进程","description":"读取进程指标"}
    ]}]}"#;
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, input_snapshot());
    seed_auth(&root);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            async move {
                let bytes = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let results: Vec<Value> = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|msg| msg["role"] == "tool")
                    .map(|msg| serde_json::from_str(msg["content"].as_str().unwrap()).unwrap())
                    .collect();
                Json(match requests.fetch_add(1, Ordering::SeqCst) {
                    0 => proposals(vec![
                        proposal(
                            "mixed-plan",
                            "update_plan",
                            r#"{"steps":[{"id":"check","title":"检查","status":"pending"}]}"#,
                        ),
                        proposal("mixed-input", "request_user_input", QUESTIONS),
                    ]),
                    1 => {
                        assert_eq!(results.len(), 2);
                        assert!(results.iter().all(|value| {
                            value["error"]["code"] == "invalid-user-input"
                                && value["error"]["message"]
                                    .as_str()
                                    .unwrap()
                                    .contains("必须单独调用")
                        }));
                        proposals(vec![proposal(
                            "invalid",
                            "request_user_input",
                            r#"{"questions":[]}"#,
                        )])
                    }
                    2 => {
                        assert_eq!(results[2]["error"]["code"], "invalid-user-input");
                        proposals(vec![proposal("ask", "request_user_input", QUESTIONS)])
                    }
                    3 => {
                        assert_eq!(results[3]["result"]["answers"]["scope"]["optionId"], "host");
                        assert_eq!(
                            results[3]["result"]["questions"][0]["recommendedOptionId"],
                            "host"
                        );
                        response(false)
                    }
                    _ => panic!("unexpected model request"),
                })
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let waiting = state(&db, "waiting-input").await;
    assert_eq!(waiting["usage"]["calls"], 4);
    assert!(waiting["plan"].is_null());
    assert_eq!(waiting["resume"]["callIndex"], 0);
    let raw: String = db
        .query_row(
            "SELECT document FROM user_inputs WHERE run_id=? AND state='pending'",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    let question: Value = serde_json::from_str(&raw).unwrap();
    let question_id = question["id"].as_str().unwrap();
    assert_eq!(question["modelCallId"], "ask");
    stop(&mut child).await;
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    let (mut child, address) = start(&root).await;
    state(&db, "waiting-input").await;
    let client = reqwest::Client::new();
    let answer = |option| {
        client
            .post(format!(
                "{address}/api/agent/runs/{RUN}/user-inputs/{question_id}/answer"
            ))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                json!({"requestId":"answer-host","answers":{"scope":{"optionId":option}}})
                    .to_string(),
            )
    };
    assert_eq!(
        answer("missing").send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        let reply = answer("host").send().await.unwrap();
        let status = reply.status();
        let body = reply.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["userInput"]["id"], question_id);
        assert_eq!(body["userInput"]["status"], "answered");
    }
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 4);
    assert_eq!(done["usage"]["modelRequests"], 4);
    let facts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM user_inputs WHERE run_id=?1 AND state='answered'),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1),
                (SELECT COUNT(*) FROM resource_leases WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(facts, (1, 0, 0));
    stop(&mut child).await;
    upstream.abort();
}

#[tokio::test]
async fn candidate_checks_plan_completion_and_reads_only_current_task_history() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, local_tool_snapshot());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES('foreign-task','foreign','{}',?,?)",
        params![json!({"id":"foreign-task","sessionId":SESSION,"kind":"agent"}).to_string(), SESSION],
    ).unwrap();
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id,run_number)
            VALUES('foreign-run','foreign-task','succeeded',?,?,?,'foreign',1)",
        params![AT, json!({"id":"foreign-run","taskId":"foreign-task","sessionId":SESSION,"status":"succeeded","createdAt":AT,"lastSeq":"1"}).to_string(), SESSION],
    ).unwrap();
    db.execute("INSERT INTO run_events(run_id,seq,document) VALUES('foreign-run',1,?)",
        [json!({"runId":"foreign-run","seq":"1","type":"plan/update","data":{"secret":"隔离证据"},"at":AT}).to_string()]).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router =
        Router::new().fallback({
            let requests = requests.clone();
            move |request: HttpRequest| {
                let requests = requests.clone();
                async move {
                    let bytes = axum::body::to_bytes(request.into_body(), 65536)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let messages = body["messages"].as_array().unwrap();
                    let result = |name: &str, index: usize| -> Value {
                        let id = messages
                            .iter()
                            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
                            .filter(|call| call["function"]["name"] == name)
                            .nth(index)
                            .unwrap()["id"]
                            .as_str()
                            .unwrap();
                        let message = messages.iter().find(|m| m["tool_call_id"] == id).unwrap();
                        serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
                    };
                    Json(match requests.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            assert_eq!(body["tools"][0]["function"]["name"], "update_plan");
                            proposals(vec![proposal(
                                "plan",
                                "update_plan",
                                r#"{"steps":[
                            {"id":"observe","title":"  记录本任务证据  ","status":"in_progress"}
                        ]}"#,
                            )])
                        }
                        1 => {
                            let plan = result("update_plan", 0);
                            assert_eq!(plan["result"]["revision"], 1);
                            assert_eq!(plan["result"]["steps"][0]["title"], "记录本任务证据");
                            response(false)
                        }
                        2 => {
                            assert!(messages.iter().any(|m| {
                                m["content"]
                                    .as_str()
                                    .is_some_and(|text| text.contains("结束核对发现计划未完成"))
                            }));
                            proposals(vec![
                                proposal("history", "task_history", r#"{"keyword":"plan/update"}"#),
                                proposal(
                                    "foreign",
                                    "task_history",
                                    r#"{"reference":"foreign-run:1"}"#,
                                ),
                            ])
                        }
                        3 => {
                            let history = result("task_history", 0);
                            let items = history["result"]["items"].as_array().unwrap();
                            let plan_event = items
                                .iter()
                                .find(|item| item["detail"]["event"]["type"] == "plan/update")
                                .unwrap();
                            assert_eq!(
                                plan_event["detail"]["call"]["result"]["steps"][0]["id"],
                                "observe"
                            );
                            assert!(items.iter().all(|item| {
                                item["reference"].as_str().unwrap().starts_with(RUN)
                            }));
                            assert_eq!(result("task_history", 1)["result"]["items"], json!([]));
                            proposals(vec![proposal(
                                "completed",
                                "update_plan",
                                r#"{"steps":[
                            {"id":"observe","title":"记录本任务证据","status":"completed"}
                        ]}"#,
                            )])
                        }
                        4 => {
                            assert_eq!(result("update_plan", 1)["result"]["revision"], 2);
                            response(false)
                        }
                        _ => panic!("unexpected extra model request"),
                    })
                }
            }
        });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let done = state(&db, "succeeded").await;
    assert_eq!(done["completionChecks"], 1);
    assert_eq!(done["plan"]["revision"], 2);
    assert_eq!(done["plan"]["steps"][0]["status"], "completed");
    assert_eq!(done["usage"]["calls"], 4);
    assert_eq!(done["usage"]["modelRequests"], 5);
    let facts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM calls WHERE run_id=?1 AND state='succeeded'
                   AND document->>'$.modelContent'<>'' AND document->>'$.operationId' IS NULL),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1),
                (SELECT COUNT(*) FROM resource_leases WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(facts, (4, 0, 0));
    stop(&mut child).await;
    upstream.abort();
}

#[tokio::test]
async fn candidate_rejects_entire_batch_including_search_when_a_tool_is_not_loaded() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, discovery_snapshot());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let router = Router::new().fallback(|| async {
        Json(proposals(vec![
            proposal("find", "tool_search", r#"{"query":"platform_sample"}"#),
            proposal("sample", "platform_sample", r#"{"scope":"host"}"#),
        ]))
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let failed = state(&db, "failed").await;
    assert_eq!(failed["endReason"], "model-tool-not-loaded");
    stop(&mut child).await;
    upstream.abort();
    let facts: (i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM calls WHERE run_id=?1),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(facts, (0, 0));
}

fn seed_auth(root: &Fixture) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    write_fixture(
        &root.0,
        "config/panel-credentials.json",
        json!({
            "version":1,"username":"operator","passwordChangedAt":AT,
            "passwordHash":"scrypt:1024:8:1:ZWx5c2lhbi1maXh0dXJlIQ==:7Aujjq8h6CQZ7wz+xrPvwCdcK0HpU3QRH7zvb3en3cQ="
        }),
    );
    write_fixture(
        &root.0,
        "state/panel-sessions.json",
        json!({"version":1,"sessions":[
            {"id":"worker-test","username":"operator","createdAt":now,"lastUsedAt":now,"pwdEpoch":AT}
        ]}),
    );
}

#[tokio::test]
async fn candidate_cancels_active_model_through_the_public_route() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed(&root, &provider);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let started = Arc::new(Notify::new());
    let router = Router::new().fallback({
        let started = started.clone();
        move || {
            let started = started.clone();
            async move {
                started.notify_one();
                std::future::pending::<StatusCode>().await
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    seed_auth(&root);
    let (mut child, address) = start(&root).await;
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .post(format!("{address}/api/agent/runs/{RUN}/cancel"))
        .header(header::ORIGIN, &address)
        .header(header::COOKIE, "elysian_session=worker-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    let done = state(&db, "cancelled").await;
    assert_eq!(done["endReason"], "cancelled");
    assert!(done["cancelRequestedAt"].is_string());
    let model_state: String = db
        .query_row(
            "SELECT state FROM model_requests WHERE run_id=?",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(model_state, "cancelled");
    let active: String = db
        .query_row(
            "SELECT active_run_id FROM sessions WHERE id=?",
            [SESSION],
            |row| row.get(0),
        )
        .unwrap();
    assert!(active.is_empty());
    stop(&mut child).await;
    upstream.abort();
}
