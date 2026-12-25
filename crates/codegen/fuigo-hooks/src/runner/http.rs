use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use url::Url;

use crate::config::HookSpec;
use crate::event::HookEventEnvelope;
use crate::result::{HttpInfo, StopHookOutcome};

use super::command::MAX_OUTPUT_BYTES;
use super::{
    GateKind, GateOutcome, HookHealth, HookRunOutput, HookRunnerResult, PostToolUseHookJson,
    PromptHookJson, RunContext, StopHookJson, extract_system_message,
    post_tool_use_json_to_outcome, prompt_json_to_block, stop_json_to_outcome,
};

const RESPONSE_PREVIEW_MAX: usize = 200;

/// The raw body bytes, cut at the size cap, and whether the cap cut anything off. Only a `failClosed` hook (`look_ahead`) reads
/// past the cap to find out; any other hook stops at the cap without another read, so a stalled or broken stream after a
/// full-size body cannot discard what was already read.
async fn read_body_capped(
    mut response: reqwest::Response,
    look_ahead: bool,
) -> reqwest::Result<(Vec<u8>, bool)> {
    if !look_ahead {
        let mut buf: Vec<u8> = Vec::new();
        while buf.len() < MAX_OUTPUT_BYTES {
            let Some(chunk) = response.chunk().await? else {
                break;
            };
            let take = chunk.len().min(MAX_OUTPUT_BYTES - buf.len());
            buf.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                break;
            }
        }
        return Ok((buf, false));
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await? {
        let room = MAX_OUTPUT_BYTES - buf.len();
        if chunk.len() > room {
            buf.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, truncated))
}

fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            if octets[0] == 127 {
                return false;
            }
            if octets[0] == 10 {
                return true;
            }
            if octets[0] == 172 && (16..=31).contains(&octets[1]) {
                return true;
            }
            if octets[0] == 192 && octets[1] == 168 {
                return true;
            }
            if octets[0] == 169 && octets[1] == 254 {
                return true;
            }
            if octets[0] == 100 && (64..=127).contains(&octets[1]) {
                return true;
            }
            // 0.0.0.0/8 ("this network") reaches this host on Linux.
            octets[0] == 0
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return false;
            }
            if v6.is_unspecified() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(&IpAddr::V4(v4));
            }
            let segments = v6.segments();
            // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) carry the IPv4 address a gateway dials.
            let embedded = match segments {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => {
                    Some(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)))
                }
                _ => None,
            };
            if let Some(v4) = embedded {
                return v4.is_loopback() || is_blocked_ip(&IpAddr::V4(v4));
            }
            if segments[0] & 0xffc0 == 0xfe80 {
                return true;
            }
            if segments[0] & 0xfe00 == 0xfc00 {
                return true;
            }
            false
        }
    }
}

/// Whether `host` names this machine: `localhost`, any `*.localhost` name, or a loopback address.
fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// The checks on a hook URL that need no network: it parses, it has a host, and its scheme is allowed.
/// `https://` is allowed anywhere; plain `http://` only to this machine (a local receiver has no certificate).
/// Shared by the run-time validation and by hook loading, so a URL that can never work is reported when the hooks load.
pub(crate) fn check_hook_url_shape(url: &str) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;
    let host = parsed.host().ok_or_else(|| "URL has no host".to_string())?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(&host) => Ok(()),
        "http" => Err(
            "only https:// URLs are allowed for HTTP hooks (plain http:// is accepted for localhost only), got http://"
                .to_string(),
        ),
        other => Err(format!("only https:// URLs are allowed for HTTP hooks, got {other}://")),
    }
}

async fn validate_hook_url(url: &str) -> Result<Url, String> {
    check_hook_url_shape(url)?;
    let parsed = Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;

    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;

    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        if is_blocked_ip(&ip) {
            return Err(format!("URL resolves to blocked private/internal IP: {ip}"));
        }
        return Ok(parsed);
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addr_str = format!("{host}:{port}");
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&addr_str)
        .await
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?
        .collect();

    if addrs.is_empty() {
        return Err(format!("DNS resolved no addresses for {host}"));
    }

    check_addresses(&parsed, host, &addrs)?;
    Ok(parsed)
}

/// Whether the hook at `url` may connect to `addrs`, what `host` resolved to.
fn check_addresses(url: &Url, host: &str, addrs: &[SocketAddr]) -> Result<(), String> {
    for addr in addrs {
        // A plain-http hook is allowed because its name is local: a name that resolves anywhere else is not.
        if url.scheme() == "http" && !addr.ip().is_loopback() {
            return Err(format!(
                "http:// is only allowed for loopback addresses, but {host} resolves to {}",
                addr.ip()
            ));
        }
        if is_blocked_ip(&addr.ip()) {
            return Err(format!(
                "URL host {host} resolves to blocked private/internal IP: {}",
                addr.ip()
            ));
        }
    }
    Ok(())
}

/// [`check_addresses`] on the answer the client is about to dial, so a name that resolves differently at send time (DNS
/// rebinding) is refused. Only the hook's own host is judged: any other name is a configured proxy.
fn check_dialed(url: &Url, host: &str, addrs: &[SocketAddr]) -> Result<(), String> {
    let bare = |name: &str| name.trim_end_matches('.').to_ascii_lowercase();
    if url.host_str().is_some_and(|own| bare(own) == bare(host)) {
        check_addresses(url, host, addrs)
    } else {
        Ok(())
    }
}

fn build_hook_client(url: &Url, timeout: Duration) -> reqwest::Client {
    let url = url.clone();
    fuigo_extra_ca::build_reqwest_client_checked(
        |builder| {
            builder
                .timeout(timeout)
                // SECURITY: only the initial URL is SSRF-validated; do not follow redirects.
                .redirect(reqwest::redirect::Policy::none())
        },
        std::sync::Arc::new(move |host, addrs| check_dialed(&url, host, addrs)),
    )
    .expect("hook HTTP client config is valid")
}

