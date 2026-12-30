//! What the dream pass learns from use: a short report and a queue of suggested fixes.
//!
//! The evidence is one small `sessions/<session suffix>.signals.json` per session (permission prompts per rule,
//! cancelled turns, failed tool calls). The model's answer is untrusted: every suggestion passes [`check_suggestion`]
//! before it is stored, and nothing here applies one. Report and queue live in `.insights/`, a dot folder, so memory
//! search, `memory_get` and the file watcher never see them.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::dream::DreamMessage;
use crate::safety::is_safe_memory;
use crate::storage::{MemoryStorage, read_regular, update_file_checked};

const LOG: &str = "xai_memory";

/// Separates the memory document from the insights in the dream's answer. Stripped from the dream's input.
pub const INSIGHTS_MARKER: &str = "<<<FUIGO-DREAM-INSIGHTS>>>";

/// Added to the dream's system prompt when insights are on.
pub const INSIGHTS_PROMPT: &str = "\
After the memory document (or after NO_REPLY) write one line holding exactly <<<FUIGO-DREAM-INSIGHTS>>> and then one \
JSON object, with nothing after it:
{\"report\": \"<markdown, at most 4000 characters>\", \"suggestions\": [<at most 8 objects>]}

The report has the sections Friction, Repeated corrections, Wasted turns and Suggested fixes. Each suggestion is \
{\"kind\": \"agents_md\" | \"memory_note\" | \"permission\", \"text\": \"<one line>\", \"why\": \"<one line>\", \
\"sessions\": [<names of the sessions it is based on>]}. A permission suggestion also has \"rule\" and \
\"action\": \"allow\" | \"ask\" | \"deny\".

Use the `Signals` lines (permission prompts per rule, cancelled turns, failed tool calls) and the `Correction:` lines \
as evidence. Suggest \"allow\" only for a rule copied exactly from a `Signals` line where the user allowed it, and name \
that session. Do not suggest a memory note for anything already in the memory document. Never include credentials. \
Leave \"suggestions\" empty when the evidence is weak. Item 4 above still applies to the memory document.";

const MAX_PART_CHARS: usize = 12_000;
const MAX_REPORT_CHARS: usize = 4_000;
const MAX_SUGGESTIONS: usize = 8;
const MAX_PENDING: usize = 20;
const MAX_LINE_CHARS: usize = 500;
const MAX_RULE_CHARS: usize = 200;
const MAX_SIDECAR_BYTES: usize = 1024;
/// A sidecar larger than this was not written here. The margin covers the at-rest transform's replacements.
const MAX_SIDECAR_READ_BYTES: u64 = 4 * MAX_SIDECAR_BYTES as u64;
/// All signals lines together, inside the dream's input cap.
const MAX_SIGNALS_CHARS: usize = 4_000;
const SIDECAR_SUFFIX: &str = ".signals.json";

/// Answers to one rule's permission prompts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptCount {
    pub allowed: u64,
    pub denied: u64,
}

/// One session's friction signals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signals {
    /// Prompts the user answered, by the rule string the prompt's "always allow" option stands for.
    pub prompts: BTreeMap<String, PromptCount>,
    pub cancels: u64,
    pub tool_errors: u64,
}

impl Signals {
    fn is_empty(&self) -> bool {
        self.prompts.is_empty() && self.cancels == 0 && self.tool_errors == 0
    }

    fn to_json(&self) -> String {
        let prompts: BTreeMap<&str, [u64; 2]> = self
            .prompts
            .iter()
            .map(|(rule, n)| (rule.as_str(), [n.allowed, n.denied]))
            .collect();
        json!({"prompts": prompts, "cancels": self.cancels, "tool_errors": self.tool_errors})
            .to_string()
    }

    /// `None` for anything that is not a sidecar. A rule that would not be written is not read either: the file can be
    /// edited by hand.
    fn from_json(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let prompts = value["prompts"]
            .as_object()?
            .iter()
            .filter(|(rule, _)| usable_rule(rule))
            .filter_map(|(rule, n)| {
                let count = PromptCount {
                    allowed: n[0].as_u64()?,
                    denied: n[1].as_u64()?,
                };
                Some((rule.clone(), count))
            })
            .collect();
        Some(Self {
            prompts,
            cancels: value["cancels"].as_u64()?,
            tool_errors: value["tool_errors"].as_u64()?,
        })
    }

