use crate::harness::sessionstore::DispatchRecords;
use rusqlite::{Connection, OptionalExtension};
use serde_json::value::RawValue;
use std::io;

pub(super) fn active(db: &Connection, id: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM operations WHERE id=? AND state='dispatched')",
        [id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

pub(super) fn read(db: &Connection, id: &str) -> io::Result<Option<DispatchRecords>> {
    let documents = db.query_row(
        "SELECT s.id,CAST(o.document AS TEXT),r.document->'$.snapshot',request.value->'$.arguments',
            CAST(a.document AS TEXT),intent.seq,(SELECT COALESCE(MAX(seq),0) FROM agent_record_outbox),
            CAST(approval.document AS TEXT)
         FROM operations o
         JOIN runs r ON r.id=o.run_id
         JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         JOIN calls c ON c.run_id=r.id AND c.id=o.document->>'$.callId'
         JOIN model_requests m ON m.run_id=r.id AND m.id=o.model_request_id
         JOIN json_each(m.document,'$.response.toolCalls') request ON request.key=o.call_index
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
           AND o.document->>'$.modelRequestId'=m.id AND o.document->>'$.callIndex'=o.call_index
           AND r.state='running' AND r.document->>'$.status'='running'
           AND r.document->>'$.id'=r.id AND r.document->>'$.sessionId'=s.id
           AND r.workflow_id='' AND s.active_workflow_id=''
           AND COALESCE(r.document->>'$.workflowId','')=''
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.endedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND c.state='running' AND c.document->>'$.status'='running'
           AND c.document->>'$.operationId'=o.id AND c.document->>'$.runId'=r.id
           AND c.document->>'$.modelRequestId'=m.id
           AND c.document->>'$.modelCallId'=o.document->>'$.modelCallId'
           AND c.document->>'$.tool'=o.document->>'$.capability.name'
           AND c.document->>'$.argumentsJson'=o.document->>'$.argumentsJson'
           AND m.state='succeeded' AND m.document->>'$.status'='succeeded'
           AND m.document->>'$.purpose'='inference'
           AND m.document->>'$.id'=m.id AND m.document->>'$.runId'=r.id
           AND request.value->>'$.id'=o.document->>'$.modelCallId'
           AND request.value->>'$.name'=o.document->>'$.capability.name'
           AND ((COALESCE(o.document->>'$.capability.metadata.resourceType','')<>'filesystem'
               AND COALESCE(json_array_length(o.document,'$.resourceClaims'),0)=0) OR EXISTS(
               SELECT 1 FROM resource_leases WHERE operation_id=o.id AND run_id=r.id AND state='held'))
           AND (COALESCE(o.document->>'$.approvalId','')='' OR approval.id IS NOT NULL)
           AND (o.document->>'$.capability.readOnly'=1
              OR (json_array_length(o.document,'$.resourceClaims')=1
                  AND o.document->>'$.resourceClaims[0].kind'='task-control') OR (
               NOT EXISTS(SELECT 1 FROM execution_barriers WHERE state='unknown')
               AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE state='unknown')))
           AND (o.document->>'$.capability.readOnly'=1 OR EXISTS(
               SELECT 1 FROM execution_barriers WHERE operation_id=o.id AND run_id=r.id AND state='dispatched'))",
        [id],
        |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?, row.get::<_, Option<String>>(7)?,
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
            )| {
                Ok(DispatchRecords {
                    session,
                    operation: RawValue::from_string(operation)?,
                    snapshot: RawValue::from_string(snapshot)?,
                    model_arguments: RawValue::from_string(model_arguments)?,
                    authorization: authorization.map(RawValue::from_string).transpose()?,
                    approval: approval.map(RawValue::from_string).transpose()?,
                    intent_watermark,
                    watermark,
                })
            },
        )
        .transpose()
}
