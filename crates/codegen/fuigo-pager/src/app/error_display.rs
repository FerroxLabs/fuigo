//! User-facing formatting for terminal request / API errors.
//!
//! Turns raw ACP / `RetryState` dumps (`API error (status 500): {"error":…}`) into the same kind of short warning banner used for 401 re-auth.

use fuigo_shell::sampling::error_verdicts::ErrorVerdicts;

/// Wire `RetryState::Failed.error_type` values the pager understands.
/// The vocabulary is the shell's `SamplingErrorKind::as_str` tags plus its special-cased tags (`context_length`, `legacy_auth`, …).
/// Unknown strings map to [`WireErrorType::Other`] rather than being matched as raw `&str` at call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireErrorType {
    Auth,
    AuthTransient,
    LegacyAuth,
    /// P42: the session token was withheld because the destination may not receive it. Fixed by
    /// configuration (`[endpoints]`), never by retrying or signing in, so its copy carries no retry advice.
    AuthDestinationRefused,
    ChatgptSignIn,
    ContextLength,
    EncryptedContentMismatch,
    DiskFull,
    Api,
    Http,
    IdleTimeout,
    EmptyResponse,
    Serialization,
    RateLimited,
    MaxTokensTruncation,
    Other,
}

impl WireErrorType {
    /// Only the pager-special tags are matched here; the shared vocabulary routes through `SamplingErrorKind`'s `FromStr`.
    /// That keeps a single string table, so a kind added there classifies here automatically.
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let Some(s) = raw else {
            return Self::Other;
        };
        match s {
            "auth_transient" => Self::AuthTransient,
            "legacy_auth" => Self::LegacyAuth,
            s if s
                == fuigo_shell::extensions::notification::AUTH_DESTINATION_REFUSED_ERROR_TYPE =>
            {
                Self::AuthDestinationRefused
            }
            s if s == fuigo_shell::extensions::notification::CONTEXT_LENGTH_ERROR_TYPE => {
                Self::ContextLength
            }
            "encrypted_content_mismatch" => Self::EncryptedContentMismatch,
            s if s == fuigo_shell::extensions::notification::DISK_FULL_ERROR_TYPE => Self::DiskFull,
            s => s
                .parse::<fuigo_shell::sampling::error::SamplingErrorKind>()
                .map(Into::into)
                .unwrap_or(Self::Other),
        }
    }
}

/// Absent stays `None`, which keeps the untyped-text recovery available; every place a kind comes off the wire uses this mapping.
/// An unknown kind (a newer shell's) parses to `Some(Other)`, so it is never text-sniffed into a different classification.
pub(crate) fn wire_error_kind(raw: Option<&str>) -> Option<WireErrorType> {
    raw.map(|s| WireErrorType::parse(Some(s)))
}

/// The shared vocabulary maps 1:1 onto the pager's wire types; kinds without their own copy render as [`Self::Other`].
impl From<fuigo_shell::sampling::error::SamplingErrorKind> for WireErrorType {
    fn from(kind: fuigo_shell::sampling::error::SamplingErrorKind) -> Self {
        use fuigo_shell::sampling::error::SamplingErrorKind as K;
        match kind {
            K::Auth => Self::Auth,
            K::ChatgptRouteClosed | K::ChatgptSignInRefused => Self::ChatgptSignIn,
            K::Http => Self::Http,
            K::Api => Self::Api,
            K::Serialization => Self::Serialization,
            K::IdleTimeout => Self::IdleTimeout,
            K::RateLimited => Self::RateLimited,
            K::EmptyResponse => Self::EmptyResponse,
            K::MaxTokensTruncation => Self::MaxTokensTruncation,
            K::DoomLoopDetected | K::Cancelled => Self::Other,
        }
    }
}

/// Clean banner for a terminal request failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormattedRequestFailure {
    pub status: Option<u16>,
    pub headline: String,
    pub detail: String,
    pub(crate) wire: WireErrorType,
}

/// `Headline: detail` (headline alone when there is no detail).
/// Shared with the scrollback block so the two renderings can't drift.
pub(crate) fn banner_message(headline: &str, detail: &str) -> String {
    if detail.is_empty() {
        headline.to_string()
    } else {
        format!("{headline}: {detail}")
    }
}

impl FormattedRequestFailure {
    pub(crate) fn message(&self) -> String {
        banner_message(&self.headline, &self.detail)
    }