    fn line(&self, session: &str) -> String {
        let mut parts = Vec::new();
        if !self.prompts.is_empty() {
            let prompts: Vec<String> = self
                .prompts
                .iter()
                .map(|(rule, n)| format!("{rule}={} allow/{} deny", n.allowed, n.denied))
                .collect();
            parts.push(format!("prompts {}", prompts.join(", ")));
        }
        parts.push(format!("cancels={}", self.cancels));
        parts.push(format!("tool_errors={}", self.tool_errors));
        format!("Signals (session {session}): {}", parts.join("; "))
    }
}

/// No control characters (a terminal escape, a line break) and no bidirectional overrides, so what a review shows is
/// what is stored.
fn is_plain(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    })
}

fn usable_rule(rule: &str) -> bool {
    !rule.trim().is_empty()
        && rule.chars().count() <= MAX_RULE_CHARS
        && is_plain(rule)
        && !rule.contains(INSIGHTS_MARKER)
        && is_safe_memory(rule)
}

/// Removes every marker, including one that only forms once an inner one is removed.
pub(crate) fn strip_marker(text: &str) -> String {
    let mut text = text.to_owned();
    while text.contains(INSIGHTS_MARKER) {
        text = text.replace(INSIGHTS_MARKER, "");
    }
    text
}

/// The memory document and, when the model wrote one, the insights part: everything after the first marker.
pub fn split_dream_response(response: &str) -> (&str, Option<&str>) {
    match response.split_once(INSIGHTS_MARKER) {
        Some((memory, insights)) => (memory, Some(insights)),
        None => (response, None),
    }
}

/// Adds a session's signals to its sidecar. `new.prompts` are the prompts since the last write; `new.cancels` and
/// `new.tool_errors` are session totals. Writes nothing for a session without signals.
pub fn write_signals(storage: &MemoryStorage, session_id: &str, new: &Signals) -> io::Result<()> {
    if storage.is_ephemeral() || new.is_empty() {
        return Ok(());
    }
    let suffix = MemoryStorage::session_suffix(session_id);
    let path = storage
        .sessions_dir()
        .join(format!("{suffix}{SIDECAR_SUFFIX}"));
    update_file_checked(&path, Some(storage), |old| {
        let mut total = match old {
            None => Signals::default(),
            Some(text) => Signals::from_json(text)
                .ok_or_else(|| io::Error::other("Unrecognized session signals file."))?,
        };
        total.cancels = total.cancels.max(new.cancels);
        total.tool_errors = total.tool_errors.max(new.tool_errors);
        for (rule, n) in new.prompts.iter().filter(|(rule, _)| usable_rule(rule)) {
            let sum = total.prompts.entry(rule.clone()).or_default();
            sum.allowed = sum.allowed.saturating_add(n.allowed);
            sum.denied = sum.denied.saturating_add(n.denied);
        }
        // Over the size cap the least prompted rules go first.
        while total.to_json().len() > MAX_SIDECAR_BYTES {
            let least = total
                .prompts
                .iter()
                .min_by_key(|(_, n)| n.allowed.saturating_add(n.denied))
                .map(|(rule, _)| rule.clone());
            match least {
                Some(rule) => total.prompts.remove(&rule),
                None => break,
            };
        }
        Ok(total.to_json())
    })
}

/// The signals a dream sends: the text block, each session's signals by its suffix, and the source snapshots to record
/// as processed.
#[derive(Debug, Default)]
pub(crate) struct SignalsInput {
    pub(crate) block: String,
    pub(crate) by_session: BTreeMap<String, Signals>,
    pub(crate) snapshots: Vec<(String, String)>,
}

