use super::{encode, recovery};
use crate::harness::state::{
    chat_context::ProtocolCorrection,
    model_request::{ModelCorrection, ModelRequest, ModelRun},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const NOT_LOADED: &str = "model-tool-not-loaded";
const INVALID_ARGUMENTS: &str = "model-tool-schema-invalid";
const METHOD_BLOCKED: &str = "method-blocked";
const SOURCE: &str = "模型响应";

pub(super) fn exhaust_correction(db: &Connection, id: &str, cancelled: bool) -> io::Result<()> {
    let message = if cancelled {
        "用户已停止本轮纠正，已取得的事实保留"
    } else {
        "本轮纠正或重试已结束，请查看具体原因和下一步"
    };
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.recovery.status','exhausted',
         '$.recovery.message',?3)
         WHERE id=?1 AND document->>'$.recovery.status'='correcting' AND document->>'$.recovery.tool'=?2",
        params![id, SOURCE, message],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn observe(
    db: &Connection,
    record: &ModelRequest,
    retry: Option<i64>,
) -> io::Result<ModelCorrection> {
    if record.purpose != "inference" {
        return Ok(ModelCorrection::None);
    }
    let error = error_code(record);
    let transient = retry.filter(|_| record.error.as_ref().is_some_and(|error| error.retryable));
    if record.status != "succeeded" && error.is_none() && transient.is_none() {
        return Ok(ModelCorrection::None);
    }
    let raw: String = db
        .query_row(
            "SELECT document FROM runs WHERE id=? AND workflow_id='' AND state='running'",
            [&record.run_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let run: ModelRun = serde_json::from_str(&raw)?;
    if run.driver_version != "v2" || run.policy_frozen || !run.cancel_requested_at.is_empty() {
        return Ok(ModelCorrection::None);
    }
    let document: Value = serde_json::from_str(&raw)?;
    if record.status == "succeeded" {
        let mut prior = document["recovery"].clone();
        if prior["tool"] == SOURCE && prior["status"] == "correcting" {
            prior["status"] = "recovered".into();
            prior["message"] = "模型响应已恢复，继续任务".into();
            save(db, &run, record, "recovery/model-recovered", &prior, None)?;
        }
        return Ok(ModelCorrection::None);
    }
    let evidence = run.evidence_recovery();
    if let Some(attempt) = transient
        && evidence
        && !run.continuous()
    {
        let projection = correcting(
            record,
            &run,
            attempt,
            "correcting",
            "模型通道暂时不可用，正在进行有界重试",
        )?;
        save(
            db,
            &run,
            record,
            "recovery/model-correcting",
            &projection,
            None,
        )?;
        return Ok(ModelCorrection::RetryTransient);
    }
    let Some((code, reason)) = error else {
        return Ok(ModelCorrection::None);
    };
    let on_demand = run.snapshot.as_ref().is_some_and(|snapshot| {
        matches!(
            snapshot.tool_loading.as_str(),
            "on-demand/v1" | "on-demand/v2"
        )
    });
    if (code == NOT_LOADED && !on_demand) || (code == INVALID_ARGUMENTS && !evidence) {
        return Ok(ModelCorrection::None);
    }
    let names = (!record.tool_names.is_empty()).then_some(&record.tool_names);
    let attempts: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM model_requests WHERE run_id=?1 AND state='failed'
          AND document->>'$.purpose'='inference' AND document->>'$.error.code'=?2
          AND (NOT ?3 OR (COALESCE(document->>'$.correctionKey','')=?4
               AND COALESCE(document->'$.toolNames','null')=?5))",
            params![
                run.id,
                code,
                evidence,
                record.correction_key,
                serde_json::to_string(&names)?
            ],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !evidence && attempts != 1 {
        return Ok(ModelCorrection::None);
    }
    let mut diagnosis = None;
    let (kind, status, message) = if code != METHOD_BLOCKED && attempts < 3 {
        let message = if code == NOT_LOADED {
            "模型提议包含尚未加载的工具，整批均未执行。先单独搜索并加载所需工具，在之后的响应中重新提议。".into()
        } else {
            reason.to_owned()
        };
        ("recovery/model-correcting", "correcting", message)
    } else if run.continuous() && document["diagnosis"]["rounds"].as_i64().unwrap_or(0) < 3 {
        let message = format!(
            "该完整提议已整批拒绝且未执行。停止重复相同提议，检查工具定义、读取相关新事实或调整方法。原因：{reason}"
        );
        diagnosis = Some(json!({
            "methods":document["diagnosis"]["methods"].as_array().cloned().unwrap_or_default(),
            "rounds":document["diagnosis"]["rounds"].as_i64().unwrap_or(0).max(0)+1,
            "lastRequest":run.usage.model_requests,"message":message
        }));
        ("recovery/protocol-diagnosing", "correcting", message)
    } else {
        let message = format!(
            "模型重复提交无法执行的工具提议，未取得新证据，已停止纠正。被拒绝的调用均未执行。原因：{reason}"
        );
        ("recovery/model-unresolved", "unresolved", message)
    };
    let projection = correcting(record, &run, attempts, status, &message)?;
    save(db, &run, record, kind, &projection, diagnosis.as_ref())?;
    Ok(ModelCorrection::Protocol)
}

fn correcting(
    record: &ModelRequest,
    run: &ModelRun,
    checks: i64,
    status: &str,
    message: &str,
) -> io::Result<Value> {
    let at = &record.ended_at;
    let deadline = OffsetDateTime::parse(at, &Rfc3339).map_err(io::Error::other)?
        + Duration::seconds(run.limits.model_timeout_seconds.clamp(1, 86400));
    Ok(
        json!({"operationId":format!("model:{}",record.id),"tool":SOURCE,
        "startedAt":at,"deadline":deadline.format(&Rfc3339).map_err(io::Error::other)?,
        "checks":checks,"status":status,"message":message}),
    )
}

fn save(
    db: &Connection,
    run: &ModelRun,
    record: &ModelRequest,
    kind: &str,
    projection: &Value,
    diagnosis: Option<&Value>,
) -> io::Result<()> {
    let seq = run.next_sequence()?;
    let event = diagnosis.map_or_else(
        || projection.clone(),
        |diagnosis| json!({"key":record.correction_key,"diagnosis":diagnosis}),
    );
    recovery::event(db, &run.id, seq, kind, &record.ended_at, Some(event))?;
    db.execute(
        "UPDATE runs SET document=json_set(CASE WHEN ?4 IS NULL THEN document
         ELSE json_set(document,'$.diagnosis',json(?4)) END,
         '$.lastSeq',?2,'$.recovery',json(?3)) WHERE id=?1",
        params![
            run.id,
            seq.to_string(),
            encode(projection)?,
            diagnosis.map(encode).transpose()?
        ],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn error_code(record: &ModelRequest) -> Option<(&str, &str)> {
    record.error.as_ref().and_then(|error| {
        matches!(
            error.code.as_str(),
            NOT_LOADED | INVALID_ARGUMENTS | METHOD_BLOCKED
        )
        .then_some((error.code.as_str(), error.message.as_str()))
    })
}

pub(in crate::harness::sessionstore::sqlite) fn correction(
    db: &Connection,
    id: &str,
    run: &str,
) -> io::Result<Option<ProtocolCorrection>> {
    let document: Value = serde_json::from_str(run)?;
    let recovery = &document["recovery"];
    let Some(status @ ("correcting" | "unresolved")) = recovery["status"].as_str() else {
        return Ok(None);
    };
    if recovery["tool"] != SOURCE {
        return Ok(None);
    }
    let Some(request) = recovery["operationId"]
        .as_str()
        .and_then(|id| id.strip_prefix("model:"))
    else {
        return Ok(None);
    };
    let Some(record) = super::super::model_requests::read(db, id, request)?
        .filter(|record| record.status == "failed" && record.purpose == "inference")
    else {
        return Ok(None);
    };
    let Some((code, _)) = error_code(&record) else {
        return Ok(None);
    };
    Ok(Some(ProtocolCorrection {
        message: recovery["message"].as_str().unwrap_or_default().into(),
        search: code == NOT_LOADED && recovery["checks"].as_i64().unwrap_or(0) < 3,
        stopped: status == "unresolved",
    }))
}
