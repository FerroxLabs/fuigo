use super::*;
use crate::{SamplerConfig, SamplingClient};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use fuigo_sampling_types::{CreateResponseWrapper, rs};
use futures_util::StreamExt;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Debug)]
struct Resolver {
    endpoint: String,
    calls: AtomicUsize,
    expired: bool,
    fresh: Option<Arc<AtomicBool>>,
}
impl SubscriptionResolver for Resolver {
    fn resolve(&self) -> BoxFuture<'_, Result<SubscriptionBearer>> {
        Box::pin(async move {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(SubscriptionBearer::new(
                format!("fake-token-{n}"),
                "account-a".into(),
                if self.expired { 0 } else { u64::MAX },
            )
            .with_fresh_sign_in(self.fresh.clone()))
        })
    }
    fn test_endpoint(&self) -> Option<String> {
        Some(self.endpoint.clone())
    }
}
type Capture = Arc<Mutex<Vec<(HeaderMap, serde_json::Value)>>>;
struct Server {
    endpoint: String,
    received: Capture,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(redirect: Option<String>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let received: Capture = Arc::new(Mutex::new(Vec::new()));
    let app=Router::new().route("/responses",post(move |State(received):State<Capture>,headers:HeaderMap,axum::Json(body):axum::Json<serde_json::Value>|{
        let redirect=redirect.clone();
        async move {
            let n={let mut r=received.lock().unwrap();r.push((headers,body));r.len()};
            if let Some(url)=redirect {return (StatusCode::TEMPORARY_REDIRECT,[("location",url)],"fake-secret-never-echo").into_response();}
            let output=if n==1 {serde_json::json!([{"type":"function_call","id":"fc1","call_id":"call1","name":"echo","arguments":"{\"text\":\"hello\"}","status":"completed"}])} else {serde_json::json!([{"type":"message","id":"msg2","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello","annotations":[]}]}])};
            let event=serde_json::json!({"type":"response.completed","sequence_number":1,"response":{"id":format!("r{n}"),"object":"response","created_at":0,"model":"fixture-model","status":"completed","output":output}});
            ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n")).into_response()
        }
    })).with_state(received.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        endpoint,
        received,
        task,
    }
}
fn resolver(server: &Server) -> Arc<Resolver> {
    Arc::new(Resolver {
        endpoint: server.endpoint.clone(),
        calls: AtomicUsize::new(0),
        expired: false,
        fresh: None,
    })
}
fn config(kind: SubscriptionKind, resolver: Arc<Resolver>) -> SamplerConfig {
    SamplerConfig {
        subscription: Some(kind),
        subscription_resolver: Some(resolver),
        base_url: kind.base_url().into(),
        model: "fixture-model".into(),
        api_backend: fuigo_sampling_types::ApiBackend::Responses,
        api_key: Some("paid-key-must-not-send".into()),
        extra_headers: indexmap::IndexMap::from([("x-api-key".into(), "other-secret".into())]),
        ..Default::default()
    }
}
fn request(input: serde_json::Value) -> CreateResponseWrapper {
    CreateResponseWrapper::new(serde_json::from_value(serde_json::json!({"model":"fixture-model","input":input,"temperature":0.5,"max_output_tokens":50,"instructions":"Follow this fixture instruction.","tools":[{"type":"function","name":"echo","description":"echo text","parameters":{"type":"object","properties":{"text":{"type":"string"}}}}]})).unwrap())
}