    pub(crate) fn into_session_event(self) -> crate::scrollback::blocks::SessionEvent {
        crate::scrollback::blocks::SessionEvent::RequestFailed {
            status: self.status,
            headline: self.headline,
            detail: self.detail,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RetryLabelStyle {
    /// Composer / turn-status: `Retrying (attempt N)...`
    Status,
    /// Title bar and subagent activity: `Retrying (N/M)`
    Compact,
}

/// `{headline} | Retrying …` using [`format_request_failure`] headlines, else the bare retry clause.
pub(crate) fn format_retry_activity_label(
    attempt: u32,
    max_retries: u32,
    reason: &str,
    error_type: Option<&str>,
    verdicts: Option<&ErrorVerdicts>,
    style: RetryLabelStyle,
) -> String {
    let base = retry_clause(attempt, max_retries, style);
    match classified_retry_headline(reason, error_type, verdicts) {
        Some(headline) => format!("{headline} | {base}"),
        None => base,
    }
}

pub(crate) fn retry_clause(attempt: u32, max_retries: u32, style: RetryLabelStyle) -> String {
    // Longer headline plus U+2026 wraps this status row into the prompt.
    match style {
        RetryLabelStyle::Status => format!("Retrying (attempt {attempt})..."),
        RetryLabelStyle::Compact => format!("Retrying ({attempt}/{max_retries})"),
    }
}

fn classified_retry_headline(
    reason: &str,
    error_type: Option<&str>,
    verdicts: Option<&ErrorVerdicts>,
) -> Option<String> {
    let reason = reason.trim();
    let kind = wire_error_kind(error_type);
    if reason.is_empty() && kind.is_none() {
        return None;
    }
    let formatted = format_request_failure_typed(None, kind, reason, verdicts);
    let generic = formatted.status.is_none() && matches!(formatted.wire, WireErrorType::Other);
    if generic {
        None
    } else {
        Some(formatted.headline)
    }
}

/// Format a terminal request / API error for the TUI.
///
/// `status` is preferred when the caller already parsed it (ACP `http_status` field).
/// Otherwise the status is recovered from the message text.
///
/// Shape: `Headline (code): optional why. What to do.`
/// Server text is kept only when it adds information.
/// It is dropped for server faults (5xx bodies are internal detail like "upstream exploded") and when it echoes the headline.
/// A status-level next step is always kept when we have one.
pub(crate) fn format_request_failure(
    status: Option<u16>,
    error_type: Option<WireErrorType>,
    raw: &str,
) -> FormattedRequestFailure {
    format_request_failure_typed(status, error_type, raw, None)
}

/// [`format_request_failure`] reading what it must infer from the failure (the status the text names, a truncation
/// message, a transport dump) from `verdicts` when the shell sent them (P119), never from `raw`: the shell may have
/// replaced a credential inside `raw`, and a decision must not change because of that. Without verdicts (an older
/// shell, whose text is unscrubbed) `raw` is read with the same functions the shell uses to compute them.
pub(crate) fn format_request_failure_typed(
    status: Option<u16>,
    error_type: Option<WireErrorType>,
    raw: &str,
    verdicts: Option<&ErrorVerdicts>,
) -> FormattedRequestFailure {
    let sniffed;
    let verdicts = match verdicts {
        Some(verdicts) => verdicts,
        None => {
            sniffed = ErrorVerdicts::sniffed_from(raw);
            &sniffed
        }
    };
    let untyped = error_type.is_none();
    let wire = if truncation_recovered_from_untyped_raw(error_type, verdicts) {
        WireErrorType::MaxTokensTruncation
    } else {
        error_type.unwrap_or(WireErrorType::Other)
    };
    // A sniffed status must not demote a dedicated wire-type headline to generic status copy
    // An `auth_transient` message contains "Unauthorized (401)", so only `Api` and `Other` recover a status from the text
    let status = status.or_else(|| {
        matches!(wire, WireErrorType::Api | WireErrorType::Other)
            .then_some(verdicts.http_status)
            .flatten()
    });
    let wire = refine_untyped_wire(wire, untyped, status, verdicts);
    let raw = if wire == WireErrorType::ChatgptSignIn {
        raw.trim_end_matches(fuigo_sampling_types::error::MODEL_CLI_HINT)
    } else {
        raw
    };
    let extracted = extract_error_detail(raw);
    let mut class = classify(status, wire);
    // A status-less `api` error proves no server fault (a 403 content-safety block arrives this way): its readable detail is the message
    // Only the headline and the canned `why` give way to it. The next step survives, because a
    // status-less `api` failure is often transient with a detail that is not self-explanatory ("stream
    // closed mid-response") and dropping the advice there left the user a reason and no guidance, which
    // 1.0.17 did not do. It is `API_NEXT_STEP` and not `class.action`: the class's action also carries
    // `API_SERVER_FAULT_WHY`, and pairing a content-policy rejection with "Something went wrong on our
    // side" tells the user their own request was a Fuigo outage.
    if status.is_none()
        && wire == WireErrorType::Api
        && let Some(detail) = extracted.as_deref()
        && !is_headline_echo(detail, &class.headline)
    {
        class = Classified {
            headline: "Request failed".to_string(),
            action: Some(API_NEXT_STEP),
            default_why: None,
        };
    }
    let why = extracted
        .filter(|d| !is_server_fault(status) && !is_headline_echo(d, &class.headline))
        .or_else(|| class.default_why.map(str::to_string));
    let detail = compose_detail(why.as_deref(), class.action);
    FormattedRequestFailure {
        status,
        headline: class.headline,
        detail,
        wire,
    }
}

/// Whether a fully untyped raw is `SamplingError::MaxTokensTruncation`'s flattened text.
/// A present-but-unknown error type is a newer shell's kind and is never reclassified.
/// An embedded HTTP status also disqualifies: an upstream body may quote the truncation phrase, and status copy wins.
///
/// TODO: error-kind-fallback-removal — this recovery is a version shim for terminals that predate the typed `errorKind`/`error_kind` fields.
/// Those are old shells, and `updates.jsonl` replays they recorded.
/// It is also the only truncation classifier for the exhausted-retry path, which passes no error type at all.
/// Removing it once fleets converge would silently regress that path; type the `RetryState::Exhausted` reason first.
fn truncation_recovered_from_untyped_raw(
    error_type: Option<WireErrorType>,
    verdicts: &ErrorVerdicts,
) -> bool {
    error_type.is_none() && verdicts.http_status.is_none() && verdicts.max_tokens_truncation
}

fn refine_untyped_wire(
    wire: WireErrorType,
    untyped: bool,
    status: Option<u16>,
    verdicts: &ErrorVerdicts,
) -> WireErrorType {
    match wire {
        WireErrorType::Other if untyped && status.is_none() => {
            // SamplingError::Http Display is `request error: {source}`.
            if verdicts.http_dump {
                WireErrorType::Http
            } else {
                wire
            }
        }
        typed => typed,
    }
}

struct Classified {
    headline: String,
    /// What the user can do. Omitted when we have no real next step.
    action: Option<&'static str>,
    /// Used only when the server body added nothing.
    default_why: Option<&'static str>,
}

/// The two halves of the `api` class's advice, kept apart because only one of them is always true.
///
/// `API_SERVER_FAULT_WHY` is a CAUSE claim: it holds when nothing contradicts it, and it is wrong the
/// moment the provider hands back a reason of its own (a content-safety block arrives as a status-less
/// `api` error). `API_NEXT_STEP` is advice, and holds either way. Composed by [`compose_detail`] they
/// read as the single sentence 1.0.17 shipped.
const API_SERVER_FAULT_WHY: &str = "Something went wrong on our side.";
const API_NEXT_STEP: &str = "Wait a minute and send again.";

fn classify(status: Option<u16>, wire: WireErrorType) -> Classified {
    if let Some(code) = status {
        let (prefix, action, default_why) = match code {
            400 | 422 => (
                "Bad request",
                None,
                Some("The server rejected this request."),
            ),
            403 => (
                "Request denied",
                None,
                Some("You don't have permission to do this."),
            ),
            404 => (
                "Not found",
                Some("Run /model to pick another."),
                Some("This model isn't available."),
            ),
            408 | 504 => (
                "Request timed out",
                Some("Try again shortly."),
                Some("The server took too long to respond."),
            ),
            409 => (
                "Conflict",
                Some("Try again."),
                Some("The request conflicted with the current state."),
            ),
            413 => (
                "Request too large",
                Some("Shorten the message or take it back with /rewind, or run /compact."),
                None,
            ),
            429 => (
                "Rate limited",
                Some("Try again later."),
                Some("You've hit the rate limit for your plan."),
            ),
            502 | 503 => (
                "Service unavailable",
                Some("The service is busy. Wait a minute and send again."),
                None,
            ),
            100..=399 => (
                "Request failed",
                None,
                Some("The request did not complete successfully."),
            ),
            400..=499 => (
                "Request failed",
                None,
                Some("The server rejected this request."),
            ),
            _ => (
                "Server error",
                Some("Something went wrong on our side. Wait a minute and send again."),
                None,
            ),
        };
        return Classified {
            headline: format!("{prefix} ({code})"),
            action,
            default_why,
        };
    }
    let (headline, action, default_why) = match wire {
        WireErrorType::IdleTimeout => (
            "No response from the model",
            Some("Try sending again."),
            Some("It may be stuck."),
        ),
        WireErrorType::EmptyResponse => (
            "Empty response",
            Some("Try sending again."),
            Some("The model returned no content."),
        ),
        WireErrorType::Serialization => (
            "Couldn't read the response",
            Some("Try sending again."),
            None,
        ),
        WireErrorType::Http => (
            "Connection failed",
            Some("Check your network and try again."),
            None,
        ),
        WireErrorType::MaxTokensTruncation => (
            "Response truncated",
            None,
            Some("The model hit its output limit."),
        ),
        WireErrorType::RateLimited => (
            "Rate limited",
            Some("Try again later."),
            Some("You've hit the rate limit for your plan."),
        ),
        WireErrorType::Api => (
            "Server error",
            Some(API_NEXT_STEP),
            Some(API_SERVER_FAULT_WHY),
        ),
        WireErrorType::ChatgptSignIn => ("Request denied", None, None),
        WireErrorType::AuthTransient => (
            "Authentication temporarily unavailable",
            Some("Try sending again in a moment."),
            None,
        ),
        // The shell's message leads with the `[endpoints]` remedy, which becomes the detail; the fallback is the
        // same remedy. No action: retrying or `/login` cannot change where the session token may go.
        WireErrorType::AuthDestinationRefused => (
            "Session token not sent",
            None,
            Some(fuigo_shell::extensions::notification::AUTH_DESTINATION_REFUSED_REMEDY),
        ),
        _ => (
            "Request failed",
            Some("Try sending again."),
            Some("Something went wrong."),
        ),
    };
    Classified {
        headline: headline.to_string(),
        action,
        default_why,
    }
}

/// `why. action`, deduplicating (ignoring case/punctuation) when one already contains the other.
fn compose_detail(why: Option<&str>, action: Option<&str>) -> String {
    match (why, action) {
        (None, None) => String::new(),
        (None, Some(one)) | (Some(one), None) => one.to_string(),
        (Some(why), Some(action)) => {
            let (w, a) = (normalize_phrase(why), normalize_phrase(action));
            if w.contains(&a) || retry_action_repeats_detail(&a, why) {
                why.to_string()
            } else if a.contains(&w) {
                action.to_string()
            } else {
                format!("{}. {action}", why.trim_end_matches('.').trim_end())
            }
        }
    }
}

/// Server-fault responses (5xx) carry internal detail ("upstream exploded") users can't act on, so always use our copy.
/// 429 stays client-side: its body may explain plan limits.
/// A status-less error is never a proven server fault: its readable detail (a content-safety reason, a stream error) is kept.
fn is_server_fault(status: Option<u16>) -> bool {
    status.is_some_and(|code| code >= 500)
}

/// The server body restates the headline (e.g. "Not Found" under a 404).
fn is_headline_echo(detail: &str, headline: &str) -> bool {
    let detail = normalize_phrase(detail);
    let headline = normalize_phrase(headline);
    detail.is_empty() || headline.starts_with(&detail) || detail.starts_with(&headline)
}

/// The retry sentences Fuigo's own messages use, normalised. Only these count as plain retry advice.
const RETRY_PHRASES: &[&str] = &[
    "try again",
    "try sending again",
    "please try again",
    "try again in a moment",
    "try sending again in a moment",
    "try again later",
    "try again shortly",
];

/// True when a whole phrase is exactly one of [`RETRY_PHRASES`] (so an action with an extra step is not).
fn is_retry_phrase(normalized: &str) -> bool {
    RETRY_PHRASES.contains(&normalized)
}

/// True when the normalised retry `action` only repeats the detail's closing retry sentence: the two phrases are equal, or the
/// action is the generic "try sending again" and the detail ends in any plain retry sentence. A longer action ("Try again
/// later.") after a plain "Try again." is kept, so its "later" is not lost.
fn retry_action_repeats_detail(action: &str, detail: &str) -> bool {
    if !is_retry_phrase(action) {
        return false;
    }
    action == "try sending again" && ends_with_retry_sentence(detail)
        || last_sentence_normalized(detail) == action
}

fn last_sentence_normalized(detail: &str) -> String {
    let trimmed = detail.trim_end().trim_end_matches(['.', '!', '?']);
    normalize_phrase(
        trimmed
            .rsplit(['.', '!', '?', '\n'])
            .next()
            .unwrap_or(trimmed),
    )
}

/// True when the last sentence of `detail` is plain retry advice, so the generic retry action would repeat it.
/// A detail that merely mentions the words ("do not try again; upgrade your plan") does not count.
fn ends_with_retry_sentence(detail: &str) -> bool {
    let trimmed = detail.trim_end().trim_end_matches(['.', '!', '?']);
    let last = trimmed
        .rsplit(['.', '!', '?', '\n'])
        .next()
        .unwrap_or(trimmed);
    is_retry_phrase(&normalize_phrase(last))
}

/// Lowercase, alphanumeric words joined by single spaces.
fn normalize_phrase(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Pull an HTTP error status out of a raw dump (the shell's definition, [`fuigo_shell::sampling::error_verdicts::parse_http_status`]).
/// 4xx/5xx only: prose like "status 200" or a year must never classify a failure.
pub(crate) fn parse_http_status(raw: &str) -> Option<u16> {
    fuigo_shell::sampling::error_verdicts::parse_http_status(raw)
}

fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn extract_error_detail(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return None;
    }

    if let Some(stripped) = strip_retry_prefix(&s) {
        s = stripped;
    }

    if let Some(rest) = strip_api_error_prefix(&s) {
        s = rest;
    }

    // JSON before the URL-clause strip: a URL inside a JSON string would otherwise split the body at its own ": " and leave garbage
    if let Some(json_start) = s.find('{')
        && let Some(extracted) = extract_from_json(&s[json_start..])
    {
        s = extracted;
    }

    s = strip_from_url_clause(&s);

    // Prefer the "X is not in your available models" sentence when present (before dropping the Model/Auth/Version dump that contains it)
    if let Some(idx) = s.find("is not in your available models") {
        let line_start = s[..idx].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line_end = s[idx..].find('\n').map(|i| idx + i).unwrap_or(s.len());
        let snippet = s[line_start..line_end].trim();
        if !snippet.is_empty() {
            s = snippet.to_string();
        }
    } else {
        for marker in ["\n\n  Model:", "\n  Model:", "\n\nModel:", "\nModel:"] {
            if let Some(idx) = s.find(marker) {
                s.truncate(idx);
                break;
            }
        }
    }

    clean_detail(&s)
}

fn strip_retry_prefix(s: &str) -> Option<String> {
    let rest = s.strip_prefix("failed after ")?;
    let idx = rest.find(" retries: ")?;
    Some(rest[idx + " retries: ".len()..].to_string())
}

fn strip_api_error_prefix(s: &str) -> Option<String> {
    let start = find_ignore_ascii_case(s, "API error (status ")?;
    let after = &s[start + "API error (status ".len()..];
    let colon = after.find("): ")?;
    Some(after[colon + 3..].trim().to_string())
}

fn strip_from_url_clause(s: &str) -> String {
    // For "Unauthorized (401) from https://…: body", keep the body when present, otherwise drop the URL clause
    if let Some(from) = find_ignore_ascii_case(s, " from http") {
        let after_from = &s[from + " from ".len()..];
        if let Some(colon) = after_from.find(": ") {
            let body = after_from[colon + 2..].trim();
            if !body.is_empty() && !body.starts_with("http") {
                return body.to_string();
            }
        }
        return s[..from].trim().to_string();
    }
    s.to_string()
}

fn extract_from_json(s: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(s.trim()).ok()?;
    if let Some(err) = value.get("error") {
        if let Some(msg) = err.as_str().filter(|m| !m.is_empty()) {
            return Some(msg.to_string());
        }
        if let Some(msg) = err
            .get("message")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
        {
            return Some(msg.to_string());
        }
    }
    value
        .get("message")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .map(str::to_string)
}

fn clean_detail(s: &str) -> Option<String> {
    let sanitized = crate::app::effects::sanitize_user_error(s.trim());
    let stripped = strip_urls(&sanitized);
    let t = stripped.trim();
    if t.is_empty() || is_noise_detail(t) {
        return None;
    }
    Some(t.to_string())
}

/// Remove `http(s)://…` tokens so no endpoint leaks into a banner; `sanitize_user_error` only rewrites known service names, not URLs.
/// Also drops the `for url (…)` clause reqwest wraps its URL in.
fn strip_urls(s: &str) -> String {
    if !s.contains("http://") && !s.contains("https://") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let Some(i) = rest
            .find("http://")
            .into_iter()
            .chain(rest.find("https://"))
            .min()
        else {
            out.push_str(rest);
            break;
        };
        let url_end = rest[i..]
            .find(|c: char| c.is_whitespace() || c == ')')
            .map_or(rest.len(), |e| i + e);
        let head = &rest[..i];
        let head = head
            .strip_suffix("for url (")
            .or_else(|| head.strip_suffix('('))
            .unwrap_or(head);
        out.push_str(head);
        rest = rest[url_end..]
            .strip_prefix(')')
            .unwrap_or(&rest[url_end..]);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Bodies that just restate an HTTP reason phrase or generic filler add nothing over the headline and canned copy.
fn is_noise_detail(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "internal server error"
            | "internal error"
            | "server error"
            | "forbidden"
            | "unauthorized"
            | "bad request"
            | "not found"
            | "error"
            | "unknown error"
            | "unknown"
            | "none"
            | "ok"
            | "request error"
            | "model does not exist"
            | "model not found"
            | "too many requests"
            | "payment required"
            | "gateway timeout"
            | "request timeout"
            | "conflict"
            | "service unavailable"
            | "bad gateway"
            | "payload too large"
            | "request entity too large"
            | "overloaded"
    ) || lower.starts_with("json-rpc")
        || lower.starts_with("request error -")
        || s.starts_with('{')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W3B item 1: a bridge message that already ends in "Try again." must not get "Try sending again." after it.
    fn sentences_starting_with_try(text: &str) -> usize {
        text.split(". ")
            .filter(|sentence| sentence.trim_start().starts_with("Try"))
            .count()
    }

    #[test]
    fn leader_restart_messages_carry_retry_advice_once() {
        use crate::acp::leader_bridge::{LOST_REQUEST_ERROR_MESSAGE, STALE_REQUEST_ERROR_MESSAGE};
        for raw in [STALE_REQUEST_ERROR_MESSAGE, LOST_REQUEST_ERROR_MESSAGE] {
            let formatted = format_request_failure(None, None, raw);
            let text = formatted.message();
            assert_eq!(sentences_starting_with_try(&text), 1, "{text}");
            assert!(!text.contains("Try sending again"), "{text}");
        }
    }

    #[test]
    fn compose_detail_keeps_the_action_unless_both_are_plain_retry_advice() {
        // A provider detail that merely mentions the words keeps Fuigo's own action.
        let t = compose_detail(
            Some("do not try again; upgrade your plan."),
            Some("Try sending again."),
        );
        assert!(t.contains("Try sending again."), "{t}");
        let t = compose_detail(
            Some("try a smaller file, then run again"),
            Some("Try sending again."),
        );
        assert!(t.contains("Try sending again."), "{t}");
        // An action with an extra step is kept after a detail ending in a retry sentence.
        let t = compose_detail(
            Some("Something broke. Try again."),
            Some("Check your network and try again."),
        );
        assert!(t.contains("Check your network and try again."), "{t}");
        // Plain retry on both sides: shown once.
        let t = compose_detail(
            Some("Something broke. Try again."),
            Some("Try sending again."),
        );
        assert_eq!(t, "Something broke. Try again.");
    }

    #[test]
    fn a_longer_retry_action_is_not_dropped_for_a_plain_try_again_followups2() {
        let t = compose_detail(
            Some("Something broke. Try again."),
            Some("Try again later."),
        );
        assert_eq!(t, "Something broke. Try again. Try again later.");
        // the same phrase on both sides is still shown once
        let t = compose_detail(
            Some("Something broke. Try again later."),
            Some("Try again later."),
        );
        assert_eq!(t, "Something broke. Try again later.");
    }

    #[test]
    fn detail_without_retry_advice_still_gets_try_sending_again() {
        let formatted = format_request_failure(None, None, "connection reset by peer");
        let text = formatted.message();
        assert_eq!(sentences_starting_with_try(&text), 1, "{text}");
        assert!(text.contains("Try sending again."), "{text}");
    }

    /// A status-less error never proves a server fault, so a readable detail is always shown.
    /// A 403 content-safety block reaches the pager as `api` with no status; its reason is the useful part,
    /// and it is shown ahead of the class's next step rather than instead of it (A-R7-3).
    #[test]
    fn status_less_api_error_keeps_a_readable_detail() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "Content violates usage guidelines.",
        );
        assert!(
            formatted
                .message()
                .contains("Content violates usage guidelines"),
            "{}",
            formatted.message()
        );
        // The next step survives with it: the branch replaces the headline and the canned `why`, not the action
        assert!(
            formatted.message().contains("Wait a minute and send again"),
            "{}",
            formatted.message()
        );
        // Nothing readable: the generic server copy stays
        let bare = format_request_failure(None, Some(WireErrorType::Api), "");
        assert_eq!(
            bare.message(),
            "Server error: Something went wrong on our side. Wait a minute and send again."
        );
    }

    /// A-R7-3: a status-less `api` failure that is transient and whose detail does not itself say what to
    /// do. Before this, replacing the whole `Classified` dropped `action` with the headline, so 1.0.17's
    /// "Server error: Something went wrong on our side. Wait a minute and send again." became
    /// "Request failed: stream closed before the response completed." -- the reason, and no next step.
    /// Both halves must be there.
    ///
    /// A-R8-1: only the NEXT STEP half. The `Api` action constant used to conflate a cause claim
    /// ("Something went wrong on our side.") with the next step ("Wait a minute and send again."), so
    /// carrying `class.action` across told the user their provider's reason was a Fuigo outage.
    #[test]
    fn status_less_api_error_keeps_the_next_step_beside_the_detail() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "stream closed before the response completed",
        );
        assert_eq!(formatted.headline, "Request failed");
        assert!(
            formatted
                .detail
                .contains("stream closed before the response completed"),
            "the readable detail survives: {}",
            formatted.detail
        );
        assert!(
            formatted.detail.contains("Wait a minute and send again"),
            "and so does the class's next step: {}",
            formatted.detail
        );
        assert_eq!(
            formatted.message(),
            "Request failed: stream closed before the response completed. Wait a minute and send again."
        );
    }

