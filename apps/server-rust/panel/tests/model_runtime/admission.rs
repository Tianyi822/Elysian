use super::{AT, Fixture, SESSION, assert_replicated};
use elysian_panel::harness::{
    chat::Admission,
    model::{Capabilities, ProfileInput, Store},
    sessionstore::{ReadView, SessionStore, sqlite::SqliteStore},
    state::{MessageAttachment, Session, batch::BatchLimits, chat::Target},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn submit(
    store: &SqliteStore,
    profiles: &Store,
    target: Target<'_>,
    body: Value,
) -> Result<(Value, bool), &'static str> {
    let admission = Admission {
        store,
        profiles,
        limits: BatchLimits::default(),
    };
    let (request, duplicate) = admission
        .submit(
            target,
            serde_json::from_value(body).unwrap(),
            &CancellationToken::new(),
            |session, _, _, _| {
                Ok(serde_json::value::to_raw_value(&json!({
                   "environment":{"sessionId":session.id},
                   "recoveryPolicy":"evidence-recovery/v2","tools":[],"digest":"fixture"
                }))
                .unwrap())
            },
        )
        .map_err(|error| error.code)?;
    Ok((serde_json::from_str(request.run.get()).unwrap(), duplicate))
}

fn seed(fixture: &Fixture) -> (SqliteStore, Store, Connection) {
    let store = SqliteStore::open(&fixture.database()).unwrap();
    let profiles = Store::open(&fixture.0.join("models.json")).unwrap();
    let profile = profiles
        .create_profile(ProfileInput {
            provider: "openai-compatible".into(),
            api_format: "chat-completions".into(),
            base_url: "http://127.0.0.1:1".into(),
            model: "fixture".into(),
            active: true,
            context_tokens: 8192,
            output_tokens: 1024,
            credential: Some("fixture-key".into()),
            capabilities: Capabilities {
                text: true,
                tools: true,
                image: true,
                source: "fixture".into(),
                ..Default::default()
            },
        })
        .unwrap();
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                model_profile_id: profile.id.clone(),
                model_revision: 1,
                title: "fixture".into(),
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    (store, profiles, db)
}

fn current_message(store: &SqliteStore) -> Value {
    let page = store.session_messages(SESSION, 0, 20).unwrap();
    assert_eq!(page.items.len(), 1);
    serde_json::from_str(page.items[0].get()).unwrap()
}

#[tokio::test]
async fn admission_rechecks_the_environment_revision_after_resolving_the_snapshot() {
    let fixture = Fixture::new();
    let (store, profiles, db) = seed(&fixture);
    let write_environment = |revision| {
        db.execute(
            "INSERT INTO environments(session_id,revision,document) VALUES(?,?,?)",
            params![
                SESSION,
                revision,
                json!({
                    "sessionId":SESSION, "revision":revision, "tools":["platform_sample"],
                })
                .to_string()
            ],
        )
        .unwrap();
    };
    let admission = Admission {
        store: &store,
        profiles: &profiles,
        limits: BatchLimits::default(),
    };
    let submit = |update_during_resolve| {
        admission.submit(
            Target::Session(SESSION),
            serde_json::from_value(json!({"requestId":"pinned-environment","content":"检查内存"}))
                .unwrap(),
            &CancellationToken::new(),
            |_, _, _, environment| {
                let environment = environment.unwrap();
                let raw: Value = serde_json::from_str(environment.document.get()).unwrap();
                assert_eq!(raw["tools"], json!(["platform_sample"]));
                assert_eq!(raw["revision"], environment.revision);
                if update_during_resolve {
                    write_environment(2);
                }
                Ok(serde_json::value::to_raw_value(&json!({
                    "environment":environment.document,
                    "recoveryPolicy":"evidence-recovery/v2",
                    "digest":"fixture",
                }))
                .unwrap())
            },
        )
    };
    write_environment(1);
    assert_eq!(submit(true).unwrap_err().code, "revision-conflict");
    assert!(
        store
            .accepted_request("pinned-environment")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .session(SESSION)
            .unwrap()
            .unwrap()
            .active_run_id
            .is_empty()
    );
    let (accepted, duplicate) = submit(false).unwrap();
    assert!(!duplicate);
    let run: Value = serde_json::from_str(accepted.run.get()).unwrap();
    assert_eq!(run["snapshot"]["environment"]["revision"], 2);
}