#[tokio::test]
async fn subscription_two_turn_tool_continuation_refreshes_and_preserves_reasoning() {
    for kind in [
        SubscriptionKind::Chatgpt,
        SubscriptionKind::Xai,
        SubscriptionKind::Plan,
    ] {
        let server = server(None).await;
        let resolver = resolver(&server);
        let client = SamplingClient::new(config(kind, resolver.clone())).unwrap();
        let (mut events, _, _) = client
            .create_response_stream(request(
                serde_json::json!([{"role":"user","content":"echo hello"}]),
            ))
            .await
            .unwrap();
        let rs::ResponseStreamEvent::ResponseCompleted(completed) =
            events.next().await.unwrap().unwrap()
        else {
            panic!("completion expected")
        };
        let mut history = vec![
            serde_json::json!({"type":"reasoning","id":"reason1","summary":[],"encrypted_content":"opaque-reasoning"}),
        ];
        history.extend(
            completed
                .response
                .output
                .iter()
                .map(|v| serde_json::to_value(v).unwrap()),
        );
        history.push(
            serde_json::json!({"type":"function_call_output","call_id":"call1","output":"hello"}),
        );
        let (mut events, _, _) = client
            .create_response_stream(request(history.into()))
            .await
            .unwrap();
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            rs::ResponseStreamEvent::ResponseCompleted(_)
        ));
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
        let received = server.received.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(client.subscription_kind(), Some(kind));
        for (index, (headers, body)) in received.iter().enumerate() {
            assert!(headers["authorization"] == format!("Bearer fake-token-{}", index + 1));
            assert!(!headers.contains_key("x-api-key"));
            assert!(!headers.contains_key("x-fuigo-conv-id"));
            assert_eq!(
                headers
                    .get("chatgpt-account-id")
                    .and_then(|v| v.to_str().ok()),
                if kind == SubscriptionKind::Chatgpt {
                    Some("account-a")
                } else {
                    None
                }
            );
            if kind == SubscriptionKind::Chatgpt {
                assert!(body.get("temperature").is_none());
                assert!(body.get("max_output_tokens").is_none());
                assert_eq!(body["instructions"], "Follow this fixture instruction.");
                assert_eq!(body["store"], false);
            }
        }
        assert_eq!(
            received[1].1["input"][0]["encrypted_content"],
            "opaque-reasoning"
        );
        assert_eq!(received[1].1["input"][1]["call_id"], "call1");
        assert_eq!(received[1].1["input"][2]["call_id"], "call1");
        if kind == SubscriptionKind::Plan {
            assert_eq!(received[0].1["tools"][0]["type"], "namespace");
            assert_eq!(received[0].1["tools"][0]["tools"][0]["name"], "echo");
            assert_eq!(received[1].1["input"][1]["namespace"], "fuigo");
            assert_eq!(received[1].1["input"][1]["name"], "echo");
        }
    }
}
#[tokio::test]
async fn subscription_nonstream_chatgpt_collects_stream_completion() {
    let server = server(None).await;
    let client = SamplingClient::new(config(SubscriptionKind::Chatgpt, resolver(&server))).unwrap();
    assert_eq!(
        client
            .create_response(request("hello".into()))
            .await
            .unwrap()
            .id,
        "r1"
    );
}
#[tokio::test]
async fn subscription_redirect_is_not_followed_and_error_body_is_redacted() {
    let attacker = server(None).await;
    let server = server(Some(attacker.endpoint.clone())).await;
    let client = SamplingClient::new(config(SubscriptionKind::Xai, resolver(&server))).unwrap();
    let error = client
        .create_response_stream(request("hello".into()))
        .await
        .err()
        .unwrap();
    assert!(!format!("{error:?} {error}").contains("fake-secret"));
    assert!(attacker.received.lock().unwrap().is_empty());
    assert_eq!(server.received.lock().unwrap().len(), 1);
}
/// P70b: the subscription transport stamps its own bearer after the shared dispatch path, so it records what it
/// sent itself; the display and log sinks then replace that token if an upstream echoes it.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the registry lock serializes this test with the ones that reset it
async fn subscription_records_the_bearer_it_sent_for_the_sink_scrub() {
    let _g = crate::sent_credentials::TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    fuigo_secrets::sent_credentials::clear_for_tests();
    let server = server(None).await;
    let client = SamplingClient::new(config(SubscriptionKind::Xai, resolver(&server))).unwrap();
    let _stream = client
        .create_response_stream(request("hello".into()))
        .await
        .unwrap();
    assert_eq!(server.received.lock().unwrap().len(), 1);
    assert_eq!(
        fuigo_secrets::sent_credentials::scrub("echo fake-token-1"),
        "echo <redacted>"
    );
    fuigo_secrets::sent_credentials::clear_for_tests();
}
#[tokio::test]
async fn subscription_wrong_host_expired_and_deserialized_configs_fail_closed() {
    let server = server(None).await;
    let resolver = resolver(&server);
    let mut plan = config(SubscriptionKind::Plan, resolver.clone());
    plan.base_url = SubscriptionKind::Chatgpt.base_url().into();
    assert!(
        SamplingClient::new(plan)
            .unwrap()
            .create_response_stream(request("hello".into()))
            .await
            .is_err()
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    let mut wrong = config(SubscriptionKind::Chatgpt, resolver.clone());
    wrong.base_url = "https://api.fluxrouter.ai/v1".into();
    assert!(
        SamplingClient::new(wrong)
            .unwrap()
            .create_response_stream(request("hello".into()))
            .await
            .is_err()
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    let expired = Arc::new(Resolver {
        endpoint: server.endpoint.clone(),
        calls: AtomicUsize::new(0),
        expired: true,
        fresh: None,
    });
    assert!(
        SamplingClient::new(config(SubscriptionKind::Xai, expired))
            .unwrap()
            .create_response_stream(request("hello".into()))
            .await
            .is_err()
    );
    let saved = serde_json::to_value(config(SubscriptionKind::Xai, resolver)).unwrap();
    let revived = serde_json::from_value(saved).unwrap();
    assert!(
        SamplingClient::new(revived)
            .unwrap()
            .create_response_stream(request("hello".into()))
            .await
            .is_err()
    );
    assert!(server.received.lock().unwrap().is_empty());
}
#[derive(Debug)]
struct Waiting;
impl SubscriptionResolver for Waiting {
    fn resolve(&self) -> BoxFuture<'_, Result<SubscriptionBearer>> {
        Box::pin(std::future::pending())
    }
}
#[tokio::test]
async fn subscription_cancel_before_auth_never_dispatches() {
    let mut cfg = SamplerConfig {
        subscription: Some(SubscriptionKind::Xai),
        base_url: SubscriptionKind::Xai.base_url().into(),
        ..Default::default()
    };
    cfg.subscription_resolver = Some(Arc::new(Waiting));
    let client = SamplingClient::new(cfg).unwrap();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(10),
            client.create_response_stream(request("hello".into()))
        )
        .await
        .is_err()
    );
}

#[test]
fn subscription_chatgpt_maps_system_to_developer_without_losing_content() {
    let original = serde_json::json!({"model":"fixture-model","instructions":"original instructions","input":[{"type":"message","role":"system","content":[{"type":"input_text","text":"preserve system policy"}]},{"role":"user","content":"hello"}]});
    let mut chatgpt = original.clone();
    adapt_body(SubscriptionKind::Chatgpt, &mut chatgpt).unwrap();
    assert_eq!(chatgpt["input"][0]["role"], "developer");
    assert_eq!(
        chatgpt["input"][0]["content"],
        original["input"][0]["content"]
    );
    assert_eq!(chatgpt["instructions"], original["instructions"]);
    let mut xai = original.clone();
    adapt_body(SubscriptionKind::Xai, &mut xai).unwrap();
    assert_eq!(xai, original);
}

