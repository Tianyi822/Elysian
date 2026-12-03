use super::*;
use crate::harness::{
    sessionstore::{UpdateError, WorkflowPromotion},
    state::batch::BatchLimits,
    workspace::{self, Version},
};
use std::path::Path;

fn approval_body() -> Value {
    json!({"entry":"review","outputSchemaJson":"true","steps":[{
        "id":"review","kind":"approval","instruction":"核对分支输入",
        "input":{"input":""},"outputSchemaJson":"true","finish":{"input":""}
    }]})
}

fn definition(kind: &str, input_schema: &str) -> (Value, Vec<Value>) {
    let body = approval_body();
    let config = match kind {
        "parallel" => json!({"join":"all","branches":[
            {"id":"right","input":{"input":"/right"},"body":body},
            {"id":"left","input":{"input":"/left"},"body":body}
        ]}),
        "foreach" => json!({"items":{"input":""},"body":body}),
        "subworkflow" => json!({"definitionId":"frozen-child","definitionRevision":2}),
        _ => unreachable!(),
    };
    let mut step = json!({"id":"step","kind":kind,"input":{"input":""},
        "outputSchemaJson":"true","finish":{"step":{"stepId":"step","pointer":""}}});
    step[kind] = config;
    let mut child = body;
    child["id"] = json!("frozen-child");
    child["revision"] = json!(2);
    child["inputSchemaJson"] = json!(input_schema);
    let mut other = child.clone();
    other["revision"] = json!(3);
    other["entry"] = json!("wrong-entry");
    (step, vec![other, child])
}

