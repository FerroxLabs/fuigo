//! Canonical session-selection CLI intent.
//!
//! Built once from CLI flags and consumed by interactive resolve, the event loop, and headless mode.
//! Resume, new-with-id, and fork are thus not re-derived in three places.
use super::cli::PagerArgs;
use std::path::{Path, PathBuf};
/// Session-create intent deferred until [`AppView::session_startup_allowed`].
///
/// Replaces the prior matrix of `startup_load_session`, cwd, the `startup_fork` tuple, and ad-hoc preferred-only replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredSessionStartup {
    /// Strict resume (`-r`, `-c`, picker load).
    Load {
        session_id: String,
        session_cwd: Option<PathBuf>,
        /// Conversation-entry bit (`source == "conversation"`), not sticky `--chat`.
        chat_kind: bool,
    },
    /// Client-chosen id (`--session-id`), also mirrored into `preferred_session_id`.
    NewWithId { session_id: String },
    /// Startup `--fork-session` after parent resolve.
    Fork {
        parent_session_id: String,
        parent_cwd: Option<PathBuf>,
        new_session_id: Option<String>,
    },
    /// Fresh plain Fuigo session whose first prompt resumes a foreign tool session.
    ForeignResume {
        tool: fuigo_foreign_sessions::ForeignSessionTool,
        native_id: String,
    },
}
/// One owner for every action deferred behind auth/folder-trust startup gates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeferredStartupActions {
    pub session: Option<DeferredSessionStartup>,
    pub preferred_session_id: Option<String>,
    pub worktree: bool,
    pub worktree_label: Option<String>,
    pub worktree_ref: Option<String>,
    pub new_session: bool,
    pub prompt: Option<String>,
    pub open_dashboard: bool,
    pub pending_chat: bool,
}
impl DeferredStartupActions {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
    /// Whether draining these actions leaves the welcome screen (so no optimistic home session is worth creating).
    pub fn leaves_home(&self) -> bool {
        self.session.is_some()
            || self.preferred_session_id.is_some()
            || self.worktree
            || self.new_session
            || self.prompt.is_some()
            || self.open_dashboard
    }
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}
/// Build `fuigo/session/fork` params shared by TUI effects and headless.
///
/// `new_cwd` is the write namespace for the child (parent session cwd when
/// cross-cwd); preflight must use the same path via [`effective_fork_new_cwd`].
/// `target_prompt_index` is the 0-based inclusive last prompt to keep (`/fork --at N` sends `N - 1`).
pub fn fork_session_params(
    parent_session_id: &str,
    parent_cwd: &Path,
    new_session_id: Option<&str>,
    parent_is_worktree: bool,
    target_prompt_index: Option<usize>,
    pinned_local: bool,
) -> serde_json::Value {
    let parent_cwd_str = fuigo_paths::path_key(parent_cwd);
    let source_cwd = if pinned_local {
        parent_cwd_str.clone()
    } else {
        fuigo_shell::session::resolve_local_session_any_cwd(parent_session_id)
            .unwrap_or_else(|| parent_cwd_str.clone())
    };
    let mut payload = serde_json::json!({
        "sourceSessionId": parent_session_id,
        "sourceCwd": source_cwd,
        "newCwd": parent_cwd_str.clone(),
        "sessionKind": "fork",
    });
    if pinned_local {
        payload["_meta"][fuigo_shell::session::persistence::PINNED_LOCAL_RESUME_META] =
            serde_json::Value::Bool(true);
    }
    if let Some(nid) = new_session_id {
        payload["newSessionId"] = serde_json::Value::String(nid.to_string());
    }
    if parent_is_worktree {
        payload["sourceWorkspaceDir"] = serde_json::Value::String(parent_cwd_str);
    }
    if let Some(i) = target_prompt_index {
        payload["targetPromptIndex"] = serde_json::json!(i);
    }
    payload
}
/// Whether a persisted session (or its cwd) is worktree-backed.
/// Mirrors in-session `/fork` reading `agent.session.is_worktree`.
pub fn parent_session_is_worktree(session_id: &str, cwd: &Path) -> bool {
    let cwd_str = fuigo_paths::path_key(cwd);
    let sessions_root = fuigo_config::sessions_root();
    let encoded = fuigo_shell::util::fuigo_home::encode_cwd_dirname(&cwd_str);
    let summary_path = sessions_root
        .join(encoded)
        .join(session_id)
        .join("summary.json");
    if let Ok(bytes) = std::fs::read(&summary_path)
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
    {
        if v.get("session_kind").and_then(|k| k.as_str()) == Some("worktree") {
            return true;
        }
        if v.get("source_workspace_dir")
            .and_then(|k| k.as_str())
            .is_some_and(|s| !s.is_empty())
        {
            return true;
        }
        if v.get("worktree_label")
            .and_then(|k| k.as_str())
            .is_some_and(|s| !s.is_empty())
        {
            return true;
        }
    }
    if let Some(info) = crate::git_info::compute_cwd_git_info(cwd) {
        return info.is_worktree;
    }
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        if git.is_file() {
            return true;
        }
        if git.is_dir() {
            return std::fs::read_to_string(git.join("fuigo-worktree-source"))
                .is_ok_and(|s| !s.trim().is_empty());
        }
    }
    false
}
/// Parse `newSessionId` from an `fuigo/session/fork` ACP response body.
pub fn fork_response_new_session_id(resp_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(resp_json).unwrap_or_default();
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return None;
    }
    v.get("newSessionId")
        .and_then(|x| x.as_str())
        .or_else(|| {
            v.get("result")
                .and_then(|r| r.get("newSessionId"))
                .and_then(|x| x.as_str())
        })
        .map(|s| s.to_string())
}
/// Error string from a fork response, if present.
pub fn fork_response_error(resp_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(resp_json).ok()?;
    v.get("error")
        .filter(|e| !e.is_null())
        .map(|e| e.to_string())
}
/// Pure interpretation of session-selection CLI flags (no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStartupIntent {
    /// Fresh session; agent picks the ID.
    NewAuto,
    /// Fresh session with a client-chosen ID (must not exist under cwd).
    NewWithId { session_id: String },
    /// Load an existing session (strict; never create).
    Resume {
        /// `None` means resolve most-recent for cwd at materialize time.
        session_id: Option<String>,
        most_recent_for_cwd: bool,
    },
    /// Resolve source like resume, then fork; optional forced ID for the child.
    ForkFrom {
        source_session_id: Option<String>,
        most_recent_for_cwd: bool,
        new_session_id: Option<String>,
    },
}
/// Flag combinations that clap allows but we reject at runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupFlagError {
    /// `--session-id` with resume, continue, or load without `--fork-session`.
    SessionIdRequiresFork,
    /// `--fork-session` with `--worktree` (not supported yet).
    ForkWithWorktree,
}
impl std::fmt::Display for StartupFlagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionIdRequiresFork => {
                write!(
                    f,
                    "Error: --session-id can only be used with --continue or --resume if --fork-session is also specified."
                )
            }
            Self::ForkWithWorktree => {
                write!(
                    f,
                    "Error: --fork-session cannot be combined with --worktree."
                )
            }
        }
    }
}
impl std::error::Error for StartupFlagError {}
/// Inputs shared by interactive CLI and headless (no clap dependency).
#[derive(Debug, Clone, Copy)]
pub struct SessionStartupFlags<'a> {
    pub session_id: Option<&'a str>,
    /// Explicit resume id from `-r` / `--resume` (not the empty most-recent sentinel).
    pub resume_session_id: Option<&'a str>,
    /// `--resume` with no value (most recent for cwd).
    pub resume_most_recent: bool,
    pub continue_last_session: bool,
    pub fork_session: bool,
    /// True when `--worktree` is set (any label, including empty default).
    pub has_worktree: bool,
}
/// Classify session-selection flags into a single intent (no I/O).
pub fn session_startup_intent_from_flags(
    f: SessionStartupFlags<'_>,
) -> Result<SessionStartupIntent, StartupFlagError> {
    let has_resume_id = f.resume_session_id.is_some();
    let most_recent = f.resume_most_recent || f.continue_last_session;
    let has_resume_or_continue = has_resume_id || most_recent;
    if f.fork_session && f.has_worktree {
        return Err(StartupFlagError::ForkWithWorktree);
    }
    if f.fork_session && has_resume_or_continue {
        return Ok(SessionStartupIntent::ForkFrom {
            source_session_id: f.resume_session_id.map(str::to_owned),
            most_recent_for_cwd: most_recent && !has_resume_id,
            new_session_id: f.session_id.map(str::to_owned),
        });
    }
    if let Some(sid) = f.session_id {
        if has_resume_or_continue {
            return Err(StartupFlagError::SessionIdRequiresFork);
        }
        return Ok(SessionStartupIntent::NewWithId {
            session_id: sid.to_owned(),
        });
    }
    if let Some(id) = f.resume_session_id {
        return Ok(SessionStartupIntent::Resume {
            session_id: Some(id.to_owned()),
            most_recent_for_cwd: false,
        });
    }
    if most_recent {
        return Ok(SessionStartupIntent::Resume {
            session_id: None,
            most_recent_for_cwd: true,
        });
    }
    Ok(SessionStartupIntent::NewAuto)
}
impl PagerArgs {
    /// Classify session-selection flags into a single intent (no I/O).
    pub fn session_startup_intent(&self) -> Result<SessionStartupIntent, StartupFlagError> {
        session_startup_intent_from_flags(SessionStartupFlags {
            session_id: self.session_id.as_deref(),
            resume_session_id: self.session_to_resume(),
            resume_most_recent: self.resume_most_recent(),
            continue_last_session: self.continue_last_session,
            fork_session: self.fork_session,
            has_worktree: self.worktree.is_some(),
        })
    }
}
/// User-facing refusal when process-wide `--chat` would open a local Build disk row.
pub const CHAT_MODE_LOCAL_BUILD_REFUSAL: &str = "cannot open a local Build session while --chat is active; \
resume a conversation or start a new chat (/chat)";
/// User-facing error when `--chat` is combined with leader mode.
pub const CHAT_MODE_LEADER_CONFLICT: &str = "gateway chat mode (--chat) cannot run with leader mode; \
pass --no-leader or disable [cli] use_leader in config";
/// Startup guard used by TUI `run` (and unit-tested): sticky `--chat` + leader is invalid.
#[inline]
pub fn chat_mode_conflicts_with_leader(chat: bool, use_leader: bool) -> bool {
    chat && use_leader
}
/// User-facing error for `--fork-session` with `--chat` (forking is a Build disk concept; chat sessions have no local copy to fork).
pub const CHAT_MODE_FORK_CONFLICT: &str = "--fork-session is not supported with --chat";
/// User-facing error for `--restore-code` with `--chat` (code restore is a Build and worktree concept; chat sessions carry no codebase).
pub const CHAT_MODE_RESTORE_CODE_CONFLICT: &str = "--restore-code is not supported with --chat";
/// Flag validation: Build-lifecycle flags that cannot combine with `--chat`.
/// Always `None` when `chat_mode` is false, so call sites need no `cfg`.
pub fn chat_mode_flag_conflict(
    chat_mode: bool,
    fork_session: bool,
    restore_code: bool,
) -> Option<&'static str> {
    if !chat_mode {
        return None;
    }
    if fork_session {
        return Some(CHAT_MODE_FORK_CONFLICT);
    }
    if restore_code {
        return Some(CHAT_MODE_RESTORE_CODE_CONFLICT);
    }
    None
}
/// Conservative shape check for a chat-mode `--resume <id>` passthrough.
///
/// The id skips disk and GCS resolution and flows to the gateway, but the local cwd-collision check also path-joins it.
/// So reject path separators, dots, and anything outside the conversation-id alphabet before it leaves materialization.
/// Existence is still validated by the gateway at load.
pub fn valid_conversation_id_shape(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}
/// True when `session_id` resolves under the **cwd-scoped** local Build sessions tree.
/// Deliberately does **not** use `resolve_local_session_any_cwd`.
/// A gateway conversation id colliding with a Build session under another cwd must not false-refuse CLI resume or non-entry loads under `--chat`.
pub fn local_build_session_on_disk(session_id: &str, cwd: &Path) -> bool {
    let cwd_str = fuigo_paths::path_key(cwd);
    fuigo_shell::session::resolve_local_session(session_id, &cwd_str).is_some()
}
/// Pure policy: process-wide `--chat` refuses a local Build disk row.
/// The exception is a caller-marked explicit conversation entry (picker `source == "conversation"`).
pub fn chat_mode_refuses_local_build(
    chat_mode: bool,
    conversation_entry: bool,
    is_local_build_on_disk: bool,
) -> bool {
    chat_mode && !conversation_entry && is_local_build_on_disk
}
/// Process-wide `--chat` must not load (or coerce) local Build disk rows.
///
/// `conversation_entry` is true only for picker or list rows with `source == "conversation"` (or a restore that preserved that bit).
/// It is **not** set merely because sticky `--chat` or `chat_mode` is on.
///
/// Short-circuits before any disk walk when `--chat` is off or the row is a conversation entry.
pub fn chat_mode_refuses_local_build_load(
    chat_mode: bool,
    conversation_entry: bool,
    session_id: &str,
    cwd: &Path,
) -> bool {
    if !chat_mode || conversation_entry {
        return false;
    }
    local_build_session_on_disk(session_id, cwd)
}
/// Outcome of async materialization (local resolve, remote restore, preflight).
#[derive(Debug, Clone)]
pub enum MaterializedStartup {
    /// Create a new session with an agent-chosen ID (or defer to welcome).
    NewAuto,
    /// Create a new session with this ID (`session/new` meta.sessionId).
    NewWithId { session_id: String },
    /// Strict load of an existing session.
    Resume {
        session_id: String,
        original_cwd: Option<PathBuf>,
        title: Option<String>,
        /// The target missed local id and title resolution and was deferred to the worktree resume handler.
        /// Worktree failure messages append the no-match hint only for this outcome (never inferred from shape).
        deferred_local_miss: bool,
        /// Pre-TUI conversation-only remote restore: the follow-up `LoadSession` must send `fuigo/restore_code: false`.
        /// Agent `[cli] restore_code` must not checkout in-place on the new local child.
        suppress_code_restore: bool,
    },
    /// Fork from a resolved parent, then load the child.
    Fork {
        parent_session_id: String,
        parent_cwd: Option<PathBuf>,
        parent_title: Option<String>,
        new_session_id: Option<String>,
        /// Same one-shot as [`Self::Resume::suppress_code_restore`]: the follow-up child `LoadSession` must not inherit agent restore-code.
        suppress_code_restore: bool,
    },
}
/// Which lookups materialization may perform after sandbox selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleResolution<'a> {
    /// No pre-sandbox pin ran (direct callers, tests): materialization owns title selection.
    Allowed,
    /// The composition root already pinned (or definitively missed) the target before the irreversible OS sandbox.
    /// Re-selecting by title here would race a concurrent rename or create and resume a session whose persisted profile was never checked.
    /// A pinned id that vanished must also never be reinterpreted as a title.
    PinnedPreSandbox,
    /// The id must open from this project, with no lookup of another source.
    PinnedLocal(&'a str),
}
/// Context for [`materialize_startup`] (interactive vs headless share this).
#[derive(Debug, Clone, Copy)]
pub struct MaterializeCtx<'a> {
    /// When true, skip process-cwd preflight for `NewWithId` (worktree create checks the final session cwd later).
    pub has_worktree: bool,
    /// When true, attempt remote restore if the session is not on disk.
    pub allow_remote_restore: bool,
    /// Process-wide flag: resume targets are grok.com conversations, not the local disk store.
    /// Always `false` without the optional feature; setting it anyway errors rather than silently falling back to disk.
    pub chat_mode: bool,
    /// See [`TitleResolution`]; carried from the pre-sandbox pin outcome.
    pub title_resolution: TitleResolution<'a>,
    /// CLI `--restore-code`. Remote codebase restore is never applied in-place; this flag either defers to `--worktree` or refuses the in-place path.
    pub restore_code: bool,
    /// Which rows a most-recent resume may select.
    /// Interactive startup excludes headless rows; single-prompt continuation preserves the inclusive rule.
    pub recent_session_selection: RecentSessionSelection,
    /// Pre-TUI restore progress on stdout (interactive tty).
    /// Headless keeps stdout as JSON or NDJSON and uses stderr instead.
    pub restore_progress_on_stdout: bool,
}
impl<'a> MaterializeCtx<'a> {
    pub const fn default_allow_remote_restore() -> bool {
        false
    }
    pub fn from_pager_args(args: &'a PagerArgs) -> Self {
        Self {
            has_worktree: args.worktree.is_some(),
            allow_remote_restore: Self::default_allow_remote_restore(),
            chat_mode: args.chat(),
            title_resolution: if let Some(cwd) = args.pinned_local_resume_cwd.as_deref() {
                TitleResolution::PinnedLocal(cwd)
            } else if args.resume_target_pinned {
                TitleResolution::PinnedPreSandbox
            } else {
                TitleResolution::Allowed
            },
            restore_code: args.restore_code,
            recent_session_selection: args.local_resume_selection(),
            restore_progress_on_stdout: false,
        }
    }
}
/// Cwd where a forked child session is written (the interactive and headless SSOT).
///
/// When the parent lives under another directory, the fork effect sets `newCwd` to that parent session cwd; preflight must use the same path.
pub fn effective_fork_new_cwd(process_cwd: &str, parent_cwd: Option<&Path>) -> String {
    parent_cwd
        .map(fuigo_paths::path_key)
        .unwrap_or_else(|| process_cwd.to_string())
}
pub use fuigo_shell::session::persistence::RecentSessionSelection;
/// Resolve most-recent session id for cwd, or error.
async fn most_recent_session_id(
    cwd: &str,
    selection: RecentSessionSelection,
) -> anyhow::Result<(String, Option<String>)> {
    let cwd = cwd.to_owned();
    let first =
        tokio::task::spawn_blocking(move || select_local_resume(&cwd, selection, None)).await??;
    Ok((first.info.id.to_string(), first.display_title_opt()))
}

