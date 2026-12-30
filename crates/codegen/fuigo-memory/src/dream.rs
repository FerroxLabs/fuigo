//! autoDream gating and execution logic.
//!
//! Decides whether a dream consolidation should fire based on config gates, time elapsed, and session count.

use std::path::Path;
use std::time::SystemTime;

use super::dream_lock::DreamLock;
use fuigo_config_types::MemoryDreamConfig;

/// Result of the dream gate check.
#[derive(Debug, PartialEq, Eq)]
pub enum DreamGate {
    /// All gates passed; the dream should fire.
    Open {
        /// Sessions to consolidate (file stems for the prompt).
        sessions: Vec<String>,
    },
    /// Dream is disabled by config.
    Disabled,
    /// Not enough time has passed since last consolidation.
    TooSoon { hours_since: u64 },
    /// Not enough sessions since last consolidation.
    TooFewSessions { count: usize, required: u64 },
    /// Lock acquisition or I/O failed.
    Error(String),
}

/// Check all dream gates, cheapest first: `dream.enabled`, then elapsed hours against `min_hours`, then session count against `min_sessions`.
/// Does not acquire the lock; callers acquire it after confirming `Open`.
pub fn check_dream_gates(
    config: &MemoryDreamConfig,
    lock: &DreamLock,
    sessions_dir: &Path,
    current_session_sid8: Option<&str>,
) -> DreamGate {
    if !config.enabled {
        return DreamGate::Disabled;
    }

    // Time gate: enough hours must have passed since the last consolidation
    let last_at = match lock.last_consolidated_at() {
        Ok(Some(t)) => t,
        Ok(None) => SystemTime::UNIX_EPOCH,
        Err(e) => return DreamGate::Error(e.to_string()),
    };
    let elapsed = SystemTime::now()
        .duration_since(last_at)
        .unwrap_or_default();
    let hours_since = elapsed.as_secs() / 3600;
    if hours_since < config.min_hours {
        return DreamGate::TooSoon { hours_since };
    }

    // Session gate: enough sessions must have accumulated since the last consolidation
    let sessions = match super::dream_lock::sessions_since(
        sessions_dir,
        SystemTime::UNIX_EPOCH,
        current_session_sid8,
    ) {
        Ok(s) => s,
        Err(e) => return DreamGate::Error(e.to_string()),
    };
    if (sessions.len() as u64) < config.min_sessions {
        return DreamGate::TooFewSessions {
            count: sessions.len(),
            required: config.min_sessions,
        };
    }

    DreamGate::Open { sessions }
}

// ---------------------------------------------------------------------------
// Dream prompt, response processing, and execution
// ---------------------------------------------------------------------------

use super::text_utils::{has_markdown_headers, is_no_reply};

const LOG: &str = "xai_memory";

pub const DREAM_SYSTEM_PROMPT: &str = "\
You are performing a dream \u{2014} a reflective pass over memory files. \
Synthesize recent session logs into durable, well-organized memories \
so future sessions orient quickly.

You will receive the contents of recent session logs. \
You may also receive an existing memory document \u{2014} merge it with new sessions \
rather than discarding prior knowledge. Your job:

1. **Merge** related information into coherent topic summaries
2. **Resolve** contradictions \u{2014} if a recent session disproves an older fact, keep only the current truth
3. **Convert** relative dates (\"yesterday\", \"last week\") to absolute dates
4. **Discard** ephemeral details:
   - Greetings, meta-commentary, tool output noise
   - Message counts and tool-usage statistics
   - 'Current state' and 'Next steps' sections
   - User preferences already in global memory (OS, shell, editor)
   - Session metadata (dates, message counts)
5. **Preserve** decisions, rationale, architecture, preferences, and problem/solution pairs
6. **Generalize** task narratives into reusable mechanisms, rules, and root causes
7. **Ground details** — use stable repo-relative paths for project structure; include an absolute \
workspace root only when operationally necessary and present in the session logs. Copy exact \
identifiers and numerical values only when they appear verbatim in the input; omit unsupported details

Respond with a single markdown document. Use ## headers to separate topics. \
Each topic should be self-contained and useful to a future session that knows \
nothing about the current conversation.

If the session logs contain nothing worth persisting, respond with NO_REPLY.";

/// The dream's system prompt; with `insights` it also asks for the insights part.
pub fn dream_system_prompt(insights: bool) -> String {
    if insights {
        format!(
            "{DREAM_SYSTEM_PROMPT}\n\n{}",
            crate::dream_insights::INSIGHTS_PROMPT
        )
    } else {
        DREAM_SYSTEM_PROMPT.to_owned()
    }
}

/// Outcome of a dream consolidation attempt.
#[derive(Debug)]
pub struct DreamResult {
    pub status: DreamStatus,
    /// Number of gate-eligible sessions: all sessions passed to the dream, including those beyond the 32K input cap that were never read.
    pub sessions_eligible: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DreamStatus {
    /// Dream ran and produced consolidated output.
    Completed { chars_written: usize },
    /// Dream ran but model returned nothing useful.
    NothingToConsolidate,
    /// Dream failed.
    Failed(String),
}

const MAX_DREAM_INPUT_CHARS: usize = 32_000;

/// Output of [`build_dream_user_message`]: the prompt text and the stems that were actually read (within the size cap).
#[derive(Debug)]
pub struct DreamMessage {
    /// The concatenated session content for the model prompt.
    pub content: String,
    /// File stems that were successfully read and included; only these sessions are cleaned up after a successful consolidation.
    /// Stems beyond the [`MAX_DREAM_INPUT_CHARS`] cap are excluded so their content survives for a future dream pass.
    pub processed_stems: Vec<String>,
    /// Exact source snapshots retained for the successful processing receipt.
    pub source_snapshots: Vec<(String, String)>,
    /// The signals included in `content`, by session suffix: the evidence a permission suggestion is checked against.
    pub signals: std::collections::BTreeMap<String, crate::dream_insights::Signals>,
}

/// Returns `true` if the content is scaffold boilerplate that should not be fed to the dream model as existing memory context.
///
/// A file is scaffold only if it is short (under 500 bytes trimmed), contains a scaffold marker and holds nothing but
/// the template's own lines. Files with substantial content are never scaffold, even if they contain leftover marker
/// strings from the initial template, and neither is a short file holding one note of the user's.
pub(crate) fn is_scaffold_template(content: &str) -> bool {
    const SCAFFOLD_MAX_LEN: usize = 500;
    const MARKERS: &[&str] = &[
        "Auto-populated by dream consolidation",
        "Add project-specific knowledge here",
        "Add any cross-project preferences here",
    ];
    let trimmed = content.trim();
    trimmed.len() < SCAFFOLD_MAX_LEN
        && MARKERS.iter().any(|marker| trimmed.contains(marker))
        && only_template_lines(trimmed)
}

/// Whether every non-blank line is one the memory templates write: their headings, notes and marker comments,
/// exactly. Any other line, a heading or comment of the user's included, is a note that must be kept.
fn only_template_lines(content: &str) -> bool {
    const LINES: &[&str] = &[
        "# Project Memory",
        "## Project Context",
        "<!-- Add project-specific knowledge here -->",
        "> Auto-populated by dream consolidation. Edit freely.",
        "# Global Memory",
        "> This file is automatically managed by Fuigo's memory system.",
        "> You can also edit it manually \u{2014} changes will be indexed on next session.",
        "## Preferences",
        "<!-- Add any cross-project preferences here -->",
    ];
    content.trim().lines().map(str::trim).all(|line| {
        line.is_empty() || LINES.contains(&line) || line.starts_with("# Project Memory \u{2014} ")
    })
}

/// Why a dream input could not be prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamInputError {
    NoReadableSessions,
    ContentFiltered,
    ExistingMemoryTooLarge,
}

impl DreamInputError {
    /// The user-facing reason, as shown after "skipped: " by `/dream`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoReadableSessions => "no readable session content",
            Self::ContentFiltered => "session content excluded by the memory content filter",
            Self::ExistingMemoryTooLarge => "existing memory exceeds the dream input limit",
        }
    }
}

impl std::fmt::Display for DreamInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for DreamInputError {}

/// Build the user message for the dream model call from session log contents.
///
/// Non-scaffold `existing_memory` is prepended before the session logs so the model merges prior knowledge instead of discarding it.
/// Reads each session file and concatenates their contents with separators.
/// Stops adding sessions once total size exceeds [`MAX_DREAM_INPUT_CHARS`].
/// Returns `None` if no session files could be read.
pub fn build_dream_user_message(
    sessions_dir: &Path,
    stems: &[String],
    existing_memory: Option<&str>,
) -> Option<DreamMessage> {
    match build_dream_user_message_checked(sessions_dir, stems, existing_memory) {
        Ok(message) => Some(message),
        Err(reason) => {
            tracing::warn!(target: LOG, %reason, "DREAM_BUILD_MESSAGE: skipped");
            None
        }
    }
}

/// Build dream input with a specific skip reason for callers that display diagnostics.
/// Source snapshots retain original bytes while model input excludes rejected lines.
pub fn build_dream_user_message_checked(
    sessions_dir: &Path,
    stems: &[String],
    existing_memory: Option<&str>,
) -> Result<DreamMessage, DreamInputError> {
    build_message(sessions_dir, stems, existing_memory, None)
}

/// The same input for a dream that also writes insights: the sessions' signals are added inside the same size cap, and
/// the insights marker is removed, so only the model can write one. Signals never decide whether the dream runs.
pub fn build_dream_user_message_with_signals(
    sessions_dir: &Path,
    stems: &[String],
    existing_memory: Option<&str>,
    exclude_sid8: Option<&str>,
) -> Result<DreamMessage, DreamInputError> {
    let signals = crate::dream_insights::read_signals(sessions_dir, stems, exclude_sid8);
    let mut message = build_message(
        sessions_dir,
        stems,
        existing_memory,
        Some(signals.block.len()),
    )?;
    if !signals.block.is_empty() {
        let content = format!("{}\n\n{}", message.content, signals.block);
        if crate::safety::is_safe_memory(&content) {
            message.content = content;
            message.source_snapshots.extend(signals.snapshots);
            message.signals = signals.by_session;
        } else {
            tracing::warn!(target: LOG, "DREAM_BUILD_MESSAGE: signals excluded by the memory content filter");
        }
    }
    Ok(message)
}