/// Reads the sidecars no earlier dream has processed, those of the sessions in `stems` first, up to
/// [`MAX_SIGNALS_CHARS`]. A sidecar without a session log counts too: a routine session writes no log.
pub(crate) fn read_signals(
    sessions_dir: &Path,
    stems: &[String],
    exclude_sid8: Option<&str>,
) -> SignalsInput {
    let processed = crate::dream_lock::processed_sources(sessions_dir);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(sessions_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let Some(session) = name.to_str().and_then(|n| n.strip_suffix(SIDECAR_SUFFIX)) else {
            continue;
        };
        if session.is_empty()
            || !session.bytes().all(|b| b.is_ascii_hexdigit())
            || Some(session) == exclude_sid8
        {
            continue;
        }
        let path = entry.path();
        // A link is another file's content under this name.
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_SIDECAR_READ_BYTES)
        {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let key = format!("{session}.signals");
        if processed.get(&key) == Some(&blake3::hash(raw.as_bytes()).to_hex().to_string()) {
            continue;
        }
        let Some(signals) = Signals::from_json(&raw).filter(|s| !s.is_empty()) else {
            continue;
        };
        let has_log = stems.iter().any(|stem| names_session(stem, session));
        found.push((!has_log, session.to_owned(), key, raw, signals));
    }
    found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    let mut input = SignalsInput::default();
    for (_, session, key, raw, signals) in found {
        let line = signals.line(&session);
        let start = if input.block.is_empty() {
            "--- Session Signals ---\n\n"
        } else {
            "\n"
        };
        if input.block.len() + start.len() + line.len() > MAX_SIGNALS_CHARS
            || !is_safe_memory(&line)
        {
            continue;
        }
        input.block.push_str(start);
        input.block.push_str(&line);
        input.by_session.insert(session, signals);
        input.snapshots.push((key, raw));
    }
    input
}

/// Whether `cited` (a log's stem, or the suffix a signals line shows) names the session with this suffix.
fn names_session(cited: &str, session: &str) -> bool {
    cited
        .strip_suffix(session)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('-'))
}

fn insights_dir(storage: &MemoryStorage) -> PathBuf {
    storage.workspace_dir().join(".insights")
}

/// The latest report.
pub fn report_file(storage: &MemoryStorage) -> PathBuf {
    insights_dir(storage).join("report.md")
}

fn queue_file(storage: &MemoryStorage) -> PathBuf {
    insights_dir(storage).join("suggestions.json")
}

/// Compares two wordings of the same note: case, spacing and a final full stop do not count.
fn normalized(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_end_matches('.').to_lowercase()
}

/// A stored one-line field, or `None` when it is missing, too long or not safe to keep.
fn one_line(value: &Value) -> Option<String> {
    let text = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()
        && text.chars().count() <= MAX_LINE_CHARS
        && is_plain(&text)
        && is_safe_memory(&text))
    .then_some(text)
}

/// Checks a permission rule: `None` when it cannot be used with this action (`allow`, `ask` or `deny`), else whether
/// it covers everything the tool does. The rule parser lives above this crate, so the caller passes it in.
pub type RuleCheck<'a> = &'a dyn Fn(&str, &str) -> Option<bool>;

/// Turns one model proposal into a queue item, or drops it.
fn check_suggestion(
    proposal: &Value,
    dream: &DreamMessage,
    memory: &str,
    check_rule: RuleCheck<'_>,
) -> Option<Value> {
    let kind = proposal["kind"].as_str()?;
    let text = one_line(&proposal["text"])?;
    let why = one_line(&proposal["why"])?;
    // Only sessions this dream read, so a made-up name is neither stored nor evidence.
    let sessions: BTreeSet<&str> = proposal["sessions"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|cited| {
            dream.signals.contains_key(*cited)
                || (dream.processed_stems.iter().any(|stem| stem == cited) && is_safe_memory(cited))
        })
        .collect();
    let (identity, payload) = match kind {
        "agents_md" => (normalized(&text), json!({"text": text})),
        "memory_note" => {
            let note = normalized(&text);
            if memory.contains(&note) {
                return None;
            }
            (note, json!({"text": text}))
        }
        "permission" => {
            let rule = proposal["rule"].as_str()?.trim();
            let action = proposal["action"].as_str()?;
            if !matches!(action, "allow" | "ask" | "deny") || !usable_rule(rule) {
                return None;
            }
            let broad = check_rule(rule, action)?;
            // "allow" needs a prompt the user really answered with yes in a cited session, not model prose.
            let allowed_by_user = || {
                dream.signals.iter().any(|(session, signals)| {
                    signals.prompts.get(rule).is_some_and(|n| n.allowed > 0)
                        && sessions.iter().any(|cited| names_session(cited, session))
                })
            };
            if action == "allow" && !allowed_by_user() {
                return None;
            }
            // Separately safe fields can still join into a rejected phrase.
            if !is_safe_memory(&format!("{text}\n{rule}\n{why}")) {
                return None;
            }
            (
                format!("{action} {rule}"),
                json!({"text": text, "rule": rule, "action": action, "broad": broad}),
            )
        }
        _ => return None,
    };
    if !is_safe_memory(&format!("{text}\n{why}")) {
        return None;
    }
    let id = blake3::hash(format!("{kind}\0{identity}").as_bytes()).to_hex();
    Some(json!({
        "id": id.as_str(),
        "kind": kind,
        "payload": payload,
        "why": why,
        "sessions": sessions,
        "status": "pending",
        "created": chrono::Utc::now().to_rfc3339(),
    }))
}