pub(crate) fn select_local_resume(
    cwd: &str,
    selection: RecentSessionSelection,
    rank: Option<&str>,
) -> anyhow::Result<fuigo_shell::session::persistence::Summary> {
    let (summaries, skipped) =
        fuigo_shell::session::persistence::recent_local_summaries_for_cwd_sync(cwd, selection)?;
    let index = match rank {
        Some(rank) => rank.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
        None => Some(0),
    };
    let count = summaries.len();
    let Some(selected) = index.and_then(|index| summaries.into_iter().nth(index)) else {
        if let Some(rank) = rank {
            if skipped > 0 {
                anyhow::bail!(
                    "Cannot resume -{rank}: only {count} usable sessions in this folder. Skipped unreadable session summaries ({skipped})."
                );
            }
            anyhow::bail!("Cannot resume -{rank}: only {count} sessions in this folder");
        }
        if skipped > 0 {
            anyhow::bail!(
                "No usable session found for current directory. Skipped unreadable session summaries ({skipped})."
            );
        }
        anyhow::bail!(
            "No session found for current directory. \
             Use 'fuigo' to start a new session."
        );
    };
    if skipped > 0 {
        fuigo_tty_utils::cli_eprintln!(
            "Warning: skipped unreadable session summaries ({skipped})."
        );
    }
    Ok(selected)
}
/// `AuthManager` for direct grok.com calls made outside the agent (pre-ACP `--continue` conversation listing, the GCS restore effect).
/// Wires the auth-provider refresher before the first `auth()`.
/// Without it, environments that mint credentials via `auth_provider_command` report `NoOauth`.
pub(crate) fn pre_acp_auth_manager(
    agent_config: &fuigo_shell::agent::config::Config,
) -> std::sync::Arc<fuigo_shell::auth::AuthManager> {
    let auth = std::sync::Arc::new(fuigo_shell::auth::AuthManager::new(
        &fuigo_shell::util::fuigo_home::fuigo_home(),
        agent_config.fuigo_com_config.clone(),
    ));
    auth.configure_refresher(
        agent_config.fuigo_com_config.auth_provider_command.clone(),
        None,
    );
    auth
}
/// Pre-TUI remote restore (session state and memory only).
/// Codebase checkout is never applied on this path; `--restore-code` requires `--worktree`.
const REMOTE_RESTORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// `--restore-code` without `--worktree` on a remote miss: refuse in-place checkout.
const REMOTE_RESTORE_NEEDS_WORKTREE: &str = "--restore-code on a remote session requires --worktree \
     (refusing to check out snapshot code into the current directory)";
/// `--worktree` resume without `--restore-code`: conversation only.
pub(crate) const WORKTREE_NO_RESTORE_CODE_NOTICE: &str =
    "Snapshot code will not be restored into the worktree; pass --restore-code to restore it.";
