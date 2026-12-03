use crate::harness::sessionstore::DispatchRecords;
use rusqlite::{Connection, OptionalExtension};
use serde_json::value::RawValue;
use std::io;

pub(super) fn active(db: &Connection, id: &str, dispatch: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM operations WHERE id=? AND state='dispatched'
            AND document->>'$.dispatchId'=?)",
        [id, dispatch],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

pub(super) fn read(db: &Connection, id: &str) -> io::Result<Option<DispatchRecords>> {
    let documents = db.query_row(
        "SELECT s.id,CAST(o.document AS TEXT),r.document->'$.snapshot',
            CASE WHEN o.document->>'$.source'='workflow' THEN r.document->>'$.input'
                 ELSE request.value->'$.arguments' END,
            CAST(a.document AS TEXT),intent.seq,(SELECT COALESCE(MAX(seq),0) FROM agent_record_outbox),
            CAST(approval.document AS TEXT),o.document->'$.execution',r.id,r.workflow_id
         FROM operations o
         JOIN runs r ON r.id=o.run_id
         JOIN sessions s ON s.id=r.session_id AND (s.active_run_id=r.id OR s.active_workflow_id=r.workflow_id AND r.workflow_id<>'')
         JOIN calls c ON c.run_id=r.id AND c.id=o.document->>'$.callId'
         LEFT JOIN model_requests m ON m.run_id=r.id AND m.id=o.model_request_id
         LEFT JOIN json_each(m.document,'$.response.toolCalls') request ON request.key=o.call_index
         JOIN agent_record_outbox intent ON intent.seq=(
             SELECT MAX(seq) FROM agent_record_outbox WHERE owner_kind='session' AND owner_id=s.id
               AND fact_type='operations' AND fact_key=o.id) AND intent.document=o.document
         LEFT JOIN session_authorizations a ON a.id=o.document->>'$.authorization.sessionAuthorizationId'
             AND a.session_id=s.id AND a.state='active'
             AND a.scope_key=o.document->>'$.access.scopeKey'
         LEFT JOIN approvals approval ON approval.id=o.document->>'$.approvalId'
             AND approval.operation_id=o.id AND approval.run_id=r.id AND approval.state='consumed'
         WHERE o.id=?1 AND o.state='dispatched' AND o.document->>'$.status'='dispatched'
           AND o.document->>'$.id'=o.id AND o.document->>'$.runId'=r.id
           AND o.document->>'$.callIndex'=o.call_index
           AND r.state='running' AND r.document->>'$.status'='running'
           AND r.document->>'$.id'=r.id AND r.document->>'$.sessionId'=s.id
           AND COALESCE(r.document->>'$.workflowId','')=r.workflow_id
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.endedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND c.state='running' AND c.document->>'$.status'='running'
           AND c.document->>'$.operationId'=o.id AND c.document->>'$.runId'=r.id
           AND c.document->>'$.tool'=o.document->>'$.capability.name'
           AND c.document->>'$.argumentsJson'=o.document->>'$.argumentsJson'
           AND (r.workflow_id='' OR (o.document->>'$.workflowId'=r.workflow_id
                 AND o.document->>'$.taskId'=r.task_id
                 AND o.document->>'$.workflowStepId'=r.document->>'$.workflowStepId'
                 AND o.document->>'$.workflowAttempt'=r.document->>'$.workflowAttempt'
                 AND COALESCE(o.document->>'$.scopeId','')=COALESCE(r.document->>'$.scopeId','')
                 AND COALESCE(o.document->>'$.nodeId','')=COALESCE(r.document->>'$.nodeId','')))
           AND ((((r.workflow_id='' AND s.active_workflow_id='' AND s.active_run_id=r.id)
                 OR (r.workflow_id<>'' AND s.active_workflow_id=r.workflow_id
                     AND r.document->>'$.driver'='agent' AND o.document->>'$.source'='model'))
                 AND o.document->>'$.modelRequestId'=m.id AND c.document->>'$.modelRequestId'=m.id
                 AND c.document->>'$.modelCallId'=o.document->>'$.modelCallId'
                 AND m.state='succeeded' AND m.document->>'$.status'='succeeded'
                 AND (m.document->>'$.purpose'='inference' OR (
                     m.document->>'$.purpose'='input-material' AND m.request_index=-1
                     AND COALESCE(r.document->>'$.usage.modelRequests',0)=0
                     AND o.document->>'$.capability.source' IN ('skill-load','mcp-resource','mcp-prompt')))
                 AND m.document->>'$.id'=m.id AND m.document->>'$.runId'=r.id
                 AND request.value->>'$.id'=o.document->>'$.modelCallId'
                 AND request.value->>'$.name'=o.document->>'$.capability.name')
              OR (r.workflow_id<>'' AND s.active_workflow_id=r.workflow_id
                 AND o.document->>'$.source'='workflow'
                 AND o.model_request_id='' AND o.call_index=0
                 AND COALESCE(o.document->>'$.modelRequestId','')='' AND COALESCE(c.document->>'$.modelRequestId','')=''
                 AND COALESCE(o.document->>'$.modelCallId','')='' AND COALESCE(c.document->>'$.modelCallId','')=''))
           AND ((COALESCE(o.document->>'$.capability.metadata.resourceType','')<>'filesystem'
               AND COALESCE(json_array_length(o.document,'$.resourceClaims'),0)=0) OR EXISTS(
               SELECT 1 FROM resource_leases WHERE operation_id=o.id AND run_id=r.id AND state='held'))
           AND (COALESCE(o.document->>'$.approvalId','')='' OR approval.id IS NOT NULL)
           AND ((o.document->>'$.capability.readOnly'=1 AND o.document->'$.execution' IS NULL)
              OR (json_array_length(o.document,'$.resourceClaims')=1
                  AND o.document->>'$.resourceClaims[0].kind'='task-control') OR (
               NOT EXISTS(SELECT 1 FROM execution_barriers WHERE state='unknown')
               AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE state='unknown')))
           AND ((o.document->>'$.capability.readOnly'=1 AND o.document->'$.execution' IS NULL) OR EXISTS(
               SELECT 1 FROM execution_barriers WHERE operation_id=o.id AND run_id=r.id AND state='dispatched'))",
        [id],
        |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?, row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?, row.get::<_, String>(9)?, row.get::<_, String>(10)?,
        )),
    ).optional().map_err(io::Error::other)?;
    documents
        .map(
            |(
                session,
                operation,
                snapshot,
                model_arguments,
                authorization,
                intent_watermark,
                watermark,
                approval,
                execution,
                run,
                workflow,
            )| {
                let snapshot = RawValue::from_string(snapshot)?;
                if !workflow.is_empty() {
                    use super::workflow_recovery::operation as workflow_operation;
                    let operation: crate::harness::state::tool_execution::Operation =
                        serde_json::from_str(&operation)?;
                    let (workspace, quarantined) =
                        super::workspace::current(db, &operation.task_id, false)?;
                    let binding = match operation.source.as_str() {
                        "workflow" => {
                            let capability: serde_json::Value =
                                serde_json::from_str(operation.capability.get())?;
                            workflow_operation::read(db, &run, "running")?
                                .filter(|direct| {
                                    capability["name"].as_str() == Some(&direct.request.tool)
                                })
                                .map(|direct| direct.binding)
                        }
                        "model" => workflow_operation::model_binding(db, &run, "running", false)?,
                        _ => None,
                    };
                    if binding.as_ref() != Some(&operation.workflow)
                        || quarantined
                        || workspace.map_or(0, |version| version.revision)
                            != operation.workspace_revision
                    {
                        return Ok(None);
                    }
                }

                let execution = execution.map(RawValue::from_string).transpose()?;
                if super::revocations::frozen_grant(db, &snapshot)?
                    || super::revocations::execution(db, execution.as_deref())?
                {
                    return Ok(None);
                }
                Ok(Some(DispatchRecords {
                    session,
                    operation: RawValue::from_string(operation)?,
                    snapshot,
                    model_arguments: RawValue::from_string(model_arguments)?,
                    authorization: authorization.map(RawValue::from_string).transpose()?,
                    approval: approval.map(RawValue::from_string).transpose()?,
                    intent_watermark,
                    watermark,
                }))
            },
        )
        .transpose()
        .map(Option::flatten)
}
