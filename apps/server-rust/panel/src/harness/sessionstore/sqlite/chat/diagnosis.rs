use super::{encode, recovery};
use crate::harness::{
    model::{Problem, recovery_method},
    state::model_request::{BlockedMethod, ModelRequest, ModelRun, RunDiagnosis},
};
use elysian_go_compat::json;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    collections::{BTreeMap, HashSet},
    io,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    tool: String,
    status: String,
    #[serde(default)]
    arguments_json: String,
    args: Option<Box<RawValue>>,
    result: Option<Box<RawValue>>,
    error: Option<crate::harness::state::batch_execution::Failure>,
    attempts: Option<Vec<Attempt>>,
}

#[derive(Deserialize)]
struct Attempt {
    error: Option<crate::harness::state::batch_execution::Failure>,
}

/// Rebuild method failures from committed tool receipts in their execution order.
/// New evidence can release only the failed methods for its own target.
pub(in crate::harness::sessionstore::sqlite) fn project(
    db: &Connection,
    run: &ModelRun,
    latest: Option<&ModelRequest>,
) -> io::Result<Option<Option<RunDiagnosis>>> {
    if run.driver_version != "v2"
        || !run.workflow_id.is_empty()
        || !matches!(
            run.recovery_policy.as_str(),
            "evidence-recovery/v1" | "evidence-recovery/v2"
        )
    {
        return Ok(None);
    }
    let has_failure: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM calls WHERE run_id=? AND state='failed')",
            [&run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !has_failure {
        return Ok(None);
    }
    let mut failures = BTreeMap::<(String, String), (BlockedMethod, usize)>::new();
    let mut seen = HashSet::new();
    let mut stmt = db
        .prepare(
            "SELECT document FROM calls WHERE run_id=? AND state IN ('succeeded','failed')
         ORDER BY step_index",
        )
        .map_err(io::Error::other)?;
    let mut rows = stmt.query([&run.id]).map_err(io::Error::other)?;
    let empty = serde_json::value::to_raw_value(&Value::Null)?;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let receipt: Receipt =
            serde_json::from_str(&row.get::<_, String>(0).map_err(io::Error::other)?)?;
        if matches!(
            receipt.tool.as_str(),
            "tool_search" | "update_plan" | "request_user_input"
        ) || run.continuous() && receipt.tool == "task_history"
        {
            continue;
        }
        let args = if receipt.arguments_json.is_empty() {
            receipt.args
        } else {
            RawValue::from_string(receipt.arguments_json).ok()
        };
        let (key, target) = recovery_method(&receipt.tool, args.as_deref().unwrap_or(&empty));
        if receipt.status == "succeeded" {
            let raw = receipt.result.as_deref().unwrap_or(&empty);
            let evidence = json::parse(raw.get().as_bytes())
                .map_or_else(|_| raw.get().to_owned(), |value| value.encode());
            if seen.insert((key, crate::tools::digest(evidence.as_bytes()))) {
                failures.retain(|_, (method, _)| method.target != target);
            }
        } else if let Some(error) = receipt.error {
            let attempts = receipt.attempts.as_deref().unwrap_or_default();
            let count = if run.continuous() {
                attempts.len().max(1)
            } else {
                1 + attempts
                    .iter()
                    .skip(1)
                    .filter(|attempt| {
                        attempt
                            .error
                            .as_ref()
                            .is_some_and(|attempt| attempt.code == error.code)
                    })
                    .count()
            };
            let (method, total) = failures
                .entry((key.clone(), error.code))
                .or_insert_with(|| {
                    (
                        BlockedMethod {
                            key,
                            target,
                            tool: receipt.tool,
                            reason: String::new(),
                        },
                        0,
                    )
                });
            method.reason = error.message;
            *total = total.saturating_add(count);
            if !run.continuous() && *total >= 3 {
                return Err(io::Error::other(Problem::new(
                    409,
                    "no-progress",
                    "相同操作在没有新证据或进展的情况下失败三次，已停止重复尝试；请根据结果总结调整方案后继续",
                )));
            }
        }
    }
    if !run.continuous() {
        return Ok(None);
    }
    let blocked: Vec<_> = failures
        .into_values()
        .filter_map(|(method, attempts)| (attempts >= 3).then_some(method))
        .collect();
    let prior = run.diagnosis.as_ref();
    if blocked.is_empty() {
        return Ok(prior
            .filter(|prior| !prior.methods.is_empty())
            .map(|_| None));
    }
    let rounds = if let Some(prior) = prior.filter(|prior| prior.methods == blocked) {
        if prior.rounds >= 3 {
            return Err(io::Error::other(Problem::new(
                409,
                "no-progress",
                "已完成三轮诊断，仍未取得相关新证据；已停止重复方法，执行事实与未完成计划已保存",
            )));
        }
        if latest.is_none_or(|record| record.index < prior.last_request) {
            return Ok(None);
        }
        prior.rounds + 1
    } else {
        0
    };
    Ok(Some(Some(RunDiagnosis {
        methods: blocked,
        rounds,
        last_request: run.usage.model_requests,
        message: "相同方法已无进展，禁止按原参数重复；请诊断原因、读取相关新事实或更换方案，在现有权限内继续完成目标".into(),
    })))
}

pub(in crate::harness::sessionstore::sqlite) fn save(
    db: &Connection,
    id: &str,
    sequence: &str,
    at: &str,
    diagnosis: Option<&RunDiagnosis>,
) -> io::Result<()> {
    let seq = super::next_sequence(super::number_cursor(sequence)?)?;
    let changed = db
        .execute(
            "UPDATE runs SET document=json_set(
           CASE WHEN ?4 IS NULL THEN json_remove(document,'$.diagnosis')
                ELSE json_set(document,'$.diagnosis',json(?4)) END,
           '$.lastSeq',?3)
         WHERE id=?1 AND state='running' AND document->>'$.lastSeq'=?2",
            params![
                id,
                sequence,
                seq.to_string(),
                diagnosis.map(encode).transpose()?
            ],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(io::Error::other(Problem::new(
            409,
            "context-changed",
            "保存诊断前运行事实已变化",
        )));
    }
    recovery::event(
        db,
        id,
        seq,
        "recovery/diagnosing",
        at,
        diagnosis.map(serde_json::to_value).transpose()?,
    )
}