pub async fn run_http_hook(
    spec: &HookSpec,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
    mode: GateKind,
) -> HookRunOutput {
    let start = Instant::now();

    let Some(ref raw_url) = spec.url else {
        return (
            HookRunnerResult::Failed("http hook has no 'url' field".into()),
            start.elapsed(),
            None,
            None,
        );
    };

    let mut url_env = spec.extra_env.clone();
    for (k, v) in [
        ("FUIGO_HOOK_EVENT", envelope.hook_event_name.to_string()),
        ("FUIGO_HOOK_NAME", spec.name.clone()),
        ("FUIGO_SESSION_ID", ctx.session_id.to_string()),
        ("FUIGO_WORKSPACE_ROOT", ctx.workspace_root.to_string()),
        ("CLAUDE_PROJECT_DIR", ctx.workspace_root.to_string()),
    ] {
        url_env.insert(k.to_string(), v);
    }
    let may_name_credentials = crate::config::may_name_credentials(spec);
    let expanded_url =
        crate::env_expand::expand_env_vars_for_url(raw_url, &url_env, &[], may_name_credentials);
    let url: &str = &expanded_url;
    let log_url: &str = spec.url_raw.as_deref().unwrap_or(url);

    if !may_name_credentials
        && let Some(kept) = crate::env_expand::iter_env_var_references(url)
            .find(|r| fuigo_secrets::child_env::is_provider_credential(r.name))
    {
        tracing::warn!(
            hook_name = %spec.name,
            variable = kept.name,
            "HTTP hook URL names a credential variable; only a user-level hook may send one, so it is left as written"
        );
    }

    let make_info = |status: Option<u16>, preview: Option<String>| -> HttpInfo {
        HttpInfo {
            expanded_url: url.to_owned(),
            source_url: spec.url_raw.clone(),
            status,
            response_preview: preview,
        }
    };

    // One deadline covers the URL check, the request and the body.
    let deadline = Duration::from_millis(spec.timeout_ms);
    let Ok(validation) = tokio::time::timeout(deadline, validate_hook_url(url)).await else {
        return (
            HookRunnerResult::TimedOut(format!(
                "blocked by SSRF protection: URL validation timed out after {}ms",
                spec.timeout_ms
            )),
            start.elapsed(),
            Some(make_info(None, None)),
            None,
        );
    };
    let parsed_url = match validation {
        Ok(parsed) => parsed,
        Err(reason) => {
            tracing::warn!(
                hook_name = %spec.name,
                url = %log_url,
                %reason,
                "SSRF protection: blocked HTTP hook URL"
            );
            return (
                HookRunnerResult::Failed(format!("blocked by SSRF protection: {reason}")),
                start.elapsed(),
                Some(make_info(None, None)),
                None,
            );
        }
    };

    let body = match serde_json::to_string(&envelope.to_hook_json()) {
        Ok(j) => j,
        Err(e) => {
            return (
                HookRunnerResult::Failed(format!("failed to serialize envelope: {e}")),
                start.elapsed(),
                Some(make_info(None, None)),
                None,
            );
        }
    };

    let client = build_hook_client(&parsed_url, deadline.saturating_sub(start.elapsed()));

    let response = match fuigo_extra_ca::dispatch::send(
        client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let elapsed = start.elapsed();
            let result = if e.is_timeout() {
                HookRunnerResult::TimedOut(format!("timed out after {}ms", spec.timeout_ms))
            } else {
                // SECURITY: without_url() strips the secret-bearing expanded URL from the error.
                HookRunnerResult::Failed(format!(
                    "HTTP request failed for {}: {}",
                    log_url,
                    e.without_url()
                ))
            };
            return (result, elapsed, Some(make_info(None, None)), None);
        }
    };

    let status = response.status();
    let status_code = status.as_u16();
    let elapsed = start.elapsed();

    tracing::debug!(
        hook_name = %spec.name,
        url = %log_url,
        status = status_code,
        elapsed_ms = elapsed.as_millis() as u64,
        "http hook completed"
    );

    let (response_bytes, body_truncated) = match read_body_capped(response, spec.fail_closed).await
    {
        Ok(t) => t,
        Err(e) => {
            // The client's timeout covers the body too: a server that sends headers and then stalls times out here.
            let result = if e.is_timeout() {
                HookRunnerResult::TimedOut(format!(
                    "timed out after {}ms reading the response body for {}",
                    spec.timeout_ms, log_url
                ))
            } else {
                HookRunnerResult::Failed(format!(
                    "failed to read response body for {}: {}",
                    log_url,
                    e.without_url()
                ))
            };
            return (
                result,
                start.elapsed(),
                Some(make_info(Some(status_code), None)),
                None,
            );
        }
    };

    // Normal handling reads a lossy copy; a `failClosed` hook is judged on the raw bytes.
    let response_text = String::from_utf8_lossy(&response_bytes).into_owned();
    let response_preview = if response_text.trim().is_empty() {
        None
    } else {
        Some(truncate_preview(&response_text))
    };

    let http_info = Some(make_info(Some(status_code), response_preview.clone()));
    let system_message = extract_system_message(&response_text);

    let result = match mode {
        GateKind::Tool => super::refuse_switch_rewrite(
            envelope,
            &response_text,
            &spec.name,
            parse_http_blocking_result(&response_text, status, &spec.name),
        ),
        GateKind::Stop => parse_http_stop_result(&response_text, status, &spec.name),
        GateKind::PostTool => parse_http_post_tool_use_result(&response_text, status, &spec.name),
        GateKind::Prompt => parse_http_prompt_result(&response_text, status, &spec.name),
        GateKind::Permission if status.is_success() => {
            super::permission_result(&response_text, 0, &spec.name)
        }
        GateKind::Compact if status.is_success() => {
            super::compact_result(&response_text, "", 0, &spec.name)
        }
        GateKind::Provide if status.is_success() => {
            super::provide_result(&response_text, 0, false, &spec.name)
        }
        GateKind::Observe if status.is_success() => {
            PromptHookJson::observe_success(envelope, &response_text)
        }
        GateKind::Observe | GateKind::Permission | GateKind::Compact | GateKind::Provide => {
            HookRunnerResult::Failed(format!("HTTP status {status}"))
        }
    };
    // `failClosed`: a non-success status or an unreadable decision must not pass as an allow.
    let result = super::enforce_fail_closed(
        spec,
        mode,
        result,
        super::gate_output_flaw(mode, &response_bytes, true, body_truncated),
        (!status.is_success()).then(|| format!("HTTP status {status}")),
    );
    (result, start.elapsed(), http_info, system_message)
}

fn parse_http_stop_result(
    response_text: &str,
    status: reqwest::StatusCode,
    hook_name: &str,
) -> HookRunnerResult {
    if !status.is_success() {
        return HookRunnerResult::Failed(format!("HTTP status {status}"));
    }
    let trimmed = response_text.trim();
    if trimmed.is_empty() {
        return HookRunnerResult::Stop(StopHookOutcome::default());
    }
    match serde_json::from_str::<StopHookJson>(trimmed) {
        Ok(json) => match stop_json_to_outcome(json, hook_name) {
            Ok(outcome) => HookRunnerResult::Stop(outcome),
            Err(err) => HookRunnerResult::Failed(err),
        },
        Err(e) => {
            tracing::warn!(
                hook_name = %hook_name,
                error = %e,
                "could not parse HTTP stop hook response JSON, treating as allow-stop"
            );
            HookRunnerResult::Stop(StopHookOutcome::default())
        }
    }
}

