use fuigo_sampling_types::refusal::{Action, classify};
use serde_json::json;

/// A Flux code that clears by itself names the refusal; words in its text that a plain refusal would stop on do not
/// change it. The same words with no code, or with the name only in the old `error` field, still stop.
#[test]
fn a_transient_code_is_not_made_final_by_its_text() {
    let now = chrono::Utc::now();
    let headers = json!({"retry-after": "30"});
    for code in [
        "billing_system_degraded",
        "cloud_home_billing_gate_off",
        "cloud_home_busy",
        "cloud_home_gate_disabled",
        "cloud_home_gate_unavailable",
        "cloud_home_state_lost",
        "provider_rate_limited",
    ] {
        for text in [
            "Your credit is on hold, so this could not be verified.",
            "The home's monthly budget could not be verified.",
            "Cloud credit is exhausted for now. Please retry in 30s.",
        ] {
            let coded = json!({"error": {"message": text, "code": "503",
                "provider_specific_fields": {"code": code}}});
            let c = classify("chat", 503, &headers, &coded, now);
            assert_eq!(c.action, Action::Backoff, "{code}: {text}");
            let old = json!({"error": {"message": text, "code": "503", "error": code}});
            assert!(
                classify("chat", 503, &headers, &old, now).is_terminal(),
                "{code} in the old field: {text}"
            );
        }
    }
}
