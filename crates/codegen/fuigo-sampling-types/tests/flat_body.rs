//! A 429 body without an `error` object (fields at the top level, or plain text) is read like a nested one.
use fuigo_sampling_types::refusal::{extract, flat_body};
use serde_json::json;

fn signals(body: serde_json::Value, bytes: &[u8]) -> fuigo_sampling_types::refusal::Signals {
    let body = flat_body(body, bytes);
    extract("resp", 429, &json!({}), &body, chrono::Utc::now())
}

#[test]
fn top_level_code_message_and_wait_are_read() {
    let body = json!({"code": "cloud_home_busy", "message": "The home is busy. Retry in 7s"});
    let s = signals(body, b"");
    assert_eq!(s.codes, vec!["cloud_home_busy".to_string()]);
    assert_eq!(s.wait, Some(7));
}

#[test]
fn plain_text_is_the_message() {
    let s = signals(serde_json::Value::Null, b"Too many requests. Retry in 9s");
    assert_eq!(s.wait, Some(9));
    assert!(s.text.contains("Too many requests"));
}

#[test]
fn a_nested_error_object_is_left_alone() {
    let body = json!({"error": {"code": "key_rate_limit", "message": "slow down"}, "code": "cloud_home_busy"});
    let s = signals(body, b"");
    assert_eq!(s.codes, vec!["key_rate_limit".to_string()]);
}
