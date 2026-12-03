use super::{
    BatchService, DEMO, Method, Problem, Request, Response, StatusCode, json_reply, models,
    parse_query, percent_decode_str, read, stamp,
};
use crate::{docker::Docker, harness::state::tool_execution::AccessDecision};
use serde::Deserialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

pub(super) enum Endpoint<'a> {
    List,
    Decision(&'a str),
    AccessDecision(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        if path == "/approvals" {
            return Some(Self::List);
        }
        let (id, action) = path.strip_prefix("/approvals/")?.split_once('/')?;
        if id.is_empty() {
            return None;
        }
        match action {
            "decision" => Some(Self::Decision(id)),
            "access-decision" => Some(Self::AccessDecision(id)),
            _ => None,
        }
    }
}

pub(super) async fn route(
    service: Option<BatchService>,
    docker: Option<Docker>,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    let method = match endpoint {
        Endpoint::List => Method::GET,
        Endpoint::Decision(_) | Endpoint::AccessDecision(_) => Method::POST,
    };
    if req.method() != method {
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let service = service.ok_or_else(|| Problem::new(503, "unavailable", DEMO))?;
    match endpoint {
        Endpoint::List => {
            let mut query = parse_query(
                req.uri().query().unwrap_or_default(),
                &["workflowId", "runId"],
                50,
            )?;
            let workflow = query.take("workflowId");
            let run = query.take("runId");
            let mut result = read(move || service.store().approvals(&workflow, &run)).await?;
            if let Some(docker) = docker.as_ref().and_then(Docker::service) {
                add_docker_targets(&mut result, docker).await;
            }
            Ok(json_reply(StatusCode::OK, result))
        }
        Endpoint::Decision(id) => decide(service, req, id, false).await,
        Endpoint::AccessDecision(id) => decide(service, req, id, true).await,
    }
}

async fn add_docker_targets(approvals: &mut [Box<RawValue>], docker: &crate::docker::Service) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = HashMap::new();
    for approval in approvals {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(approval.get()) else {
            continue;
        };
        let Some(id) = docker_approval_id(&value) else {
            continue;
        };
        if !seen.contains_key(&id) {
            let target = timeout_at(deadline, docker.agent_target_notes(&id))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|notes| {
                    json!({"kind":"docker-container", "key":id,
                    "label":notes.name, "notes":notes.descriptions()})
                });
            seen.insert(id.clone(), target);
        }
        if let Some(target) = seen.get(&id).and_then(Option::as_ref)
            && let Ok(mut fields) =
                serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(approval.get())
        {
            let mut target = target.clone();
            let operation = &value["operation"];
            if operation["capability"]["name"] == crate::tools::docker::lifecycle::RECREATE
                && let Some(run) = operation["runId"].as_str()
                && let Some(raw) = operation["argumentsJson"].as_str()
                && let Ok(input) = crate::docker::recreate::Submission::parse(raw)
                && let Some(notes) = target["notes"].as_array_mut()
            {
                notes.extend(
                    docker
                        .recreate_approval_notes(&input, run)
                        .into_iter()
                        .map(Value::String),
                );
            }
            if let Ok(target) = to_raw_value(&target) {
                fields.insert("target".into(), target);
            }
            if let Ok(projected) = to_raw_value(&fields) {
                *approval = projected;
            }
        }
    }
}

fn docker_approval_id(approval: &Value) -> Option<String> {
    let op = &approval["operation"];
    let tool = &op["capability"];
    let metadata = &tool["metadata"];
    if approval["kind"] == "workflow-gate"
        || !matches!(approval["status"].as_str(), Some("pending" | "approved"))
        || tool["source"] != "builtin"
        || tool["readOnly"] == true
        || metadata["domain"] != "docker"
        || metadata["resourceType"] != "docker-container"
        || metadata["resourceKeyArgument"] != "id"
    {
        return None;
    }
    let name = tool["name"].as_str()?;
    if !crate::tools::docker::lifecycle::write_tool(name)
        && !matches!(
            name,
            "docker_container_exec" | "docker_container_update" | "docker_container_recreate"
        )
    {
        return None;
    }
    let args: Value = serde_json::from_str(op["argumentsJson"].as_str()?).ok()?;
    let id = args["id"].as_str()?;
    crate::task_records::hex_id(id).then(|| id.to_owned())
}

async fn decide(
    service: BatchService,
    req: Request,
    id: &str,
    access: bool,
) -> Result<Response, Problem> {
    #[derive(Deserialize)]
    struct Input {
        decision: String,
    }
    enum Decision {
        Legacy(Input),
        Access(AccessDecision),
    }
    let input = if access {
        models::read_input(
            req,
            &[
                "requestId",
                "expectedRevision",
                "expectedDigest",
                "decision",
            ],
            false,
        )
        .await
        .map(|(_, input)| Decision::Access(input))
    } else {
        models::read_input(req, &["decision"], false)
            .await
            .map(|(_, input)| Decision::Legacy(input))
    }
    .map_err(|error| Problem::new(error.status, error.code, "审批请求格式无效"))?;
    let id = percent_decode_str(id)
        .decode_utf8()
        .map_err(|_| Problem::new(404, "not-found", "审批记录不存在"))?
        .into_owned();
    let permit = service
        .admit_chat_write()
        .await
        .map_err(|error| Problem::new(error.status, error.code, error.message))?;
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut result = None;
        service
            .store()
            .update(&cancel, &mut |tx| {
                if !service.storage_ready() {
                    return Err(crate::harness::state::batch::reject(
                        503,
                        "record-storage-unavailable",
                        "运行记录副本不可用，请稍后重试",
                    ));
                }
                let at = stamp()?;
                result = Some(match &input {
                    Decision::Legacy(input) => tx.decide_approval(&id, &input.decision, &at)?,
                    Decision::Access(input) => tx.decide_access(&id, input, &at)?,
                });
                Ok(())
            })
            .map_err(Problem::update)?;
        service.wake();
        result.ok_or_else(Problem::internal)
    })
    .await
    .map_err(|_| Problem::internal())??;
    Ok(json_reply(StatusCode::OK, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_target_uses_only_the_approved_exact_container() {
        let id = "a".repeat(64);
        let mut approval = json!({"status":"pending","operation":{
            "capability":{"name":"docker_container_power","source":"builtin","readOnly":false,"metadata":{
                "domain":"docker","resourceType":"docker-container","resourceKeyArgument":"id"
            }},"argumentsJson":json!({"id":id,"action":"start"}).to_string()
        }});
        assert_eq!(docker_approval_id(&approval), Some(id));
        approval["operation"]["argumentsJson"] =
            json!(r#"{"id":"container-name","action":"start"}"#);
        assert!(docker_approval_id(&approval).is_none());
        approval["operation"]["argumentsJson"] =
            json!(json!({"id":"b".repeat(64),"action":"start"}).to_string());
        approval["status"] = json!("consumed");
        assert!(docker_approval_id(&approval).is_none());
    }
}