fn fixture(
    step: Value,
    input: &str,
    definitions: Vec<Value>,
) -> (Scratch, SqliteStore, Connection) {
    let scratch =
        Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow.XXXXXXXX")).unwrap());
    let path = scratch.0.join("harness.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    seed_ready_control(&tx, V2, step, vec![]);
    tx.execute_batch("DELETE FROM workflow_nodes WHERE id='next';
        UPDATE workflow_nodes SET document=json_set(document,'$.stableKey','root/step') WHERE id='node';
        UPDATE tasks SET document=json_set(document,'$.goal','保留根目标');
        UPDATE working_memories SET document=json('{\"taskId\":\"task\",\"revision\":3,\"coverage\":{\"runNumber\":9,\"eventSeq\":\"17\"},\"summary\":\"保留父记忆\"}')").unwrap();
    tx.execute(
        "UPDATE workflow_scopes SET document=json_set(document,'$.inputJson',?)",
        [input],
    )
    .unwrap();
    tx.execute("UPDATE workflow_instances SET document=json_set(document,'$.inputJson',?1,'$.definitions',json(?2))",
        params![input, json!(definitions).to_string()]).unwrap();
    tx.commit().unwrap();
    (scratch, store, db)
}

fn set_workspace_file(store: &SqliteStore, task: &str, path: &str, content: &[u8]) -> Version {
    let cancel = CancellationToken::new();
    let (fd, scratch) =
        nix::unistd::mkstemp(&std::env::temp_dir().join("ely-flow-tar.XXXXXXXX")).unwrap();
    fs::remove_file(scratch).unwrap();
    let mut tar = fs::File::from(fd);
    let mut writer = tar::Builder::new(&mut tar);
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o600);
    header.set_size(content.len() as u64);
    writer.append_data(&mut header, path, content).unwrap();
    writer.finish().unwrap();
    drop(writer);
    let (current, _) = store.workspace_current(task, false).unwrap();
    let version = store
        .workspace_files()
        .prepare_import(task, current.as_ref(), &tar, &cancel)
        .unwrap();
    store
        .update(&cancel, &mut |tx| tx.commit_workspace(&version, false))
        .unwrap();
    version
}

async fn approve_next_branch(store: &SqliteStore, db: &Connection, cancel: &CancellationToken) {
    let job = store.next_workflow_promotion(1).unwrap().unwrap();
    assert!(matches!(&job, WorkflowPromotion::Node(_)));
    let receipt = store
        .update(cancel, &mut |tx| {
            assert!(tx.promote_workflow(
                &job,
                BatchLimits {
                    queue_capacity: 1,
                    ..BatchLimits::default()
                },
                AT
            )?);
            let id = tx.next_workflow_control()?.unwrap();
            assert!(tx.step_workflow_control(&id, AT)?);
            Ok(())
        })
        .unwrap();
    store
        .await_replicated(receipt.watermark, cancel)
        .await
        .unwrap();
    let gate = fact(db, "SELECT document FROM approvals WHERE state='pending'");
    let receipt = store
        .update(cancel, &mut |tx| {
            tx.decide_approval(gate["id"].as_str().unwrap(), "approved", AT)?;
            let id = tx.next_workflow_control()?.unwrap();
            assert!(tx.step_workflow_control(&id, AT)?);
            Ok(())
        })
        .unwrap();
    store
        .await_replicated(receipt.watermark, cancel)
        .await
        .unwrap();
}

#[tokio::test]
async fn composite_scopes_resume_and_join_with_precise_values_and_isolated_files() {
    for (kind, input, expected, branches) in [
        (
            "parallel",
            r#"{"right":{"n":9007199254740993},"left":{"n":2}}"#,
            r#"{"left":{"n":2},"right":{"n":9007199254740993}}"#,
            2,
        ),
        (
            "foreach",
            r#"[{"n":9007199254740993},{"n":2}]"#,
            r#"[{"n":9007199254740993},{"n":2}]"#,
            2,
        ),
        ("foreach", "[]", "[]", 0),
        (
            "subworkflow",
            r#"{"n":9007199254740993}"#,
            r#"{"n":9007199254740993}"#,
            1,
        ),
    ] {
        let (step, definitions) = definition(kind, r#"{"type":"object"}"#);
        let (scratch, store, db) = fixture(step, input, definitions);
        let cancel = CancellationToken::new();
        let parent = set_workspace_file(&store, "task", "shared.txt", b"root");
        assert_eq!(
            store.next_workflow_promotion(0).unwrap(),
            Some(WorkflowPromotion::Composite("node".into()))
        );
        let receipt = store
            .advance_workflow_composite("node", AT, &cancel)
            .unwrap()
            .unwrap();
        store
            .await_replicated(receipt.watermark, &cancel)
            .await
            .unwrap();
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM workflow_scopes"),
            branches + 1
        );
        assert_eq!(
            count(&db, "SELECT COUNT(DISTINCT task_id) FROM workflow_scopes"),
            branches + 1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM working_memories WHERE revision=1 AND document->>'$.coverage.runNumber'=0 AND document->>'$.summary'='保留父记忆'"
            ),
            branches
        );
        let tasks = strings(
            &db,
            "SELECT task_id FROM workflow_scopes WHERE parent_node_id='node' ORDER BY ordinal",
            [],
        )
        .unwrap();
        for (ordinal, task) in tasks.iter().enumerate() {
            let (version, _) = store.workspace_current(task, false).unwrap();
            assert_eq!(version.unwrap().digest, parent.digest);
            set_workspace_file(
                &store,
                task,
                "shared.txt",
                format!("child-{ordinal}").as_bytes(),
            );
        }
        drop(store);

        let store = SqliteStore::open(&scratch.0.join("harness.sqlite")).unwrap();
        store
            .update(&cancel, &mut |tx| tx.recover_at_start(AT, false))
            .unwrap();
        for _ in 0..branches {
            approve_next_branch(&store, &db, &cancel).await;
        }
        assert_eq!(
            store.next_workflow_promotion(0).unwrap(),
            Some(WorkflowPromotion::Composite("node".into()))
        );
        let receipt = store
            .advance_workflow_composite("node", AT, &cancel)
            .unwrap()
            .unwrap();
        store
            .await_replicated(receipt.watermark, &cancel)
            .await
            .unwrap();
        assert!(
            store
                .advance_workflow_composite("node", AT, &cancel)
                .unwrap()
                .is_none()
        );
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(flow["status"], "succeeded");
        assert_eq!(flow["outputJson"], expected);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM workflow_events WHERE document->>'$.type' IN ('workflow/expanded','workflow/joined')"
            ),
            2
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM sessions WHERE active_workflow_id='' AND active_run_id=''"
            ),
            1
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM runs WHERE state='succeeded'"),
            branches
        );
        let view = |task: &str, path: &str| {
            serde_json::to_value(workspace::view(&store, task, path, &cancel).unwrap()).unwrap()
        };
        assert_eq!(view("task", "shared.txt")["content"], "cm9vdA==");
        let root = view("task", "");
        assert_eq!(root["files"].as_array().unwrap().len() as i64, branches + 1);
        for (ordinal, task) in tasks.iter().enumerate() {
            assert_eq!(
                view("task", &format!(".workflow/node/{ordinal}/shared.txt"))["content"],
                view(task, "shared.txt")["content"]
            );
        }
        assert_eq!(
            root["version"]["revision"] == parent.revision,
            branches == 0
        );
    }
}

