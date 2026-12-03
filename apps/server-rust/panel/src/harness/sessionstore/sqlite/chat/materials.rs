use super::{encode, invalid};
use crate::harness::{
    model::{Response, ToolCall},
    skill_loading::{FULL_READ, selected_tools},
    state::{
        model_request::{ModelRequest, ModelRun},
        random_id,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, value::RawValue};
use std::io;

pub(super) fn select(db: &Connection, id: &str, at: &str) -> io::Result<()> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT CAST(document AS TEXT),document->'$.snapshot' FROM runs WHERE id=?1
         AND document->>'$.driverVersion'='v2' AND (
             json_array_length(document,'$.selection.skills')>0 OR
             json_array_length(document,'$.selection.resources')>0 OR
             json_array_length(document,'$.selection.prompts')>0)
         AND NOT EXISTS(SELECT 1 FROM model_requests WHERE run_id=?1)",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((document, raw_snapshot)) = row else {
        return Ok(());
    };
    let run: ModelRun = serde_json::from_str(&document)?;
    let snapshot = RawValue::from_string(raw_snapshot)?;
    let tools = tools(&run, &snapshot)?;
    let sequence = run.next_sequence()?;
    let request = random_id()?;
    let tool_calls = tools
        .into_iter()
        .enumerate()
        .map(|(index, (name, arguments))| ToolCall {
            id: format!("{request}_{index}"),
            name,
            arguments,
        })
        .collect();
    let record = ModelRequest {
        id: request,
        run_id: id.into(),
        index: -1,
        purpose: "input-material".into(),
        status: "succeeded".into(),
        started_at: at.into(),
        ended_at: at.into(),
        context_refs: Some(Vec::new()),
        history_seq: run.history_seq,
        event_seq: sequence.to_string(),
        response: Some(Response {
            finish_reason: "tool_calls".into(),
            tool_calls,
            ..Default::default()
        }),
        ..Default::default()
    };
    db.execute(
        "INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES(?1,?2,-1,'succeeded',?3)",
        params![record.id, id, encode(&record)?],
    ).map_err(io::Error::other)?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?1,?2,?3)",
        params![
            id,
            sequence,
            encode(&json!({
                "runId":id,"seq":record.event_seq,"type":"materials/selected","at":at,
                "data":{"modelRequestId":record.id},
            }))?
        ],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.lastSeq',?2) WHERE id=?1",
        params![id, record.event_seq],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn tools(run: &ModelRun, snapshot: &RawValue) -> io::Result<Vec<(String, Box<RawValue>)>> {
    let Some(selection) = &run.selection else {
        return Ok(Vec::new());
    };
    let mut tools = selected_tools(snapshot, selection.skills.as_deref().unwrap_or_default())
        .map_err(io::Error::other)?
        .into_iter()
        .map(|name| Ok((name, RawValue::from_string(FULL_READ.into())?)))
        .collect::<io::Result<Vec<_>>>()?;
    tools.extend(
        crate::harness::mcp_tool::selected_materials(
            snapshot,
            selection.resources.as_deref().unwrap_or_default(),
            selection.prompts.as_deref().unwrap_or_default(),
        )
        .map_err(io::Error::other)?,
    );
    Ok(tools)
}

pub(in crate::harness::sessionstore::sqlite) fn verify(
    run: &ModelRun,
    snapshot: &RawValue,
    record: &ModelRequest,
) -> io::Result<()> {
    let changed = || invalid("材料调用与本轮固定选择不符");
    if run.driver_version != "v2" || run.usage.model_requests != 0 || record.index != -1 {
        return Err(changed());
    }
    let response = record.response.as_ref().ok_or_else(changed)?;
    let names = tools(run, snapshot)?;
    if response.finish_reason != "tool_calls"
        || names.is_empty()
        || response.tool_calls.len() != names.len()
        || !response.tool_calls.iter().zip(names).enumerate().all(
            |(index, (call, (name, args)))| {
                call.name == name
                    && call.id == format!("{}_{index}", record.id)
                    && elysian_go_compat::json::parse(call.arguments.get().as_bytes()).is_ok_and(
                        |actual| {
                            elysian_go_compat::json::parse(args.get().as_bytes())
                                .is_ok_and(|expected| actual.encode() == expected.encode())
                        },
                    )
            },
        )
    {
        return Err(changed());
    }
    Ok(())
}