#[test]
fn plan_form_groups_own_tools_and_names_the_group_on_past_calls() {
    let read =
        serde_json::json!({"type":"function","name":"read_file","parameters":{"type":"object"}});
    let patch = serde_json::json!({"type":"custom","name":"apply_patch"});
    let search = serde_json::json!({"type":"web_search"});
    let mut body = serde_json::json!({
        "model": "fixture-model", "temperature": 0.5, "max_output_tokens": 9, "metadata": {}, "user": "u",
        "tools": [read, search, patch],
        "input": [
            {"type":"message","role":"system","content":"policy"},
            {"type":"function_call","call_id":"c1","name":"read_file","arguments":"{}"},
            {"type":"function_call_output","call_id":"c1","output":"text"},
            {"type":"custom_tool_call","call_id":"c2","name":"apply_patch","input":"x"},
        ],
    });
    adapt_body(SubscriptionKind::Chatgpt, &mut body).unwrap();
    group_tools_for_plan(&mut body);
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "namespace");
    assert_eq!(tools[0]["tools"], serde_json::json!([read, patch]));
    assert_eq!(tools[1], search);
    assert_eq!(body["input"][0]["role"], "developer");
    assert_eq!(body["input"][1]["namespace"], tools[0]["name"]);
    assert_eq!(body["input"][1]["name"], "read_file");
    assert!(body["input"][2].get("namespace").is_none());
    assert_eq!(body["input"][3]["namespace"], tools[0]["name"]);
    for refused in ["temperature", "max_output_tokens", "metadata", "user"] {
        assert!(body.get(refused).is_none(), "{refused}");
    }

    // Without tools nothing is added; an empty group is not a tool.
    let mut bare = serde_json::json!({"tools": [], "input": []});
    group_tools_for_plan(&mut bare);
    assert_eq!(bare, serde_json::json!({"tools": [], "input": []}));

    // A call that comes back with the group's name is still read as a call of the plain tool.
    let done: rs::ResponseStreamEvent = serde_json::from_value(serde_json::json!({
        "type":"response.output_item.done","sequence_number":1,"output_index":0,
        "item":{"type":"function_call","id":"fc","call_id":"c3","name":"read_file","namespace":"fuigo","arguments":"{}","status":"completed"}
    }))
    .unwrap();
    assert!(
        matches!(done, rs::ResponseStreamEvent::ResponseOutputItemDone(e)
            if matches!(&e.item, rs::OutputItem::FunctionCall(c) if c.name == "read_file"))
    );
}

#[test]
fn subscription_codex_restores_streamed_output_without_replacing_terminal_output() {
    let item = serde_json::json!({"type":"function_call","id":"fc-1","call_id":"call-1","name":"read_file","arguments":"{}","status":"completed"});
    let mut done:rs::ResponseStreamEvent=serde_json::from_value(serde_json::json!({"type":"response.output_item.done","sequence_number":1,"output_index":0,"item":item.clone()})).unwrap();
    let terminal = |output: serde_json::Value| -> rs::ResponseStreamEvent {
        serde_json::from_value(serde_json::json!({"type":"response.completed","sequence_number":2,"response":{"id":"r1","object":"response","created_at":0,"model":"fixture-model","status":"completed","output":output}})).unwrap()
    };
    let mut accumulator = CodexOutput::default();
    accumulator.observe(&mut done);
    let mut completed = terminal(serde_json::json!([]));
    accumulator.observe(&mut completed);
    let rs::ResponseStreamEvent::ResponseCompleted(completed) = completed else {
        panic!("completed")
    };
    assert_eq!(
        serde_json::to_value(&completed.response.output[0]).unwrap()["call_id"],
        "call-1"
    );
    accumulator.observe(&mut done);
    let mut authoritative = item.clone();
    authoritative["call_id"] = "terminal-call".into();
    let mut completed = terminal(serde_json::json!([authoritative]));
    accumulator.observe(&mut completed);
    let rs::ResponseStreamEvent::ResponseCompleted(completed) = completed else {
        panic!("completed")
    };
    assert_eq!(
        serde_json::to_value(&completed.response.output[0]).unwrap()["call_id"],
        "terminal-call"
    );
}