#[test]
fn composite_invalid_inputs_record_recovery_without_creating_children() {
    for (kind, input, code) in [
        (
            "foreach",
            format!("[{}]", vec!["{}"; 33].join(",")),
            "workflow-foreach-limit",
        ),
        ("subworkflow", "[]".into(), "workflow-schema-mismatch"),
        (
            "parallel",
            r#"{"left":{}}"#.into(),
            "workflow-binding-invalid",
        ),
    ] {
        let (step, definitions) = definition(kind, r#"{"type":"object"}"#);
        let (_scratch, store, db) = fixture(step, &input, definitions);
        let cancel = CancellationToken::new();
        assert!(
            store
                .advance_workflow_composite("node", AT, &cancel)
                .unwrap()
                .is_some()
        );
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(flow["status"], "recovery-required");
        assert_eq!(flow["gateClosed"], true);
        assert_eq!(flow["error"]["code"], code);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 1);
        let node = fact(&db, "SELECT document FROM workflow_nodes");
        assert_eq!(node["attempt"], 1);
        assert_ne!(node["expanded"], true);
        assert!(store.next_workflow_promotion(1).unwrap().is_none());
    }
}

fn archives(dir: &Path) -> Vec<String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    entries
}

#[test]
fn composite_rolls_back_rejected_writes_and_removes_staged_branch_archives() {
    let (step, definitions) = definition("parallel", "true");
    let (_scratch, store, db) = fixture(step, r#"{"left":{},"right":{}}"#, definitions);
    let parent = set_workspace_file(&store, "task", "shared.txt", b"root");
    let before = archives(store.workspace_files().path());
    db.execute_batch(
        "CREATE TRIGGER reject_composite BEFORE INSERT ON workflow_events
        WHEN NEW.document->>'$.type'='workflow/expanded' BEGIN SELECT RAISE(ABORT,'fixture'); END",
    )
    .unwrap();
    let error = store
        .advance_workflow_composite("node", AT, &CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, UpdateError::NotCommitted(_)));
    assert_eq!(archives(store.workspace_files().path()), before);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow_scopes"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 1);
    assert_eq!(
        store.workspace_current("task", false).unwrap().0,
        Some(parent)
    );
}

#[test]
fn composite_retains_archives_when_sqlite_does_not_confirm_commit() {
    let (step, definitions) = definition("parallel", "true");
    let (_scratch, store, db) = fixture(step, r#"{"left":{},"right":{}}"#, definitions);
    set_workspace_file(&store, "task", "shared.txt", b"root");
    let before = archives(store.workspace_files().path());
    db.execute_batch(
        "CREATE TABLE commit_fault(workflow_id TEXT NOT NULL REFERENCES
        workflow_instances(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER reject_composite_commit AFTER INSERT ON workflow_events
        WHEN NEW.document->>'$.type'='workflow/expanded' BEGIN
          INSERT INTO commit_fault VALUES('nonexistent');
        END",
    )
    .unwrap();
    let error = store
        .advance_workflow_composite("node", AT, &CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, UpdateError::CommitUnknown(_)));
    assert!(store.write_faulted());
    let after = archives(store.workspace_files().path());
    assert_eq!(after.len(), before.len() + 4);
    assert!(before.iter().all(|name| after.contains(name)));
}

#[tokio::test]
async fn composite_join_refuses_to_overwrite_a_changed_parent_pointer() {
    let (step, definitions) = definition("subworkflow", "true");
    let (_scratch, store, db) = fixture(step, r#"{"n":1}"#, definitions);
    let cancel = CancellationToken::new();
    set_workspace_file(&store, "task", "shared.txt", b"root");
    store
        .advance_workflow_composite("node", AT, &cancel)
        .unwrap()
        .unwrap();
    approve_next_branch(&store, &db, &cancel).await;
    let new_parent = set_workspace_file(&store, "task", "shared.txt", b"new parent");
    let before = archives(store.workspace_files().path());
    assert!(
        store
            .advance_workflow_composite("node", AT, &cancel)
            .unwrap()
            .is_some()
    );
    let flow = fact(&db, "SELECT document FROM workflow_instances");
    assert_eq!(flow["error"]["code"], "workspace-revision-conflict");
    assert_eq!(flow["gateClosed"], true);
    assert_eq!(
        store.workspace_current("task", false).unwrap().0,
        Some(new_parent)
    );
    assert_eq!(archives(store.workspace_files().path()), before);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM workflow_events WHERE document->>'$.type'='workflow/joined'"
        ),
        0
    );
}
