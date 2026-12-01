use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request as HttpRequest,
    http::{HeaderValue, StatusCode, header},
    response::Response as HttpResponse,
};
use elysian_panel::harness::model::{
    Capabilities, CompletionClient, Image, Message, Profile, Progress, Request, ResolvedProfile,
    Tool, ToolCall,
};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const FIXTURE_KEY: &str = "fixture-provider-key";

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Fixture {
    name: String,
    format: String,
    provider: String,
    choice: String,
    reasoning: String,
    history: bool,
    omit_result: bool,
    progress: String,
    stream: bool,
    base_v1: bool,
    retry_after: String,
    status: Option<u16>,
    body: String,
    expected: String,
}

fn request(fixture: &Fixture) -> Request {
    let mut messages = vec![
        Message {
            role: "system".into(),
            content: "系统".into(),
            ..Default::default()
        },
        Message {
            role: "user".into(),
            content: "问题".into(),
            ..Default::default()
        },
    ];
    if fixture.history {
        messages[1].images.push(Image {
            mime_type: "image/jpeg".into(),
            data: vec![0, 1, 2],
        });
        messages.push(Message {
            role: "assistant".into(),
            tool_calls: vec![ToolCall {
                id: "old-call".into(),
                name: "lookup".into(),
                arguments: RawValue::from_string(r#"{"id":9007199254740993}"#.into()).unwrap(),
            }],
            ..Default::default()
        });
        if !fixture.omit_result {
            messages.push(Message {
                role: "tool".into(),
                tool_call_id: "old-call".into(),
                ..Default::default()
            });
            messages.push(Message {
                role: "user".into(),
                content: "继续".into(),
                ..Default::default()
            });
        }
    }
    Request {
        messages,
        tools: vec![Tool {
            name: "lookup".into(),
            description: "lookup fixture".into(),
            parameters: RawValue::from_string(
                r#"{"type":"object","properties":{"id":{"type":"integer"}}}"#.into(),
            )
            .unwrap(),
        }],
        reasoning_level: fixture.reasoning.clone(),
        max_tokens: 128,
        tool_choice: fixture.choice.clone(),
        continuous: false,
    }
}

fn profile(fixture: &Fixture, mut url: String) -> ResolvedProfile {
    if fixture.base_v1 {
        url.push_str("/v1");
    }
    let provider = if fixture.provider.is_empty() {
        "openai-compatible"
    } else {
        &fixture.provider
    };
    let mut levels = vec!["low".into(), "high".into()];
    if provider != "zhipu" {
        levels.push("disabled".into());
    }
    ResolvedProfile {
        profile: Profile {
            provider: provider.into(),
            api_format: fixture.format.clone(),
            base_url: url,
            model: "fixture-model".into(),
            context_tokens: 8192,
            output_tokens: 1024,
            active: true,
            capabilities: Capabilities {
                text: true,
                tools: true,
                image: true,
                source: "fixture".into(),
                reasoning_levels: levels,
                ..Default::default()
            },
            ..Default::default()
        },
        credential: FIXTURE_KEY.into(),
    }
}

#[tokio::test]
async fn model_completion_go_receipts() {
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../../compat/model-wire.json")).unwrap();
    let client = CompletionClient::default();
    let cancel = CancellationToken::new();
    let mut previous_correction = None;
    for fixture in fixtures {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let remote = Router::new().fallback({
            let observed = observed.clone();
            let use_anthropic = fixture.format == "anthropic-messages";
            let body = Arc::new(fixture.body.as_bytes().to_vec());
            let streaming = fixture.stream;
            let retry_after = (!fixture.retry_after.is_empty()).then(|| HeaderValue::from_str(&fixture.retry_after).unwrap());
            let status = StatusCode::from_u16(fixture.status.unwrap_or(200)).unwrap();
            move |request: HttpRequest| {
                let observed = observed.clone();
                let (parts, raw) = request.into_parts();
                let retry_after = retry_after.clone();
                let body = body.clone();
                async move {
                    let auth = if use_anthropic {
                        parts.headers.get("x-api-key").is_some_and(|value| value == FIXTURE_KEY)
                            && parts.headers.get("anthropic-version").is_some_and(|value| value == "2023-06-01")
                            && !parts.headers.contains_key(header::AUTHORIZATION)
                    } else {
                        parts.headers.get(header::AUTHORIZATION).is_some_and(|value| value == "Bearer fixture-provider-key")
                            && !parts.headers.contains_key("x-api-key") && !parts.headers.contains_key("anthropic-version")
                    };
                    assert!(auth);
                    let raw = to_bytes(raw, 16 * 1024 * 1024).await.unwrap();
                    let body_json: Box<RawValue> = serde_json::from_slice(&raw).unwrap();
                    observed.lock().unwrap().push(json!({"path":parts.uri.path(),"method":parts.method.as_str(),
                        "accept":parts.headers[header::ACCEPT].to_str().unwrap(),"contentType":parts.headers[header::CONTENT_TYPE].to_str().unwrap(),
                        "authorized":auth,"body":body_json}));
                    let mut response = HttpResponse::builder().status(status).header(header::CONTENT_TYPE,
                        if streaming { "text/event-stream; charset=utf-8" } else { "application/json" });
                    if let Some(value) = retry_after { response = response.header(header::RETRY_AFTER, value); }
                    if status == StatusCode::TEMPORARY_REDIRECT { response = response.header(header::LOCATION, "/unexpected-redirect"); }
                    let body = if streaming {
                        let fragments: Vec<_> = body.chunks(7).map(|chunk| Ok::<_, Infallible>(axum::body::Bytes::copy_from_slice(chunk))).collect();
                        Body::from_stream(stream::iter(fragments))
                    } else { Body::from(body.to_vec()) };
                    response.body(body).unwrap()
                }
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, remote).await.unwrap() });
        let model = profile(&fixture, format!("http://{address}"));
        let request = request(&fixture);
        let mut content = Vec::new();
        let mut reasoning = Vec::new();
        let mut emit_content = |value: &str| content.push(value.to_owned());
        let mut emit_reasoning = |value: &str| reasoning.push(value.to_owned());
        let progress = Progress {
            content: (!fixture.progress.is_empty()).then_some(&mut emit_content),
            reasoning: (fixture.progress == "both").then_some(&mut emit_reasoning),
        };
        let result = client.complete(&model, &request, progress, &cancel).await;
        let mut arguments = Vec::new();
        let (response, error) = match result {
            Ok(response) => {
                assert!(
                    fixture.expected.is_empty(),
                    "{} expected {}",
                    fixture.name,
                    fixture.expected
                );
                arguments.extend(
                    response
                        .tool_calls
                        .iter()
                        .map(|call| call.arguments.get().to_owned()),
                );
                (serde_json::to_value(response).unwrap(), Value::Null)
            }
            Err(error) => {
                assert_eq!(error.code, fixture.expected, "{}: {error}", fixture.name);
                if error.code == "model-tool-not-loaded" {
                    if let Some(previous) = &previous_correction {
                        assert_eq!(&error.correction_key, previous);
                    }
                    assert_eq!(error.correction_key.len(), 64);
                    previous_correction = Some(error.correction_key.clone());
                }
                (
                    Value::Null,
                    json!({"status":error.status,"code":error.code,"message":error.message,
                    "retryable":error.retryable,"retryAfter":error.retry_after_seconds,"correctionKey":error.correction_key}),
                )
            }
        };
        let requests = observed.lock().unwrap().clone();
        let calls_upstream = !matches!(
            fixture.expected.as_str(),
            "incomplete-tool-history" | "unsupported-reasoning-level"
        );
        assert_eq!(
            requests.len(),
            usize::from(calls_upstream),
            "{}",
            fixture.name
        );
        println!(
            "model-wire-receipt {} {}",
            fixture.name,
            json!({"requests":requests,"response":response,"error":error,"arguments":arguments,"reasoning":reasoning,"content":content})
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn cancellation_stops_an_incomplete_stream_after_display_progress() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(|| async {
        let first = axum::body::Bytes::from_static(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"pending\"}}]}\n\n",
        );
        let stream = stream::iter([Ok::<_, Infallible>(first)]).chain(stream::pending());
        HttpResponse::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap()
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let model = profile(
        &Fixture {
            format: "chat-completions".into(),
            ..Default::default()
        },
        format!("http://{address}"),
    );
    let request = request(&Fixture::default());
    let cancel = CancellationToken::new();
    let client = CompletionClient::default();
    let mut emitted = String::new();
    let mut emit = |value: &str| {
        emitted.push_str(value);
        cancel.cancel();
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.complete(
            &model,
            &request,
            Progress {
                content: Some(&mut emit),
                reasoning: None,
            },
            &cancel,
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.err().unwrap().code, "model-cancelled");
    assert_eq!(emitted, "pending");
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