#[tokio::test]
async fn subscription_codex_empty_terminal_output_reaches_real_stream_transform() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let app=Router::new().route("/responses",post(||async {
        let done=serde_json::json!({"type":"response.output_item.done","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"call1","name":"read_file","arguments":"{}","status":"completed"}});
        let terminal=serde_json::json!({"type":"response.completed","sequence_number":2,"response":{"id":"r1","object":"response","created_at":0,"model":"fixture-model","status":"completed","output":[]}});
        ([("content-type","text/event-stream")],format!("data: {done}\n\ndata: {terminal}\n\n"))
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let resolver = Arc::new(Resolver {
        endpoint,
        calls: AtomicUsize::new(0),
        expired: false,
        fresh: None,
    });
    let client = SamplingClient::new(config(SubscriptionKind::Chatgpt, resolver)).unwrap();
    let response = client
        .create_response(request("hello".into()))
        .await
        .unwrap();
    assert_eq!(response.output.len(), 1);
    assert_eq!(
        serde_json::to_value(&response.output[0]).unwrap()["call_id"],
        "call1"
    );
    server.abort();
    let _ = server.await;
}

#[test]
fn subscription_switch_filters_foreign_reasoning_but_preserves_history_and_tool_ids() {
    use fuigo_sampling_types::{AssistantItem, ConversationItem, ConversationRequest, ToolCall};
    let reasoning = |id: &str| {
        ConversationItem::Reasoning(rs::ReasoningItem {
            id: id.into(),
            summary: vec![],
            content: None,
            encrypted_content: Some(format!("{id}-opaque")),
            status: None,
        })
    };
    let assistant = |model: &str, call: &str| {
        ConversationItem::Assistant(AssistantItem {
            content: "visible answer".into(),
            tool_calls: vec![ToolCall {
                id: call.into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
            model_id: Some(model.into()),
            model_fingerprint: None,
            reasoning_effort: None,
            output_order: None,
        })
    };
    let original = vec![
        ConversationItem::user("task"),
        reasoning("chatgpt"),
        assistant("gpt-6-astra", "call-chatgpt"),
        ConversationItem::tool_result("call-chatgpt", "first result"),
        reasoning("grok"),
        assistant("grok-4.6", "call-grok"),
        ConversationItem::tool_result("call-grok", "second result"),
        ConversationItem::user("continue"),
    ];
    for (model, reason_id) in [("gpt-6-astra", "chatgpt"), ("grok-4.6", "grok")] {
        let mut filtered = original.clone();
        retain_reasoning_for_model(&mut filtered, model);
        let reasoning_items = filtered
            .iter()
            .filter_map(|item| {
                if let ConversationItem::Reasoning(r) = item {
                    Some(r)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning_items.len(), 1);
        assert_eq!(reasoning_items[0].id, reason_id);
        assert_eq!(
            reasoning_items[0].encrypted_content.as_deref(),
            Some(format!("{reason_id}-opaque").as_str())
        );
        let visible = |items: &Vec<ConversationItem>| {
            serde_json::to_value(
                items
                    .iter()
                    .filter(|item| !matches!(item, ConversationItem::Reasoning(_)))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        assert_eq!(visible(&original), visible(&filtered));
        let request: rs::CreateResponse = (&ConversationRequest::from_items(filtered)).into();
        let body = serde_json::to_value(request).unwrap();
        let inputs = body["input"].as_array().unwrap();
        for call in ["call-chatgpt", "call-grok"] {
            assert_eq!(
                inputs
                    .iter()
                    .filter(
                        |item| item.get("call_id").and_then(serde_json::Value::as_str)
                            == Some(call)
                    )
                    .count(),
                2
            );
        }
    }
    assert_eq!(
        original
            .iter()
            .filter(|item| matches!(item, ConversationItem::Reasoning(_)))
            .count(),
        2,
        "stored/source history remains untouched"
    );
}

// --- P16: subscription error classification -----------------------------------------------
// `classify` used to answer every non-2xx with one fixed string and `should_retry: Some(false)`,
// the shared retry veto (`SamplingError::is_retry_vetoed`). A subscription user lost the turn on
// a transient 503 that an API-key user on the identical status retried. These cover the four
// losses in that struct literal: the veto, `Retry-After`, `error_code`, and the unread body.

/// One fixed non-2xx answer, with chosen headers and body, on the same `/responses` route.
async fn error_server(
    status: StatusCode,
    extra_headers: Vec<(&'static str, &'static str)>,
    body: String,
) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let received: Capture = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/responses",
            post(
                move |State(received): State<Capture>, headers: HeaderMap, sent: String| {
                    let extra_headers = extra_headers.clone();
                    let body = body.clone();
                    async move {
                        received.lock().unwrap().push((
                            headers,
                            serde_json::from_str(&sent).unwrap_or(serde_json::Value::Null),
                        ));
                        let mut response = (status, body).into_response();
                        for (name, value) in extra_headers {
                            response.headers_mut().insert(
                                axum::http::HeaderName::from_static(name),
                                axum::http::HeaderValue::from_static(value),
                            );
                        }
                        response
                    }
                },
            ),
        )
        .with_state(received.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        endpoint,
        received,
        task,
    }
}

async fn subscription_error(kind: SubscriptionKind, server: &Server) -> SamplingError {
    SamplingClient::new(config(kind, resolver(server)))
        .unwrap()
        .create_response_stream(request("hello".into()))
        .await
        .err()
        .expect("a non-2xx subscription response must produce an error")
}

#[tokio::test]
async fn only_an_explicit_chatgpt_code_closes_the_route() {
    for body in [
        r#"{"error":{"code":"invalid_client","message":"ignored"}}"#,
        r#"{"code":"invalid_client","error":"ignored"}"#,
    ] {
        let server = error_server(StatusCode::FORBIDDEN, vec![], body.into()).await;
        let err = subscription_error(SubscriptionKind::Chatgpt, &server).await;
        assert!(matches!(err, SamplingError::ChatgptRouteClosed(Some(403))));
        assert!(!err.to_string().contains("ignored"));
        assert!(!err.is_retryable());
        assert!(matches!(
            crate::retry::classify_error(&err, 0, 3, 2),
            crate::retry::RetryDecision::Fatal(SamplingError::ChatgptRouteClosed(Some(403)))
        ));
        let other = subscription_error(SubscriptionKind::Xai, &server).await;
        assert!(matches!(other, SamplingError::Api { .. }));
        assert_eq!(server.received.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn ordinary_chatgpt_denials_keep_the_provider_detail_and_advice() {
    for (status, body, detail) in [
        (401, "", "Request failed (HTTP 401)."),
        (403, "", "Request failed (HTTP 403)."),
        (
            403,
            r#"{"error":{"message":"user not eligible"}}"#,
            "user not eligible",
        ),
        (
            401,
            r#"{"error":{"code":"invalid_grant","message":"expired"}}"#,
            "expired",
        ),
        (
            401,
            r#"{"error":{"message":"invalid_client"}}"#,
            "invalid_client",
        ),
        (
            403,
            r#"{"error":{"type":"invalid_client","message":"denied"}}"#,
            "invalid_client: denied",
        ),
        (
            403,
            r#"{"error":{"code":"invalid_client ","message":"limited"}}"#,
            "limited",
        ),
        (
            429,
            r#"{"error":{"code":"invalid_client","message":"limit"}}"#,
            "limit",
        ),
        (
            429,
            r#"{"error":{"code":"rate_limit_exceeded","message":"limit"}}"#,
            "limit",
        ),
    ] {
        let server = error_server(StatusCode::from_u16(status).unwrap(), vec![], body.into()).await;
        let err = subscription_error(SubscriptionKind::Chatgpt, &server).await;
        assert_eq!(err.is_retryable(), status == 429);
        assert_eq!(err.is_auth_error(), status == 401);
        let SamplingError::Api { message, .. } = err else {
            panic!("ordinary refusal")
        };
        assert_eq!(
            message,
            format!(
                "{detail} Check login, model access and subscription limits. No API-key fallback was attempted."
            )
        );
    }
}

#[tokio::test]
async fn fresh_chatgpt_hint_lasts_until_a_completed_response() {
    let fresh = Arc::new(AtomicBool::new(true));
    let client = |kind, server: &Server| {
        let mut r = resolver(server);
        Arc::get_mut(&mut r).unwrap().fresh = Some(fresh.clone());
        SamplingClient::new(config(kind, r)).unwrap()
    };
    let chat = SubscriptionKind::Chatgpt;
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let denied = error_server(status, vec![], String::new()).await;
        let err = client(chat, &denied)
            .create_response(request("hello".into()))
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, SamplingError::ChatgptSignInRefused(Some(s)) if s == status.as_u16())
        );
        assert!(!err.to_string().contains("sign in again"));
        let other = client(SubscriptionKind::Xai, &denied)
            .create_response_stream(request("hello".into()))
            .await
            .err()
            .unwrap();
        assert!(matches!(other, SamplingError::Api { .. }));
    }
    let explicit = error_server(
        StatusCode::UNAUTHORIZED,
        vec![],
        r#"{"error":{"code":"invalid_client"}}"#.into(),
    )
    .await;
    assert!(matches!(
        client(chat, &explicit)
            .create_response(request("hello".into()))
            .await,
        Err(SamplingError::ChatgptRouteClosed(Some(401)))
    ));
    for event in [
        r#"{"type":"response.failed","response":{"error":{"code":"invalid_client"}}}"#,
        r#"{"type":"error","code":"invalid_client","message":"ignored"}"#,
    ] {
        let failed = error_server(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            format!("data: {event}\n\n"),
        )
        .await;
        assert!(matches!(
            client(chat, &failed)
                .create_response(request("hello".into()))
                .await,
            Err(SamplingError::ChatgptRouteClosed(None))
        ));
        assert!(fresh.load(Ordering::Relaxed));
    }
    let success = server(None).await;
    client(chat, &success)
        .create_response(request("hello".into()))
        .await
        .unwrap();
    let denied = error_server(StatusCode::UNAUTHORIZED, vec![], String::new()).await;
    assert!(matches!(
        client(chat, &denied)
            .create_response(request("hello".into()))
            .await,
        Err(SamplingError::Api { .. })
    ));
}

/// A transient 5xx is the case the hardcoded veto broke: it is safe to retry because `classify`
/// only ever inspects a response HEAD, so a non-2xx status line means the provider refused
/// before producing any completion. That is NOT P14's ambiguous exchange (a read that failed
/// after a 2xx, where the reply may exist and be lost) — nothing here can reach a 2xx body.
#[tokio::test]
async fn subscription_transient_5xx_retries_and_keeps_the_providers_explanation() {
    let server = error_server(
        StatusCode::SERVICE_UNAVAILABLE,
        vec![],
        r#"{"error":{"message":"Upstream is warming up; try again shortly.","type":"server_error"}}"#
            .to_string(),
    )
    .await;
    let err = subscription_error(SubscriptionKind::Xai, &server).await;
    err.assert_boundary_classified();
    let SamplingError::Api {
        status,
        message,
        should_retry,
        ..
    } = &err
    else {
        panic!("expected SamplingError::Api, got {err:?}");
    };
    assert_eq!(status.as_u16(), 503);
    assert_eq!(
        *should_retry, None,
        "the provider sent no x-should-retry; a hardcoded Some(false) is the defect"
    );
    assert!(!err.is_retry_vetoed(), "a transient 5xx must not be vetoed");
    assert!(err.is_retryable());
    assert!(
        message.contains("Upstream is warming up"),
        "the provider's own explanation must survive: {message}"
    );
    assert!(
        message.contains("No API-key fallback was attempted"),
        "Fuigo's advice is an addition, not a substitution: {message}"
    );
    assert!(
        matches!(
            crate::retry::classify_error(&err, 0, 3, 2),
            crate::retry::RetryDecision::Retry { .. }
                | crate::retry::RetryDecision::RetryWithClientRebuild { .. }
        ),
        "a transient subscription 5xx must retry, exactly as it does for an API key"
    );
}

/// The existing multi-vendor header parser (`client::extract_retry_after`) now feeds this path,
/// so the provider's stated wait and machine-readable code reach the retry loop and the user.
#[tokio::test]
async fn subscription_429_carries_the_providers_retry_after_and_error_code() {
    let server = error_server(
        StatusCode::TOO_MANY_REQUESTS,
        vec![("retry-after", "7")],
        r#"{"error":{"message":"Rate limit reached; it resets in 7 seconds.","type":"rate_limit_exceeded","code":"rate_limit_exceeded"}}"#.to_string(),
    )
    .await;
    let err = subscription_error(SubscriptionKind::Chatgpt, &server).await;
    err.assert_boundary_classified();
    assert_eq!(
        err.retry_after(),
        Some(7),
        "Retry-After must not be dropped"
    );
    assert!(err.is_rate_limited());
    let SamplingError::Api {
        error_code,
        message,
        ..
    } = &err
    else {
        panic!("expected SamplingError::Api, got {err:?}");
    };
    assert_eq!(
        error_code.as_ref().map(|code| code.as_str()),
        Some("rate_limit_exceeded")
    );
    assert!(message.contains("resets in 7 seconds"), "{message}");
    assert!(matches!(
        crate::retry::classify_error(&err, 0, 3, 2),
        crate::retry::RetryDecision::RetryWithBackoff { backoff, is_rate_limited: true }
            if backoff == std::time::Duration::from_secs(7)
    ));
}

/// An expired subscription must stay fatal. Nothing about dropping the veto may make a 401
/// retryable: `is_auth_error` short-circuits `classify_error` before any retry arm.
#[tokio::test]
async fn subscription_401_stays_fatal() {
    let server = error_server(
        StatusCode::UNAUTHORIZED,
        vec![],
        r#"{"error":{"message":"Your subscription session has expired.","type":"invalid_request_error"}}"#.to_string(),
    )
    .await;
    let err = subscription_error(SubscriptionKind::Chatgpt, &server).await;
    err.assert_boundary_classified();
    assert!(err.is_auth_error());
    assert!(!err.is_retryable());
    assert!(matches!(
        crate::retry::classify_error(&err, 0, 3, 2),
        crate::retry::RetryDecision::EmitToSession(_)
    ));
}

/// The body is read bounded and only ever surfaces through `user_facing_api_error_message`,
/// which yields status copy for anything that is not a structured JSON envelope. A body past
/// the cap is truncated, so it stops parsing and cannot reach the user or a log.
#[tokio::test]
async fn subscription_oversized_error_body_is_truncated_and_never_echoed() {
    let body = format!(
        r#"{{"error":{{"message":"marker-must-not-echo {}","type":"server_error"}}}}"#,
        "p".repeat(200_000)
    );
    let server = error_server(StatusCode::BAD_GATEWAY, vec![], body).await;
    let err = subscription_error(SubscriptionKind::Xai, &server).await;
    err.assert_boundary_classified();
    let rendered = format!("{err} {err:?}");
    assert!(
        !rendered.contains("marker-must-not-echo"),
        "a truncated body must never be shown: {}",
        &rendered[..rendered.len().min(300)]
    );
    assert!(rendered.contains("502"), "{rendered}");
    assert!(
        rendered.len() < 2_000,
        "an error must not carry a 200 KiB body: {} bytes",
        rendered.len()
    );
}

/// A structured message that fits the cap is still bounded by `MAX_USER_ERROR_BODY_CHARS`.
#[tokio::test]
async fn subscription_long_structured_error_message_is_capped() {
    let body = format!(
        r#"{{"error":{{"message":"{}","type":"server_error"}}}}"#,
        "x".repeat(4_000)
    );
    let server = error_server(StatusCode::INTERNAL_SERVER_ERROR, vec![], body).await;
    let err = subscription_error(SubscriptionKind::Xai, &server).await;
    err.assert_boundary_classified();
    let SamplingError::Api { message, .. } = &err else {
        panic!("expected SamplingError::Api, got {err:?}");
    };
    assert!(
        message.chars().count() < 500,
        "provider message must be capped: {} chars",
        message.chars().count()
    );
    assert!(message.contains("No API-key fallback was attempted"));
}

/// Counts admits and refunds; used to prove the call slot is given back exactly once.
#[derive(Debug, Default)]
struct CountingSlots {
    admits: AtomicUsize,
    refunds: AtomicUsize,
}
impl fuigo_sampling_types::ExecutionAdmission for CountingSlots {
    fn scope_id(&self) -> &str {
        "p189-a2-r3-slots"
    }
    fn admit(
        &self,
        _: fuigo_sampling_types::RequestPurpose,
        _: String,
    ) -> fuigo_sampling_types::AdmissionFuture<'_> {
        self.admits.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
    fn settle(
        &self,
        _: String,
        _: Option<fuigo_sampling_types::TokenUsage>,
    ) -> fuigo_sampling_types::AdmissionFuture<'_> {
        Box::pin(async { Ok(()) })
    }
    fn refund(
        &self,
        _: fuigo_sampling_types::RequestPurpose,
        _: String,
    ) -> fuigo_sampling_types::AdmissionFuture<'_> {
        self.refunds.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

/// Opens until `close()`; then every `wait_open` pends forever.
#[derive(Debug, Default)]
struct ClosableGate(std::sync::atomic::AtomicBool);
impl fuigo_sampling_types::DispatchGate for ClosableGate {
    fn wait_open(&self) -> fuigo_sampling_types::DispatchGateFuture<'_> {
        Box::pin(async move {
            if self.0.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        })
    }
}

/// A resolver that closes the gate while it resolves (a park lands during the auth await), then succeeds.
#[derive(Debug)]
struct ClosingResolver(Arc<ClosableGate>);
impl SubscriptionResolver for ClosingResolver {
    fn resolve(&self) -> BoxFuture<'_, Result<SubscriptionBearer>> {
        self.0.0.store(true, Ordering::SeqCst);
        Box::pin(async {
            Ok(SubscriptionBearer::new(
                "fake-token".into(),
                "account-a".into(),
                u64::MAX,
            ))
        })
    }
}

async fn run_cancelled(cfg: SamplerConfig, slots: &Arc<CountingSlots>) {
    let mut conv = fuigo_sampling_types::ConversationRequest::new();
    conv.execution_admission = Some(slots.clone());
    let attempt =
        crate::request_accounting::Attempt::new(&conv, &uuid::Uuid::new_v4().to_string(), 1);
    let client = SamplingClient::new(cfg).unwrap();
    let _ = attempt
        .scope(tokio::time::timeout(
            std::time::Duration::from_millis(100),
            client.create_response_stream(request("hello".into())),
        ))
        .await;
    drop(attempt);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
}

/// R3 #1: a cancel while the subscription auth resolve is pending (after admission) refunds the slot once.
#[tokio::test]
async fn subscription_cancel_during_auth_resolve_refunds_the_slot() {
    let slots = Arc::new(CountingSlots::default());
    let mut cfg = SamplerConfig {
        subscription: Some(SubscriptionKind::Xai),
        base_url: SubscriptionKind::Xai.base_url().into(),
        ..Default::default()
    };
    cfg.subscription_resolver = Some(Arc::new(Waiting));
    run_cancelled(cfg, &slots).await;
    assert_eq!(slots.admits.load(Ordering::SeqCst), 1);
    assert_eq!(
        slots.refunds.load(Ordering::SeqCst),
        1,
        "a never-sent attempt kept its call slot"
    );
}

/// R3 #1: a cancel at the subscription's own second gate wait (a park landed during the resolve) refunds once.
#[tokio::test]
async fn subscription_cancel_at_the_late_gate_refunds_the_slot() {
    let slots = Arc::new(CountingSlots::default());
    let gate = Arc::new(ClosableGate::default());
    let mut cfg = SamplerConfig {
        subscription: Some(SubscriptionKind::Xai),
        base_url: SubscriptionKind::Xai.base_url().into(),
        ..Default::default()
    };
    cfg.subscription_resolver = Some(Arc::new(ClosingResolver(gate.clone())));
    cfg.dispatch_gate = Some(gate);
    run_cancelled(cfg, &slots).await;
    assert_eq!(slots.admits.load(Ordering::SeqCst), 1);
    assert_eq!(
        slots.refunds.load(Ordering::SeqCst),
        1,
        "a never-sent attempt kept its call slot"
    );
}

/// R3 #1: a subscription attempt that was sent is never refunded.
#[tokio::test]
async fn subscription_sent_attempt_is_not_refunded() {
    let server = server(None).await;
    let slots = Arc::new(CountingSlots::default());
    let mut conv = fuigo_sampling_types::ConversationRequest::new();
    conv.execution_admission = Some(slots.clone());
    let attempt =
        crate::request_accounting::Attempt::new(&conv, &uuid::Uuid::new_v4().to_string(), 1);
    let client = SamplingClient::new(config(SubscriptionKind::Xai, resolver(&server))).unwrap();
    let res = attempt
        .scope(client.create_response_stream(request("hello".into())))
        .await;
    assert!(res.is_ok());
    drop(res);
    drop(attempt);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(slots.admits.load(Ordering::SeqCst), 1);
    assert_eq!(slots.refunds.load(Ordering::SeqCst), 0);
}

/// The subscription transport returns before the shared send, so it needs its own bound on the wait for headers.
#[tokio::test]
async fn subscription_stream_times_out_when_headers_never_arrive() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });
    let resolver = Arc::new(Resolver {
        endpoint,
        calls: AtomicUsize::new(0),
        expired: false,
        fresh: None,
    });
    let client = SamplingClient::new(SamplerConfig {
        idle_timeout_secs: Some(1),
        ..config(SubscriptionKind::Chatgpt, resolver)
    })
    .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        client.create_response_stream(request(serde_json::json!([{"role":"user","content":"hi"}]))),
    )
    .await
    .expect("subscription request hung waiting for response headers");
    assert!(
        matches!(result, Err(SamplingError::IdleTimeout { .. })),
        "expected an idle timeout"
    );
}

/// A dropped connection is a network failure the retry ladder can resend, not a settings error.
#[tokio::test]
async fn subscription_transport_failure_is_a_retryable_network_error() {
    let endpoint = fuigo_test_support::refused_loopback_url() + "/responses";
    let resolver = Arc::new(Resolver {
        endpoint,
        calls: AtomicUsize::new(0),
        expired: false,
        fresh: None,
    });
    let charged = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = charged.clone();
    let client = SamplingClient::new(config(SubscriptionKind::Chatgpt, resolver)).unwrap();
    let err = crate::watch_liability(
        move |may_be_charged| seen.lock().unwrap().push(may_be_charged),
        client.create_response_stream(request("hello".into())),
    )
    .await
    .err()
    .expect("nothing listens");
    // Marked when sent, cleared because no connection was made
    assert_eq!(*charged.lock().unwrap(), [true, false]);
    assert!(matches!(err, SamplingError::Http(_)), "{err:?}");
    assert!(err.is_retryable(), "{err:?}");
}

/// One pooled client per recipient, so later turns reuse the open TCP+TLS connection.
#[test]
fn subscription_client_is_built_once_per_recipient() {
    let first = subscription_client(Recipient::ChatGptInference).unwrap();
    let again = subscription_client(Recipient::ChatGptInference).unwrap();
    let other = subscription_client(Recipient::XaiInference).unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert!(!Arc::ptr_eq(&first, &other));
    // A failed send drops the pooled client, so the resend starts on a fresh pool.
    forget_subscription_client(Recipient::ChatGptInference);
    let fresh = subscription_client(Recipient::ChatGptInference).unwrap();
    assert!(!Arc::ptr_eq(&first, &fresh));
    assert!(Arc::ptr_eq(
        &other,
        &subscription_client(Recipient::XaiInference).unwrap()
    ));
}

#[test]
fn plan_requests_keep_chat_images_and_omit_unsupported_features() {
    let image = serde_json::json!({"type":"input_image","image_url":"data:image/png;base64,AA=="});
    let mut body = serde_json::json!({
        "model":"chatgpt-plan/example", "store":true, "stream":false, "previous_response_id":"old",
        "max_output_tokens":30, "temperature":1, "service_tier":"fast", "metadata":{},
        "input":[{"role":"system","content":"instructions"},
            {"role":"user","content":[image,{"type":"input_audio"}]},
            {"type":"tool_search_call"}],
        "tools":[{"type":"image_generation"},{"type":"computer_use"},{"type":"file_search"},
            {"type":"programmatic_tool_calling"},{"type":"tool_search"},{"type":"mcp"},
            {"type":"code_interpreter"},{"type":"function","name":"image_gen"},
            {"type":"function","name":"web_search"},{"type":"function","name":"read"}],
    });
    adapt_body(SubscriptionKind::Plan, &mut body).unwrap();
    assert_eq!(body["model"], "example");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["input"][0]["role"], "developer");
    assert_eq!(body["input"][1]["content"], serde_json::json!([image]));
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["tools"][0]["name"], "read");
    for key in [
        "previous_response_id",
        "max_output_tokens",
        "temperature",
        "service_tier",
        "metadata",
    ] {
        assert!(body.get(key).is_none());
    }
    assert!(SubscriptionKind::for_endpoint(SubscriptionKind::Plan.base_url()).is_none());
}

