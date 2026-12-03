use super::{chat, history, invalid, store};
use crate::harness::state::{
    ChatMessage,
    batch_execution::Failure,
    chat_timeline::{Call, Operation, Run, TerminalResult, tool_status},
    model_request::{ModelRequest, ModelRun},
    random_id,
    report::{Plan, Report, Step, budget_text},
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::{collections::VecDeque, io};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Source {
    recovery_policy: String,
    budget_policy: String,
    driver_version: String,
    cancel_requested_at: String,
    phase: String,
    task_id: String,
    input: String,
    failure_analysis: String,
    budget_stop: Option<BudgetStop>,
    plan: Option<Plan>,
}
#[derive(Deserialize)]
struct BudgetStop {
    resource: String,
}

pub(super) fn prepare_summary(
    db: &Connection,
    id: &str,
    failure: &Failure,
) -> io::Result<Option<String>> {
    let raw = history::run(db, id)?.ok_or_else(|| invalid("运行记录不存在"))?;
    let current: ModelRun = serde_json::from_str(raw.get())?;
    let source: Source = serde_json::from_str(raw.get())?;
    if current.driver_version != "v2"
        || !matches!(
            current.recovery_policy.as_str(),
            "evidence-recovery/v1" | "evidence-recovery/v2"
        )
        || !current.workflow_id.is_empty()
        || current.session_id.is_empty()
        || current.status != "running"
        || source.budget_stop.is_some()
        || chat::recovery::has_unsettled(db, id)?
        || current.continuous()
            && matches!(
                failure.code.as_str(),
                "model-auth-failed"
                    | "model-http-failed"
                    | "model-unavailable"
                    | "model-unresponsive"
            )
    {
        return Ok(None);
    }
    let already_requested: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM model_requests
         WHERE run_id=? AND document->>'$.purpose'='failure-summary')",
            [id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if already_requested {
        return Ok(None);
    }
    let mut run: Run = serde_json::from_str(raw.get())?;
    run.error = Some(serde_json::to_value(failure)?);
    let report = build(db, &run, &source)?;
    let pending = serde_json::json!({"error":failure,"report":report});
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.pendingFailure',json(?2)) WHERE id=?1",
        params![id, crate::harness::state::chat::encode(&pending)?],
    )
    .map_err(io::Error::other)?;
    Ok(Some(report.text()))
}

pub(super) fn save_analysis(db: &Connection, record: &ModelRequest) -> io::Result<()> {
    let Some(response) = record.response.as_ref().filter(|response| {
        response.finish_reason == "stop"
            && response.tool_calls.is_empty()
            && !response.content.trim().is_empty()
    }) else {
        return Ok(());
    };
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.failureAnalysis',?2,
           '$.pendingFailure.report.analysis',?2)
         WHERE id=?1 AND state='running' AND document->'$.pendingFailure' IS NOT NULL
           AND COALESCE(document->>'$.cancelRequestedAt','')=''",
        params![record.run_id, response.content],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn save_terminal_result(db: &Connection, id: &str) -> io::Result<()> {
    let raw = history::run(db, id)?.ok_or_else(|| invalid("运行记录不存在"))?;
    let run: Run = serde_json::from_str(raw.get())?;
    let Some(result) = terminal_result(db, &run, raw.get())? else {
        return Ok(());
    };
    if let Some(report) = result.report
        && run.report.is_none()
    {
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.report',json(?)) WHERE id=?",
            params![report.get(), id],
        )
        .map_err(io::Error::other)?;
    }
    let has_message: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE run_id=? AND role='assistant')",
            [id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if has_message {
        return Ok(());
    }
    let mut session =
        store::read_session(db, &run.session_id)?.ok_or_else(|| invalid("聊天运行的会话不存在"))?;
    let message = ChatMessage {
        id: random_id()?,
        session_id: run.session_id,
        task_id: run.task_id,
        run_id: run.id,
        seq: super::retirement::next_sequence(&session.last_seq)?.to_string(),
        role: "assistant".into(),
        origin: result.origin.into(),
        content: result.content,
        created_at: run.ended_at,
        run_status: run.status,
        ..Default::default()
    };
    chat::insert_message(db, &message)?;
    session.last_seq = message.seq;
    session.last_activity_at = message.created_at;
    store::save_session(db, &session)
}