    /// A-R8-1: the status-less `api` branch exists because a 403 content-safety block arrives that way.
    /// Its detail is the whole answer, and nothing about it is a server fault: the reply must not claim
    /// the failure happened "on our side". The next step stays -- it is advice, not a diagnosis.
    #[test]
    fn status_less_content_safety_block_never_claims_a_server_fault() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "Content violates usage guidelines.",
        );
        assert_eq!(formatted.headline, "Request failed");
        assert_eq!(
            formatted.message(),
            "Request failed: Content violates usage guidelines. Wait a minute and send again."
        );
        assert!(
            !formatted.message().contains("on our side"),
            "a content-policy rejection is not a Fuigo outage: {}",
            formatted.message()
        );
    }

    #[test]
    fn formats_500_json_dump() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            r#"API error (status 500 Internal Server Error): {"error":"upstream exploded","request_id":"abc"}"#,
        );
        assert_eq!(formatted.status, Some(500));
        assert_eq!(formatted.headline, "Server error (500)");
        assert_eq!(
            formatted.detail,
            "Something went wrong on our side. Wait a minute and send again."
        );
        assert_eq!(
            formatted.message(),
            "Server error (500): Something went wrong on our side. Wait a minute and send again."
        );
        assert!(!formatted.message().contains("exploded"));
    }

    /// A parsed provider reason on a 4xx survives the banner formatting end-to-end.
    /// The message shape is what `user_facing_api_error_message` produces via `SamplingError::Api`'s Display.
    /// The sampler's body parser recovers double-encoded relay bodies, so the reason arrives already parsed.
    #[test]
    fn keeps_parsed_provider_reason_on_4xx() {
        let formatted = format_request_failure(
            Some(400),
            Some(WireErrorType::Api),
            "API error (status 400 Bad Request): invalid_request_error: \
             Values detected in request that violate rules: JWT Token",
        );
        assert_eq!(formatted.headline, "Bad request (400)");
        assert!(
            formatted
                .detail
                .contains("Values detected in request that violate rules: JWT Token"),
            "provider reason must survive: {}",
            formatted.detail
        );
    }

    #[test]
    fn untyped_truncation_text_recovers_truncation_copy() {
        // Pre-`errorKind` terminals deliver only the raw string; the literal (not the const) pins the historical wire bytes
        let formatted = format_request_failure(None, None, "response truncated by max_tokens");
        assert_eq!(
            formatted.message(),
            "Response truncated: The model hit its output limit."
        );
    }

    #[test]
    fn untyped_other_errors_keep_generic_fallback() {
        let formatted = format_request_failure(None, None, "connection reset by peer");
        assert_eq!(
            formatted.message(),
            "Request failed: connection reset by peer. Try sending again."
        );
    }

    #[test]
    fn untyped_unknown_kind_is_not_sniff_reclassified() {
        // A genuinely unknown kind (a newer shell's) enters as `Some(Other)` via `wire_error_kind`, not `None`
        // Quoting the truncation phrase must not steal its classification
        let kind = wire_error_kind(Some("a_future_kind"));
        assert_eq!(kind, Some(WireErrorType::Other));
        let formatted = format_request_failure(
            None,
            kind,
            "a future failure quoting: response truncated by max_tokens",
        );
        assert_eq!(formatted.headline, "Request failed");
        assert!(formatted.detail.contains("Try sending again."));
    }

    #[test]
    fn untyped_status_bearing_raw_prefers_status_copy() {
        // An upstream body may quote the client's truncation phrase; a raw carrying a parseable HTTP status keeps its status classification
        let formatted = format_request_failure(
            None,
            None,
            "API error (status 400 Bad Request): response truncated by max_tokens is not \
             acceptable input",
        );
        assert_eq!(formatted.headline, "Bad request (400)");
        assert!(!formatted.message().contains("output limit"));
    }

    #[test]
    fn dedups_action_already_in_client_error_detail() {
        // 4xx bodies are kept (unlike 5xx), and the canned action is dropped when the server text already says it
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "API error (status 429 Too Many Requests): Plan limit reached, try again later",
        );
        assert_eq!(
            formatted.message(),
            "Rate limited (429): Plan limit reached, try again later"
        );
    }

    #[test]
    fn formats_403_with_server_message() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "API error (status 403 Forbidden): Access to the chat endpoint is denied",
        );
        assert_eq!(
            formatted.message(),
            "Request denied (403): Access to the chat endpoint is denied"
        );
    }

    #[test]
    fn chatgpt_refusals_show_both_choices_without_retry_advice() {
        use fuigo_sampling_types::SamplingError;
        for (kind, error, expected) in [
            (
                "chatgpt_route_closed",
                SamplingError::ChatgptRouteClosed(Some(401)),
                "OpenAI no longer accepts this ChatGPT sign-in.",
            ),
            (
                "chatgpt_sign_in_refused",
                SamplingError::ChatgptSignInRefused(Some(403)),
                "OpenAI also refused the new ChatGPT sign-in.",
            ),
        ] {
            let raw = error.to_string();
            assert!(raw.contains("fuigo --model") && raw.contains("fuigo login --provider"));
            let formatted = format_request_failure(None, wire_error_kind(Some(kind)), &raw);
            assert_eq!(
                formatted.detail,
                format!(
                    "{expected} Choose a Flux Router model or a model with your own key: /model (add a key with /login)."
                )
            );
            assert!(
                !fuigo_shell::extensions::notification::is_reauthable_failure(Some(kind), &raw)
            );
        }
    }

    #[test]
    fn formats_401_dump_without_triggering_reauth_copy() {
        // Re-auth is a dedicated banner; this helper only pretty-prints.
        let formatted = format_request_failure(
            Some(401),
            Some(WireErrorType::Api),
            r#"Unauthorized (401) from https://cli-chat-proxy.grok.com/v1/responses: {"error":"Invalid or expired credentials (auth_kind=bearer)"}"#,
        );
        assert_eq!(formatted.status, Some(401));
        assert!(formatted.detail.contains("Invalid or expired credentials"));
        assert!(!formatted.message().contains("cli-chat-proxy"));
        assert!(!formatted.message().contains("https://"));
    }

    #[test]
    fn formats_413() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "API error (status 413 Payload Too Large): request too large",
        );
        assert_eq!(
            formatted.message(),
            "Request too large (413): Shorten the message or take it back with /rewind, or run /compact."
        );
    }

    #[test]
    fn formats_openai_shaped_json() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            r#"API error (status 400 Bad Request): {"error":{"message":"model does not support tools","type":"invalid_request_error"}}"#,
        );
        assert_eq!(
            formatted.message(),
            "Bad request (400): model does not support tools"
        );
    }

    #[test]
    fn formats_idle_timeout_without_status() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::IdleTimeout),
            "inference idle timeout after 90s with no chunks",
        );
        assert_eq!(formatted.status, None);
        assert_eq!(
            formatted.message(),
            "No response from the model: inference idle timeout after 90s with no chunks. \
             Try sending again."
        );
    }

    #[test]
    fn typed_headline_survives_status_in_message_text() {
        // `auth_transient` copy routinely embeds "Unauthorized (401)"
        // The sniffed status must not demote the dedicated headline to generic "Request failed (401)" copy
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::AuthTransient),
            "Unauthorized (401): token refresh already in progress",
        );
        assert_eq!(formatted.status, None);
        assert_eq!(formatted.headline, "Authentication temporarily unavailable");

        // An explicit caller-parsed status still wins over the wire type.
        let formatted =
            format_request_failure(Some(503), Some(WireErrorType::IdleTimeout), "whatever");
        assert_eq!(formatted.headline, "Service unavailable (503)");
    }

    #[test]
    fn formats_exhausted_retry_prefix() {
        let formatted = format_request_failure(
            None,
            None,
            r#"failed after 3 retries: API error (status 503): {"error":"overloaded"}"#,
        );
        assert_eq!(
            formatted.message(),
            "Service unavailable (503): The service is busy. Wait a minute and send again."
        );
    }

    #[test]
    fn formats_404_short_body_tells_user_to_switch_model() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            r#"API error (status 404 Not Found): {"error":"model does not exist"}"#,
        );
        assert_eq!(
            formatted.message(),
            "Not found (404): This model isn't available. Run /model to pick another."
        );
    }

    #[test]
    fn drops_model_catalog_dump() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            "API error (status 404 Not Found): model does not exist\n\n  Model:     fuigo-foo\n  Auth:      ApiKey\n  Version:   0.1.0\n  Available: fuigo-build\n\n  'fuigo-foo' is not in your available models.\n  Switch models with /model or start a new session.",
        );
        assert_eq!(formatted.status, Some(404));
        assert_eq!(
            formatted.message(),
            "Not found (404): 'fuigo-foo' is not in your available models. \
             Run /model to pick another."
        );
        assert!(!formatted.message().contains("Available:"));
        assert!(!formatted.message().contains("Version:"));
    }

    #[test]
    fn recovers_status_from_own_banner_text() {
        // PromptResponse race fallbacks (401 re-auth, 402 credit limit) sniff the already-formatted error text when http_status is absent
        // Our own headlines must parse
        assert_eq!(
            parse_http_status("Request failed (402): usage balance exhausted"),
            Some(402)
        );
        assert_eq!(
            parse_http_status("Server error (500): Something went wrong on our side."),
            Some(500)
        );
    }

    #[test]
    fn strips_reqwest_url_from_connection_error() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Http),
            "error sending request for url (https://server.grok.com/v1/responses)",
        );
        assert!(
            !formatted.message().contains("http"),
            "{}",
            formatted.message()
        );
        assert_eq!(
            formatted.message(),
            "Connection failed: error sending request. \
             Check your network and try again."
        );
    }

    #[test]
    fn url_inside_json_body_does_not_mangle_detail() {
        let formatted = format_request_failure(
            None,
            Some(WireErrorType::Api),
            r#"API error (status 400 Bad Request): {"error":"fetch from https://example.com: connection refused"}"#,
        );
        assert_eq!(formatted.message(), "Bad request (400): connection refused");
    }

    #[test]
    fn parse_http_status_rejects_non_status_numbers() {
        // Success codes, years, and prose parentheticals are not failures.
        assert_eq!(parse_http_status("expected status 200 but got EOF"), None);
        assert_eq!(parse_http_status("status 2024 items processed"), None);
        assert_eq!(
            parse_http_status("merge conflict (300 files changed)"),
            None
        );
        // A later occurrence still parses.
        assert_eq!(
            parse_http_status("status unknown; API error (status 503): overloaded"),
            Some(503)
        );
    }

    #[test]
    fn wire_error_type_parse_known_and_unknown() {
        assert_eq!(WireErrorType::parse(Some("auth")), WireErrorType::Auth);
        assert_eq!(
            WireErrorType::parse(Some("auth_transient")),
            WireErrorType::AuthTransient
        );
        assert_eq!(
            WireErrorType::parse(Some("encrypted_content_mismatch")),
            WireErrorType::EncryptedContentMismatch
        );
        assert_eq!(
            WireErrorType::parse(Some("disk_full")),
            WireErrorType::DiskFull
        );
        assert_eq!(
            WireErrorType::parse(Some("rate_limited")),
            WireErrorType::RateLimited
        );
        assert_eq!(WireErrorType::parse(Some("nope")), WireErrorType::Other);
        assert_eq!(WireErrorType::parse(None), WireErrorType::Other);
    }

    #[test]
    fn parse_http_status_from_common_shapes() {
        assert_eq!(
            parse_http_status("API error (status 502 Bad Gateway): nope"),
            Some(502)
        );
        assert_eq!(
            parse_http_status("Unauthorized (401) from https://x"),
            Some(401)
        );
        assert_eq!(parse_http_status("Server error (500): boom"), Some(500));
        assert_eq!(parse_http_status("connection reset"), None);
    }

    #[test]
    fn retry_activity_label_uses_request_failure_headline() {
        let dns = "request error: error sending request for url (https://api.x.ai/v1/responses): client error (Connect): dns error: failed to lookup address information: Temporary failure in name resolution";
        assert_eq!(
            format_retry_activity_label(8, 10, dns, None, None, RetryLabelStyle::Status),
            "Connection failed | Retrying (attempt 8)..."
        );
        assert!(
            !format_retry_activity_label(8, 10, dns, None, None, RetryLabelStyle::Status)
                .contains("http")
        );
        assert_eq!(
            format_retry_activity_label(
                2,
                5,
                "API error (status 429 Too Many Requests): rate limit exceeded",
                None,
                None,
                RetryLabelStyle::Compact
            ),
            "Rate limited (429) | Retrying (2/5)"
        );
        assert_eq!(
            format_retry_activity_label(2, 5, "", None, None, RetryLabelStyle::Status),
            "Retrying (attempt 2)..."
        );
        assert_eq!(
            format_retry_activity_label(
                1,
                3,
                "Re-authenticated after 401; retrying request",
                None,
                None,
                RetryLabelStyle::Status
            ),
            "Retrying (attempt 1)..."
        );
        assert_eq!(
            format_retry_activity_label(
                3,
                5,
                "weird dump",
                Some("http"),
                None,
                RetryLabelStyle::Status
            ),
            "Connection failed | Retrying (attempt 3)..."
        );
        assert_eq!(
            format_retry_activity_label(
                2,
                5,
                "slow down",
                Some("rate_limited"),
                None,
                RetryLabelStyle::Compact
            ),
            "Rate limited | Retrying (2/5)"
        );
        assert_eq!(
            format_retry_activity_label(
                1,
                3,
                dns,
                Some("a_future_kind"),
                None,
                RetryLabelStyle::Status
            ),
            "Retrying (attempt 1)..."
        );
        assert_eq!(
            format_request_failure(
                None,
                Some(WireErrorType::Other),
                "error sending request for url (https://api.x.ai)"
            )
            .headline,
            "Request failed"
        );
    }
    /// P42 (audit round 6, M1): a refused session destination keeps its `[endpoints]` remedy in the banner.
    /// The shell's message leads with the remedy and the plain sentence, so the `Model:` cut keeps both; it
    /// carries no status, so no 401 copy or sign-in reading can attach. Both the notification path and the
    /// ACP-error path format through here with no status (the shell sends no `http_status`).
    #[test]
    fn auth_destination_refused_banner_keeps_the_endpoints_remedy() {
        use fuigo_shell::extensions::notification::{
            AUTH_DESTINATION_REFUSED_ERROR_TYPE, AUTH_DESTINATION_REFUSED_REMEDY,
            AUTH_DESTINATION_REFUSED_SENTENCE, auth_destination_refused_message,
        };
        let kind = wire_error_kind(Some(AUTH_DESTINATION_REFUSED_ERROR_TYPE));
        let raw = auth_destination_refused_message(
            "http://127.0.0.1:9/v1",
            "  Model:     p42-model\n  Auth:      Oidc\n  Version:   1.0.21\n  Available: p42-model",
        );
        let formatted = format_request_failure(None, kind, &raw);
        let message = formatted.message();
        assert_eq!(formatted.status, None, "{message}");
        assert_eq!(
            formatted.wire,
            WireErrorType::AuthDestinationRefused,
            "{message}"
        );
        assert!(
            message.contains(AUTH_DESTINATION_REFUSED_REMEDY),
            "{message}"
        );
        assert!(
            message.contains(AUTH_DESTINATION_REFUSED_SENTENCE),
            "{message}"
        );
        for leaked in ["Model:", "127.0.0.1", "(401)", "Unauthorized"] {
            assert!(!message.contains(leaked), "{leaked:?} in {message}");
        }
        // The fix is configuration: the banner carries no retry or sign-in advice (no generic "Try sending again").
        for advice in [
            "Try sending again",
            "Try again",
            "send again",
            "/login",
            "Wait a minute",
        ] {
            assert!(!message.contains(advice), "{advice:?} in {message}");
        }
        // With no readable detail the fallback is still the remedy, still with no retry advice.
        let bare = format_request_failure(None, kind, "").message();
        assert!(bare.contains(AUTH_DESTINATION_REFUSED_REMEDY), "{bare}");
        assert!(!bare.contains("Try sending again"), "{bare}");
        // Control: the round-6 shape (sampler text, diagnostics, then the remedy) loses the remedy at the cut.
        let old = format!(
            "Unauthorized (401)\n\n  Model:     p42-model\n  Version:   1.0.21\n\n{AUTH_DESTINATION_REFUSED_REMEDY}"
        );
        let old = format_request_failure(None, kind, &old).message();
        assert!(!old.contains("[endpoints]"), "{old}");
    }

    /// P119: the status, the truncation message and the transport dump come from the shell's verdicts when it sent
    /// them; the scrubbed text no longer names them.
    #[test]
    fn typed_verdicts_decide_what_the_scrubbed_text_no_longer_says() {
        use fuigo_shell::sampling::error_verdicts::ErrorVerdicts;
        let scrubbed = "<redacted>: out of balance";
        let status = ErrorVerdicts {
            http_status: Some(402),
            ..ErrorVerdicts::default()
        };
        let formatted =
            format_request_failure_typed(None, Some(WireErrorType::Api), scrubbed, Some(&status));
        assert_eq!(formatted.status, Some(402));
        assert!(formatted.headline.contains("402"), "{}", formatted.headline);
        // Without verdicts the same text carries no status.
        assert_eq!(
            format_request_failure(None, Some(WireErrorType::Api), scrubbed).status,
            None
        );

        let truncated = ErrorVerdicts {
            max_tokens_truncation: true,
            ..ErrorVerdicts::default()
        };
        assert_eq!(
            format_request_failure_typed(None, None, scrubbed, Some(&truncated)).wire,
            WireErrorType::MaxTokensTruncation
        );
        let dump = ErrorVerdicts {
            http_dump: true,
            ..ErrorVerdicts::default()
        };
        assert_eq!(
            format_request_failure_typed(None, None, scrubbed, Some(&dump)).wire,
            WireErrorType::Http
        );
    }
}
