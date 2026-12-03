use super::{Problem, failure, json_reply, parse_query};
use crate::harness::{batch::pool::BatchService, workspace};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use futures_util::{StreamExt, stream};
use percent_encoding::percent_decode_str;
use std::io;
use tokio_util::{
    io::{StreamReader, SyncIoBridge},
    sync::CancellationToken,
};

pub(super) async fn route(
    batch: Option<BatchService>,
    req: Request,
    task: &str,
) -> Result<Response, Problem> {
    let method = req.method().clone();
    let fields: &[&str] = match method {
        Method::GET => &["path"],
        Method::PUT | Method::DELETE => &["path", "expectedRevision"],
        _ => {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
    };
    let batch = batch.ok_or_else(|| Problem::new(503, "unavailable", "Agent 会话服务不可用"))?;
    let mut query = parse_query(req.uri().query().unwrap_or_default(), fields, 50)?;
    let task = percent_decode_str(task).decode_utf8_lossy().into_owned();
    let path = query.take("path");
    let expected = if method == Method::GET {
        0
    } else {
        query
            .take("expectedRevision")
            .parse::<i64>()
            .ok()
            .filter(|&revision| revision >= 0 && !path.is_empty())
            .ok_or_else(|| {
                Problem::new(
                    400,
                    "workspace-input",
                    "必须提供 path 与非负 expectedRevision",
                )
            })?
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let store = batch.store();
        let result = match method {
            Method::GET => workspace::view(store, &task, &path, &cancel)
                .map(|view| json_reply(StatusCode::OK, view)),
            Method::PUT => {
                let body = req.into_body().into_data_stream();
                let stream = stream::try_unfold((cancel.clone(), body), |(cancel, mut body)| async move {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "工作区上传已取消")),
                        item = body.next() => item.map(|item| {
                            item.map(|bytes| (bytes, (cancel, body))).map_err(io::Error::other)
                        }).transpose()
                    }
                });
                let mut reader = SyncIoBridge::new(StreamReader::new(Box::pin(stream)));
                workspace::mutate(store, &task, expected, &path, Some(&mut reader), &cancel)
                    .map(|version| json_reply(StatusCode::OK, version))
            }
            _ => workspace::mutate(store, &task, expected, &path, None, &cancel)
                .map(|version| json_reply(StatusCode::OK, version)),
        };
        result.unwrap_or_else(|error| failure(error.status, error.code, error.message))
    })
    .await
    .map_err(|_| Problem::internal())
}