pub(super) fn terminal_result(
    db: &Connection,
    run: &Run,
    raw: &str,
) -> io::Result<Option<TerminalResult>> {
    if run.session_id.is_empty()
        || !run.workflow_id.is_empty()
        || !matches!(run.status.as_str(), "failed" | "interrupted" | "cancelled")
    {
        return Ok(None);
    }
    let source: Source = serde_json::from_str(raw)?;
    let evidence = source.driver_version == "v2"
        && matches!(
            source.recovery_policy.as_str(),
            "evidence-recovery/v1" | "evidence-recovery/v2"
        );
    if !evidence
        && run.status == "cancelled"
        && (source.cancel_requested_at.is_empty()
            || run
                .error
                .as_ref()
                .is_none_or(|error| error["code"] == "cancelled"))
    {
        return Ok(None);
    }
    if !evidence && !source.cancel_requested_at.is_empty() {
        let stopped:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM run_events WHERE run_id=? AND json_extract(document,'$.type')='run/cancel-requested')",[&run.id],|r|r.get(0)).map_err(io::Error::other)?;
        if stopped {
            return Ok(None);
        }
    }
    let budget = source
        .budget_stop
        .as_ref()
        .map(|stop| budget_text(&stop.resource, source.plan.as_ref()));
    if !evidence {
        let reason = error_message(run)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("运行异常结束，未获得可用结果");
        return Ok(Some(TerminalResult {
            origin: "runtime",
            content: budget.unwrap_or_else(|| format!("本轮任务未能完成。\n\n原因：{reason}")),
            report: None,
        }));
    }
    let report = match &run.report {
        Some(report) => report.clone(),
        None => serde_json::value::to_raw_value(&build(db, run, &source)?)?,
    };
    Ok(Some(TerminalResult::from_report(budget, report)?))
}

fn error_message(run: &Run) -> Option<&str> {
    run.error
        .as_ref()
        .and_then(|error| error["message"].as_str())
}

fn build(db: &Connection, run: &Run, source: &Source) -> io::Result<Report> {
    let cancelled = run.status == "cancelled";
    let mut report = Report {
        outcome: if cancelled {
            "本轮任务已停止，已取得的执行事实已保存。"
        } else {
            "本轮任务未全部完成，进度已保存。"
        }
        .into(),
        reason: error_message(run)
            .unwrap_or(if cancelled {
                "用户已停止本轮任务"
            } else {
                "未取得可确认的结束原因"
            })
            .into(),
        next: "可在原会话调整方案后继续；已确认成功的操作不会重放。".into(),
        analysis: source.failure_analysis.clone(),
        ..Default::default()
    };
    if run.budget_policy == "resource-budget/v2" && source.driver_version == "v2" {
        let goal: String = db
            .query_row(
                "SELECT COALESCE(json_extract(document,'$.goal'),'') FROM tasks WHERE id=?",
                [&source.task_id],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        report.objective = if goal.is_empty() {
            source.input.clone()
        } else if source.input.is_empty() || source.input == goal {
            goal
        } else {
            format!("{goal}；本轮补充：{}", source.input)
        };
        report.stage = report_stage(&source.phase).into();
    }
    if let Some(plan) = &source.plan {
        report.remaining = plan.remaining();
    }
    let mut recent = VecDeque::with_capacity(20);
    let mut stmt=db.prepare("SELECT json_remove(c.document,'$.result','$.args','$.argumentsJson','$.modelContent'),
        (SELECT json_remove(o.document,'$.pendingResult') FROM operations o WHERE o.run_id=c.run_id AND json_extract(o.document,'$.callId')=c.id ORDER BY o.rowid DESC LIMIT 1)
        FROM calls c WHERE c.run_id=? ORDER BY c.step_index").map_err(io::Error::other)?;
    let mut rows = stmt.query([&run.id]).map_err(io::Error::other)?;
    while let Some(r) = rows.next().map_err(io::Error::other)? {
        let call: Call = serde_json::from_str(&r.get::<_, String>(0).map_err(io::Error::other)?)?;
        if matches!(
            call.tool.as_str(),
            "tool_search" | "update_plan" | "request_user_input" | "task_history"
        ) {
            continue;
        }
        let operation: Option<Operation> = r
            .get::<_, Option<String>>(1)
            .map_err(io::Error::other)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        let status = tool_status(&run.status, operation.as_ref(), &call).to_owned();
        match status.as_str() {
            "succeeded" => report.completed += 1,
            "failed" => report.failed += 1,
            "unknown" | "waiting-task" => report.unconfirmed += 1,
            _ => {}
        }
        if recent.len() == 20 {
            recent.pop_front();
        }
        recent.push_back(Step {
            call_id: call.id,
            tool: call.tool,
            status,
            attempts: call.attempts.map_or(1, |attempts| attempts.len().max(1)) as i64,
            error: call
                .error
                .as_ref()
                .map(serde_json::value::to_raw_value)
                .transpose()?,
        });
    }
    report.steps = recent.into();
    if report.unconfirmed > 0 {
        report.next =
            "先核实结果未确认的操作；取得可信结束证据并解除保护后才能继续，不能直接重复提交。"
                .into();
    }
    Ok(report)
}

fn report_stage(phase: &str) -> &'static str {
    match phase {
        "queued" => "等待执行",
        "model" | "inference" | "thinking" => "模型分析与方案执行",
        "waiting-model" => "等待模型通道恢复",
        "waiting-storage" => "等待记录同步恢复",
        "waiting-input" => "等待用户补充",
        "waiting-approval" => "等待操作确认",
        "tool" | "executing" | "calling" => "工具执行",
        "waiting-task" => "等待后台操作结束",
        "waiting-resource" => "等待资源释放",
        "waiting-recovery" | "recovering" => "核实执行结果",
        "memory" | "checkpoint" | "consolidating" => "整理执行上下文",
        "policy-frozen" => "兼容版本保护",
        _ => "任务结果核对与收尾",
    }
}
