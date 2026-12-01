use super::{invalid, retirement, tool_execution::has_unsettled};
use crate::harness::state::{
    batch::reject,
    batch_execution::Failure,
    chat::encode,
    chat_input::{self, InputRequest},
    local_tool::{HistoryPage, HistoryQuery, LocalTool, RunPlan, plan_steps},
    model_request::ModelRun,
    random_id,
    tool_execution::{Attempt, ToolRequest, ToolStart},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::io;

pub(super) fn execute(
    db: &Connection,
    run: &ModelRun,
    request: &ToolRequest,
    arguments: String,
    tool: LocalTool,
    at: &str,
    mixed_input: bool,
) -> io::Result<ToolStart> {
    let changed = || reject(409, "invalid-worker-call", "本地工具回执与原模型调用不符");
    let prior: Option<String> = db
        .query_row(
            "SELECT document FROM calls WHERE run_id=?1 AND document->>'$.modelRequestId'=?2
             AND document->>'$.modelCallId'=?3",
            params![run.id, request.response_id, request.call_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    if let Some(prior) = prior {
        let receipt: Attempt = serde_json::from_str(&prior)?;
        if receipt.tool != request.tool
            || !receipt.operation_id.is_empty()
            || receipt.arguments_json != arguments
            || !matches!(receipt.status.as_str(), "succeeded" | "failed")
        {
            return Err(changed());
        }
        return Ok(ToolStart::Completed(RawValue::from_string(prior)?));
    }
    let next_index = run
        .resume
        .as_ref()
        .filter(|cursor| cursor.response_id == request.response_id)
        .map_or(0, |cursor| cursor.call_index);
    if request.index != next_index || has_unsettled(db, &run.id)? {
        return Err(changed());
    }
    let plan_tool = matches!(tool, LocalTool::Plan);
    if !matches!(tool, LocalTool::History) {
        super::tool_execution::check_call_budget(run)?;
    }
    let id = random_id()?;
    let mut reserved = 0;
    let outcome = match tool {
        LocalTool::Plan => update_plan(db, run, &arguments, at)?.map(Some),
        LocalTool::History => task_history(db, run, &arguments)?.map(Some),
        LocalTool::Input if mixed_input => {
            Err(Failure::new("invalid-user-input", chat_input::MIXED))
        }
        LocalTool::Input => match chat_input::questions(&arguments) {
            Ok(questions) => {
                reserved =
                    super::tool_execution::check_result_budget(db, run, run.limits.result_bytes)?;
                let input_id = random_id()?;
                let input = InputRequest {
                    id: &input_id,
                    run_id: &run.id,
                    model_request_id: &request.response_id,
                    model_call_id: &request.call_id,
                    call_id: &id,
                    status: "pending",
                    questions,
                    created_at: at,
                };
                db.execute(
                    "INSERT INTO user_inputs(id,run_id,model_request_id,model_call_id,state,document)
                     VALUES(?,?,?,?,'pending',?)",
                    params![input.id, input.run_id, input.model_request_id, input.model_call_id, encode(&input)?],
                ).map_err(io::Error::other)?;
                Ok(None)
            }
            Err(failure) => Err(failure),
        },
    };
    let wait = matches!(outcome, Ok(None));
    let mut plan = None;
    let (result, error, status) = match outcome {
        Ok(Some(result)) => {
            let bytes = i64::try_from(result.get().len()).map_err(|_| changed())?;
            if plan_tool {
                super::tool_execution::check_result_budget(db, run, bytes)?;
                if bytes > run.limits.result_bytes
                    || (!run.continuous()
                        && run.usage.result_bytes.saturating_add(bytes)
                            > run.limits.run_result_bytes)
                {
                    return Err(reject(409, "result-limit", "计划超过本轮结果容量限制"));
                }
                plan = Some(result.clone());
            }
            (Some(result), None, "succeeded")
        }
        Ok(None) => (None, None, "waiting-input"),
        Err(failure) => (None, Some(failure), "failed"),
    };
    let bytes =
        i64::try_from(result.as_ref().map_or(0, |raw| raw.get().len())).map_err(|_| changed())?;
    let total = run
        .usage
        .result_bytes
        .checked_add(bytes)
        .ok_or_else(changed)?;
    let call = encode(&Receipt {
        attempt: Attempt {
            id: id.clone(),
            run_id: run.id.clone(),
            operation_id: String::new(),
            model_request_id: request.response_id.clone(),
            model_call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            arguments_json: arguments,
            status: status.into(),
            started_at: at.into(),
            step_index: run.usage.calls,
            args: None,
            truncated: false,
            reserved_result_bytes: reserved,
        },
        ended_at: if wait { "" } else { at },
        result,
        error,
    })?;
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES(?,?,?,?,?)",
        params![id, run.id, run.usage.calls, status, call],
    )
    .map_err(io::Error::other)?;
    if !wait {
        retirement::save_terminal_call(db, &id, status, &call)?;
    }
    let sequence = run.next_sequence()?;
    let event = encode(
        &json!({"runId":run.id,"seq":sequence.to_string(),"type":tool.event(),
        "at":at,"callId":id,"stepIndex":run.usage.calls}),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![run.id, sequence, event],
    )
    .map_err(io::Error::other)?;
    let count = run.usage.calls.checked_add(1).ok_or_else(changed)?;
    let next = i64::try_from(request.index)
        .ok()
        .and_then(|i| i.checked_add(i64::from(!wait)))
        .ok_or_else(changed)?;
    db.execute(
        "UPDATE runs SET state=COALESCE(?8,state),document=json_set(
          CASE WHEN ?8 IS NOT NULL THEN json_set(document,'$.status',?8,'$.phase',?8)
               WHEN ?7 IS NOT NULL THEN json_set(document,'$.plan',json(?7)) ELSE document END,
          '$.lastSeq',?2,'$.usage.calls',?3,'$.usage.resultBytes',?4,
          '$.resume',json_object('responseId',?5,'callIndex',?6)) WHERE id=?1",
        params![
            run.id,
            sequence.to_string(),
            count,
            total,
            request.response_id,
            next,
            plan.as_deref().map(RawValue::get),
            wait.then_some(status)
        ],
    )
    .map_err(io::Error::other)?;
    if wait {
        return Ok(ToolStart::WaitingInput);
    }
    let saved: String = db
        .query_row("SELECT document FROM calls WHERE id=?", [&id], |row| {
            row.get(0)
        })
        .map_err(io::Error::other)?;
    Ok(ToolStart::Completed(RawValue::from_string(saved)?))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt<'a> {
    #[serde(flatten)]
    attempt: Attempt,
    #[serde(skip_serializing_if = "str::is_empty")]
    ended_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

type Outcome = Result<Box<RawValue>, Failure>;

fn update_plan(db: &Connection, run: &ModelRun, arguments: &str, at: &str) -> io::Result<Outcome> {
    let steps = match plan_steps(arguments) {
        Ok(steps) => steps,
        Err(error) => return Ok(Err(error)),
    };
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase", default)]
    struct Prior {
        source_run_id: String,
        revision: i64,
    }
    let prior: Option<String> = db
        .query_row(
            "SELECT document->>'$.plan' FROM runs WHERE id=?",
            [&run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let prior: Prior = prior
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default();
    let plan = RunPlan {
        source_run_id: prior.source_run_id,
        revision: prior
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("计划版本超出范围"))?,
        updated_at: at.into(),
        steps,
    };
    Ok(Ok(RawValue::from_string(encode(&plan)?)?))
}

fn task_history(db: &Connection, run: &ModelRun, arguments: &str) -> io::Result<Outcome> {
    let query = match HistoryQuery::parse(arguments) {
        Ok(query) => query,
        Err(error) => return Ok(Err(error)),
    };
    let mut statement = db.prepare(
        "SELECT e.rowid,e.document,
          json_object('tool',json_extract(c.document,'$.tool'),'status',c.state,'result',json_extract(c.document,'$.result'),
                      'error',json_extract(c.document,'$.error'),'originalModelContent',json_extract(c.document,'$.modelContent')),
          json_object('purpose',json_extract(m.document,'$.purpose'),
                      'response',json_remove(json_extract(m.document,'$.response'),'$.reasoning'),
                      'error',json_extract(m.document,'$.error'))
         FROM run_events e JOIN runs r ON r.id=e.run_id
         LEFT JOIN calls c ON c.run_id=e.run_id AND c.id=e.document->>'$.callId'
         LEFT JOIN model_requests m ON m.run_id=e.run_id AND m.id=e.document->>'$.data.modelRequestId'
         WHERE r.task_id=?1 AND COALESCE(r.document->>'$.supersededByRunId','')='' AND e.rowid>?2
           AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE
             (x.kind='run' AND x.id=e.run_id) OR (x.kind='model-request' AND x.id=m.id)
             OR (x.kind='operation' AND x.id=c.document->>'$.operationId'))
           AND (?3='' OR (e.run_id=?3 AND e.seq=?4))
           AND (?5='' OR instr(e.document,?5)>0 OR instr(c.document,?5)>0 OR instr(m.document,?5)>0)
         ORDER BY e.rowid LIMIT 21",
    ).map_err(io::Error::other)?;
    let mut rows = statement
        .query(params![
            run.task_id,
            query.cursor,
            query.run,
            query.sequence,
            query.keyword
        ])
        .map_err(io::Error::other)?;
    let mut page = HistoryPage::default();
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let row_id: i64 = row.get(0).map_err(io::Error::other)?;
        let raw = |index| -> io::Result<Box<RawValue>> {
            Ok(RawValue::from_string(
                row.get(index).map_err(io::Error::other)?,
            )?)
        };
        match page.push(row_id, &raw(1)?, &raw(2)?, &raw(3)?, query.offset)? {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => return Ok(Err(error)),
        }
    }
    Ok(Ok(RawValue::from_string(encode(&page)?)?))
}
