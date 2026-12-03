use super::{
    BatchService, Problem, cursor, json_reply, page, parse_query, read, read_json_value, stamp,
};
use crate::harness::reconciliation::commit;
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::json;

pub(super) enum Endpoint<'a> {
    List,
    Revoke(&'static str, &'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        if path == "/capability-revocations" {
            return Some(Self::List);
        }
        let tail = path.strip_suffix("/revoke")?;
        let (kind, id) = if let Some(id) = tail.strip_prefix("/skills/") {
            ("skill", id)
        } else if let Some(id) = tail.strip_prefix("/execution-profiles/") {
            ("execution-profile", id)
        } else if let Some(id) = tail.strip_prefix("/grants/") {
            ("grant", id)
        } else {
            ("mcp", tail.strip_prefix("/mcp-servers/")?)
        };
        (!id.is_empty() && !id.contains('/')).then_some(Self::Revoke(kind, id))
    }
}

pub(super) async fn route(
    service: Option<BatchService>,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    let service = service
        .ok_or_else(|| Problem::new(503, "extensions-unavailable", "所需 Agent 扩展尚未装配"))?;
    match (req.method(), endpoint) {
        (&Method::GET, Endpoint::List) => {
            let mut query = parse_query(
                req.uri().query().unwrap_or_default(),
                &["kind", "id", "cursor", "limit"],
                50,
            )?;
            let kind = query.take("kind");
            if !matches!(
                kind.as_str(),
                "" | "skill" | "mcp" | "execution-profile" | "grant"
            ) {
                return Err(Problem::new(400, "invalid-revocation", "撤销能力类型无效"));
            }
            let id = query.take("id");
            let after = query.take("cursor");
            if !after.is_empty() {
                cursor(after.clone())?;
            }
            let result = read(move || {
                service
                    .store()
                    .capability_revocations(&kind, &id, &after, query.limit)
            })
            .await?;
            Ok(page(result))
        }
        (&Method::POST, Endpoint::Revoke(kind, id)) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Revocation {
                #[serde(default)]
                revision: i64,
                #[serde(default)]
                reason: String,
            }
            let id = percent_decode_str(id)
                .decode_utf8()
                .ok()
                .filter(|id| !id.is_empty() && !id.contains(['/', '\0']))
                .ok_or_else(|| Problem::invalid("能力编号无效"))?
                .into_owned();
            let raw = read_json_value(req).await.map_err(|(status, message)| {
                Problem::new(status.as_u16(), "invalid-request", message)
            })?;
            let input: Revocation =
                serde_json::from_value(raw).map_err(|_| Problem::invalid("撤销请求 JSON 无效"))?;
            if input.revision < 0 || input.reason.is_empty() || input.reason.len() > 2048 {
                return Err(Problem::new(
                    400,
                    "invalid-revocation",
                    "必须提供能力编号、修订和中文撤销原因",
                ));
            }
            let cancellation = service.shutdown().child_token();
            commit(&service, &cancellation, move |tx| {
                tx.revoke_capability(kind, &id, input.revision, &input.reason, &stamp()?)
            })
            .await
            .map_err(Problem::update)?;
            Ok(json_reply(StatusCode::OK, json!({"revoked":true})))
        }
        _ => Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        )),
    }
}