/// Stores the insights part of a dream's answer: the report, and the suggestions that pass every check. Returns how
/// many suggestions are new and whether an unrecognized report was left in place. Call it only once
/// the dream itself has succeeded.
pub fn save_insights(
    storage: &MemoryStorage,
    part: &str,
    dream: &DreamMessage,
    check_rule: RuleCheck<'_>,
) -> io::Result<(usize, bool)> {
    if storage.is_ephemeral() {
        return Ok((0, false));
    }
    let part = part.trim();
    let part = part
        .strip_prefix("```json")
        .or_else(|| part.strip_prefix("```"))
        .and_then(|inner| inner.strip_suffix("```"))
        .unwrap_or(part);
    if part.chars().count() > MAX_PART_CHARS {
        tracing::warn!(target: LOG, "DREAM_INSIGHTS: over the size cap, dropped");
        return Ok((0, false));
    }
    let insights: Value = match serde_json::from_str(part) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(target: LOG, %error, "DREAM_INSIGHTS: not valid JSON, dropped");
            return Ok((0, false));
        }
    };

    let memory = normalized(&storage.read_dream_memory()?.unwrap_or_default());
    let mut report_hash = None;
    let mut report_skipped = false;
    if let Some(report) = insights["report"].as_str() {
        let report = report.replace("\r\n", "\n");
        let report = report.trim();
        if !report.is_empty()
            && report.chars().count() <= MAX_REPORT_CHARS
            && is_plain(&report.replace(['\n', '\t'], " "))
            && is_safe_memory(report)
        {
            let path = report_file(storage);
            let hash = blake3::hash(&fuigo_secrets::at_rest::transform_whole(report.as_bytes()))
                .to_hex()
                .to_string();
            let mut expected = None;
            // Until the rename is confirmed, a restart can find either version on disk.
            let staged = update_file_checked(&queue_file(storage), Some(storage), |old| {
                let mut queue = parse_queue(old)?;
                expected = read_regular(&path)?;
                if let Some(text) = &expected {
                    let current = blake3::hash(text.as_bytes()).to_hex();
                    if queue["report_hash"] != current.as_str()
                        && queue["pending_report_hash"] != current.as_str()
                    {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    queue["report_hash"] = json!(current.as_str());
                } else {
                    queue["report_hash"] = Value::Null;
                }
                queue["pending_report_hash"] = json!(hash);
                Ok(queue.to_string())
            });
            let result = staged.and_then(|()| {
                update_file_checked(&path, Some(storage), |old| {
                    if old != expected.as_deref() {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    Ok(report.to_owned())
                })
            });
            match result {
                Ok(()) => report_hash = Some(hash),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    report_skipped = true;
                    tracing::warn!(target: LOG, "Dream left an unrecognized or edited report in place");
                }
                Err(e) => return Err(e),
            }
        } else {
            tracing::warn!(target: LOG, "DREAM_INSIGHTS: report dropped");
        }
    }

    let proposals = insights["suggestions"].as_array();
    let proposals = proposals.map_or(&[][..], Vec::as_slice);
    let checked: Vec<Value> = proposals
        .iter()
        .take(MAX_SUGGESTIONS)
        .filter_map(|proposal| check_suggestion(proposal, dream, &memory, check_rule))
        .collect();
    if checked.len() < proposals.len() {
        tracing::info!(
            target: LOG,
            proposed = proposals.len(),
            kept = checked.len(),
            "DREAM_INSIGHTS: suggestions dropped by the checks"
        );
    }
    if checked.is_empty() && report_hash.is_none() {
        return Ok((0, report_skipped));
    }

    let mut added = 0;
    update_file_checked(&queue_file(storage), Some(storage), |old| {
        let mut queue = parse_queue(old)?;
        if let Some(hash) = report_hash {
            queue["report_hash"] = json!(hash);
            queue["pending_report_hash"] = Value::Null;
        }
        let items = queue_items(&mut queue)?;
        for item in checked {
            // An id in any state blocks it: an answered suggestion is never shown again.
            if !items.iter().any(|known| known["id"] == item["id"]) {
                items.push(item);
                added += 1;
            }
        }
        while items.iter().filter(|i| i["status"] == "pending").count() > MAX_PENDING {
            let Some(oldest) = items.iter().position(|i| i["status"] == "pending") else {
                break;
            };
            items.remove(oldest);
        }
        if added > 0 {
            queue["revision"] = json!(queue["revision"].as_u64().unwrap_or(0) + 1);
        }
        Ok(queue.to_string())
    })?;
    Ok((added, report_skipped))
}