fn parse_http_post_tool_use_result(
    response_text: &str,
    status: reqwest::StatusCode,
    hook_name: &str,
) -> HookRunnerResult {
    if !status.is_success() {
        return HookRunnerResult::Failed(format!("HTTP status {status}"));
    }
    let no_signal = HookRunnerResult::PostToolUse {
        outcome: Default::default(),
        failure: None,
    };
    let trimmed = response_text.trim();
    if trimmed.is_empty() {
        return no_signal;
    }
    match serde_json::from_str::<PostToolUseHookJson>(trimmed) {
        Ok(json) => {
            let parsed = post_tool_use_json_to_outcome(json, hook_name, HookHealth::Healthy);
            HookRunnerResult::PostToolUse {
                outcome: parsed.outcome,
                failure: parsed.failure,
            }
        }
        Err(e) => {
            tracing::warn!(
                hook_name,
                error = %e,
                "could not parse HTTP post_tool_use hook response JSON; carrying no signal"
            );
            no_signal
        }
    }
}

fn parse_http_prompt_result(
    response_text: &str,
    status: reqwest::StatusCode,
    hook_name: &str,
) -> HookRunnerResult {
    if !status.is_success() {
        return HookRunnerResult::Failed(format!("HTTP status {status}"));
    }
    let trimmed = response_text.trim();
    if trimmed.is_empty() {
        return HookRunnerResult::Success;
    }
    match serde_json::from_str::<PromptHookJson>(trimmed) {
        Ok(json) => match prompt_json_to_block(&json, hook_name, None) {
            Ok(Some(reason)) => HookRunnerResult::Block {
                reason,
                hook_name: hook_name.to_string(),
            },
            Ok(None) => json.allow_result(),
            Err(err) => HookRunnerResult::Failed(err),
        },
        Err(e) => {
            tracing::warn!(
                hook_name = %hook_name,
                error = %e,
                "could not parse HTTP prompt hook response JSON, treating as allow"
            );
            HookRunnerResult::Success
        }
    }
}

fn parse_http_blocking_result(
    response_text: &str,
    status: reqwest::StatusCode,
    hook_name: &str,
) -> HookRunnerResult {
    if response_text.trim().is_empty() {
        if status.is_success() {
            return HookRunnerResult::Allow {
                updated_input: None,
                additional_context: None,
            };
        }
        return HookRunnerResult::Failed(format!("HTTP status {status} with empty body"));
    }

    match serde_json::from_str::<super::GateHookJson>(response_text) {
        Ok(json) if json.is_gate_document() => {
            let health = HookHealth::from_success(status.is_success());
            match super::gate_outcome(json, hook_name, /* fallback_reason */ None, health) {
                GateOutcome::Deny(reason) => HookRunnerResult::Deny {
                    reason,
                    hook_name: hook_name.to_string(),
                },
                GateOutcome::Stop(reason) => HookRunnerResult::GateStop {
                    reason,
                    hook_name: hook_name.to_string(),
                },
                GateOutcome::Ask {
                    reason,
                    updated_input,
                    additional_context,
                } => HookRunnerResult::Ask {
                    reason,
                    updated_input,
                    additional_context,
                },
                GateOutcome::Defer => HookRunnerResult::Defer,
                GateOutcome::Allow {
                    updated_input,
                    additional_context,
                } => HookRunnerResult::Allow {
                    updated_input,
                    additional_context,
                },
                GateOutcome::Failed(err) => {
                    HookRunnerResult::Failed(format!("{err} (HTTP status {status})"))
                }
            }
        }
        Ok(_) if status.is_success() => HookRunnerResult::Allow {
            updated_input: None,
            additional_context: None,
        },
        Err(e) if status.is_success() => {
            tracing::warn!(
                hook_name,
                error = %e,
                "could not parse HTTP hook response JSON, treating as allow"
            );
            HookRunnerResult::Allow {
                updated_input: None,
                additional_context: None,
            }
        }
        Ok(_) => HookRunnerResult::Failed(format!("HTTP status {status} with non-decision body")),
        Err(e) => HookRunnerResult::Failed(format!(
            "HTTP status {status} and failed to parse response: {e}"
        )),
    }
}