/// Preflight: preferred id must be a UUID and not a persisted session under `cwd`.
///
/// Agent `session/new` rejects non-UUID `_meta.sessionId`; fail fast here so
/// CLI users get a clear error before ACP.
pub fn ensure_session_id_available(session_id: &str, cwd: &str) -> anyhow::Result<()> {
    if uuid::Uuid::try_parse(session_id).is_err() {
        anyhow::bail!("Error: --session-id must be a valid UUID (got '{session_id}').");
    }
    if fuigo_shell::session::persistence::session_exists_for_cwd(session_id, cwd) {
        anyhow::bail!("Error: Session ID {session_id} is already in use.");
    }
    Ok(())
}
/// Materialize CLI intent into a concrete startup plan (I/O + remote restore).
pub async fn materialize_startup(
    ctx: MaterializeCtx<'_>,
    intent: SessionStartupIntent,
) -> anyhow::Result<MaterializedStartup> {
    let cwd = fuigo_paths::path_key(
        &std::env::current_dir().map_err(|e| anyhow::anyhow!("Failed to get cwd: {e}"))?,
    );
    materialize_startup_for_cwd(ctx, intent, &cwd).await
}
/// Same as [`materialize_startup`] but with an explicit process cwd (tests, headless).
pub async fn materialize_startup_for_cwd(
    ctx: MaterializeCtx<'_>,
    intent: SessionStartupIntent,
    cwd: &str,
) -> anyhow::Result<MaterializedStartup> {
    if ctx.chat_mode && matches!(intent, SessionStartupIntent::ForkFrom { .. }) {
        anyhow::bail!("{CHAT_MODE_FORK_CONFLICT}");
    }
    match intent {
        SessionStartupIntent::NewAuto => Ok(MaterializedStartup::NewAuto),
        SessionStartupIntent::NewWithId { session_id } => {
            if !ctx.has_worktree {
                ensure_session_id_available(&session_id, cwd)?;
            } else if uuid::Uuid::try_parse(&session_id).is_err() {
                anyhow::bail!("Error: --session-id must be a valid UUID (got '{session_id}').");
            }
            Ok(MaterializedStartup::NewWithId { session_id })
        }
        SessionStartupIntent::Resume {
            session_id: None,
            most_recent_for_cwd: true,
        } => {
            if ctx.chat_mode {
                anyhow::bail!("chat-mode resume requires a build with the `chat` cargo feature");
            }
            let started = std::time::Instant::now();
            let (id, title) = most_recent_session_id(cwd, ctx.recent_session_selection).await?;
            tracing::info!(
                source = "local",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "startup.continue.resolve"
            );
            Ok(MaterializedStartup::Resume {
                session_id: id,
                original_cwd: None,
                title,
                deferred_local_miss: false,
                suppress_code_restore: false,
            })
        }
        SessionStartupIntent::ForkFrom {
            source_session_id: None,
            most_recent_for_cwd: true,
            new_session_id,
        } => {
            if let Some(ref nid) = new_session_id {
                ensure_session_id_available(nid, cwd)?;
            }
            let (id, title) = most_recent_session_id(cwd, ctx.recent_session_selection).await?;
            Ok(MaterializedStartup::Fork {
                parent_session_id: id,
                parent_cwd: None,
                parent_title: title,
                new_session_id,
                suppress_code_restore: false,
            })
        }
        SessionStartupIntent::Resume {
            session_id: Some(session_id),
            ..
        } => {
            if ctx.chat_mode {
                if !valid_conversation_id_shape(&session_id) {
                    anyhow::bail!("invalid conversation id {session_id:?}");
                }
                return Ok(MaterializedStartup::Resume {
                    session_id,
                    original_cwd: None,
                    title: None,
                    deferred_local_miss: false,
                    suppress_code_restore: false,
                });
            }
            let r = resolve_existing_session(ctx, &session_id, cwd).await?;
            Ok(MaterializedStartup::Resume {
                session_id: r.id,
                original_cwd: r.original_cwd,
                title: r.title,
                deferred_local_miss: r.deferred_local_miss,
                suppress_code_restore: r.suppress_code_restore,
            })
        }
        SessionStartupIntent::ForkFrom {
            source_session_id: Some(session_id),
            new_session_id,
            ..
        } => {
            let r = resolve_existing_session(ctx, &session_id, cwd).await?;
            if let Some(ref nid) = new_session_id {
                let new_cwd = effective_fork_new_cwd(cwd, r.original_cwd.as_deref());
                ensure_session_id_available(nid, &new_cwd)?;
            }
            Ok(MaterializedStartup::Fork {
                parent_session_id: r.id,
                parent_cwd: r.original_cwd,
                parent_title: r.title,
                new_session_id,
                suppress_code_restore: r.suppress_code_restore,
            })
        }
        SessionStartupIntent::Resume {
            session_id: None,
            most_recent_for_cwd: false,
        }
        | SessionStartupIntent::ForkFrom {
            source_session_id: None,
            most_recent_for_cwd: false,
            ..
        } => {
            anyhow::bail!("internal: invalid session startup intent (unreachable from CLI flags)")
        }
    }
}
struct ResolvedExisting {
    id: String,
    original_cwd: Option<PathBuf>,
    title: Option<String>,
    /// True only for the worktree-defer arm: the target missed local id and title resolution.
    deferred_local_miss: bool,
    suppress_code_restore: bool,
}
/// Resolve an existing session for strict resume (local, any-cwd, remote, or worktree defer).
async fn resolve_existing_session(
    ctx: MaterializeCtx<'_>,
    session_id: &str,
    cwd: &str,
) -> anyhow::Result<ResolvedExisting> {
    if let TitleResolution::PinnedLocal(project) = ctx.title_resolution {
        fuigo_shell::session::persistence::check_pinned_local_resume(session_id, project)?;
        return Ok(ResolvedExisting {
            id: session_id.to_owned(),
            original_cwd: Some(fuigo_paths::path_from_key(project)),
            title: None,
            deferred_local_miss: false,
            suppress_code_restore: false,
        });
    }
    if let Some(local_id) = fuigo_shell::session::resolve_local_session(session_id, cwd) {
        tracing::info!(session_id = %session_id, local_id = %local_id, "Session found locally");
        if !in_place_restore_code_allowed(ctx.restore_code, ctx.has_worktree, session_id, &local_id)
        {
            anyhow::bail!("{REMOTE_RESTORE_NEEDS_WORKTREE}");
        }
        return Ok(ResolvedExisting {
            id: local_id,
            original_cwd: None,
            title: None,
            deferred_local_miss: false,
            suppress_code_restore: false,
        });
    }
    if let Some(original_cwd) = fuigo_shell::session::resolve_local_session_any_cwd(session_id) {
        tracing::info!(
            session_id = %session_id,
            original_cwd = %original_cwd,
            "Session found locally under different CWD"
        );
        fuigo_tty_utils::cli_eprintln!(
            "Session {} found locally (originally in {})",
            fuigo_tty_utils::untrusted(session_id),
            fuigo_tty_utils::untrusted(&original_cwd)
        );
        return Ok(ResolvedExisting {
            id: session_id.to_string(),
            original_cwd: Some(fuigo_paths::path_from_key(&original_cwd)),
            title: None,
            deferred_local_miss: false,
            suppress_code_restore: false,
        });
    }
    let arg_is_uuid = super::session_title_resolve::is_uuid_shaped(session_id);
    if !arg_is_uuid
        && ctx.title_resolution == TitleResolution::Allowed
        && let Some(resolved) =
            resolve_session_by_title(session_id, cwd, ctx.recent_session_selection).await?
    {
        return Ok(resolved);
    }
    match plan_remote_miss(ctx, arg_is_uuid) {
        RemoteMissPlan::DeferToWorktree {
            deferred_local_miss,
        } => {
            tracing::info!(
                session_id = %session_id,
                restore_code = ctx.restore_code,
                "Session not found locally; deferring restore to worktree resume handler"
            );
            fuigo_tty_utils::cli_eprintln!(
                "Session '{}' not found locally; it will be restored into the new worktree.",
                fuigo_tty_utils::untrusted(session_id)
            );
            if !ctx.restore_code {
                fuigo_tty_utils::cli_eprintln!("{WORKTREE_NO_RESTORE_CODE_NOTICE}");
            }
            Ok(ResolvedExisting {
                id: session_id.to_string(),
                original_cwd: None,
                title: None,
                deferred_local_miss,
                suppress_code_restore: !ctx.restore_code,
            })
        }
        RemoteMissPlan::RejectInPlaceCodeRestore { title_miss_hint } => {
            if title_miss_hint {
                anyhow::bail!(
                    "{REMOTE_RESTORE_NEEDS_WORKTREE}; {}",
                    super::session_title_resolve::title_miss_hint_for(
                        session_id,
                        cwd,
                        ctx.recent_session_selection
                    )
                );
            }
            anyhow::bail!("{REMOTE_RESTORE_NEEDS_WORKTREE}")
        }
        RemoteMissPlan::NotFound { title_miss_hint } => {
            if title_miss_hint {
                anyhow::bail!(
                    "Session does not exist: {}",
                    super::session_title_resolve::title_miss_hint_for(
                        session_id,
                        cwd,
                        ctx.recent_session_selection
                    )
                );
            }
            anyhow::bail!("Session does not exist")
        }
        RemoteMissPlan::RestoreConversation => {
            let restored =
                restore_session_from_remote(session_id, cwd, ctx.restore_progress_on_stdout).await;
            if arg_is_uuid {
                return restored;
            }
            restored.map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}; {}",
                    super::session_title_resolve::title_miss_hint_for(
                        session_id,
                        cwd,
                        ctx.recent_session_selection
                    )
                )
            })
        }
    }
}
/// Policy after local id/title resolution misses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteMissPlan {
    DeferToWorktree {
        deferred_local_miss: bool,
    },
    RejectInPlaceCodeRestore {
        title_miss_hint: bool,
    },
    /// Pre-TUI restore of session state and memory only (never codebase).
    RestoreConversation,
    NotFound {
        title_miss_hint: bool,
    },
}
/// Whether `--restore-code` may run in-place for this local hit.
///
/// `resolved_id != requested_id` means the CLI handle was a remote UUID that only exists as a previously restored child.
/// That is still a remote session, so snapshot checkout requires `--worktree`.
pub(crate) fn in_place_restore_code_allowed(
    restore_code: bool,
    has_worktree: bool,
    requested_id: &str,
    resolved_id: &str,
) -> bool {
    if !restore_code || has_worktree {
        return true;
    }
    requested_id == resolved_id
}
pub(crate) fn plan_remote_miss(ctx: MaterializeCtx<'_>, arg_is_uuid: bool) -> RemoteMissPlan {
    if ctx.has_worktree {
        return RemoteMissPlan::DeferToWorktree {
            deferred_local_miss: !arg_is_uuid,
        };
    }
    if !ctx.allow_remote_restore {
        return RemoteMissPlan::NotFound {
            title_miss_hint: !arg_is_uuid,
        };
    }
    if ctx.restore_code {
        return RemoteMissPlan::RejectInPlaceCodeRestore {
            title_miss_hint: !arg_is_uuid,
        };
    }
    RemoteMissPlan::RestoreConversation
}
/// Remote-restore tail of [`resolve_existing_session`], split out so non-id targets can wrap every failure with the title-miss hint.
///
/// Always restores session state and memory only.
/// Codebase checkout is refused in-place ([`RemoteMissPlan::RejectInPlaceCodeRestore`]) or deferred to the worktree handler.
///
/// On timeout the future is cancelled; partial JSONL may already be on disk and is recovered via a local-child scan of the remote id.
async fn restore_session_from_remote(
    session_id: &str,
    cwd: &str,
    progress_on_stdout: bool,
) -> anyhow::Result<ResolvedExisting> {
    let raw_config = fuigo_shell::config::load_effective_config()
        .map_err(|e| anyhow::anyhow!("Failed to load config: {}", e))?;
    if let Some((false, source)) =
        fuigo_shell::util::config::session_registry_local_override_sourced(Some(&raw_config))
    {
        anyhow::bail!(
            "Session does not exist locally (session registry is disabled by {})",
            source.label()
        );
    }
    emit_pre_tui_restore_line(
        progress_on_stdout,
        &format!(
            "Session {:?} not found locally, restoring conversation from remote...",
            session_id
        ),
    );
    let agent_config = fuigo_shell::agent::config::Config::new_from_toml_cfg(&raw_config)
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {}", e))?;
    use fuigo_shell::agent::session_registry_client::SessionRegistryClient;
    use fuigo_shell::auth::{AuthManager, ensure_authenticated_or_noninteractive};
    use fuigo_shell::session::restore::{RestoreSessionOpts, restore_session_with_storage};
    use fuigo_shell::util::fuigo_home::fuigo_home;
    let deployment_key = agent_config.endpoints.deployment_key.clone();
    ensure_authenticated_or_noninteractive(
        &agent_config.fuigo_com_config,
        deployment_key.is_some(),
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("Failed to authenticate for session restore: {}", e))?;
    let auth_manager = std::sync::Arc::new(AuthManager::new(
        &fuigo_home(),
        agent_config.fuigo_com_config.clone(),
    ));
    let registry_client =
        SessionRegistryClient::new(agent_config.endpoints.proxy_url(), String::new())
            .with_deployment_key(deployment_key.clone())
            .with_alpha_test_key(agent_config.endpoints.alpha_test_key.clone())
            .with_auth(auth_manager.clone());
    let storage_client = fuigo_shell::auth::credential_provider::build_storage_client_for_proxy(
        &agent_config.endpoints.proxy_url(),
        deployment_key,
        agent_config.endpoints.alpha_test_key.clone(),
        Some(auth_manager),
        None,
        None,
        "fuigo-pager",
    );
    let progress: fuigo_shell::session::restore::ProgressCallback = Box::new(move |event| {
        emit_pre_tui_restore_line(progress_on_stdout, &format!("  {}", event.display_line()));
    });
    let timed = tokio::time::timeout(
        REMOTE_RESTORE_TIMEOUT,
        restore_session_with_storage(
            &registry_client,
            &storage_client,
            session_id,
            cwd,
            RestoreSessionOpts {
                turn_override: None,
                progress: Some(progress),
                restore_code: false,
            },
        ),
    )
    .await;
    let (timed_out, restore_result) = match timed {
        Ok(inner) => (false, Some(inner)),
        Err(_) => (true, None),
    };
    let recovered_local_id = fuigo_shell::session::find_local_child_for_remote(session_id, cwd);
    match classify_remote_restore(
        timed_out,
        restore_result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|r| r.local_session_id.as_str()),
        restore_result
            .as_ref()
            .and_then(|r| r.as_ref().err())
            .map(|e| format!("{e:#}"))
            .as_deref(),
        recovered_local_id.as_deref(),
    ) {
        RemoteRestoreOutcome::Restored { local_session_id } => {
            emit_pre_tui_restore_line(
                progress_on_stdout,
                &format!("  Restored conversation as local session {local_session_id}"),
            );
            Ok(ResolvedExisting {
                id: local_session_id,
                original_cwd: None,
                title: None,
                deferred_local_miss: false,
                suppress_code_restore: true,
            })
        }
        RemoteRestoreOutcome::RecoveredAfterFailure { local_session_id } => {
            let msg = if timed_out {
                format!(
                    "Remote restore timed out after {}s; continuing with conversation {local_session_id}.",
                    REMOTE_RESTORE_TIMEOUT.as_secs(),
                )
            } else if let Some(Err(e)) = restore_result {
                format!(
                    "Remote restore failed ({e:#}); continuing with conversation {local_session_id}."
                )
            } else {
                format!(
                    "Remote restore incomplete; continuing with conversation {local_session_id}."
                )
            };
            emit_pre_tui_restore_line(progress_on_stdout, &msg);
            Ok(ResolvedExisting {
                id: local_session_id,
                original_cwd: None,
                title: None,
                deferred_local_miss: false,
                suppress_code_restore: true,
            })
        }
        RemoteRestoreOutcome::Failed(msg) => anyhow::bail!("{msg}"),
    }
}
fn emit_pre_tui_restore_line(on_stdout: bool, line: &str) {
    use std::io::Write;
    if on_stdout {
        fuigo_tty_utils::cli_println!("{}", fuigo_tty_utils::untrusted(line));
        let _ = std::io::stdout().flush();
    } else {
        fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(line));
        let _ = std::io::stderr().flush();
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteRestoreOutcome {
    Restored { local_session_id: String },
    RecoveredAfterFailure { local_session_id: String },
    Failed(String),
}
pub(crate) fn classify_remote_restore(
    timed_out: bool,
    local_session_id: Option<&str>,
    restore_err: Option<&str>,
    recovered_local_id: Option<&str>,
) -> RemoteRestoreOutcome {
    if let Some(id) = local_session_id.filter(|s| !s.is_empty()) {
        return RemoteRestoreOutcome::Restored {
            local_session_id: id.to_string(),
        };
    }
    if let Some(id) = recovered_local_id.filter(|s| !s.is_empty()) {
        return RemoteRestoreOutcome::RecoveredAfterFailure {
            local_session_id: id.to_string(),
        };
    }
    if timed_out {
        return RemoteRestoreOutcome::Failed(format!(
            "Timed out restoring session from remote after {}s. Conversation cannot be recovered.",
            REMOTE_RESTORE_TIMEOUT.as_secs()
        ));
    }
    if let Some(e) = restore_err {
        return RemoteRestoreOutcome::Failed(format!("Failed to restore session from remote: {e}"));
    }
    RemoteRestoreOutcome::Failed(
        "Failed to restore session from remote: conversation history was unavailable.".to_string(),
    )
}
/// Resolve a non-id resume arg as a session title among local sessions for `cwd`.
///
/// Matching and disambiguation rules live in [`super::session_title_resolve`] (shared with the pre-sandbox saved-profile peek).
/// This adds the cwd-scoped listing and the resolved-id announcement.
/// The arg is matched in memory and never used as a filesystem path.
async fn resolve_session_by_title(
    arg: &str,
    cwd: &str,
    selection: RecentSessionSelection,
) -> anyhow::Result<Option<ResolvedExisting>> {
    let summaries = fuigo_shell::session::persistence::list_summaries(Some(cwd)).await?;
    let candidates: Vec<_> = summaries
        .into_iter()
        .filter(|summary| selection.admits(summary))
        .collect();
    let Some(chosen) = super::session_title_resolve::select_by_title(arg, &candidates)? else {
        return Ok(None);
    };
    let id = chosen.info.id.to_string();
    tracing::info!(session_id = %id, "Session resolved by title");
    fuigo_tty_utils::cli_eprintln!(
        "Resuming session {} (matched by title)",
        fuigo_tty_utils::untrusted(&id)
    );
    Ok(Some(ResolvedExisting {
        id,
        original_cwd: None,
        title: chosen.display_title_opt(),
        deferred_local_miss: false,
        suppress_code_restore: false,
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    fn parse(args: &[&str]) -> PagerArgs {
        PagerArgs::try_parse_from(args).unwrap()
    }
    #[test]
    fn parent_session_is_worktree_detects_standalone_marker() {
        let main = crate::test_util::TempGitRepo::init("main-only");
        let clone = main.standalone_clone("wt-branch");
        assert!(clone.path.join(".git").is_dir());
        assert!(parent_session_is_worktree("any-sid", &clone.path));
        assert!(!parent_session_is_worktree("any-sid", &main.path));
    }
    #[test]
    fn parent_session_is_worktree_detects_linked_git_worktree() {
        let main = crate::test_util::TempGitRepo::init("main-only");
        let wt = main.add_linked_worktree("wt", "wt-branch");
        assert!(wt.join(".git").is_file());
        assert!(parent_session_is_worktree("any-sid", &wt));
        assert!(!parent_session_is_worktree("any-sid", &main.path));
    }
    #[test]
    fn parent_session_is_worktree_relocated_gitdir_file_is_not_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_path = tmp.path().join("sub");
        crate::test_util::init_git_repo_on_branch(&repo_path, "main");
        let git_dir = tmp.path().join("modules").join("sub");
        std::fs::create_dir_all(git_dir.parent().unwrap()).unwrap();
        std::fs::rename(repo_path.join(".git"), &git_dir).unwrap();
        std::fs::write(
            repo_path.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        assert!(repo_path.join(".git").is_file());
        assert!(
            git2::Repository::discover(&repo_path).is_ok(),
            "relocated gitdir must still discover"
        );
        assert!(!parent_session_is_worktree("any-sid", &repo_path));
    }
    #[test]
    fn parent_session_is_worktree_plain_clone_nested_in_linked_worktree() {
        let main = crate::test_util::TempGitRepo::init("main-only");
        let wt = main.add_linked_worktree("wt", "wt-branch");
        let nested = wt.join("vendor").join("dep");
        crate::test_util::init_git_repo_on_branch(&nested, "dep-branch");
        assert!(!parent_session_is_worktree("any-sid", &nested));
        assert!(!parent_session_is_worktree("any-sid", &main.path));
    }
    #[test]
    fn parent_session_is_worktree_broken_gitdir_file_is_last_resort_true() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "not-a-gitdir\n").unwrap();
        assert!(git2::Repository::discover(&dir).is_err());
        assert!(parent_session_is_worktree("any-sid", &dir));
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[test]
    fn parent_session_is_worktree_summary_session_kind() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let repo = crate::test_util::TempGitRepo::init("main");
        let cwd = repo.path.to_string_lossy().to_string();
        fx.write_summary(
            &cwd,
            "sid-kind",
            serde_json::json!({ "session_kind": "worktree" }),
        );
        assert!(parent_session_is_worktree("sid-kind", &repo.path));
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[test]
    fn parent_session_is_worktree_summary_source_workspace_dir() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let repo = crate::test_util::TempGitRepo::init("main");
        let cwd = repo.path.to_string_lossy().to_string();
        fx.write_summary(
            &cwd,
            "sid-src",
            serde_json::json!({ "source_workspace_dir": "/src/main" }),
        );
        assert!(parent_session_is_worktree("sid-src", &repo.path));
        fx.write_summary(
            &cwd,
            "sid-src-empty",
            serde_json::json!({ "source_workspace_dir": "" }),
        );
        assert!(!parent_session_is_worktree("sid-src-empty", &repo.path));
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[test]
    fn parent_session_is_worktree_summary_worktree_label() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let repo = crate::test_util::TempGitRepo::init("main");
        let cwd = repo.path.to_string_lossy().to_string();
        fx.write_summary(
            &cwd,
            "sid-label",
            serde_json::json!({ "worktree_label": "my-wt" }),
        );
        assert!(parent_session_is_worktree("sid-label", &repo.path));
        fx.write_summary(
            &cwd,
            "sid-label-empty",
            serde_json::json!({ "worktree_label": "" }),
        );
        assert!(!parent_session_is_worktree("sid-label-empty", &repo.path));
    }
    #[test]
    fn deferred_startup_owner_take_is_atomic() {
        let mut actions = DeferredStartupActions {
            session: Some(DeferredSessionStartup::ForeignResume {
                tool: fuigo_foreign_sessions::ForeignSessionTool::Cursor,
                native_id: "cursor-id".into(),
            }),
            prompt: Some("prompt".into()),
            pending_chat: true,
            ..Default::default()
        };
        assert!(!actions.is_empty());
        let snapshot = actions.take();
        assert!(actions.is_empty());
        assert!(snapshot.session.is_some());
        assert_eq!(snapshot.prompt.as_deref(), Some("prompt"));
        assert!(snapshot.pending_chat);
    }
    #[test]
    fn chat_mode_refuses_only_local_build_non_conversation() {
        assert!(chat_mode_refuses_local_build(true, false, true));
        assert!(!chat_mode_refuses_local_build(true, false, false));
        assert!(!chat_mode_refuses_local_build(true, true, true));
        assert!(!chat_mode_refuses_local_build(false, false, true));
    }
    #[test]
    fn intent_default_is_new_auto() {
        assert_eq!(
            parse(&["fuigo"]).session_startup_intent().unwrap(),
            SessionStartupIntent::NewAuto
        );
    }
    #[test]
    fn intent_resume_id() {
        assert_eq!(
            parse(&["fuigo", "--resume", "abc"])
                .session_startup_intent()
                .unwrap(),
            SessionStartupIntent::Resume {
                session_id: Some("abc".into()),
                most_recent_for_cwd: false,
            }
        );
    }
    #[test]
    fn intent_resume_empty_is_most_recent() {
        assert_eq!(
            parse(&["fuigo", "--resume"])
                .session_startup_intent()
                .unwrap(),
            SessionStartupIntent::Resume {
                session_id: None,
                most_recent_for_cwd: true,
            }
        );
    }
    #[test]
    fn intent_continue() {
        assert_eq!(
            parse(&["fuigo", "-c"]).session_startup_intent().unwrap(),
            SessionStartupIntent::Resume {
                session_id: None,
                most_recent_for_cwd: true,
            }
        );
    }
    #[test]
    fn intent_session_id_alone_is_new_with_id() {
        assert_eq!(
            parse(&["fuigo", "--session-id", "my-id"])
                .session_startup_intent()
                .unwrap(),
            SessionStartupIntent::NewWithId {
                session_id: "my-id".into(),
            }
        );
    }
    #[test]
    fn intent_session_id_with_resume_without_fork_errors() {
        let err = parse(&["fuigo", "-r", "a", "-s", "b"])
            .session_startup_intent()
            .unwrap_err();
        assert_eq!(err, StartupFlagError::SessionIdRequiresFork);
    }
    #[test]
    fn intent_fork_with_resume() {
        assert_eq!(
            parse(&["fuigo", "-r", "old", "--fork-session"])
                .session_startup_intent()
                .unwrap(),
            SessionStartupIntent::ForkFrom {
                source_session_id: Some("old".into()),
                most_recent_for_cwd: false,
                new_session_id: None,
            }
        );
    }
    #[test]
    fn intent_fork_with_resume_and_new_id() {
        assert_eq!(
            parse(&["fuigo", "-r", "old", "--fork-session", "-s", "new"])
                .session_startup_intent()
                .unwrap(),
            SessionStartupIntent::ForkFrom {
                source_session_id: Some("old".into()),
                most_recent_for_cwd: false,
                new_session_id: Some("new".into()),
            }
        );
    }
    #[test]
    fn fork_session_alone_starts_new_session() {
        assert_eq!(
            parse(&["fuigo", "--fork-session"]).session_startup_intent(),
            Ok(SessionStartupIntent::NewAuto)
        );
    }
    #[test]
    fn fork_session_alone_with_session_id_is_new_with_id() {
        let id = "aaaaaaaa-1111-2222-3333-444444444444";
        assert_eq!(
            parse(&["fuigo", "--fork-session", "--session-id", id]).session_startup_intent(),
            Ok(SessionStartupIntent::NewWithId {
                session_id: id.into()
            })
        );
    }
    #[test]
    fn intent_fork_with_worktree_errors() {
        let err = parse(&["fuigo", "-r", "a", "--fork-session", "-w"])
            .session_startup_intent()
            .unwrap_err();
        assert_eq!(err, StartupFlagError::ForkWithWorktree);
    }
    #[test]
    fn intent_from_flags_matches_pager_args() {
        let args = parse(&["fuigo", "-r", "old", "--fork-session", "-s", "new"]);
        let from_flags = session_startup_intent_from_flags(SessionStartupFlags {
            session_id: Some("new"),
            resume_session_id: Some("old"),
            resume_most_recent: false,
            continue_last_session: false,
            fork_session: true,
            has_worktree: false,
        })
        .unwrap();
        assert_eq!(from_flags, args.session_startup_intent().unwrap());
    }
    #[test]
    fn ensure_rejects_non_uuid() {
        let err = ensure_session_id_available("my-run-1", "/tmp/does-not-matter").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("must be a valid UUID"),
            "unexpected message: {msg}"
        );
    }
    #[test]
    fn effective_fork_new_cwd_prefers_parent() {
        let parent = PathBuf::from("/proj-a");
        assert_eq!(
            effective_fork_new_cwd("/proj-b", Some(parent.as_path())),
            "/proj-a"
        );
        assert_eq!(effective_fork_new_cwd("/proj-b", None), "/proj-b");
    }
    /// Two folders whose names differ only in bytes that are not UTF-8 must not send the same fork folder.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_twin_folders_send_distinct_fork_folders() {
        use std::os::unix::ffi::OsStringExt as _;
        let twin = |raw: &[u8]| PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
        let (ff, fe) = (twin(b"/w/a\xffb"), twin(b"/w/a\xfeb"));
        let fork = |cwd: &Path| fork_session_params("parent-1", cwd, None, true, None, true);
        for key in ["sourceCwd", "newCwd", "sourceWorkspaceDir"] {
            assert_ne!(fork(&ff)[key], fork(&fe)[key], "{key}");
        }
    }
    #[test]
    fn fork_session_params_sets_new_session_id_and_workspace_dir() {
        let cwd = PathBuf::from("/wt");
        let p = fork_session_params("parent-1", &cwd, Some("child-uuid"), true, None, false);
        assert_eq!(p["sourceSessionId"], "parent-1");
        assert_eq!(p["newCwd"], "/wt");
        assert_eq!(p["newSessionId"], "child-uuid");
        assert_eq!(p["sourceWorkspaceDir"], "/wt");
        assert_eq!(p["sessionKind"], "fork");
    }
    #[test]
    fn fork_session_params_omits_workspace_dir_when_not_worktree() {
        let cwd = PathBuf::from("/proj");
        let p = fork_session_params("parent-1", &cwd, None, false, None, false);
        assert!(p.get("sourceWorkspaceDir").is_none());
        assert!(p.get("newSessionId").is_none());
        assert!(p.get("targetPromptIndex").is_none());
    }
    #[test]
    fn fork_session_params_carries_target_prompt_index() {
        let cwd = PathBuf::from("/proj");
        let p = fork_session_params("parent-1", &cwd, None, false, Some(1), false);
        assert_eq!(p["targetPromptIndex"], 1);
    }
    #[test]
    fn fork_response_parses_nested_and_top_level_id() {
        assert_eq!(
            fork_response_new_session_id(r#"{"newSessionId":"a"}"#).as_deref(),
            Some("a")
        );
        assert_eq!(
            fork_response_new_session_id(r#"{"result":{"newSessionId":"b"}}"#).as_deref(),
            Some("b")
        );
        assert!(fork_response_new_session_id(r#"{"error":"nope"}"#).is_none());
        assert_eq!(
            fork_response_error(r#"{"error":"boom"}"#).as_deref(),
            Some("\"boom\"")
        );
    }
    #[test]
    fn deferred_session_intent_variants_are_distinct() {
        let load = DeferredSessionStartup::Load {
            session_id: "s".into(),
            session_cwd: None,
            chat_kind: false,
        };
        let nid = DeferredSessionStartup::NewWithId {
            session_id: "s".into(),
        };
        assert_ne!(load, nid);
    }
    fn chat_ctx() -> MaterializeCtx<'static> {
        MaterializeCtx {
            has_worktree: false,
            allow_remote_restore: true,
            chat_mode: true,
            title_resolution: TitleResolution::Allowed,
            restore_code: false,
            recent_session_selection: RecentSessionSelection::Interactive,
            restore_progress_on_stdout: false,
        }
    }
    #[test]
    fn chat_mode_flag_conflict_matrix() {
        assert_eq!(
            chat_mode_flag_conflict(true, true, false),
            Some(CHAT_MODE_FORK_CONFLICT)
        );
        assert_eq!(
            chat_mode_flag_conflict(true, false, true),
            Some(CHAT_MODE_RESTORE_CODE_CONFLICT)
        );
        assert_eq!(
            chat_mode_flag_conflict(true, true, true),
            Some(CHAT_MODE_FORK_CONFLICT)
        );
        assert_eq!(chat_mode_flag_conflict(true, false, false), None);
        assert_eq!(chat_mode_flag_conflict(false, true, true), None);
    }
    #[test]
    fn materialize_ctx_recent_selection_follows_surface() {
        assert_eq!(
            MaterializeCtx::from_pager_args(&parse(&["fuigo"])).recent_session_selection,
            RecentSessionSelection::Interactive,
        );
        assert_eq!(
            MaterializeCtx::from_pager_args(&parse(&["fuigo", "-p", "run"]))
                .recent_session_selection,
            RecentSessionSelection::Any,
        );
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[tokio::test]
    async fn ranked_resume_checks_the_local_summary_and_never_uses_another_project() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        let other = format!("{cwd}/other");
        fx.write_summary(
            &cwd,
            "stale",
            serde_json::json!({
                "info": {"id": "foreign", "cwd": cwd},
                "updated_at": "2026-07-02T00:00:00Z",
            }),
        );
        fx.write_summary(&other, "foreign", serde_json::json!({}));
        fx.write_summary(
            &cwd,
            "local",
            serde_json::json!({"sandbox_profile": "strict"}),
        );
        let explicit = parse(&["fuigo", "-r", "foreign"]);
        assert!(matches!(
            materialize_startup_for_cwd(
                MaterializeCtx::from_pager_args(&explicit),
                explicit.session_startup_intent().unwrap(),
                &cwd,
            )
            .await
            .unwrap(),
            MaterializedStartup::Resume { original_cwd: Some(path), .. } if path == Path::new(&other)
        ));

        let mut resume = parse(&["fuigo", "--resume=-1"]);
        let mut fork = parse(&["fuigo", "--resume=-1", "--fork-session"]);
        for args in [&mut resume, &mut fork] {
            args.pin_local_resume_target_for_cwd(Some(&cwd)).unwrap();
            assert_eq!(args.session_to_resume(), Some("local"));
            assert_eq!(
                args.saved_resume_profile_for_cwd(Some(&cwd)).as_deref(),
                Some("strict")
            );
        }

        fx.remove_session(&cwd, "local");
        fx.write_summary(&other, "local", serde_json::json!({}));
        for args in [&resume, &fork] {
            let err = materialize_startup_for_cwd(
                MaterializeCtx::from_pager_args(args),
                args.session_startup_intent().unwrap(),
                &cwd,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("no longer available in the selected project"),
                "{err}"
            );
        }
    }

    fn without_root_file_access<T>(f: impl FnOnce() -> T) -> T {
        #[cfg(target_os = "linux")]
        let _reset = {
            struct Reset(libc::uid_t);
            impl Drop for Reset {
                fn drop(&mut self) {
                    // SAFETY: restore the calling thread's original filesystem identity.
                    unsafe { libc::setfsuid(self.0) };
                }
            }
            // SAFETY: only the calling thread's filesystem identity changes.
            Reset(unsafe { libc::setfsuid(65534) } as libc::uid_t)
        };
        f()
    }

    #[cfg(target_os = "linux")]
    fn unreadable_summary(cwd: &str, id: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let home = fuigo_config::fuigo_home();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = fuigo_config::sessions_root()
            .join(fuigo_config::encode_cwd_dirname(cwd))
            .join(id)
            .join("summary.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    #[serial_test::serial(FUIGO_HOME)]
    #[test]
    fn rank_and_continue_keep_strict_despite_an_unreadable_summary() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        fx.write_summary(&cwd, "unreadable", serde_json::json!({}));
        let unreadable = unreadable_summary(&cwd, "unreadable");
        fx.write_summary(
            &cwd,
            "usable",
            serde_json::json!({"sandbox_profile": "strict"}),
        );
        let mut args = [
            parse(&["fuigo", "--resume=-1"]),
            parse(&["fuigo", "--continue"]),
        ];
        without_root_file_access(|| {
            assert_eq!(
                std::fs::read(&unreadable).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            for args in &mut args {
                args.pin_local_resume_target_for_cwd(Some(&cwd)).unwrap();
            }
        });
        fx.write_summary(
            &cwd,
            "usable",
            serde_json::json!({"sandbox_profile": "workspace"}),
        );
        for args in &args {
            assert_eq!(
                args.saved_resume_profile_for_cwd(Some(&cwd)).as_deref(),
                Some("strict")
            );
        }
    }

    #[serial_test::serial(FUIGO_HOME)]
    #[test]
    fn continue_distinguishes_unreadable_entries_from_an_empty_folder() {
        let skipped = if cfg!(target_os = "linux") { 4 } else { 2 };
        let warning = format!("Warning: skipped unreadable session summaries ({skipped}).");
        let name = std::thread::current().name().unwrap().to_owned();
        if std::env::var("FUIGO_TEST_OWN_PROCESS").as_deref() != Ok(name.as_str()) {
            let output = fuigo_test_support::env::child_command()
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .env("FUIGO_TEST_OWN_PROCESS", &name)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert_eq!(
                stderr
                    .lines()
                    .filter(|line| line.contains("Warning: skipped unreadable session summaries"))
                    .collect::<Vec<_>>(),
                [warning.as_str()]
            );
            assert!(
                stderr.find(&warning).unwrap()
                    < stderr.find("finished pre-sandbox selection").unwrap()
            );
            return;
        }
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all();
        #[cfg(target_os = "linux")]
        runtime.on_thread_start(|| {
            // SAFETY: only this test runtime's blocking thread loses root file access.
            unsafe { libc::setfsuid(65534) };
        });
        runtime.build().unwrap().block_on(async {
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(fuigo_config::fuigo_home(), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let selection = RecentSessionSelection::Interactive;
        let empty = most_recent_session_id(&cwd, selection).await.unwrap_err();
        assert!(empty.to_string().contains("No session found"));
        fx.write_summary(&cwd, "hidden", serde_json::json!({"hidden": true}));
        fx.write_summary(
            &cwd,
            "batch",
            serde_json::json!({"session_kind": "headless"}),
        );
        fx.write_summary(
            &cwd,
            "unused",
            serde_json::json!({"num_messages": 0, "session_summary": ""}),
        );
        let filtered = most_recent_session_id(&cwd, selection).await.unwrap_err();
        assert_eq!(filtered.to_string(), empty.to_string());
        fx.write_summary(&cwd, "broken", serde_json::json!({"info": null}));
        fx.write_summary(
            &cwd,
            "also-broken",
            serde_json::json!({"num_messages": null}),
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            fx.write_summary(&cwd, "unreadable", serde_json::json!({}));
            let unreadable = unreadable_summary(&cwd, "unreadable");
            fx.write_summary(&cwd, "unsearchable", serde_json::json!({}));
            let unsearchable = unreadable.parent().unwrap().with_file_name("unsearchable");
            std::fs::set_permissions(&unsearchable, std::fs::Permissions::from_mode(0o644)).unwrap();
            without_root_file_access(|| {
                assert_eq!(std::fs::read(unreadable).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(std::fs::symlink_metadata(unsearchable.join("summary.json")).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
            });
        }
        let corrupt = fuigo_config::sessions_root().join(fuigo_config::encode_cwd_dirname(&cwd)).join("broken/summary.json");
        let before = std::fs::read(&corrupt).unwrap();
        let error = most_recent_session_id(&cwd, selection).await.unwrap_err();
        assert!(error.to_string().contains("unreadable"), "{error}");
        assert!(error.to_string().contains(&format!("({skipped})")), "{error}");
        fx.write_summary(&cwd, "usable", serde_json::json!({}));
        let mut args = parse(&["fuigo", "--continue"]);
        without_root_file_access(|| args.pin_local_resume_target_for_cwd(Some(&cwd))).unwrap();
        fuigo_tty_utils::cli_eprintln!("finished pre-sandbox selection");
        let out = materialize_startup_for_cwd(
            MaterializeCtx::from_pager_args(&args),
            args.session_startup_intent().unwrap(),
            &cwd,
        ).await.unwrap();
        assert!(matches!(out, MaterializedStartup::Resume { session_id, .. } if session_id == "usable"));
        assert_eq!(std::fs::read(corrupt).unwrap(), before);
        });
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[tokio::test]
    async fn continue_skips_empty_worktree_stamped_husk() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        let real_id = "aaaaaaaa-1111-2222-3333-444444444444";
        let husk_id = "bbbbbbbb-1111-2222-3333-444444444444";
        fx.write_summary(
            &cwd,
            real_id,
            serde_json::json!({
                "updated_at": "2026-07-01T00:00:00Z",
                "generated_title": "real work",
                "num_messages": 3,
            }),
        );
        fx.write_summary(
            &cwd,
            husk_id,
            serde_json::json!({
                "updated_at": "2026-07-02T00:00:00Z",
                "session_kind": "worktree",
                "worktree_label": "fix-bug",
                "num_messages": 0,
                "session_summary": "",
            }),
        );
        let args = parse(&["fuigo", "-c"]);
        let result = materialize_startup_for_cwd(
            MaterializeCtx::from_pager_args(&args),
            args.session_startup_intent().unwrap(),
            &cwd,
        )
        .await
        .unwrap();
        match result {
            MaterializedStartup::Resume { session_id, .. } => {
                assert_eq!(session_id, real_id)
            }
            other => panic!("expected Resume of the prior session, got {other:?}"),
        }
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[tokio::test]
    async fn continue_keeps_empty_worktree_fork() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        let older_id = "aaaaaaaa-1111-2222-3333-444444444444";
        let fork_id = "bbbbbbbb-1111-2222-3333-444444444444";
        fx.write_summary(
            &cwd,
            older_id,
            serde_json::json!({
                "updated_at": "2026-07-01T00:00:00Z",
                "generated_title": "older",
                "num_messages": 3,
            }),
        );
        fx.write_summary(
            &cwd,
            fork_id,
            serde_json::json!({
                "updated_at": "2026-07-02T00:00:00Z",
                "session_kind": "worktree",
                "worktree_label": "fix-bug",
                "parent_session_id": older_id,
                "forked_at": "2026-07-02T00:00:00Z",
                "num_messages": 0,
                "session_summary": "",
            }),
        );
        let args = parse(&["fuigo", "-c"]);
        let result = materialize_startup_for_cwd(
            MaterializeCtx::from_pager_args(&args),
            args.session_startup_intent().unwrap(),
            &cwd,
        )
        .await
        .unwrap();
        match result {
            MaterializedStartup::Resume { session_id, .. } => {
                assert_eq!(session_id, fork_id)
            }
            other => panic!("expected Resume of the empty worktree fork, got {other:?}"),
        }
    }
    #[serial_test::serial(FUIGO_HOME)]
    #[tokio::test]
    async fn most_recent_fork_selection_follows_surface() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut fx = crate::test_util::FuigoHomeFixture::new();
        let cwd = fx.cwd_str();
        let interactive_id = "aaaaaaaa-1111-2222-3333-444444444444";
        let headless_id = "bbbbbbbb-1111-2222-3333-444444444444";
        fx.write_summary(
            &cwd,
            interactive_id,
            serde_json::json!({ "updated_at": "2026-07-01T00:00:00Z" }),
        );
        fx.write_summary(
            &cwd,
            headless_id,
            serde_json::json!({
                "updated_at": "2026-07-02T00:00:00Z",
                "session_kind": "headless",
            }),
        );
        for (args, expected_parent) in [
            (&["fuigo", "-c", "--fork-session"][..], interactive_id),
            (
                &["fuigo", "-p", "run", "-c", "--fork-session"][..],
                headless_id,
            ),
        ] {
            let args = parse(args);
            let intent = args.session_startup_intent().unwrap();
            let result =
                materialize_startup_for_cwd(MaterializeCtx::from_pager_args(&args), intent, &cwd)
                    .await
                    .unwrap();
            match result {
                MaterializedStartup::Fork {
                    parent_session_id, ..
                } => {
                    assert_eq!(parent_session_id, expected_parent)
                }
                other => panic!("expected Fork, got {other:?}"),
            }
        }
    }
    #[test]
    fn materialize_ctx_chat_mode_from_args() {
        assert!(!MaterializeCtx::from_pager_args(&parse(&["fuigo"])).chat_mode);
    }
    #[test]
    fn remote_restore_follows_compiled_restore_stack() {
        assert!(!MaterializeCtx::from_pager_args(&parse(&["fuigo"])).allow_remote_restore);
    }
    #[test]
    fn from_pager_args_does_not_probe_tty_for_progress() {
        assert!(
            !MaterializeCtx::from_pager_args(&parse(&["fuigo"])).restore_progress_on_stdout,
            "stdout vs stderr is decided at the composition root, not from_pager_args"
        );
    }
    #[test]
    fn materialize_ctx_restore_code_follows_cli_flag() {
        assert!(!MaterializeCtx::from_pager_args(&parse(&["fuigo"])).restore_code);
        assert!(!MaterializeCtx::from_pager_args(&parse(&["fuigo", "-r", "abc"])).restore_code);
        assert!(
            MaterializeCtx::from_pager_args(&parse(&["fuigo", "-r", "abc", "--restore-code"]))
                .restore_code
        );
        let args = parse(&["fuigo", "-r", "abc", "--restore-code", "--worktree"]);
        let wt = MaterializeCtx::from_pager_args(&args);
        assert!(wt.restore_code);
        assert!(wt.has_worktree);
    }
    fn remote_miss_ctx(restore_code: bool, has_worktree: bool) -> MaterializeCtx<'static> {
        MaterializeCtx {
            has_worktree,
            allow_remote_restore: true,
            chat_mode: false,
            title_resolution: TitleResolution::Allowed,
            restore_code,
            recent_session_selection: RecentSessionSelection::Interactive,
            restore_progress_on_stdout: false,
        }
    }
    #[test]
    fn in_place_restore_code_allowed_blocks_restored_remote_child() {
        assert!(in_place_restore_code_allowed(
            true, false, "local-id", "local-id"
        ));
        assert!(!in_place_restore_code_allowed(
            true,
            false,
            "remote-uuid",
            "restored-child"
        ));
        assert!(in_place_restore_code_allowed(
            true,
            true,
            "remote-uuid",
            "restored-child"
        ));
        assert!(in_place_restore_code_allowed(
            false,
            false,
            "remote-uuid",
            "restored-child"
        ));
    }
    #[test]
    fn plan_remote_miss_restore_code_false_restores_conversation_only() {
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(false, false), true),
            RemoteMissPlan::RestoreConversation
        );
    }
    #[test]
    fn plan_remote_miss_restore_code_true_without_worktree_is_rejected() {
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(true, false), true),
            RemoteMissPlan::RejectInPlaceCodeRestore {
                title_miss_hint: false,
            }
        );
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(true, false), false),
            RemoteMissPlan::RejectInPlaceCodeRestore {
                title_miss_hint: true,
            }
        );
    }
    #[test]
    fn plan_remote_miss_worktree_defers_without_restore_code() {
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(false, true), true),
            RemoteMissPlan::DeferToWorktree {
                deferred_local_miss: false,
            }
        );
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(false, true), false),
            RemoteMissPlan::DeferToWorktree {
                deferred_local_miss: true,
            }
        );
    }
    #[test]
    fn plan_remote_miss_restore_code_true_with_worktree_defers() {
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(true, true), true),
            RemoteMissPlan::DeferToWorktree {
                deferred_local_miss: false,
            }
        );
        assert_eq!(
            plan_remote_miss(remote_miss_ctx(true, true), false),
            RemoteMissPlan::DeferToWorktree {
                deferred_local_miss: true,
            }
        );
    }
    #[test]
    fn classify_remote_restore_prefers_returned_local_id() {
        assert_eq!(
            classify_remote_restore(false, Some("child"), Some("boom"), Some("other")),
            RemoteRestoreOutcome::Restored {
                local_session_id: "child".into(),
            }
        );
    }
    #[test]
    fn classify_remote_restore_recovers_disk_child_on_timeout_or_error() {
        assert_eq!(
            classify_remote_restore(true, None, None, Some("child")),
            RemoteRestoreOutcome::RecoveredAfterFailure {
                local_session_id: "child".into(),
            }
        );
        assert_eq!(
            classify_remote_restore(false, Some(""), Some("network"), Some("child")),
            RemoteRestoreOutcome::RecoveredAfterFailure {
                local_session_id: "child".into(),
            }
        );
    }
    #[test]
    fn classify_remote_restore_errors_when_conversation_missing() {
        match classify_remote_restore(true, None, None, None) {
            RemoteRestoreOutcome::Failed(msg) => {
                assert!(msg.contains("Timed out"), "{msg}");
                assert!(msg.contains("cannot be recovered"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        match classify_remote_restore(false, None, Some("registry 404"), None) {
            RemoteRestoreOutcome::Failed(msg) => {
                assert!(msg.contains("Failed to restore"), "{msg}");
                assert!(msg.contains("registry 404"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        match classify_remote_restore(false, Some(""), None, None) {
            RemoteRestoreOutcome::Failed(msg) => {
                assert!(
                    msg.contains("conversation history was unavailable"),
                    "{msg}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
    #[test]
    fn worktree_no_restore_code_notice_mentions_flag() {
        assert!(WORKTREE_NO_RESTORE_CODE_NOTICE.contains("--restore-code"));
    }
    /// `--restore-code` without `--worktree` must fail before any in-place checkout.
    #[tokio::test]
    async fn remote_miss_restore_code_without_worktree_errors() {
        let err = materialize_startup_for_cwd(
            remote_miss_ctx(true, false),
            SessionStartupIntent::Resume {
                session_id: Some("99999999-9999-4999-8999-999999999999".into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/remote-miss-code-no-wt",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("--worktree"),
            "unexpected error: {err}"
        );
        let title_err = materialize_startup_for_cwd(
            remote_miss_ctx(true, false),
            SessionStartupIntent::Resume {
                session_id: Some("no such title".into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/remote-miss-code-no-wt-title",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(title_err.contains("--worktree"), "{title_err}");
        assert!(
            title_err.contains("no session id or title matched"),
            "{title_err}"
        );
    }
    /// `--restore-code --worktree` stays on the existing defer path.
    #[tokio::test]
    async fn remote_miss_restore_code_with_worktree_defers() {
        let id = "no such remote target";
        let out = materialize_startup_for_cwd(
            remote_miss_ctx(true, true),
            SessionStartupIntent::Resume {
                session_id: Some(id.into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/remote-miss-code-wt",
        )
        .await
        .unwrap();
        match out {
            MaterializedStartup::Resume {
                session_id,
                deferred_local_miss,
                suppress_code_restore,
                ..
            } => {
                assert_eq!(session_id, id);
                assert!(deferred_local_miss, "non-uuid defer must flag a title miss");
                assert!(
                    !suppress_code_restore,
                    "--restore-code --worktree must still restore snapshot code"
                );
            }
            other => panic!("expected Resume, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn remote_miss_worktree_without_restore_code_suppresses_snapshot() {
        let id = "no such remote target";
        let out = materialize_startup_for_cwd(
            remote_miss_ctx(false, true),
            SessionStartupIntent::Resume {
                session_id: Some(id.into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/remote-miss-wt-no-code",
        )
        .await
        .unwrap();
        match out {
            MaterializedStartup::Resume {
                session_id,
                suppress_code_restore,
                ..
            } => {
                assert_eq!(session_id, id);
                assert!(suppress_code_restore);
            }
            other => panic!("expected Resume, got {other:?}"),
        }
    }
    /// Explicit-id resume under `--chat` passes the id through untouched: no disk resolution, no GCS restore (the cwd does not even exist).
    #[tokio::test]
    async fn materialize_chat_resume_id_is_conversation_direct() {
        let out = materialize_startup_for_cwd(
            chat_ctx(),
            SessionStartupIntent::Resume {
                session_id: Some("conv-e2f1".into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/chat-resume-test",
        )
        .await
        .unwrap();
        match out {
            MaterializedStartup::Resume {
                session_id,
                original_cwd,
                title,
                ..
            } => {
                assert_eq!(session_id, "conv-e2f1");
                assert!(original_cwd.is_none());
                assert!(title.is_none());
            }
            other => panic!("expected Resume, got {other:?}"),
        }
    }
    /// Chat-mode passthrough rejects ids that could escape the sessions tree via the collision check's path join (or are junk for the gateway).
    #[tokio::test]
    async fn materialize_chat_resume_id_rejects_unsafe_shapes() {
        for bad in ["../../../etc/passwd", "a/b", "conv id", "conv\u{7}", ""] {
            let err = materialize_startup_for_cwd(
                chat_ctx(),
                SessionStartupIntent::Resume {
                    session_id: Some(bad.into()),
                    most_recent_for_cwd: false,
                },
                "/tmp",
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("invalid conversation id"),
                "expected shape rejection for {bad:?}, got: {err}"
            );
        }
        assert!(valid_conversation_id_shape(
            "aaaaaaaa-1111-2222-3333-444444444444"
        ));
        assert!(valid_conversation_id_shape("conv_abc123"));
    }
    /// A no-feature build asked for chat most-recent must fail loudly, not silently resolve a local Build session.
    #[tokio::test]
    async fn materialize_chat_most_recent_without_feature_bails() {
        let err = materialize_startup_for_cwd(
            chat_ctx(),
            SessionStartupIntent::Resume {
                session_id: None,
                most_recent_for_cwd: true,
            },
            "/nonexistent/cwd/for/no-feature-chat-test",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("chat"), "unexpected error: {err}");
    }
    /// Without `--chat` an unknown id still goes through disk and GCS resolution.
    /// Pinned via `allow_remote_restore: false`, so strict "does not exist".
    #[tokio::test]
    async fn materialize_resume_id_without_chat_still_resolves_on_disk() {
        let ctx = MaterializeCtx {
            has_worktree: false,
            allow_remote_restore: false,
            chat_mode: false,
            title_resolution: TitleResolution::Allowed,
            restore_code: false,
            recent_session_selection: RecentSessionSelection::Interactive,
            restore_progress_on_stdout: false,
        };
        let err = materialize_startup_for_cwd(
            ctx,
            SessionStartupIntent::Resume {
                session_id: Some("00000000-dead-beef-0000-000000000000".into()),
                most_recent_for_cwd: false,
            },
            "/nonexistent/cwd/for/build-resume-test",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
    }
    #[tokio::test]
    async fn materialize_fork_refused_under_chat_mode() {
        for intent in [
            SessionStartupIntent::ForkFrom {
                source_session_id: Some("conv-1".into()),
                most_recent_for_cwd: false,
                new_session_id: None,
            },
            SessionStartupIntent::ForkFrom {
                source_session_id: None,
                most_recent_for_cwd: true,
                new_session_id: None,
            },
        ] {
            let err = materialize_startup_for_cwd(chat_ctx(), intent, "/tmp")
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), CHAT_MODE_FORK_CONFLICT);
        }
    }
    /// The chat passthrough does not bypass the cwd-collision refusal that `app/mod.rs` runs on the materialized id.
    #[serial_test::serial(FUIGO_HOME)]
    #[tokio::test]
    async fn chat_resume_passthrough_keeps_cwd_collision_refusal() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().expect("home tempdir");
        let _fuigo_home = crate::test_util::EnvVarGuard::set("FUIGO_HOME", home.path());
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cwd_str = cwd.path().to_string_lossy().to_string();
        let id = "aaaaaaaa-1111-2222-3333-444444444444";
        let encoded = fuigo_shell::util::fuigo_home::encode_cwd_dirname(&cwd_str);
        let sessions_cwd_dir = fuigo_config::sessions_root().join(&encoded);
        struct RmDirOnDrop(std::path::PathBuf);
        impl Drop for RmDirOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = RmDirOnDrop(sessions_cwd_dir.clone());
        let session_dir = sessions_cwd_dir.join(id);
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("summary.json"), "{}").unwrap();
        let out = materialize_startup_for_cwd(
            chat_ctx(),
            SessionStartupIntent::Resume {
                session_id: Some(id.into()),
                most_recent_for_cwd: false,
            },
            &cwd_str,
        )
        .await
        .unwrap();
        match &out {
            MaterializedStartup::Resume { session_id, .. } => {
                assert_eq!(session_id, id);
                assert!(
                    chat_mode_refuses_local_build_load(true, false, session_id, cwd.path()),
                    "cwd-local Build collision must still be refused after passthrough"
                );
            }
            other => panic!("expected Resume, got {other:?}"),
        }
    }
    mod resume_by_title {
        use super::*;
        use crate::test_util::FuigoHomeFixture;
        fn local_ctx() -> MaterializeCtx<'static> {
            MaterializeCtx {
                has_worktree: false,
                allow_remote_restore: false,
                chat_mode: false,
                title_resolution: TitleResolution::Allowed,
                restore_code: false,
                recent_session_selection: RecentSessionSelection::Interactive,
                restore_progress_on_stdout: false,
            }
        }
        async fn resume_with(
            arg: &str,
            cwd: &str,
            selection: RecentSessionSelection,
        ) -> anyhow::Result<MaterializedStartup> {
            let ctx = MaterializeCtx {
                recent_session_selection: selection,
                ..local_ctx()
            };
            materialize_startup_for_cwd(
                ctx,
                SessionStartupIntent::Resume {
                    session_id: Some(arg.into()),
                    most_recent_for_cwd: false,
                },
                cwd,
            )
            .await
        }
        async fn resume(arg: &str, cwd: &str) -> anyhow::Result<MaterializedStartup> {
            resume_with(arg, cwd, RecentSessionSelection::Interactive).await
        }
        #[serial_test::serial(FUIGO_HOME)]
        #[tokio::test]
        async fn title_fallback_ignores_headless_matches() {
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            let mut fx = FuigoHomeFixture::new();
            let cwd_str = fx.cwd_str();
            fx.write_summary(
                &cwd_str,
                "bbbbbbbb-1111-2222-3333-444444444444",
                serde_json::json!({
                    "generated_title": "Fix Login Bug",
                    "session_kind": "headless",
                }),
            );
            let error = resume("fix login bug", &cwd_str)
                .await
                .expect_err("headless title must not resolve interactively");
            assert!(error.to_string().contains("does not exist"));
        }
        #[serial_test::serial(FUIGO_HOME)]
        #[tokio::test]
        async fn headless_title_resume_keeps_headless_matches() {
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            let mut fx = FuigoHomeFixture::new();
            let cwd_str = fx.cwd_str();
            let id = "aaaaaaaa-1111-2222-3333-444444444444";
            fx.write_summary(
                &cwd_str,
                id,
                serde_json::json!({
                    "generated_title": "Batch Run",
                    "session_kind": "headless",
                }),
            );
            match resume_with("batch run", &cwd_str, RecentSessionSelection::Any)
                .await
                .unwrap()
            {
                MaterializedStartup::Resume { session_id, .. } => {
                    assert_eq!(session_id, id)
                }
                other => panic!("expected Resume, got {other:?}"),
            }
        }
        /// Also covers letter-case insensitivity: the query case differs from the stored title.
        #[serial_test::serial(FUIGO_HOME)]
        #[tokio::test]
        async fn title_fallback_resumes_single_match_case_insensitively() {
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            let mut fx = FuigoHomeFixture::new();
            let cwd_str = fx.cwd_str();
            let id = "bbbbbbbb-1111-2222-3333-444444444444";
            fx.write_summary(
                &cwd_str,
                id,
                serde_json::json!({ "generated_title": "Fix Login Bug", "title_is_manual": true }),
            );
            fx.write_summary(
                &cwd_str,
                "bbbbbbbb-1111-2222-3333-555555555555",
                serde_json::json!({ "generated_title": "Other Work" }),
            );
            match resume("fix login bug", &cwd_str).await.unwrap() {
                MaterializedStartup::Resume {
                    session_id,
                    original_cwd,
                    title,
                    ..
                } => {
                    assert_eq!(session_id, id);
                    assert!(original_cwd.is_none());
                    assert_eq!(title.as_deref(), Some("Fix Login Bug"));
                }
                other => panic!("expected Resume, got {other:?}"),
            }
        }
        /// Id resolution stays authoritative: when the arg is an on-disk session id, the title fallback is never consulted.
        /// That holds even though another session carries that exact title.
        #[serial_test::serial(FUIGO_HOME)]
        #[tokio::test]
        async fn id_hit_beats_title_fallback() {
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            let mut fx = FuigoHomeFixture::new();
            let cwd_str = fx.cwd_str();
            fx.write_summary(
                &cwd_str,
                "release-notes",
                serde_json::json!({ "generated_title": "id-owner" }),
            );
            fx.write_summary(
                &cwd_str,
                "cccccccc-1111-2222-3333-444444444444",
                serde_json::json!({ "generated_title": "release-notes", "title_is_manual": true }),
            );
            match resume("release-notes", &cwd_str).await.unwrap() {
                MaterializedStartup::Resume {
                    session_id, title, ..
                } => {
                    assert_eq!(session_id, "release-notes");
                    assert!(title.is_none());
                }
                other => panic!("expected Resume, got {other:?}"),
            }
        }
        /// Provenance for the worktree failure hint: only the defer arm (a local id and title miss under `--worktree`) flags the target.
        /// A resolved local id, even a legacy non-UUID one, never does.
        #[serial_test::serial(FUIGO_HOME)]
        #[tokio::test]
        async fn worktree_defer_flags_local_miss_and_local_hit_does_not() {
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            let mut fx = FuigoHomeFixture::new();
            let cwd_str = fx.cwd_str();
            fx.write_summary(&cwd_str, "release-notes", serde_json::json!({}));
            let worktree_ctx = MaterializeCtx {
                has_worktree: true,
                ..local_ctx()
            };
            let resume_intent = |arg: &str| SessionStartupIntent::Resume {
                session_id: Some(arg.into()),
                most_recent_for_cwd: false,
            };
            let hit =
                materialize_startup_for_cwd(worktree_ctx, resume_intent("release-notes"), &cwd_str)
                    .await
                    .unwrap();
            match hit {
                MaterializedStartup::Resume {
                    session_id,
                    deferred_local_miss,
                    ..
                } => {
                    assert_eq!(session_id, "release-notes");
                    assert!(!deferred_local_miss, "resolved id must not flag a miss");
                }
                other => panic!("expected Resume, got {other:?}"),
            }
            let miss = materialize_startup_for_cwd(
                worktree_ctx,
                resume_intent("no such target"),
                &cwd_str,
            )
            .await
            .unwrap();
            match miss {
                MaterializedStartup::Resume {
                    session_id,
                    deferred_local_miss,
                    ..
                } => {
                    assert_eq!(session_id, "no such target");
                    assert!(deferred_local_miss, "defer must flag the local miss");
                }
                other => panic!("expected Resume, got {other:?}"),
            }
            let uuid_miss = materialize_startup_for_cwd(
                worktree_ctx,
                resume_intent("99999999-9999-4999-8999-999999999999"),
                &cwd_str,
            )
            .await
            .unwrap();
            match uuid_miss {
                MaterializedStartup::Resume {
                    deferred_local_miss,
                    ..
                } => {
                    assert!(
                        !deferred_local_miss,
                        "UUID defer must not flag a title-capable miss"
                    );
                }
                other => panic!("expected Resume, got {other:?}"),
            }
        }
    }
}