/// `signals_len` is `Some` for a dream with insights: the size its signals take from the cap.
fn build_message(
    sessions_dir: &Path,
    stems: &[String],
    existing_memory: Option<&str>,
    signals_len: Option<usize>,
) -> Result<DreamMessage, DreamInputError> {
    let max_chars = MAX_DREAM_INPUT_CHARS - signals_len.unwrap_or(0);
    let existing_len = existing_memory.map_or(0, str::len);
    let mut buf = String::with_capacity(existing_len + stems.len().min(10) * 2000);

    if let Some(mem) = existing_memory {
        let trimmed = mem.trim();
        if !(trimmed.is_empty() || is_scaffold_template(trimmed)) {
            // Refuse oversized input before filtering so size limits cannot hide old knowledge.
            if trimmed.chars().count() > MAX_DREAM_INPUT_CHARS / 2 {
                return Err(DreamInputError::ExistingMemoryTooLarge);
            }
            let filtered = crate::safety::filter_memory_lines(trimmed);
            if filtered != trimmed {
                tracing::warn!(target: LOG, "DREAM_BUILD_MESSAGE: existing memory lines excluded by the memory content filter");
            }
            if !filtered.trim().is_empty() {
                buf.push_str("--- Existing Memory (merge with new sessions) ---\n\n");
                buf.push_str(&filtered);
            }
        }
    }

    let mut processed_stems = Vec::with_capacity(stems.len());
    let mut source_snapshots = Vec::new();
    let mut content_filtered = false;
    for stem in stems {
        if std::path::Path::new(stem).components().count() != 1 {
            continue;
        }
        let path = sessions_dir.join(format!("{stem}.md"));
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_file())
        {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path)
            && !content.trim().is_empty()
        {
            let filtered = crate::safety::filter_memory_lines(&content);
            if filtered != content {
                content_filtered = true;
                tracing::warn!(target: LOG, "DREAM_BUILD_MESSAGE: session lines excluded by the memory content filter");
            }
            if filtered.trim().is_empty() {
                continue;
            }
            if !buf.is_empty() {
                buf.push_str("\n\n");
            }
            buf.push_str("--- Session: ");
            // The file name is model input too. A rejected name is replaced here, so it
            // cannot take a clean session's lines with it in the assembled check below
            // (a `PEM BEGIN-marker` name would blank what follows).
            buf.push_str(if crate::safety::is_safe_memory(stem) {
                stem
            } else {
                "(name excluded by the memory content filter)"
            });
            buf.push_str(" ---\n\n");
            buf.push_str(&filtered);
            processed_stems.push(stem.clone());
            source_snapshots.push((stem.clone(), content));

            if buf.len() >= max_chars {
                tracing::warn!(
                    target: LOG,
                    sessions_read = processed_stems.len(),
                    total = stems.len(),
                    chars = buf.len(),
                    "DREAM_BUILD_MESSAGE: truncated input at {max_chars} chars"
                );
                break;
            }
        }
    }
    if signals_len.is_some() {
        // Before the check below, so it judges the text the model will read.
        buf = crate::dream_insights::strip_marker(&buf);
    }
    // Separately admitted parts (a file name, the end of one session, the start of the
    // next) can still form a rejected phrase once joined: judge the model input as a whole.
    if !crate::safety::is_safe_memory(&buf) {
        tracing::warn!(target: LOG, "DREAM_BUILD_MESSAGE: assembled input filtered");
        buf = crate::safety::filter_memory_lines(&buf);
        content_filtered = true;
        if buf.trim().is_empty() {
            processed_stems.clear();
        }
    }
    if processed_stems.is_empty() {
        return Err(if content_filtered {
            DreamInputError::ContentFiltered
        } else {
            DreamInputError::NoReadableSessions
        });
    }
    tracing::info!(
        target: LOG,
        sessions_read = processed_stems.len(),
        total = stems.len(),
        chars = buf.len(),
        "DREAM_BUILD_MESSAGE: built user message"
    );
    Ok(DreamMessage {
        content: buf,
        processed_stems,
        source_snapshots,
        signals: Default::default(),
    })
}

/// Output cap for dream responses; hardcoded for v1, move to `MemoryDreamConfig` if operational tuning is needed.
const MAX_DREAM_CHARS: usize = 16_000;

/// Process the dream model's response.
///
/// Returns the processed content ready for writing, or `None` if:
/// - Response is empty/whitespace
/// - Response matches the `NO_REPLY` pattern
/// - Response lacks markdown heading structure
///
/// `write_long_term` writes content directly without normalization, so the dream's markdown structure is preserved as-is.
/// Rejects content exceeding [`MAX_DREAM_CHARS`] to avoid silently dropping facts.
pub fn process_dream_response(response: &str) -> Option<String> {
    let trimmed = response.trim();
    if !crate::safety::is_safe_memory(trimmed) {
        return None;
    }
    if trimmed.is_empty() {
        tracing::info!(target: LOG, "DREAM_RESPONSE: empty");
        return None;
    }

    if is_no_reply(trimmed) {
        tracing::info!(target: LOG, "DREAM_RESPONSE: NO_REPLY");
        return None;
    }

    if !has_markdown_headers(trimmed) {
        tracing::info!(
            target: LOG,
            len = trimmed.len(),
            "DREAM_RESPONSE: no markdown headers, rejected"
        );
        return None;
    }

    let char_count = trimmed.chars().count();
    if char_count > MAX_DREAM_CHARS {
        return None;
    }
    let (content, accepted_chars) = (trimmed.to_string(), char_count);

    tracing::info!(
        target: LOG,
        chars = accepted_chars,
        "DREAM_RESPONSE: accepted"
    );
    Some(content)
}

