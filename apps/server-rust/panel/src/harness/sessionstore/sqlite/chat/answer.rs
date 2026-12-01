use super::super::{history, retirement};
use super::{encode, invalid};
use crate::harness::state::{
    batch::reject,
    chat_input::{Answer, AnswerInput, AnswerReceipt},
    model_request::ModelRun,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::{collections::BTreeMap, io};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pending {
    call_id: String,
    model_request_id: String,
    status: String,
    questions: Box<RawValue>,
    #[serde(default)]
    answer_request_id: String,
    answers: Option<BTreeMap<String, Answer>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    queue_capacity: usize,
    result_bytes: usize,
}

pub(in crate::harness::sessionstore::sqlite) fn answer(
    db: &Connection,
    run_id: &str,
    question_id: &str,
    input: &AnswerInput,
    at: &str,
) -> io::Result<AnswerReceipt> {
    input.check_request_id()?;
    let run =
        history::run(db, run_id)?.ok_or_else(|| reject(404, "not-found", "运行记录不存在"))?;
    let raw: Option<String> = db
        .query_row(
            "SELECT document FROM user_inputs WHERE id=? AND run_id=?",
            params![question_id, run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    let raw =
        raw.ok_or_else(|| reject(409, "user-input-conflict", "问题不属于当前运行或已不可用"))?;
    let question: Pending = serde_json::from_str(&raw)?;
    if question.status == "answered"
        && question.answer_request_id == input.request_id
        && question.answers.as_ref() == Some(&input.answers)
    {
        return Ok(AnswerReceipt {
            user_input: RawValue::from_string(raw)?,
            run,
        });
    }
    let model: ModelRun = serde_json::from_str(run.get())?;
    if question.status != "pending"
        || model.status != "waiting-input"
        || !model.cancel_requested_at.is_empty()
        || model.policy_frozen
        || !model.workflow_id.is_empty()
        || !model.superseded_by_run_id.is_empty()
    {
        return Err(reject(
            409,
            "user-input-conflict",
            "问题已回答或本轮已取消，请刷新查看",
        ));
    }
    let owner: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN runs r ON r.session_id=s.id
         WHERE s.active_run_id=r.id AND s.active_workflow_id='' AND r.id=? AND r.state='waiting-input')",
        [run_id], |row| row.get(0),
    ).map_err(io::Error::other)?;
    if !owner {
        return Err(reject(
            409,
            "user-input-conflict",
            "问题不属于当前运行或已不可用",
        ));
    }
    input.check_answers(&question.questions)?;
    let limits: Limits = db
        .query_row(
            "SELECT document->'limits' FROM runs WHERE id=?",
            [run_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(io::Error::other)
        .and_then(|raw| serde_json::from_str(&raw).map_err(io::Error::other))?;
    if history::queued_count(db)? >= limits.queue_capacity {
        return Err(reject(429, "queue-full", "任务队列已满，问题保持待回答"));
    }
    let answers = encode(&input.answers)?;
    let result = encode(&json!({"answers":&input.answers,"questions":question.questions}))?;
    let used = i64::try_from(result.len()).map_err(io::Error::other)?;
    let total = model
        .usage
        .result_bytes
        .checked_add(used)
        .ok_or_else(|| invalid("回答结果计量超过上限"))?;
    if result.len() > limits.result_bytes
        || (!model.continuous() && total > model.limits.run_result_bytes)
    {
        return Err(reject(400, "result-limit", "回答超过本轮结果容量限制"));
    }
    let (index, call): (i64, String) = db
        .query_row(
            "SELECT step_index,json_set(json_remove(document,'$.reservedResultBytes'),
         '$.status','succeeded','$.endedAt',?1,'$.result',json(?2))
         FROM calls WHERE id=?3 AND run_id=?4 AND state='waiting-input'",
            params![at, result, question.call_id, run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io::Error::other)?;
    retirement::save_terminal_call(db, &question.call_id, "succeeded", &call)?;
    let updated: String = db
        .query_row(
            "UPDATE user_inputs SET state='answered',document=json_set(document,
          '$.status','answered','$.answerRequestId',?1,'$.answers',json(?2),'$.endedAt',?3)
         WHERE id=?4 AND run_id=?5 AND state='pending' RETURNING document",
            params![input.request_id, answers, at, question_id, run_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let seq = model.next_sequence()?;
    let event = encode(&json!({
        "runId":run_id,"seq":seq.to_string(),"type":"user-input/answered","at":at,
        "callId":question.call_id,"stepIndex":index,
    }))?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![run_id, seq, event],
    )
    .map_err(io::Error::other)?;
    let run: String = db.query_row(
        "UPDATE runs SET state='queued',document=json_set(document,'$.status','queued','$.phase','queued',
          '$.lastSeq',?1,'$.usage.resultBytes',?2,
          '$.resume',json_object('responseId',?3,'callIndex',1)) WHERE id=?4 RETURNING document",
        params![seq.to_string(), total, question.model_request_id, run_id], |row| row.get(0),
    ).map_err(io::Error::other)?;
    Ok(AnswerReceipt {
        user_input: RawValue::from_string(updated)?,
        run: RawValue::from_string(run)?,
    })
}
