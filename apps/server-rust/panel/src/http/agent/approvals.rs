use super::{
    BatchService, DEMO, Method, Problem, Request, Response, StatusCode, json_reply, models,
    parse_query, percent_decode_str, read, stamp,
};
use serde::Deserialize;

pub(super) enum Endpoint<'a> {
    List,
    Decision(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        if path == "/approvals" {
            return Some(Self::List);
        }
        path.strip_prefix("/approvals/")?
            .strip_suffix("/decision")
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .map(Self::Decision)
    }
}

pub(super) async fn route(
    service: Option<BatchService>,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    let method = match endpoint {
        Endpoint::List => Method::GET,
        Endpoint::Decision(_) => Method::POST,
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
            let result = read(move || service.store().approvals(&workflow, &run)).await?;
            Ok(json_reply(StatusCode::OK, result))
        }
        Endpoint::Decision(id) => decide(service, req, id).await,
    }
}

async fn decide(service: BatchService, req: Request, id: &str) -> Result<Response, Problem> {
    #[derive(Deserialize)]
    struct Input {
        decision: String,
    }
    let (_, input): (_, Input) = models::read_input(req, &["decision"], false)
        .await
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
                result = Some(tx.decide_approval(&id, &input.decision, &stamp()?)?);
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
