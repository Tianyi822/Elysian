use super::{Agent, DEMO, Problem, get_run, json_reply, models};
use crate::harness::{
    batch::pool::BatchService,
    reconciliation::{self, DomainTasks},
};
use axum::{extract::Request, http::StatusCode, response::Response};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
struct Decision {
    decision: String,
    evidence: String,
}

#[cfg(test)]
mod tests;

pub(super) async fn reconcile(agent: Agent, req: Request, id: &str) -> Result<Response, Problem> {
    let (_, input): (_, Decision) = models::read_input(req, &["decision", "evidence"], false)
        .await
        .map_err(|error| Problem::new(error.status, error.code, "核实请求无效"))?;
    let service = agent
        .batch
        .ok_or_else(|| Problem::new(503, "unavailable", DEMO))?;
    let id = percent_decode_str(id)
        .decode_utf8()
        .map_err(|_| Problem::invalid("核实屏障编号无效"))?
        .into_owned();
    let document =
        reconciliation::reconcile(service, agent.recovery, id, input.decision, input.evidence)
            .await
            .map_err(Problem::update)?;
    Ok(json_reply(StatusCode::OK, document))
}

pub(super) async fn verify(
    service: BatchService,
    domain: Option<Arc<dyn DomainTasks>>,
    run: String,
) -> Result<Response, Problem> {
    reconciliation::verify(service.clone(), domain, run.clone())
        .await
        .map_err(Problem::update)?;
    let result = tokio::task::spawn_blocking(move || get_run(&service, &run))
        .await
        .map_err(|_| Problem::internal())??;
    Ok(json_reply(StatusCode::OK, result))
}