#[tokio::test]
async fn plan_denials_are_safe_before_and_during_streaming() {
    let mut messages = std::collections::HashSet::new();
    for (code, status) in [
        ("subscription_sharing_user_not_eligible", 403),
        ("subscription_sharing_usage_limit_exceeded", 429),
        ("subscription_sharing_usage_unavailable", 503),
        ("subscription_sharing_unsupported_capability", 400),
        ("subscription_sharing_route_not_supported", 403),
        ("subscription_sharing_invalid_user", 401),
        ("chatpass_v2_scope_not_authorized", 403),
        ("chatpass_v2_invalid_authorization_context", 403),
        ("subscription_sharing_user_unavailable", 503),
    ] {
        let status = StatusCode::from_u16(status).unwrap();
        let body = serde_json::json!({
            "error": {"code":code,"message":"private response","param":"tools","reason":"busy"},
            "retry_after_seconds": 30, "available_at": 60
        });
        let http = error_server(
            status,
            vec![("x-flux-hold-reason", "usage")],
            body.to_string(),
        )
        .await;
        let failure = subscription_error(SubscriptionKind::Plan, &http).await;
        assert_eq!(
            failure.upstream().client_hold.hold_reason.as_deref(),
            (status == StatusCode::TOO_MANY_REQUESTS).then_some("usage")
        );
        let event = serde_json::json!({"type":"response.failed","response":body});
        let stream = error_server(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            format!("data: {event}\n\n"),
        )
        .await;
        let client =
            SamplingClient::new(config(SubscriptionKind::Plan, resolver(&stream))).unwrap();
        let (mut events, _, _) = client
            .create_response_stream(request("hello".into()))
            .await
            .unwrap();
        let streamed = events.next().await.unwrap().err().unwrap();
        assert!(messages.insert(failure.to_string()));
        for error in [failure, streamed] {
            assert!(
                matches!(&error, SamplingError::Api { status: actual, error_code: Some(c), .. }
                if actual == &status && c.as_str() == code)
            );
            assert_eq!(
                error.is_retry_vetoed(),
                status != StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(!format!("{error} {error:?}").contains("private response"));
            if status == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(
                    error.upstream().client_hold.body(),
                    Some(serde_json::json!({"provider_specific_fields": {
                        "code": code, "reason": "busy",
                        "retry_after_seconds": 30, "available_at": 60
                    }}))
                );
                assert!(
                    error
                        .to_string()
                        .contains("https://chatgpt.com/settings/usage")
                );
            }
        }
    }
}