/// Raw session sources are retained for recovery and provenance. Successful source
/// hashes in the consolidation marker prevent duplicate processing; changed and
/// unprocessed sources remain eligible. No model output authorizes source deletion.
pub fn clean_processed_sessions(_sessions_dir: &Path, _stems: &[String]) -> Vec<String> {
    Vec::new()
}

/// Execute the dream around a provided model response.
///
/// The session actor makes the actual model call and passes the response here.
pub fn execute_dream(
    storage: &super::storage::MemoryStorage,
    response: &str,
    sessions_eligible: usize,
    expected_memory: &str,
) -> DreamResult {
    let content = match process_dream_response(response) {
        Some(c) => c,
        None => {
            tracing::info!(target: LOG, sessions_eligible, "DREAM_EXECUTE: nothing to consolidate");
            return DreamResult {
                status: if is_no_reply(response.trim()) {
                    DreamStatus::NothingToConsolidate
                } else {
                    DreamStatus::Failed("empty, malformed or oversized consolidation output".into())
                },
                sessions_eligible,
            };
        }
    };

    let chars_written = content.chars().count();
    if let Err(e) = storage.replace_dream_memory(expected_memory, &content) {
        tracing::warn!(target: LOG, error = %e, "DREAM_EXECUTE: write failed");
        return DreamResult {
            status: DreamStatus::Failed(format!("failed to write MEMORY.md: {e}")),
            sessions_eligible,
        };
    }

    tracing::info!(
        target: LOG,
        chars_written,
        sessions_eligible,
        "DREAM_EXECUTE: completed"
    );
    DreamResult {
        status: DreamStatus::Completed { chars_written },
        sessions_eligible,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::FileTime;
    use std::fs;
    use std::time::Duration;
    use tempfile::TempDir;

    // Mirrors `dream_lock::tests::write_session`; it is kept local to avoid cross-module test coupling for a trivial 5-line helper
    fn write_session(dir: &Path, name: &str, age_secs: u64) {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{name}.md"));
        fs::write(&path, "test").unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        filetime::set_file_mtime(&path, FileTime::from_system_time(t)).unwrap();
    }

    fn enabled_config() -> MemoryDreamConfig {
        MemoryDreamConfig {
            enabled: true,
            min_hours: 24,
            min_sessions: 5,
            stale_lock_secs: 3600,
            check_interval_secs: None,
            insights: true,
            ..Default::default()
        }
    }

    fn set_consolidation_age(dir: &Path, age_secs: u64) {
        let marker = dir.join(".dream-consolidated");
        fs::write(&marker, "").unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        filetime::set_file_mtime(&marker, FileTime::from_system_time(t)).unwrap();
    }

    #[test]
    fn a_short_user_note_after_the_template_is_still_merged() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");
        let stems = vec!["sess-a".to_string()];
        let existing = "# Project Memory \u{2014} /w\n\n> Auto-populated by dream consolidation. Edit freely.\n\nDeploy with make deploy.\n";
        let msg = build_dream_user_message_checked(&sessions, &stems, Some(existing)).unwrap();
        assert!(msg.content.contains("Deploy with make deploy."));
        // The untouched template alone is still skipped.
        let bare = "# Project Memory \u{2014} /w\n\n> Auto-populated by dream consolidation. Edit freely.\n";
        let msg = build_dream_user_message_checked(&sessions, &stems, Some(bare)).unwrap();
        assert!(!msg.content.contains("Existing Memory"));
    }

    #[test]
    fn build_message_counts_existing_memory_in_chars_not_bytes() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");
        let stems = vec!["sess-a".to_string()];
        // 9,000 chars but 27,000 bytes: under the 16,000-char response cap that accepted it.
        let existing = format!("## Prior\n\n{}", "\u{6f22}".repeat(9_000));
        let msg = build_dream_user_message_checked(&sessions, &stems, Some(&existing));
        assert!(msg.is_ok(), "{:?}", msg.err());
    }

    #[test]
    fn disabled_config_returns_disabled() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        let config = MemoryDreamConfig {
            enabled: false,
            ..enabled_config()
        };
        assert_eq!(
            check_dream_gates(&config, &lock, &sessions, None),
            DreamGate::Disabled
        );
    }

    #[test]
    fn too_soon_when_recently_consolidated() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());

        assert!(lock.acquire(0).unwrap().unwrap().commit());

        let sessions = dir.path().join("sessions");
        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, None);
        match result {
            DreamGate::TooSoon { hours_since } => {
                assert!(hours_since < config.min_hours);
            }
            other => panic!("expected TooSoon, got {other:?}"),
        }
    }

    #[test]
    fn too_few_sessions_when_under_threshold() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        set_consolidation_age(dir.path(), 48 * 3600);

        for i in 0..3 {
            write_session(&sessions, &format!("2026-01-0{i}-proj-aaa{i:05}"), 100);
        }

        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, None);
        assert_eq!(
            result,
            DreamGate::TooFewSessions {
                count: 3,
                required: 5,
            }
        );
    }

    #[test]
    fn all_gates_pass_returns_open_with_sessions() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        set_consolidation_age(dir.path(), 48 * 3600);

        for i in 0..6 {
            write_session(&sessions, &format!("2026-01-{i:02}-proj-aaa{i:05}"), 100);
        }

        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, None);
        match result {
            DreamGate::Open { sessions } => {
                assert_eq!(sessions.len(), 6);
                assert!(sessions.windows(2).all(|w| w[0] <= w[1]));
            }
            other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn no_prior_consolidation_treats_as_epoch() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        for i in 0..5 {
            write_session(&sessions, &format!("2026-01-0{i}-proj-aaa{i:05}"), 100);
        }

        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, None);
        match result {
            DreamGate::Open { sessions } => assert_eq!(sessions.len(), 5),
            other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn nonexistent_sessions_dir_returns_too_few() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("nonexistent");

        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, None);
        assert_eq!(
            result,
            DreamGate::TooFewSessions {
                count: 0,
                required: 5,
            }
        );
    }

    #[test]
    fn current_session_excluded_from_count() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        set_consolidation_age(dir.path(), 48 * 3600);

        for i in 0..4 {
            write_session(&sessions, &format!("2026-01-0{i}-proj-aaa{i:05}"), 100);
        }
        write_session(&sessions, "2026-01-05-proj-current1", 100);

        let config = enabled_config();
        let result = check_dream_gates(&config, &lock, &sessions, Some("current1"));
        assert_eq!(
            result,
            DreamGate::TooFewSessions {
                count: 4,
                required: 5,
            }
        );
    }

    #[test]
    fn min_hours_boundary_exact_is_too_soon() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        let config = MemoryDreamConfig {
            min_hours: 24,
            ..enabled_config()
        };
        set_consolidation_age(dir.path(), 23 * 3600 + 59 * 60);

        let result = check_dream_gates(&config, &lock, &sessions, None);
        match result {
            DreamGate::TooSoon { hours_since } => assert_eq!(hours_since, 23),
            other => panic!("expected TooSoon, got {other:?}"),
        }
    }

    #[test]
    fn min_sessions_boundary_exact_passes() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        let config = MemoryDreamConfig {
            min_sessions: 3,
            ..enabled_config()
        };
        for i in 0..3 {
            write_session(&sessions, &format!("2026-01-0{i}-proj-aaa{i:05}"), 100);
        }

        let result = check_dream_gates(&config, &lock, &sessions, None);
        match result {
            DreamGate::Open { sessions } => assert_eq!(sessions.len(), 3),
            other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn min_sessions_boundary_one_below_fails() {
        let dir = TempDir::new().unwrap();
        let lock = DreamLock::new(dir.path());
        let sessions = dir.path().join("sessions");

        let config = MemoryDreamConfig {
            min_sessions: 3,
            ..enabled_config()
        };
        for i in 0..2 {
            write_session(&sessions, &format!("2026-01-0{i}-proj-aaa{i:05}"), 100);
        }

        let result = check_dream_gates(&config, &lock, &sessions, None);
        assert_eq!(
            result,
            DreamGate::TooFewSessions {
                count: 2,
                required: 3,
            }
        );
    }

    // -------------------------------------------------------------------
    // build_dream_user_message tests
    // -------------------------------------------------------------------

    fn write_session_content(dir: &Path, name: &str, content: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{name}.md")), content).unwrap();
    }

    /// Write a session file and back-date its mtime so it passes the recency guard in `clean_processed_sessions`.
    #[test]
    fn build_message_with_valid_sessions() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");
        write_session_content(&sessions, "sess-b", "Architecture: event-driven");

        let stems = vec!["sess-a".to_string(), "sess-b".to_string()];
        let msg = build_dream_user_message(&sessions, &stems, None).unwrap();

        assert!(msg.content.contains("--- Session: sess-a ---"));
        assert!(msg.content.contains("Decision: use Rust"));
        assert!(msg.content.contains("--- Session: sess-b ---"));
        assert!(msg.content.contains("Architecture: event-driven"));
        assert_eq!(msg.processed_stems, vec!["sess-a", "sess-b"]);
    }

    #[test]
    fn build_message_skips_empty_sessions() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "real", "Some content");
        write_session_content(&sessions, "empty", "   ");

        let stems = vec!["real".to_string(), "empty".to_string()];
        let msg = build_dream_user_message(&sessions, &stems, None).unwrap();

        assert!(msg.content.contains("--- Session: real ---"));
        assert!(!msg.content.contains("--- Session: empty ---"));
        assert_eq!(msg.processed_stems, vec!["real"]);
    }

    #[test]
    fn build_message_returns_none_for_no_readable_files() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let stems = vec!["missing-a".to_string(), "missing-b".to_string()];
        assert!(build_dream_user_message(&sessions, &stems, None).is_none());
    }

    #[test]
    fn build_message_mixed_readable_and_missing() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "exists", "Important info");

        let stems = vec!["exists".to_string(), "ghost".to_string()];
        let msg = build_dream_user_message(&sessions, &stems, None).unwrap();

        assert!(msg.content.contains("Important info"));
        assert!(!msg.content.contains("ghost"));
        assert_eq!(msg.processed_stems, vec!["exists"]);
    }

    // -------------------------------------------------------------------
    // process_dream_response tests
    // -------------------------------------------------------------------

    #[test]
    fn process_empty_response_returns_none() {
        assert!(process_dream_response("").is_none());
        assert!(process_dream_response("   ").is_none());
        assert!(process_dream_response("\n\n").is_none());
    }

    #[test]
    fn process_no_reply_returns_none() {
        assert!(process_dream_response("NO_REPLY").is_none());
        assert!(process_dream_response("no reply").is_none());
        assert!(process_dream_response("No-Reply").is_none());
        assert!(process_dream_response("  NO_REPLY  ").is_none());
    }

    #[test]
    fn process_valid_markdown_returns_content() {
        let input = "## Topic A\n\nSome insight.\n\n## Topic B\n\nAnother insight.";
        let result = process_dream_response(input).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn process_h1_header_accepted() {
        let input = "# Top Level\n\nSome content.";
        assert_eq!(process_dream_response(input).unwrap(), input);
    }

    #[test]
    fn process_no_headers_returns_none() {
        assert!(process_dream_response("Just plain text without headers.").is_none());
    }

    #[test]
    fn process_rejects_oversized_content() {
        let header = "## Long\n\n";
        let body = "x".repeat(MAX_DREAM_CHARS + 1000);
        let input = format!("{header}{body}");

        assert!(process_dream_response(&input).is_none());
    }

    #[test]
    fn process_exactly_at_limit_not_truncated() {
        let header = "## H\n\n";
        let remaining = MAX_DREAM_CHARS - header.len();
        let body = "a".repeat(remaining);
        let input = format!("{header}{body}");

        let result = process_dream_response(&input).unwrap();
        assert_eq!(result.chars().count(), MAX_DREAM_CHARS);
        assert_eq!(result, input);
    }

    // -------------------------------------------------------------------
    // execute_dream tests
    // -------------------------------------------------------------------

    use super::super::storage::{MemoryScope, MemoryStorage};
    use std::path::PathBuf;

    fn test_storage(tmp: &TempDir) -> (MemoryStorage, PathBuf) {
        let global = tmp.path().join("memory");
        let workspace = global.join("test-ws");
        let storage = MemoryStorage::with_paths(global, workspace.clone());
        (storage, workspace)
    }

    #[test]
    fn execute_dream_valid_response_writes_memory() {
        let dir = TempDir::new().unwrap();
        let (storage, ws) = test_storage(&dir);

        let response = "## Decisions\n\nWe chose Rust.\n\n## Architecture\n\nEvent-driven.";
        let result = execute_dream(
            &storage,
            response,
            5,
            &std::fs::read_to_string(storage.workspace_memory_file()).unwrap_or_default(),
        );

        assert!(
            matches!(result.status, DreamStatus::Completed { chars_written } if chars_written == response.chars().count())
        );
        assert_eq!(result.sessions_eligible, 5);

        let memory = fs::read_to_string(ws.join("MEMORY.md")).unwrap();
        assert!(memory.contains("We chose Rust."));
        assert!(memory.contains("Event-driven."));
    }

    #[test]
    fn execute_dream_empty_response_nothing_to_consolidate() {
        let dir = TempDir::new().unwrap();
        let (storage, _) = test_storage(&dir);

        let result = execute_dream(
            &storage,
            "",
            3,
            &std::fs::read_to_string(storage.workspace_memory_file()).unwrap_or_default(),
        );
        assert!(matches!(result.status, DreamStatus::Failed(_)));
        assert_eq!(result.sessions_eligible, 3);
    }

    #[test]
    fn execute_dream_write_failure_returns_failed() {
        let dir = TempDir::new().unwrap();

        // Point the workspace dir at a path under a regular file so create_dir_all inside append_to_memory fails
        // This works even when running as root, unlike chmod-based approaches
        let blocker = dir.path().join("memory").join("blocker");
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        fs::write(&blocker, "I am a file").unwrap();
        let workspace = blocker.join("impossible-subdir");

        let storage = MemoryStorage::with_paths(dir.path().join("memory"), workspace);

        let result = execute_dream(
            &storage,
            "## Topic\n\nContent",
            3,
            &std::fs::read_to_string(storage.workspace_memory_file()).unwrap_or_default(),
        );

        match &result.status {
            DreamStatus::Failed(reason) => {
                assert!(reason.contains("MEMORY.md"), "reason: {reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn execute_dream_overwrites_existing_memory() {
        let dir = TempDir::new().unwrap();
        let (storage, ws) = test_storage(&dir);

        // Pre-populate MEMORY.md
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("MEMORY.md"), "## Existing\n\nOld content.").unwrap();

        let response = "## New Topic\n\nFresh insight.";
        let result = execute_dream(
            &storage,
            response,
            2,
            &std::fs::read_to_string(storage.workspace_memory_file()).unwrap_or_default(),
        );

        assert!(matches!(result.status, DreamStatus::Completed { .. }));

        let memory = fs::read_to_string(ws.join("MEMORY.md")).unwrap();
        // write_long_term overwrites rather than appends
        assert!(!memory.contains("Old content."));
        assert_eq!(memory.trim(), response);
    }

    #[test]
    fn build_message_respects_input_size_cap() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        let big_content = "x".repeat(MAX_DREAM_INPUT_CHARS);
        write_session_content(&sessions, "big", &big_content);
        write_session_content(&sessions, "small", "should not appear");

        let stems = vec!["big".to_string(), "small".to_string()];
        let msg = build_dream_user_message(&sessions, &stems, None).unwrap();

        assert!(msg.content.len() >= MAX_DREAM_INPUT_CHARS);
        assert!(
            !msg.content.contains("should not appear"),
            "second session should be skipped after cap"
        );
        // The second stem was beyond the 32K cap and must not be cleaned up
        assert_eq!(msg.processed_stems, vec!["big"]);
    }

    // -------------------------------------------------------------------
    // Session cleanup tests
    // -------------------------------------------------------------------

    #[test]
    fn build_message_processed_stems_excludes_capped_sessions() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");

        // The first session fills the buffer past the cap
        let big_content = "x".repeat(MAX_DREAM_INPUT_CHARS);
        write_session_content(&sessions, "first", &big_content);
        // The second session lands over the cap and must not be processed
        write_session_content(&sessions, "second", "small content");
        // The third session must not be processed either
        write_session_content(&sessions, "third", "more content");

        let stems = vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ];
        let msg = build_dream_user_message(&sessions, &stems, None).unwrap();

        assert_eq!(
            msg.processed_stems,
            vec!["first"],
            "only the first session should be in processed_stems"
        );
        assert_eq!(msg.processed_stems.len(), 1);
    }

    #[test]
    fn scaffold_detects_old_workspace_template() {
        assert!(is_scaffold_template(
            "# Project Memory\n\n## Project Context\n\n<!-- Add project-specific knowledge here -->\n",
        ));
    }

    #[test]
    fn scaffold_detects_new_workspace_template() {
        assert!(is_scaffold_template(
            "# Project Memory — /test\n\n> Auto-populated by dream consolidation. Edit freely.\n",
        ));
    }

    #[test]
    fn scaffold_detects_global_template() {
        assert!(is_scaffold_template(
            "# Global Memory\n\n## Preferences\n\n<!-- Add any cross-project preferences here -->\n",
        ));
    }

    #[test]
    fn scaffold_rejects_real_content() {
        assert!(!is_scaffold_template(
            "## Decisions\n\nWe chose Rust.\n\n## Architecture\n\nEvent-driven.",
        ));
    }

    #[test]
    fn scaffold_boundary_499_bytes_is_scaffold() {
        let content = padded_template(499);
        assert_eq!(content.trim().len(), 499);
        assert!(
            is_scaffold_template(&content),
            "499-byte content with marker must be classified as scaffold"
        );
    }

    #[test]
    fn scaffold_boundary_500_bytes_is_not_scaffold() {
        let content = padded_template(500);
        assert_eq!(content.trim().len(), 500);
        assert!(
            !is_scaffold_template(&content),
            "500-byte content with marker must NOT be classified as scaffold"
        );
    }

    /// The old workspace template, padded with blank lines to `len` bytes.
    fn padded_template(len: usize) -> String {
        let (head, marker) = (
            "# Project Memory",
            "<!-- Add project-specific knowledge here -->",
        );
        format!(
            "{head}{}{marker}",
            "\n".repeat(len - head.len() - marker.len())
        )
    }

    /// A short file that still holds the template's marker but also a note of the user's written as a heading, or as
    /// a one-line comment, is not scaffold: the note is kept.
    #[test]
    fn scaffold_rejects_a_user_note_written_as_a_heading_or_comment() {
        for note in [
            "## Always run make lint before commit",
            "#deploy: make deploy",
            "<!-- staging is eu-west -->",
        ] {
            let content = format!(
                "# Project Memory \u{2014} /test\n\n> Auto-populated by dream consolidation. Edit freely.\n\n{note}\n"
            );
            assert!(!is_scaffold_template(&content), "{note}");
        }
    }

    #[test]
    fn scaffold_rejects_large_content_with_leftover_marker() {
        let real_content = "x".repeat(600);
        let content_with_marker = format!(
            "# Project Memory\n\n<!-- Add project-specific knowledge here -->\n\n## Decisions\n\n{}",
            real_content
        );
        assert!(
            !is_scaffold_template(&content_with_marker),
            "large file with leftover scaffold marker must NOT be classified as scaffold"
        );
    }

    #[test]
    fn scaffold_rejects_large_workspace_template_with_real_content() {
        let real_content = "a ".repeat(300);
        let content = format!(
            "# Project Memory — /test\n\n> Auto-populated by dream consolidation. Edit freely.\n\n## Architecture\n\n{}",
            real_content
        );
        assert!(
            !is_scaffold_template(&content),
            "workspace template with substantial appended content must not be scaffold"
        );
    }

    // -------------------------------------------------------------------
    // build_dream_user_message with existing memory tests
    // -------------------------------------------------------------------

    #[test]
    fn build_message_prepends_existing_memory() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");

        let stems = vec!["sess-a".to_string()];
        let existing = "## Prior\n\nOld knowledge.";
        let msg = build_dream_user_message(&sessions, &stems, Some(existing)).unwrap();

        assert!(msg.content.starts_with("--- Existing Memory"));
        assert!(msg.content.contains("Old knowledge."));
        assert!(msg.content.contains("Decision: use Rust"));
        let mem_pos = msg.content.find("Old knowledge.").unwrap();
        let sess_pos = msg.content.find("Decision: use Rust").unwrap();
        assert!(mem_pos < sess_pos, "existing memory must precede sessions");
    }

    #[test]
    fn build_message_skips_scaffold_existing_memory() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");

        let stems = vec!["sess-a".to_string()];
        let scaffold = "# Project Memory\n\n<!-- Add project-specific knowledge here -->\n";
        let msg = build_dream_user_message(&sessions, &stems, Some(scaffold)).unwrap();

        assert!(!msg.content.contains("Existing Memory"));
        assert!(msg.content.contains("Decision: use Rust"));
    }

    #[test]
    fn build_message_includes_large_memory_with_scaffold_marker() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_content(&sessions, "sess-a", "Decision: use Rust");

        let stems = vec!["sess-a".to_string()];
        let real_content = "x".repeat(600);
        let memory = format!(
            "# Project Memory\n\n<!-- Add project-specific knowledge here -->\n\n## Architecture\n\n{}",
            real_content
        );
        let msg = build_dream_user_message(&sessions, &stems, Some(&memory)).unwrap();

        assert!(
            msg.content.contains("Existing Memory"),
            "large memory with leftover scaffold marker must be included"
        );
        assert!(msg.content.contains(&real_content));
    }

    #[test]
    fn build_message_returns_none_with_existing_memory_but_no_sessions() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let stems = vec!["missing".to_string()];
        let existing = "## Prior\n\nOld knowledge.";
        assert!(
            build_dream_user_message(&sessions, &stems, Some(existing)).is_none(),
            "should return None when no sessions are readable, even with existing memory"
        );
    }
    #[test]
    fn consolidation_retains_sources_and_recovers_previous_memory() {
        let tmp = TempDir::new().unwrap();
        let (storage, _) = test_storage(&tmp);
        storage
            .write_long_term(MemoryScope::Workspace, "## Prior\nFact")
            .unwrap();
        let sessions = storage.sessions_dir();
        write_session_content(&sessions, "processed", "## Decision\nsource");
        write_session_content(&sessions, "unprocessed", "## Later\nsource");
        let result = execute_dream(&storage, "## Merged\nFact", 1, "## Prior\nFact");
        assert!(matches!(result.status, DreamStatus::Completed { .. }));
        assert!(clean_processed_sessions(&sessions, &["processed".into()]).is_empty());
        assert!(sessions.join("processed.md").exists());
        assert!(sessions.join("unprocessed.md").exists());
        let backup = fs::read_dir(storage.workspace_dir().join(".memory-recovery"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(backup.path()).unwrap(), "## Prior\nFact");
    }
    #[test]
    fn consolidation_rejects_changed_input_and_preserves_external_edit() {
        let tmp = TempDir::new().unwrap();
        let (storage, _) = test_storage(&tmp);
        storage
            .write_long_term(MemoryScope::Workspace, "## External\nNew fact")
            .unwrap();
        let result = execute_dream(&storage, "## Stale\nSummary", 1, "## Old\nFact");
        assert!(matches!(result.status, DreamStatus::Failed(_)));
        assert_eq!(
            fs::read_to_string(storage.workspace_memory_file()).unwrap(),
            "## External\nNew fact"
        );
    }
    #[test]
    fn recovery_failure_does_not_replace_memory() {
        let tmp = TempDir::new().unwrap();
        let (storage, _) = test_storage(&tmp);
        storage
            .write_long_term(MemoryScope::Workspace, "## Original\nFact")
            .unwrap();
        fs::write(
            storage.workspace_dir().join(".memory-recovery"),
            "not a directory",
        )
        .unwrap();
        let result = execute_dream(&storage, "## New\nFact", 1, "## Original\nFact");
        assert!(matches!(result.status, DreamStatus::Failed(_)));
        assert_eq!(
            fs::read_to_string(storage.workspace_memory_file()).unwrap(),
            "## Original\nFact"
        );
    }
    #[test]
    fn oversized_existing_memory_never_gets_truncated_for_replacement() {
        let tmp = TempDir::new().unwrap();
        write_session_content(tmp.path(), "session", "## New\nFact");
        let prior = format!("## Prior\n{}", "a".repeat(MAX_DREAM_INPUT_CHARS));
        assert!(build_dream_user_message(tmp.path(), &["session".into()], Some(&prior)).is_none());
    }
}
