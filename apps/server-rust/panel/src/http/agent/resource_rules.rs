use super::{
    BatchService, Method, Problem, Request, Response, StatusCode, UpdateError, json_reply, models,
    parse_query, percent_decode_str, read, stamp,
};
use crate::harness::resource_rules;
use std::borrow::Cow;

pub(super) fn endpoint(path: &str) -> Option<Option<&str>> {
    if path == "/resource-rules" {
        return Some(None);
    }
    path.strip_prefix("/resource-rules/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .map(Some)
}

pub(super) async fn route(
    service: Option<BatchService>,
    req: Request,
    id: Option<&str>,
) -> Result<Response, Problem> {
    let method = req.method().clone();
    if !matches!(
        (&method, id),
        (&Method::GET, _) | (&Method::POST, None) | (&Method::PUT, Some(_))
    ) {
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let service = service
        .ok_or_else(|| Problem::new(503, "resource-rules-unavailable", "资源规则服务不可用"))?;
    let id = id
        .map(|id| {
            percent_decode_str(id)
                .decode_utf8()
                .map(|id| id.into_owned())
                .map_err(|_| Problem::update(UpdateError::NotCommitted(resource_rules::missing())))
        })
        .transpose()?;
    if method == Method::GET {
        let query = req.uri().query().unwrap_or_default();
        return match id {
            Some(id) => {
                let mut query = parse_query(query, &["revision"], 50)?;
                let text = query.take("revision");
                let revision = if text.is_empty() {
                    0
                } else {
                    text.parse::<i32>()
                        .ok()
                        .filter(|value| *value > 0 && value.to_string() == text)
                        .map(i64::from)
                        .ok_or_else(|| Problem::new(400, "invalid-revision", "修订必须为正整数"))?
                };
                let document = tokio::task::spawn_blocking(move || {
                    service.store().resource_rule(&id, revision)
                })
                .await
                .map_err(|_| Problem::internal())?
                .map_err(|error| Problem::update(UpdateError::NotCommitted(error)))?;
                Ok(json_reply(StatusCode::OK, document))
            }
            None => {
                parse_query(query, &[], 50)?;
                let list = read(move || service.store().resource_rules()).await?;
                Ok(json_reply(StatusCode::OK, list))
            }
        };
    }
    let update = id.is_some();
    let (expected, input): (_, resource_rules::Input) = models::read_input(
        req,
        &["name", "enabled", "complete", "selector", "mappings"],
        update,
    )
    .await
    .map_err(|error| {
        let message = match error.message {
            Cow::Borrowed(message) => message,
            Cow::Owned(_) => "资源规则请求格式无效",
        };
        Problem::new(error.status, error.code, message)
    })?;
    let permit = service
        .admit_chat_write()
        .await
        .map_err(|error| Problem::new(error.status, error.code, error.message))?;
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let document = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut document = None;
        service
            .store()
            .update(&cancel, &mut |tx| {
                document =
                    Some(tx.put_resource_rule(id.as_deref(), expected, &input, &stamp()?)?);
                Ok(())
            })
            .map_err(Problem::update)?;
        document.ok_or_else(Problem::internal)
    })
    .await
    .map_err(|_| Problem::internal())??;
    Ok(json_reply(
        if update {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        document,
    ))
}