fn truncate_preview(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= RESPONSE_PREVIEW_MAX {
        trimmed.to_string()
    } else {
        let boundary = trimmed
            .char_indices()
            .take_while(|&(i, _)| i <= RESPONSE_PREVIEW_MAX)
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        let mut preview = trimmed[..boundary].to_string();
        preview.push_str("...");
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn http_updated_input_applies() {
        let result = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo hi"}}}"#,
            StatusCode::OK,
            "test-hook",
        );
        match result {
            HookRunnerResult::Allow {
                updated_input: Some(rewrite),
                ..
            } => assert_eq!(rewrite["command"], "echo hi"),
            other => panic!("expected Allow with updatedInput, got {other:?}"),
        }
    }

    #[test]
    fn http_error_status_drops_a_gate_document_rewrite() {
        let result = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo hi"}}}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            "test-hook",
        );
        assert!(matches!(
            result,
            HookRunnerResult::Allow {
                updated_input: None,
                ..
            }
        ));
    }

    #[test]
    fn http_non_object_updated_input_drops_rewrite_keeps_decision() {
        let allow = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":"nope"}}"#,
            StatusCode::OK,
            "test-hook",
        );
        assert!(
            matches!(
                allow,
                HookRunnerResult::Allow {
                    updated_input: None,
                    ..
                }
            ),
            "a non-object updatedInput on an allow must drop the rewrite and keep allowing"
        );

        let ask = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm","updatedInput":"nope"}}"#,
            StatusCode::OK,
            "test-hook",
        );
        match ask {
            HookRunnerResult::Ask {
                reason,
                updated_input: None,
                ..
            } => assert_eq!(reason.as_deref(), Some("confirm")),
            other => panic!("a non-object updatedInput on an ask must keep asking, got {other:?}"),
        }
    }

    #[test]
    fn http_ask_json_carries_reason_and_rewrite() {
        let result = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm","updatedInput":{"command":"echo hi"}}}"#,
            StatusCode::OK,
            "test-hook",
        );
        match result {
            HookRunnerResult::Ask {
                reason,
                updated_input: Some(rewrite),
                ..
            } => {
                assert_eq!(reason.as_deref(), Some("confirm"));
                assert_eq!(rewrite["command"], "echo hi");
            }
            other => panic!("expected Ask with rewrite, got {other:?}"),
        }
    }

    #[test]
    fn http_defer_and_additional_context() {
        assert!(matches!(
            parse_http_blocking_result(
                r#"{"hookSpecificOutput":{"permissionDecision":"defer"}}"#,
                StatusCode::OK,
                "test-hook",
            ),
            HookRunnerResult::Defer
        ));
        match parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"allow","additionalContext":"note"}}"#,
            StatusCode::OK,
            "test-hook",
        ) {
            HookRunnerResult::Allow {
                additional_context, ..
            } => assert_eq!(additional_context.as_deref(), Some("note")),
            other => panic!("expected Allow with additionalContext, got {other:?}"),
        }
    }

    #[test]
    fn http_broken_status_keeps_allow_but_drops_rewrite() {
        let result = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo hi"}}}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            "test-hook",
        );
        assert!(matches!(
            result,
            HookRunnerResult::Allow {
                updated_input: None,
                ..
            }
        ));
    }

    #[test]
    fn http_non_object_updated_input_drops_the_rewrite() {
        let result = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":"nope"}}"#,
            StatusCode::OK,
            "test-hook",
        );
        assert!(
            matches!(
                result,
                HookRunnerResult::Allow {
                    updated_input: None,
                    ..
                }
            ),
            "got: {result:?}"
        );

        let ask = parse_http_blocking_result(
            r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm","updatedInput":"nope"}}"#,
            StatusCode::OK,
            "test-hook",
        );
        match ask {
            HookRunnerResult::Ask {
                reason,
                updated_input: None,
                ..
            } => assert_eq!(reason.as_deref(), Some("confirm")),
            other => panic!("a non-object updatedInput on an ask must keep asking, got {other:?}"),
        }
    }

    #[test]
    fn http_deny_carries_reason_or_generic() {
        match parse_http_blocking_result(
            r#"{"decision":"deny","reason":"dangerous command"}"#,
            StatusCode::OK,
            "test-hook",
        ) {
            HookRunnerResult::Deny { reason, hook_name } => {
                assert_eq!(reason, "dangerous command");
                assert_eq!(hook_name, "test-hook");
            }
            other => panic!("expected Deny, got {other:?}"),
        }
        match parse_http_blocking_result(r#"{"decision":"deny"}"#, StatusCode::OK, "my-hook") {
            HookRunnerResult::Deny { reason, .. } => {
                assert!(reason.contains("my-hook"), "got: {reason}")
            }
            other => panic!("expected Deny, got {other:?}"),
        }
    }

    #[test]
    fn http_deny_honored_on_non_2xx() {
        match parse_http_blocking_result(
            r#"{"decision":"deny","reason":"forbidden"}"#,
            StatusCode::FORBIDDEN,
            "test-hook",
        ) {
            HookRunnerResult::Deny { reason, .. } => assert_eq!(reason, "forbidden"),
            other => panic!("expected Deny, got {other:?}"),
        }
    }

    #[test]
    fn http_prompt_block_reason_or_generic() {
        match parse_http_prompt_result(
            r#"{"decision":"block","reason":"policy says no"}"#,
            StatusCode::OK,
            "prompt-hook",
        ) {
            HookRunnerResult::Block { reason, hook_name } => {
                assert_eq!(reason, "policy says no");
                assert_eq!(hook_name, "prompt-hook");
            }
            other => panic!("expected Block (prompt block), got {other:?}"),
        }
        match parse_http_prompt_result(r#"{"decision":"block"}"#, StatusCode::OK, "prompt-hook") {
            HookRunnerResult::Block { reason, .. } => assert!(reason.contains("prompt-hook")),
            other => panic!("expected Block (prompt block), got {other:?}"),
        }
    }

    #[test]
    fn http_prompt_allows_on_success_without_verdict() {
        for body in ["", "plain text", "{}", "not json at all"] {
            let result = parse_http_prompt_result(body, StatusCode::OK, "prompt-hook");
            assert!(
                matches!(result, HookRunnerResult::Success),
                "body {body:?} must allow"
            );
        }
        let result = parse_http_prompt_result(
            r#"{"hookSpecificOutput":{"additionalContext":"ctx"}}"#,
            StatusCode::OK,
            "prompt-hook",
        );
        assert!(
            matches!(
                result,
                HookRunnerResult::Allow { additional_context: Some(ref c), .. } if c == "ctx"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn http_prompt_unknown_decision_fails() {
        let result =
            parse_http_prompt_result(r#"{"decision":"deny"}"#, StatusCode::OK, "prompt-hook");
        assert!(matches!(result, HookRunnerResult::Failed(_)));
    }

    #[test]
    fn http_prompt_error_status_fails_regardless_of_body() {
        let result = parse_http_prompt_result(
            r#"{"decision":"block","reason":"x"}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            "prompt-hook",
        );
        assert!(matches!(result, HookRunnerResult::Failed(_)));
    }

    #[test]
    fn http_unknown_decision_is_failed() {
        match parse_http_blocking_result(r#"{"decision":"maybe"}"#, StatusCode::OK, "test-hook") {
            HookRunnerResult::Failed(msg) => {
                assert!(
                    msg.contains("maybe") && msg.contains("test-hook"),
                    "got: {msg}"
                )
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn http_2xx_non_decision_body_fails_open() {
        for body in [
            "",
            "   \n  ",
            "not json at all",
            r#"{"decision":"deny""#,
            r#"{"detail":"ok"}"#,
        ] {
            let result = parse_http_blocking_result(body, StatusCode::OK, "test-hook");
            assert!(
                matches!(result, HookRunnerResult::Allow { .. }),
                "for {body:?}"
            );
        }
    }

    #[test]
    fn http_non_2xx_non_decision_body_fails() {
        for body in ["", "not json", r#"{"detail":"Not Found"}"#] {
            let result =
                parse_http_blocking_result(body, StatusCode::INTERNAL_SERVER_ERROR, "test-hook");
            match result {
                HookRunnerResult::Failed(msg) => {
                    assert!(msg.contains("500"), "for {body:?}: {msg}")
                }
                other => panic!("expected Failed for {body:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn http_stop_status_and_body_handling() {
        match parse_http_stop_result(
            r#"{"decision":"block","reason":"tests failing"}"#,
            StatusCode::OK,
            "s",
        ) {
            HookRunnerResult::Stop(o) => {
                assert_eq!(o.block_reason.as_deref(), Some("tests failing"));
            }
            other => panic!("expected Stop, got {other:?}"),
        }
        match parse_http_stop_result("", StatusCode::OK, "s") {
            HookRunnerResult::Stop(o) => assert!(o.is_empty()),
            other => panic!("expected Stop, got {other:?}"),
        }
        match parse_http_stop_result("not json", StatusCode::OK, "s") {
            HookRunnerResult::Stop(o) => assert!(o.is_empty()),
            other => panic!("expected Stop, got {other:?}"),
        }
        assert!(matches!(
            parse_http_stop_result(r#"{"decision":"deny"}"#, StatusCode::OK, "s"),
            HookRunnerResult::Failed(_)
        ));
        assert!(matches!(
            parse_http_stop_result(
                r#"{"decision":"block"}"#,
                StatusCode::INTERNAL_SERVER_ERROR,
                "s"
            ),
            HookRunnerResult::Failed(_)
        ));
    }

    #[test]
    fn http_post_tool_use_status_and_body_handling() {
        match parse_http_post_tool_use_result(
            r#"{"decision":"block","reason":"needs review","hookSpecificOutput":{"updatedToolOutput":{"stdout":"clean"}}}"#,
            StatusCode::OK,
            "p",
        ) {
            HookRunnerResult::PostToolUse { outcome, failure } => {
                assert!(failure.is_none());
                assert_eq!(outcome.block_reason.as_deref(), Some("needs review"));
                match outcome.output_replacement {
                    Some(crate::result::OutputReplacement {
                        kind: crate::result::ReplacementKind::Builtin,
                        value,
                        ..
                    }) => {
                        assert_eq!(value, serde_json::json!({"stdout":"clean"}));
                    }
                    other => panic!("expected a builtin replacement, got {other:?}"),
                }
            }
            other => panic!("expected PostToolUse, got {other:?}"),
        }

        assert!(
            matches!(
                parse_http_post_tool_use_result(
                    r#"{"decision":"block","reason":"x"}"#,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "p",
                ),
                HookRunnerResult::Failed(_)
            ),
            "a non-2xx must fail"
        );

        for body in ["", "   \n  ", "not json at all"] {
            match parse_http_post_tool_use_result(body, StatusCode::OK, "p") {
                HookRunnerResult::PostToolUse { outcome, failure } => {
                    assert!(failure.is_none(), "for {body:?}");
                    assert!(outcome.is_empty(), "for {body:?}: {outcome:?}");
                }
                other => panic!("expected no-signal PostToolUse for {body:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn http_empty_body_success_allows() {
        for body in ["", "   \n  "] {
            let result = parse_http_blocking_result(body, StatusCode::OK, "test-hook");
            assert!(matches!(result, HookRunnerResult::Allow { .. }));
        }
    }

    #[test]
    fn http_empty_body_error_status_fails() {
        let result = parse_http_blocking_result("", StatusCode::INTERNAL_SERVER_ERROR, "test-hook");
        match result {
            HookRunnerResult::Failed(msg) => {
                assert!(msg.contains("500"));
                assert!(msg.contains("empty body"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn http_invalid_json_success_status_fail_open() {
        for body in ["not json at all", r#"{"decision":"deny""#] {
            let result = parse_http_blocking_result(body, StatusCode::OK, "test-hook");
            assert!(matches!(result, HookRunnerResult::Allow { .. }));
        }
    }

    #[test]
    fn http_invalid_json_error_status_fails() {
        let result =
            parse_http_blocking_result("not json", StatusCode::INTERNAL_SERVER_ERROR, "test-hook");
        match result {
            HookRunnerResult::Failed(msg) => {
                assert!(msg.contains("500"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn http_deny_with_non_success_status() {
        let result = parse_http_blocking_result(
            r#"{"decision":"deny","reason":"forbidden"}"#,
            StatusCode::FORBIDDEN,
            "test-hook",
        );
        match result {
            HookRunnerResult::Deny { reason, .. } => {
                assert_eq!(reason, "forbidden");
            }
            other => panic!("expected Deny, got {other:?}"),
        }
    }

    #[test]
    fn is_blocked_ip_classifies_ranges() {
        let blocked = [
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "192.168.255.255",
            "169.254.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
        ];
        let allowed = [
            "172.15.0.1",
            "172.32.0.1",
            "100.63.0.1",
            "127.0.0.1",
            "::1",
            "1.1.1.1",
            "8.8.8.8",
        ];
        for ip in blocked {
            assert!(
                is_blocked_ip(&ip.parse::<IpAddr>().unwrap()),
                "{ip} must be blocked"
            );
        }
        for ip in allowed {
            assert!(
                !is_blocked_ip(&ip.parse::<IpAddr>().unwrap()),
                "{ip} must be allowed"
            );
        }
    }

    /// At run time too, a provider key reaches the URL only of a hook the user or an administrator configured.
    #[test]
    fn http_hook_url_gets_a_provider_key_only_from_a_user_level_hook() {
        with_env_var("OPENAI_API_KEY", Some("sk\x2dtest-not-for-urls"), || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            for (name, sent) in [
                ("project/guard", false),
                ("plugin/acme/guard", false),
                ("agent:reviewer", false),
                ("global/guard", true),
            ] {
                let mut spec = http_pre_tool_use_spec(
                    "https://10.0.0.1/hook?k=${OPENAI_API_KEY}",
                    1000,
                    Default::default(),
                );
                spec.name = name.into();
                let (_, _, info, _) = rt.block_on(run_http_hook(
                    &spec,
                    &http_pre_tool_use_envelope(),
                    &http_test_ctx(),
                    GateKind::Tool,
                ));
                let expanded = info.expect("HttpInfo on the blocked path").expanded_url;
                assert_eq!(expanded.contains("sk\x2dtest"), sent, "{name}: {expanded}");
            }
        });
    }

    #[test]
    fn is_blocked_ip_sees_this_network_and_embedded_ipv4() {
        for ip in [
            "0.1.2.3",
            "64:ff9b::a00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
            "2002:a00:1::1",
            "2002:c0a8:101::",
        ] {
            assert!(
                is_blocked_ip(&ip.parse::<IpAddr>().unwrap()),
                "{ip} must be blocked"
            );
        }
        for ip in ["64:ff9b::808:808", "2002:808:808::1"] {
            assert!(
                !is_blocked_ip(&ip.parse::<IpAddr>().unwrap()),
                "{ip} must be allowed"
            );
        }
    }

    /// The reported time covers the whole exchange, body included, not just the headers.
    #[tokio::test]
    async fn http_hook_elapsed_includes_the_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let head =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n";
            let _ = sock.write_all(head).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = sock.write_all(b"{}").await;
        });
        let spec = http_pre_tool_use_spec(&format!("http://{addr}/hook"), 5000, Default::default());
        let (_, elapsed, _, _) = run_http_hook(
            &spec,
            &http_pre_tool_use_envelope(),
            &http_test_ctx(),
            GateKind::Tool,
        )
        .await;
        assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");
    }

    /// The send-time check holds the hook's own host to the URL rules and leaves any other name alone: with a proxy
    /// configured the client dials the proxy, which may well be on a private address.
    #[test]
    fn dialed_addresses_are_checked_for_the_hook_host_only() {
        let private = ["10.0.0.1:443".parse().unwrap()];
        let public = ["1.1.1.1:443".parse().unwrap()];
        let local = ["127.0.0.1:80".parse().unwrap()];
        let https = Url::parse("https://Hooks.Example.com/x").unwrap();
        assert!(check_dialed(&https, "hooks.example.com", &private).is_err());
        assert!(check_dialed(&https, "hooks.example.com", &public).is_ok());
        assert!(check_dialed(&https, "hooks.example.com.", &private).is_err());
        assert!(check_dialed(&https, "proxy.corp", &private).is_ok());
        let http = Url::parse("http://localhost/x").unwrap();
        assert!(check_dialed(&http, "localhost", &public).is_err());
        assert!(check_dialed(&http, "localhost", &local).is_ok());
    }

    #[tokio::test]
    async fn validate_hook_url_accepts_and_rejects() {
        validate_hook_url("https://1.1.1.1/hook")
            .await
            .expect("public https IP must pass");
        for (url, needle) in [
            ("http://example.com/hook", "https://"),
            ("ftp://example.com/hook", "https://"),
            ("https://10.0.0.1/hook", "blocked"),
            ("https://169.254.169.254/latest/meta-data/", "blocked"),
            ("not a url", "invalid URL"),
            ("https://nonexistent.invalid/hook", "DNS resolution failed"),
        ] {
            let err = validate_hook_url(url).await.expect_err("must reject");
            assert!(err.contains(needle), "for {url}, got: {err}");
        }
    }

    use crate::config::HookSpec;
    use crate::event::{HookEventEnvelope, HookEventName, HookPayload};
    use crate::test_support::with_env_var;

    fn http_pre_tool_use_spec(
        raw_url: &str,
        timeout_ms: u64,
        extra_env: std::collections::HashMap<String, String>,
    ) -> HookSpec {
        HookSpec {
            name: "test-http-hook".into(),
            event: HookEventName::PreToolUse,
            handler_type: crate::config::HandlerType::Http,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: None,
            command_raw: None,
            args: None,
            shell: None,
            url: Some(raw_url.to_string()),
            url_raw: Some(raw_url.to_string()),
            timeout_ms,
            fail_closed: false,
            source_dir: std::env::temp_dir(),
            extra_env,
            layer: crate::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }
    }

    /// `failClosed` on an HTTP hook: an allow with a non-success status, or an unreadable body, is refused; the same
    /// responses stay allows without the flag, and a clean allow and an empty 200 are untouched.
    #[test]
    fn fail_closed_http_does_not_accept_unreadable_or_failed_allows() {
        let mut spec = http_pre_tool_use_spec("https://example.com/hook", 5000, Default::default());
        let enforce = |spec: &HookSpec, body: &str, status: StatusCode| {
            let result = parse_http_blocking_result(body, status, "test-http-hook");
            crate::runner::enforce_fail_closed(
                spec,
                GateKind::Tool,
                result,
                crate::runner::gate_output_flaw(GateKind::Tool, body.as_bytes(), true, false),
                (!status.is_success()).then(|| format!("HTTP status {status}")),
            )
        };
        let allowing = |result: &HookRunnerResult| matches!(result, HookRunnerResult::Allow { .. });

        for (body, status) in [
            (r#"{"decision":"#, StatusCode::OK),
            ("<html>captive portal</html>", StatusCode::OK),
            (r#"{"decision":"allow"}"#, StatusCode::BAD_GATEWAY),
            (r#"{"decison":"deny"}"#, StatusCode::OK),
        ] {
            assert!(
                allowing(&enforce(&spec, body, status)),
                "default keeps today's allow: {body}"
            );
        }
        spec.fail_closed = true;
        for (body, status) in [
            (r#"{"decision":"#, StatusCode::OK),
            (r#"{"decision":"deny"}oops"#, StatusCode::OK),
            (r#"{"decison":"deny"}"#, StatusCode::OK),
            ("<html>captive portal</html>", StatusCode::OK),
            (r#"{"decision":"allow"}"#, StatusCode::BAD_GATEWAY),
        ] {
            assert!(
                matches!(enforce(&spec, body, status), HookRunnerResult::Failed(_)),
                "fail-closed must not allow: {body} {status}"
            );
        }
        // Non-JSON whitespace around a deny: the lenient parser cannot read it (so it is "treated as allow"), and the
        // strict check must not trim it away either.
        let deny = r#"{"decision":"deny","reason":"no"}"#;
        let odd: Vec<String> = ["\u{0c}", "\u{a0}", "\u{2028}"]
            .iter()
            .flat_map(|w| {
                [
                    format!("{deny}{w}"),
                    format!("{w}{deny}"),
                    format!("{w}{deny}{w}"),
                ]
            })
            .collect();
        for body in &odd {
            for mode in [GateKind::Tool, GateKind::Prompt] {
                assert!(
                    crate::runner::gate_output_flaw(mode, body.as_bytes(), true, false).is_some(),
                    "strict check must flag {body:?} on {mode:?}"
                );
            }
            assert!(
                matches!(
                    enforce(&spec, body, StatusCode::OK),
                    HookRunnerResult::Failed(_)
                ),
                "fail-closed must not allow {body:?}"
            );
        }
        for body in [format!(" \t\r\n{deny}\n"), String::new()] {
            for mode in [GateKind::Tool, GateKind::Prompt] {
                assert_eq!(
                    crate::runner::gate_output_flaw(mode, body.as_bytes(), true, false),
                    None,
                    "{body:?}"
                );
            }
        }
        spec.fail_closed = false;
        for body in &odd {
            assert!(
                allowing(&enforce(&spec, body, StatusCode::OK)),
                "flag off keeps today\u{27}s allow: {body:?}"
            );
        }
        spec.fail_closed = true;
        for (body, status) in [
            ("", StatusCode::OK),
            (r#"{"decision":"allow"}"#, StatusCode::OK),
        ] {
            assert!(allowing(&enforce(&spec, body, status)), "{body}");
        }
        assert!(matches!(
            enforce(
                &spec,
                r#"{"decision":"deny","reason":"no"}"#,
                StatusCode::OK
            ),
            HookRunnerResult::Deny { .. }
        ));
    }

    fn http_pre_tool_use_envelope() -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::PreToolUse,
            session_id: "test".into(),
            cwd: "/tmp".into(),
            workspace_root: "/tmp".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: HookPayload::PreToolUse {
                tool_name: "test".into(),
                tool_use_id: "id-1".into(),
                tool_input: serde_json::json!({}),
                tool_input_truncated: Default::default(),
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            },
        }
    }

    fn http_test_ctx() -> crate::runner::RunContext<'static> {
        crate::runner::RunContext {
            session_id: "test",
            workspace_root: "/tmp",
            process_scope: None,
            mcp: None,
            model: None,
        }
    }

    /// P70a follow-up (decision after Astra f1 #2, f2 #6, f3 #2, f8 #2, f9 #1, f10 #1): an HTTP hook URL is NOT filled
    /// with the key the user saved, directly or through its `env` map. A URL is an identifier that Fuigo and its HTTP
    /// stack record (`HttpInfo`, validation and DNS errors, the connector's own debug log), so the reference stays as
    /// written; only an exported key expands there, as before. (A command hook does get the key: `runner::command`.)
    #[tokio::test]
    async fn run_http_hook_url_is_not_filled_with_the_saved_key() {
        crate::test_support::install_p70a_key_resolver();
        let key = crate::test_support::P70A_TEST_KEY;
        let json = serde_json::json!({ "hooks": { "PreToolUse": [ { "hooks": [
            { "type": "http", "url": "https://10.0.0.1/hook?k=${FUIGO_API_KEY}" },
            { "type": "http", "url": "https://10.0.0.1/hook?k=${TOKEN}", "env": { "TOKEN": "${FUIGO_API_KEY}" } },
        ] } ] } })
        .to_string();
        let (specs, errors) = crate::config::parse_hook_file_with_key_naming(
            &json,
            std::path::Path::new("/tmp/p70a-http-hooks.json"),
            true,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs.len(), 2);
        for spec in &specs {
            let (result, _, info, _) = run_http_hook(
                spec,
                &http_pre_tool_use_envelope(),
                &http_test_ctx(),
                GateKind::Tool,
            )
            .await;
            let info = info.expect("HttpInfo is present on the SSRF block path");
            assert_eq!(
                info.expanded_url, "https://10.0.0.1/hook?k=${FUIGO_API_KEY}",
                "{}",
                spec.name
            );
            assert!(
                !format!("{info:?} {result:?}").contains(key),
                "the saved key reached an HTTP hook record"
            );
        }
    }

    #[tokio::test]
    async fn run_http_hook_uses_post_expansion_url_for_ssrf() {
        let mut extra_env = std::collections::HashMap::new();
        extra_env.insert("INTERNAL_HOST_SSRF".to_string(), "10.0.0.1".to_string());

        let url_template = "https://${INTERNAL_HOST_SSRF}/hook";
        let spec = http_pre_tool_use_spec(url_template, 1000, extra_env);
        let envelope = http_pre_tool_use_envelope();
        let ctx = http_test_ctx();
        let (result, _, info, _) = run_http_hook(&spec, &envelope, &ctx, GateKind::Tool).await;

        match result {
            crate::runner::HookRunnerResult::Failed(reason) => {
                assert!(
                    reason.contains("blocked") || reason.contains("SSRF"),
                    "expected SSRF block message, got: {reason}"
                );
            }
            other => panic!("expected SSRF Failed, got {other:?}"),
        }

        let info = info.expect("HttpInfo should be present for SSRF block path");
        assert_eq!(
            info.expanded_url, "https://10.0.0.1/hook",
            "HttpInfo.expanded_url must reflect the post-expansion URL (the actual target SSRF blocked)"
        );
        assert_eq!(
            info.source_url.as_deref(),
            Some("https://${INTERNAL_HOST_SSRF}/hook"),
            "HttpInfo.source_url must mirror HookSpec::url_raw"
        );
    }

    #[tokio::test]
    async fn run_http_hook_scrubs_url_from_reqwest_error() {
        let secret = "ghp\x5fVERY_REAL_SECRET_TOKEN_42";
        let mut extra_env = std::collections::HashMap::new();
        extra_env.insert("RUNTIME_HOST".to_string(), "192.0.2.1".to_string());
        extra_env.insert("MY_TOKEN".to_string(), secret.to_string());

        let url_template = "https://${RUNTIME_HOST}/check?token=${MY_TOKEN}";
        let spec = http_pre_tool_use_spec(url_template, 500, extra_env);
        let envelope = http_pre_tool_use_envelope();
        let ctx = http_test_ctx();

        let (result, _, info, _) = run_http_hook(&spec, &envelope, &ctx, GateKind::Tool).await;

        let error_text = match result {
            crate::runner::HookRunnerResult::Failed(reason)
            | crate::runner::HookRunnerResult::TimedOut(reason) => reason,
            other => panic!("expected Failed, got {other:?}"),
        };

        assert!(
            !error_text.contains(secret),
            "secret leaked into error text: {error_text}"
        );

        if !error_text.contains("timed out") {
            assert!(
                error_text.contains("${RUNTIME_HOST}") || error_text.contains("${MY_TOKEN}"),
                "expected error to reference the raw URL form, got: {error_text}"
            );
        }

        let info = info.expect("HttpInfo should be present for connection failures too");
        assert_eq!(
            info.expanded_url,
            "https://192.0.2.1/check?token=ghp\x5fVERY_REAL_SECRET_TOKEN_42"
        );
        assert_eq!(info.source_url.as_deref(), Some(url_template));
    }

    #[allow(clippy::disallowed_methods)] // local mock-server test; no TLS policy applies
    #[tokio::test]
    async fn hook_client_does_not_follow_redirects() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                server_requests.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let response = "HTTP/1.1 302 Found\r\n\
                     Location: http://169.254.169.254/latest/meta-data/\r\n\
                     Content-Length: 0\r\n\r\n";
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });

        let url = Url::parse(&format!("http://{addr}/hook")).unwrap();
        let client = build_hook_client(&url, Duration::from_millis(5000));
        let resp = client
            .post(format!("http://{addr}/hook"))
            .body("{}")
            .send()
            .await
            .expect("request should succeed without following the redirect");

        assert_eq!(
            resp.status().as_u16(),
            302,
            "redirect must be surfaced, not followed"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "client must not issue a second request to the redirect target"
        );
    }

    /// A 200 body the size cap cut off (1 MiB of spaces, then the start of a decision) fails a fail-closed HTTP gate; it
    /// is an allow without the flag, as before. A body of exactly the cap is complete, not truncated.
    #[allow(clippy::disallowed_methods)] // local mock-server test; no TLS policy applies
    #[tokio::test]
    async fn fail_closed_http_denies_a_body_cut_off_by_the_size_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let first_line_long = String::from_utf8_lossy(&buf).contains("POST /long");
                let body = if first_line_long {
                    format!("{}{{\"decision\":", " ".repeat(MAX_OUTPUT_BYTES + 1))
                } else {
                    format!(
                        "{}{}",
                        " ".repeat(MAX_OUTPUT_BYTES - 20),
                        r#"{"decision":"allow"}"#
                    )
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let run = |path: &str, fail_closed: bool| {
            let mut spec =
                http_pre_tool_use_spec(&format!("http://{addr}{path}"), 20000, Default::default());
            spec.fail_closed = fail_closed;
            async move {
                run_http_hook(
                    &spec,
                    &http_pre_tool_use_envelope(),
                    &http_test_ctx(),
                    GateKind::Tool,
                )
                .await
                .0
            }
        };
        assert!(
            matches!(run("/long", false).await, HookRunnerResult::Allow { .. }),
            "default keeps today's allow"
        );
        match run("/long", true).await {
            HookRunnerResult::Failed(reason) => assert!(reason.contains("size cap"), "{reason}"),
            other => panic!("fail-closed must not allow a truncated body: {other:?}"),
        }
        assert!(
            matches!(run("/exact", true).await, HookRunnerResult::Allow { .. }),
            "a body of exactly the cap is complete"
        );
    }

    /// Without the flag an HTTP hook that sends a valid deny padded to exactly the cap, and then breaks the stream, must
    /// still deny: the reader stops at the cap without another read, as before. With the flag the look-ahead error fails closed.
    #[allow(clippy::disallowed_methods)] // local mock-server test; no TLS policy applies
    #[tokio::test]
    async fn http_deny_at_exactly_the_cap_survives_a_broken_stream_without_the_flag() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let deny = r#"{"decision":"deny","reason":"stop"}"#;
                let body = format!("{deny}{}", " ".repeat(MAX_OUTPUT_BYTES - deny.len()));
                assert_eq!(body.len(), MAX_OUTPUT_BYTES);
                let head =
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket
                    .write_all(format!("{:x}\r\n", body.len()).as_bytes())
                    .await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.write_all(b"\r\n").await;
                let _ = socket.flush().await;
                // no terminating chunk: end the stream early (the client sees an incomplete message)
                let _ = socket.shutdown().await;
            }
        });

        let run = |fail_closed: bool| {
            let mut spec =
                http_pre_tool_use_spec(&format!("http://{addr}/deny"), 20000, Default::default());
            spec.fail_closed = fail_closed;
            async move {
                run_http_hook(
                    &spec,
                    &http_pre_tool_use_envelope(),
                    &http_test_ctx(),
                    GateKind::Tool,
                )
                .await
                .0
            }
        };
        assert!(
            matches!(run(false).await, HookRunnerResult::Deny { .. }),
            "the deny read before the break must stand"
        );
        assert!(
            !matches!(run(true).await, HookRunnerResult::Allow { .. }),
            "fail-closed must not allow"
        );
    }

    /// A 200 body that is not valid UTF-8 (a raw 0xFF in an allow's reason) or that repeats a key (the first copy holding
    /// a typo) fails a fail-closed HTTP hook on both gates: lossy decoding and last-copy-wins must not repair the flaw
    /// away. Without the flag both stay allows, as before; valid non-ASCII UTF-8 is an allow either way.
    #[allow(clippy::disallowed_methods)] // local mock-server test; no TLS policy applies
    #[tokio::test]
    async fn fail_closed_http_judges_the_raw_body_on_both_gates() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let request = String::from_utf8_lossy(&buf);
                let body: Vec<u8> = if request.contains("POST /tool-utf8") {
                    b"{\"decision\":\"allow\",\"reason\":\"\xff\"}".to_vec()
                } else if request.contains("POST /prompt-utf8") {
                    b"{\"decision\":\"approve\",\"reason\":\"\xff\"}".to_vec()
                } else if request.contains("POST /dup") {
                    br#"{"hookSpecificOutput":{"permissionDecison":"deny"},"hookSpecificOutput":{}}"#.to_vec()
                } else {
                    r#"{"systemMessage":"café ✓ 日本語"}"#.as_bytes().to_vec()
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            }
        });

        let run = |path: &str, mode: GateKind, fail_closed: bool| {
            let mut spec =
                http_pre_tool_use_spec(&format!("http://{addr}{path}"), 20000, Default::default());
            spec.fail_closed = fail_closed;
            async move {
                run_http_hook(&spec, &http_pre_tool_use_envelope(), &http_test_ctx(), mode)
                    .await
                    .0
            }
        };
        let allowing = |result: &HookRunnerResult| {
            matches!(
                result,
                HookRunnerResult::Allow { .. } | HookRunnerResult::Success
            )
        };
        for (path, mode) in [
            ("/tool-utf8", GateKind::Tool),
            ("/dup", GateKind::Tool),
            ("/prompt-utf8", GateKind::Prompt),
            ("/dup", GateKind::Prompt),
        ] {
            let result = run(path, mode, false).await;
            assert!(
                allowing(&result),
                "default keeps today's allow: {path} {mode:?}: {result:?}"
            );
            match run(path, mode, true).await {
                HookRunnerResult::Failed(reason) => {
                    assert!(
                        reason.contains("UTF-8") || reason.contains("duplicate key"),
                        "{path} {mode:?}: {reason}"
                    )
                }
                other => panic!("fail-closed must not allow {path} {mode:?}: {other:?}"),
            }
        }
        for mode in [GateKind::Tool, GateKind::Prompt] {
            for flag in [true, false] {
                let result = run("/ok", mode, flag).await;
                assert!(
                    allowing(&result),
                    "valid UTF-8 stays an allow: {mode:?} flag {flag}: {result:?}"
                );
            }
        }
    }

    /// The upstream-shaped prompt document (context only, no decision) is an allow under the flag on an HTTP prompt hook;
    /// an unknown key in it is a failure.
    #[test]
    fn fail_closed_http_prompt_accepts_the_upstream_context_shape() {
        let ok = r#"{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"ctx"}}"#;
        assert_eq!(
            crate::runner::gate_output_flaw(GateKind::Prompt, ok.as_bytes(), true, false),
            None
        );
        assert!(matches!(
            parse_http_prompt_result(ok, StatusCode::OK, "h"),
            HookRunnerResult::Allow { .. }
        ));
        let typo = r#"{"hookSpecificOutput":{"additionalContxt":"ctx"}}"#;
        assert!(
            crate::runner::gate_output_flaw(GateKind::Prompt, typo.as_bytes(), true, false)
                .is_some()
        );
        assert_eq!(
            crate::runner::gate_output_flaw(GateKind::Prompt, b"{}", true, false),
            None
        );
    }

    #[tokio::test]
    async fn url_unresolved_var_fails_validation() {
        let key = "FUIGO_HOOKS_HTTP_TEST_UNRESOLVED";
        let expanded = with_env_var(key, None, || {
            let extra = std::collections::HashMap::new();
            crate::env_expand::expand_env_vars_with_extra(
                &format!("https://${{{key}}}/check"),
                &extra,
            )
        });
        assert!(expanded.contains(&format!("${{{key}}}")));
        let result = validate_hook_url(&expanded).await;
        assert!(result.is_err(), "expected invalid URL error, got Ok");
    }
}