/// A queue that cannot be read is an error, never an empty queue: writing over it would lose the user's answers.
fn parse_queue(text: Option<&str>) -> io::Result<Value> {
    let Some(text) = text else {
        return Ok(json!({"revision": 0, "items": []}));
    };
    let mut queue: Value = serde_json::from_str(text).map_err(io::Error::other)?;
    if !queue["revision"].is_u64() {
        return Err(io::Error::other("Unrecognized suggestion queue."));
    }
    queue_items(&mut queue)?;
    Ok(queue)
}

fn queue_items(queue: &mut Value) -> io::Result<&mut Vec<Value>> {
    queue
        .get_mut("items")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| io::Error::other("the suggestion queue has no item list"))
}

/// The stored queue: `{revision, items: [{id, kind, payload, why, sessions, status, created}]}`, oldest item first.
pub fn load_queue(storage: &MemoryStorage) -> io::Result<Value> {
    storage.check_dream_dir(&insights_dir(storage))?;
    parse_queue(read_regular(&queue_file(storage))?.as_deref())
}

/// Records the user's answer (`applied` or `rejected`) to a pending suggestion. `false` when no pending one has this id.
pub fn mark_suggestion(storage: &MemoryStorage, id: &str, status: &str) -> io::Result<bool> {
    if !matches!(status, "applied" | "rejected") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a suggestion is marked applied or rejected",
        ));
    }
    let mut marked = false;
    update_file_checked(&queue_file(storage), Some(storage), |old| {
        let mut queue = parse_queue(old)?;
        for item in queue_items(&mut queue)? {
            if item["id"] == id && item["status"] == "pending" {
                item["status"] = json!(status);
                marked = true;
            }
        }
        Ok(queue.to_string())
    })?;
    Ok(marked)
}

/// Recheck the stored fields before displaying them or using them as instructions.
pub fn review_text(item: &Value) -> Option<&str> {
    let payload = &item["payload"];
    let text = payload["text"].as_str()?;
    let why = item["why"].as_str()?;
    if one_line(&payload["text"]).as_deref()? != text || one_line(&item["why"]).as_deref()? != why {
        return None;
    }
    let kind = item["kind"].as_str()?;
    let identity = match kind {
        "agents_md" | "memory_note" => normalized(text),
        "permission" => {
            let rule = payload["rule"].as_str()?;
            let action = payload["action"].as_str()?;
            if !usable_rule(rule)
                || !matches!(action, "allow" | "deny" | "ask")
                || !is_safe_memory(&format!("{text}\n{rule}\n{why}"))
            {
                return None;
            }
            format!("{action} {rule}")
        }
        _ => return None,
    };
    let id = blake3::hash(format!("{kind}\0{identity}").as_bytes()).to_hex();
    (item["id"] == id.as_str() && is_safe_memory(&format!("{text}\n{why}"))).then_some(text)
}

/// A concurrent decision or an edit to the previewed suggestion invalidates the review.
pub fn record_review(
    storage: &MemoryStorage,
    shown: &Value,
    replacement: &Value,
) -> io::Result<()> {
    update_file_checked(&queue_file(storage), Some(storage), |old| {
        let mut queue = parse_queue(old)?;
        let item = queue_items(&mut queue)?
            .iter_mut()
            .find(|i| **i == *shown)
            .ok_or_else(|| io::Error::other("Suggestion changed. Reopen /memory."))?;
        *item = replacement.clone();
        let content = queue.to_string();
        if fuigo_secrets::at_rest::transform_whole(content.as_bytes()).as_ref()
            != content.as_bytes()
        {
            return Err(io::Error::other("Cannot safely save this review."));
        }
        Ok(content)
    })
}