#[tokio::test]
async fn admission_rolls_back_attachments_and_keeps_the_accepted_request_after_restart() {
    let fixture = Fixture::new();
    let (store, profiles, db) = seed(&fixture);
    db.execute(
        "INSERT INTO agent_attachments(id,mime_type,bytes,width,height,name,created_at,content)
        VALUES('image','image/png',1,1,1,'example.png',?,X'00')",
        [AT],
    )
    .unwrap();
    let target = Target::Session(SESSION);
    let mut body = json!({"requestId":"chat:1","content":"参数 <&>","permissionMode":"ask",
        "attachments":[{"id":"image"},{"id":"missing"}]});
    assert_eq!(
        submit(&store, &profiles, target, body.clone()),
        Err("attachment-invalid")
    );
    assert!(store.accepted_request("chat:1").unwrap().is_none());
    let owner: Option<String> = db
        .query_row(
            "SELECT session_id FROM agent_attachments WHERE id='image'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(owner.is_none());

    body["attachments"] = json!([{"id":"image"},{"id":"image"}]);
    let (run, duplicate) = submit(&store, &profiles, target, body.clone()).unwrap();
    assert!(!duplicate);
    assert_eq!(run["status"], "queued");
    assert_eq!(run["historySeq"], "0");
    assert_eq!(run["lastSeq"], "1");
    let id = run["id"].as_str().unwrap();
    let events = store.run_events(id, "", 20).unwrap();
    let event: Value = serde_json::from_str(events.items[0].get()).unwrap();
    assert_eq!(event["type"], "run/queued");
    let message = current_message(&store);
    assert_eq!(message["runId"], id);
    assert_eq!(message["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(message["runConfig"]["modelName"], "fixture");
    body.as_object_mut().unwrap().remove("permissionMode");
    body["attachments"] = json!([{"id":"image"}]);
    assert_eq!(
        submit(&store, &profiles, target, body.clone()).unwrap(),
        (run.clone(), true)
    );
    body["content"] = json!("changed");
    assert_eq!(
        submit(&store, &profiles, target, body.clone()),
        Err("request-conflict")
    );
    body["requestId"] = json!("chat:2");
    assert_eq!(submit(&store, &profiles, target, body), Err("session-busy"));
    let watermark = store.committed_watermark().unwrap();
    store
        .await_replicated(watermark, &CancellationToken::new())
        .await
        .unwrap();
    assert_replicated(&fixture.replica(), watermark);
    drop(db);
    drop(store);
    let reopened = SqliteStore::open(&fixture.database()).unwrap();
    assert_eq!(
        reopened.session(SESSION).unwrap().unwrap().active_run_id,
        id
    );
    assert_eq!(current_message(&reopened), message);
}

#[test]
fn edit_keeps_prior_facts_and_continuation_checks_unresolved_operations() {
    let fixture = Fixture::new();
    let (store, profiles, db) = seed(&fixture);
    let (first, _) = submit(
        &store,
        &profiles,
        Target::Session(SESSION),
        json!({"requestId":"first","content":"original"}),
    )
    .unwrap();
    let task = first["taskId"].as_str().unwrap();
    let first_id = first["id"].as_str().unwrap();
    let first_message = current_message(&store);
    let finish = |id: &str| {
        db.execute("UPDATE runs SET state='failed',document=json_set(document,'$.status','failed','$.plan',json(?1)) WHERE id=?2",
            params![r#"{"revision":2,"steps":[{"id":"1","title":"check","status":"in_progress"}]}"#, id],
        ).unwrap();
        let mut session = store.session(SESSION).unwrap().unwrap();
        session.active_run_id.clear();
        store
            .update(&CancellationToken::new(), &mut |tx| {
                tx.save_session(&session)
            })
            .unwrap();
    };
    finish(first_id);
    let (edited, _) = submit(
        &store,
        &profiles,
        Target::Task(task),
        json!({
            "requestId":"edit","content":"revised","replaceMessageId":first_message["id"]
        }),
    )
    .unwrap();
    let edited_id = edited["id"].as_str().unwrap();
    assert_eq!(edited["runNumber"], 2);
    assert_eq!(edited["initialMemoryRevision"], 1);
    assert_eq!(edited["historySeq"], "1");
    let prior: Value = serde_json::from_str(store.run(first_id).unwrap().unwrap().get()).unwrap();
    assert_eq!(prior["supersededByRunId"], edited_id);
    assert_eq!(
        current_message(&store)["replacesMessageId"],
        first_message["id"]
    );
    let task_doc: Value = serde_json::from_str(store.task(task).unwrap().unwrap().get()).unwrap();
    assert_eq!(task_doc["goal"], "revised");
    finish(edited_id);
    db.execute(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
        VALUES('pending',?,'model',0,'unknown','{}')",
        [edited_id],
    )
    .unwrap();
    let retry = json!({"requestId":"retry","content":"resume","continueFromRunId":edited_id});
    let continuation = || {
        let task: Value = serde_json::from_str(store.task_details(task).unwrap().get()).unwrap();
        let direct = store.run_with_task(edited_id).unwrap().unwrap();
        let direct: Value = serde_json::from_str(direct.get()).unwrap();
        assert_eq!(direct["continuation"], task["latestRun"]["continuation"]);
        task["latestRun"]["continuation"].clone()
    };
    assert_eq!(continuation()["sourceRunId"], edited_id);
    assert_eq!(continuation()["allowed"], false);
    assert_eq!(
        continuation()["blockedReason"],
        "存在结果未知或尚未释放的操作，请先核实实际状态"
    );
    assert_eq!(
        submit(&store, &profiles, Target::Task(task), retry.clone()),
        Err("continuation-blocked")
    );
    db.execute(
        "UPDATE operations SET state='reconciled' WHERE id='pending'",
        [],
    )
    .unwrap();
    assert_eq!(
        continuation(),
        json!({"sourceRunId":edited_id,"allowed":true})
    );
    let (resumed, _) = submit(&store, &profiles, Target::Task(task), retry).unwrap();
    assert_eq!(resumed["runNumber"], 3);
    assert_eq!(resumed["plan"]["sourceRunId"], edited_id);
    assert_eq!(resumed["plan"]["steps"][0]["status"], "pending");
}

#[tokio::test]
#[ignore = "requires a session and a pinned profile written by the frozen Go baseline"]
async fn frozen_go_chat_admission_interop() {
    let path = std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap();
    let profile_path = std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_PROFILES").unwrap();
    let store = SqliteStore::open(path.as_ref()).unwrap();
    let profiles = Store::open(profile_path.as_ref()).unwrap();
    let target = Target::Session(SESSION);
    let go_image = store.attachment("go-image").unwrap().unwrap();
    assert_eq!(go_image.mime_type, "image/png");
    assert_eq!(go_image.content, b"\x89PNG\r\n\x1a\n");
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_attachment(
                &MessageAttachment {
                    id: "rust-image".into(),
                    name: "rust.jpg".into(),
                    mime_type: "image/jpeg".into(),
                    bytes: 3,
                    width: 1,
                    height: 1,
                },
                AT,
                b"\xff\xd8\xff",
            )
        })
        .unwrap();
    let body = json!({"requestId":"rust:chat","content":"<fixture>","permissionMode":"ask",
        "attachments":[{"id":"go-image"}]});
    let (run, repeat) = submit(&store, &profiles, target, body.clone()).unwrap();
    assert!(!repeat);
    assert_eq!(
        submit(&store, &profiles, target, body).unwrap(),
        (run, true)
    );
    let watermark = store.committed_watermark().unwrap();
    store
        .await_replicated(watermark, &CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a waiting user-input record written by the frozen Go baseline"]
async fn frozen_go_chat_control_interop() {
    let path = std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap();
    let id = std::env::var("ELYSIAN_TEST_CHAT_RUN").unwrap();
    let store = SqliteStore::open(path.as_ref()).unwrap();
    let cancel = CancellationToken::new();
    let input = serde_json::from_value(json!({
        "requestId":"rust:answer","answers":{"choice":{"optionId":"yes"}}
    }))
    .unwrap();
    let receipt = store
        .update(&cancel, &mut |tx| {
            let accepted = tx.answer_chat(&id, "go-chat-question", &input, AT)?;
            let response: Value = serde_json::from_str(accepted.run.get())?;
            assert_eq!(response["status"], "queued");
            let dup = tx.answer_chat(&id, "go-chat-question", &input, AT)?;
            assert_eq!(accepted.user_input.get(), dup.user_input.get());
            tx.cancel_chat(&id, AT)
        })
        .unwrap();
    store
        .await_replicated(receipt.watermark, &cancel)
        .await
        .unwrap();
}
