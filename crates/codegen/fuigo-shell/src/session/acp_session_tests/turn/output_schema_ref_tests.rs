//! R-171: a `$ref` in the caller's output schema, on the real turn path. A remote schema is fetched under the fuigo
//! egress policy, a `file:` one is read from disk, and a self-contained schema fetches nothing.

use super::disk_full_tests::{
    actor_with_mock_sampler, block_on_session, current_thread_local, spawn_persistence_stub,
};
use super::support::drain_gateway;
use super::*;
use crate::session::output_schema::tests::Server;
use fuigo_test_support::sse::responses_api_script_exact;
use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;

fn person() -> Value {
    json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]})
}

/// One turn per answer, all with `schema`; `check` gets each turn's structured output.
fn run_turns(
    session_id: &'static str,
    schema: Value,
    answers: &'static [&'static str],
    check: impl FnOnce(Vec<Result<Value, String>>) + Send + 'static,
) {
    block_on_session(move || {
        current_thread_local(async move {
            fuigo_extra_ca::ensure_default_crypto_provider();
            let server = MockInferenceServer::start().await.expect("mock server");
            for answer in answers {
                server.enqueue_response(
                    "/v1/responses",
                    ScriptedResponse::sse(responses_api_script_exact(answer, "test")),
                );
            }
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            drain_gateway(gateway_rx);
            let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            spawn_persistence_stub(persistence_rx, || Ok(()));
            let actor = actor_with_mock_sampler(
                &server,
                session_id,
                persistence_tx,
                gateway_tx,
                None,
                None,
            )
            .await;
            let mut outputs = Vec::new();
            for turn in 0..answers.len() {
                let turn = tokio::time::timeout(
                    Duration::from_secs(60),
                    Box::pin(actor.handle_prompt(
                        &format!("{session_id}-{turn}"),
                        vec![acp::ContentBlock::Text(acp::TextContent::new("hello"))],
                        PromptMode::Agent,
                        None,
                        None,
                        None,
                        None,
                        true,
                        /* send_now */ false,
                        Some(schema.clone()),
                        None,
                        None,
                    )),
                )
                .await
                .expect("turn must finish within timeout")
                .expect("turn completes");
                outputs.push(turn.structured_output.expect("a schema was requested"));
            }
            check(outputs);
        });
    });
}

fn assert_person_is_enforced(outputs: &[Result<Value, String>]) {
    assert_eq!(outputs[0], Ok(json!({"name": "alice"})));
    let err = outputs[1].as_ref().unwrap_err();
    assert!(
        err.starts_with("output does not match the required schema: "),
        "{err}"
    );
}

const GOOD_THEN_BAD: &[&str] = &[r#"{"name":"alice"}"#, r#"{"name":7}"#];

#[test]
fn an_http_ref_is_fetched_and_enforced() {
    let server = Server::json(&person());
    run_turns(
        "schemaref-http",
        json!({"$ref": server.url}),
        GOOD_THEN_BAD,
        move |outputs| {
            assert_person_is_enforced(&outputs);
            assert_eq!(server.hits.load(Ordering::SeqCst), 2, "one fetch per turn");
        },
    );
}

#[test]
fn an_http_ref_to_a_refused_host_is_not_contacted() {
    run_turns(
        "schemaref-refused",
        json!({"$ref": "http://api.x.ai/person.json"}),
        &[r#"{"name":"alice"}"#],
        |outputs| {
            let err = outputs[0].as_ref().unwrap_err();
            assert!(err.starts_with("invalid output schema: "), "{err}");
            assert!(err.contains("http://api.x.ai/person.json"), "{err}");
            assert!(err.contains("refuses to contact"), "{err}");
        },
    );
}

#[test]
fn a_file_ref_is_read_and_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("person.json");
    std::fs::write(&path, person().to_string()).unwrap();
    let url = reqwest::Url::from_file_path(&path).unwrap();
    run_turns(
        "schemaref-file",
        json!({"$ref": url.as_str()}),
        GOOD_THEN_BAD,
        move |outputs| {
            assert_person_is_enforced(&outputs);
            drop(dir);
        },
    );
}

#[test]
fn a_self_contained_schema_with_http_ids_fetches_nothing() {
    let server = Server::json(&json!(false));
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$id": server.url,
        "definitions": {"person": person()},
        "$ref": "#/definitions/person",
    });
    run_turns("schemaref-local", schema, GOOD_THEN_BAD, move |outputs| {
        assert_person_is_enforced(&outputs);
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    });
}
