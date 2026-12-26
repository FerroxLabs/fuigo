//! Worktree create and resume RPCs shared by the interactive `Effect::CreateWorktreeSession`
//! and headless `-w` startup, so the request shape, response unwrap, and failure text live once.

use std::path::{Path, PathBuf};

use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpAgentTx, acp_send};
use fuigo_shell::sampling::error::acp_error_text;
use fuigo_workspace::session::git::RestoreDegree;
use serde::Serialize;

use super::effects::{
    acp_error_user_text, acp_send_bounded, parse_worktree_restore_payload, sanitize_user_error,
};
use super::session_title_resolve::worktree_resume_failure_message;

pub(crate) const CREATE_METHOD: &str = "fuigo/git/worktree/create_from_worktree_sync";
pub(crate) const RESUME_METHOD: &str = "fuigo/git/worktree/resume_session";

/// How the new worktree's working tree is seeded from the source checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CopyMode {
    /// Checkout of `gitRef` only.
    Clean,
    /// Source's uncommitted changes overlaid on top.
    Dirty,
}

/// What `-w [NAME]` and `--worktree-ref` asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorktreeSpec {
    pub label: Option<String>,
    pub git_ref: Option<String>,
}

impl WorktreeSpec {
    /// From the CLI pair. `worktree == Some("")` is a bare `-w`.
    pub(crate) fn from_cli(worktree: Option<&str>, worktree_ref: Option<&str>) -> Option<Self> {
        worktree.map(|label| Self {
            label: Some(label).filter(|l| !l.is_empty()).map(str::to_owned),
            git_ref: worktree_ref.map(str::to_owned),
        })
    }

    /// A specific ref bases a clean checkout; otherwise the dirty tree is carried over.
    pub(crate) fn copy_mode(&self) -> CopyMode {
        if self.git_ref.is_some() {
            CopyMode::Clean
        } else {
            CopyMode::Dirty
        }
    }
}

/// Worktree and session identity for a create. A CLI `--session-id` names both; otherwise a
/// `pager-*` id (dashboard, palette, and unlabeled headless paths).
pub(crate) fn new_worktree_id(preferred_session_id: Option<&str>) -> String {
    preferred_session_id.map(str::to_owned).unwrap_or_else(|| {
        let id = uuid::Uuid::new_v4().simple().to_string();
        format!("pager-{}", id.get(..12).unwrap_or(id.as_str()))
    })
}

/// User-facing failure text, already sanitized (and hinted, for resume).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeRpcError(pub String);

impl std::fmt::Display for WorktreeRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorktreeRpcError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreatedWorktree {
    pub worktree_root: PathBuf,
    /// Where the session opens: the launch cwd's offset inside the source, replayed under the root.
    pub session_cwd: PathBuf,
    /// One short line when some files could not be copied into the worktree (it was still
    /// created, so they were untracked or ignored files); the details are in the log.
    pub copy_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResumedWorktree {
    /// The agent may fork a local session into the worktree under a new id.
    pub session_id: String,
    pub worktree_root: PathBuf,
    pub session_cwd: PathBuf,
    pub code_restored: bool,
    pub restore_summary: Option<String>,
    pub restore_degree: Option<RestoreDegree>,
    /// See [`CreatedWorktree::copy_notice`].
    pub copy_notice: Option<String>,
}

pub(crate) fn create_worktree_params(
    source_cwd: &Path,
    spec: &WorktreeSpec,
    worktree_id: &str,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "sourceWorktreePath": fuigo_paths::path_key(source_cwd),
        "newSessionId": worktree_id,
        "copyMode": spec.copy_mode(),
    });
    if let Some(obj) = params.as_object_mut() {
        if let Some(label) = &spec.label {
            obj.insert("label".into(), serde_json::Value::String(label.clone()));
        }
        if let Some(r) = &spec.git_ref {
            obj.insert("gitRef".into(), serde_json::Value::String(r.clone()));
        }
    }
    params
}

pub(crate) fn resume_worktree_params(
    source_cwd: &Path,
    spec: &WorktreeSpec,
    session_id: &str,
    restore_code: Option<bool>,
    target_prompt_index: Option<usize>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "sessionId": session_id,
        "sourceCwd": fuigo_paths::path_key(source_cwd),
        "copyMode": spec.copy_mode(),
        "worktreeType": fuigo_shell::util::config::worktree_type(),
    });
    // Omitted when unset so the agent-side default applies.
    if let Some(obj) = params.as_object_mut() {
        if let Some(rc) = restore_code {
            obj.insert("restoreCode".into(), serde_json::Value::Bool(rc));
        }
        if let Some(r) = &spec.git_ref {
            obj.insert("gitRef".into(), serde_json::Value::String(r.clone()));
        }
        if let Some(i) = target_prompt_index {
            obj.insert("targetPromptIndex".into(), serde_json::json!(i));
        }
    }
    params
}

/// Unwrap a `fuigo/*` extension envelope: an `error` member is a failure, `result` (or the
/// bare object) is the payload.
fn ext_result(raw: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if let Some(err) = value.get("error").filter(|v| !v.is_null()) {
        return Err(err
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| err.to_string()));
    }
    Ok(value.get("result").cloned().unwrap_or(value))
}

fn required_path(obj: &serde_json::Value, key: &str) -> Result<PathBuf, String> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(fuigo_paths::path_from_key)
        .ok_or_else(|| format!("response missing {key}"))
}

pub(crate) fn parse_create_response(
    raw: &str,
    source_cwd: &Path,
) -> Result<CreatedWorktree, String> {
    let result = ext_result(raw)?;
    let worktree_root = required_path(&result, "worktreePath")?;
    let session_cwd = fuigo_workspace::session::git::effective_worktree_path(
        &worktree_root,
        source_cwd,
        result
            .get("sourceGitRoot")
            .and_then(|v| v.as_str())
            .map(fuigo_paths::path_from_key)
            .as_deref(),
    );
    let session_cwd = check_hook_cwd(&result, &worktree_root, session_cwd)?;
    let copy_notice = copy_warnings_notice(&copy_warnings(&result));
    Ok(CreatedWorktree {
        worktree_root,
        session_cwd,
        copy_notice,
    })
}

fn check_hook_cwd(
    result: &serde_json::Value,
    root: &Path,
    cwd: PathBuf,
) -> Result<PathBuf, String> {
    if result.get("hookOwned").and_then(|value| value.as_bool()) == Some(true) {
        fuigo_workspace::session::git::contained_hook_worktree_cwd(root, &cwd)
            .map_err(|error| error.to_string())
    } else {
        Ok(cwd)
    }
}

/// Per-file copy problems the agent reported for a worktree it did create.
fn copy_warnings(result: &serde_json::Value) -> Vec<String> {
    result
        .get("copiedChanges")
        .and_then(|c| c.get("warnings"))
        .and_then(|w| w.as_array())
        .map(|w| {
            w.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The one-line notice for `warnings`: a count and the first problem. Every line goes to the log.
fn copy_warnings_notice(warnings: &[String]) -> Option<String> {
    let first = warnings.first()?;
    for w in warnings {
        tracing::warn!(warning = %w, "worktree copy problem");
    }
    let first: String = first.chars().take(100).collect();
    Some(match warnings.len() {
        1 => {
            format!("Worktree created, but 1 file had a copy problem: {first} (details in the log)")
        }
        n => format!(
            "Worktree created, but {n} files had copy problems, first: {first} (details in the log)"
        ),
    })
}

pub(crate) fn parse_resume_response(
    raw: &str,
    requested_session_id: &str,
) -> Result<ResumedWorktree, String> {
    let result = ext_result(raw)?;
    let worktree_root = required_path(&result, "worktreePath")?;
    let session_cwd = result
        .get("effectiveCwd")
        .and_then(|v| v.as_str())
        .map(fuigo_paths::path_from_key)
        .unwrap_or_else(|| worktree_root.clone());
    let session_cwd = check_hook_cwd(&result, &worktree_root, session_cwd)?;
    let session_id = result
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or(requested_session_id)
        .to_owned();
    let (code_restored, restore_summary, restore_degree) = parse_worktree_restore_payload(&result);
    let warnings: Vec<String> = result
        .get("copyWarnings")
        .and_then(|w| w.as_array())
        .map(|w| {
            w.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok(ResumedWorktree {
        session_id,
        worktree_root,
        session_cwd,
        code_restored,
        restore_summary,
        restore_degree,
        copy_notice: copy_warnings_notice(&warnings),
    })
}

fn create_failure(detail: &str) -> WorktreeRpcError {
    WorktreeRpcError(sanitize_user_error(&format!(
        "couldn't create worktree: {detail}"
    )))
}

/// Create a worktree from `source_cwd`. Unbounded send: hydrating a large checkout can outlast
/// the session RPC budget, and the agent has no way to resume a half-built worktree.
pub(crate) async fn create_worktree(
    acp_tx: &AcpAgentTx,
    source_cwd: &Path,
    spec: &WorktreeSpec,
    worktree_id: &str,
) -> Result<CreatedWorktree, WorktreeRpcError> {
    let params = create_worktree_params(source_cwd, spec, worktree_id);
    let req = acp::ExtRequest::new(
        CREATE_METHOD,
        serde_json::value::to_raw_value(&params)
            .map_err(|e| create_failure(&e.to_string()))?
            .into(),
    );
    let resp = acp_send(req, acp_tx)
        .await
        .map_err(|e| create_failure(&acp_error_text(&e)))?;
    parse_create_response(resp.0.get(), source_cwd).map_err(|d| create_failure(&d))
}

/// Resume `session_id` into a fresh worktree; the agent restores the snapshot when asked.
/// `local_miss` is the requested target when it missed locally, so the failure text can say so.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resume_session_into_worktree(
    acp_tx: &AcpAgentTx,
    source_cwd: &Path,
    spec: &WorktreeSpec,
    session_id: &str,
    restore_code: Option<bool>,
    target_prompt_index: Option<usize>,
    local_miss: Option<&str>,
    pinned_local: bool,
) -> Result<ResumedWorktree, WorktreeRpcError> {
    // Sanitize before appending the hint; the sanitizer collapses disk-full chains whole.
    let fail = |detail: &str| {
        WorktreeRpcError(worktree_resume_failure_message(
            local_miss,
            &sanitize_user_error(detail),
        ))
    };
    let mut params = resume_worktree_params(
        source_cwd,
        spec,
        session_id,
        restore_code,
        target_prompt_index,
    );
    if pinned_local {
        params["_meta"][fuigo_shell::session::persistence::PINNED_LOCAL_RESUME_META] =
            serde_json::Value::Bool(true);
    }
    let req = acp::ExtRequest::new(
        RESUME_METHOD,
        serde_json::value::to_raw_value(&params)
            .map_err(|e| fail(&e.to_string()))?
            .into(),
    );
    let started = std::time::Instant::now();
    let resp = match acp_send_bounded(req, acp_tx, "Worktree session resume").await {
        Ok(resp) => {
            tracing::info!(
                session_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "worktree resume_session: ACP call completed"
            );
            resp
        }
        Err(e) => {
            tracing::warn!(
                session_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = %acp_error_text(&e),
                "worktree resume_session: ACP call failed"
            );
            return Err(WorktreeRpcError(worktree_resume_failure_message(
                local_miss,
                &acp_error_user_text(&e),
            )));
        }
    };
    parse_resume_response(resp.0.get(), session_id).map_err(|d| fail(&d))
}

/// Append the worktree location to a failure that happened after the worktree was created, so
/// the caller can reclaim it.
pub(crate) fn note_orphaned_worktree(message: &str, worktree_root: &Path) -> String {
    format!(
        "{message} (worktree {} was created and is still on disk; remove it with `fuigo worktree rm`)",
        worktree_root.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j<'a>(v: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
        let Some(got) = v.get(key) else {
            panic!("missing json key {key}: {v}");
        };
        got
    }

    #[cfg(unix)]
    #[test]
    fn r365_hook_checkout_rejects_escaping_replayed_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let repo = base.join("repo");
        let checkout = repo.join("checkout");
        let source = repo.join("sub");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::os::unix::fs::symlink(&base, checkout.join("sub")).unwrap();
        let raw = serde_json::json!({
            "hookOwned":true, "worktreePath":checkout, "sourceGitRoot":repo
        });
        assert!(parse_create_response(&raw.to_string(), &source).is_err());
    }

    #[test]
    fn spec_from_cli_flags() {
        assert_eq!(WorktreeSpec::from_cli(None, None), None);
        let bare = WorktreeSpec::from_cli(Some(""), None).unwrap();
        assert_eq!(bare, WorktreeSpec::default());
        assert_eq!(bare.copy_mode(), CopyMode::Dirty);
        let named = WorktreeSpec::from_cli(Some("fix"), Some("origin/main")).unwrap();
        assert_eq!(named.label.as_deref(), Some("fix"));
        assert_eq!(named.git_ref.as_deref(), Some("origin/main"));
        assert_eq!(named.copy_mode(), CopyMode::Clean);
    }

    #[test]
    fn worktree_id_prefers_cli_session_id() {
        assert_eq!(new_worktree_id(Some("abc")), "abc");
        let generated = new_worktree_id(None);
        assert!(generated.starts_with("pager-"));
        assert_eq!(generated.len(), "pager-".len() + 12);
    }

    #[test]
    fn create_params_carry_label_ref_and_copy_mode() {
        let spec = WorktreeSpec::from_cli(Some("fix"), Some("origin/main")).unwrap();
        let p = create_worktree_params(Path::new("/repo/sub"), &spec, "wt-1");
        assert_eq!(j(&p, "sourceWorktreePath"), "/repo/sub");
        assert_eq!(j(&p, "newSessionId"), "wt-1");
        assert_eq!(j(&p, "copyMode"), "clean");
        assert_eq!(j(&p, "label"), "fix");
        assert_eq!(j(&p, "gitRef"), "origin/main");

        let bare = create_worktree_params(Path::new("/repo"), &WorktreeSpec::default(), "wt-2");
        assert_eq!(j(&bare, "copyMode"), "dirty");
        assert!(bare.get("label").is_none());
        assert!(bare.get("gitRef").is_none());
    }

    #[test]
    fn resume_params_omit_restore_code_when_unset() {
        let spec = WorktreeSpec::default();
        let p = resume_worktree_params(Path::new("/repo"), &spec, "sid", None, None);
        assert_eq!(j(&p, "sessionId"), "sid");
        assert_eq!(j(&p, "sourceCwd"), "/repo");
        assert_eq!(j(&p, "copyMode"), "dirty");
        assert!(p.get("restoreCode").is_none());
        assert!(p.get("worktreeType").is_some());

        assert!(p.get("targetPromptIndex").is_none());

        let p = resume_worktree_params(Path::new("/repo"), &spec, "sid", Some(true), Some(2));
        assert_eq!(j(&p, "restoreCode"), true);
        assert_eq!(j(&p, "targetPromptIndex"), 2);
    }

    #[test]
    fn create_response_lands_in_matching_subdirectory() {
        let raw = r#"{"result":{"worktreePath":"/wt/x","sourceGitRoot":"/repo"}}"#;
        let created = parse_create_response(raw, Path::new("/repo/crates/pager")).unwrap();
        assert_eq!(created.worktree_root, PathBuf::from("/wt/x"));
        assert_eq!(created.session_cwd, PathBuf::from("/wt/x/crates/pager"));

        let bare = r#"{"worktreePath":"/wt/y"}"#;
        let created = parse_create_response(bare, Path::new("/repo")).unwrap();
        assert_eq!(created.session_cwd, PathBuf::from("/wt/y"));
    }

    #[test]
    fn create_response_carries_copy_warnings_as_one_line() {
        let none = r#"{"result":{"worktreePath":"/wt/x","copiedChanges":{"warnings":[]}}}"#;
        assert_eq!(
            parse_create_response(none, Path::new("/repo"))
                .unwrap()
                .copy_notice,
            None
        );
        let absent = r#"{"result":{"worktreePath":"/wt/x"}}"#;
        assert_eq!(
            parse_create_response(absent, Path::new("/repo"))
                .unwrap()
                .copy_notice,
            None
        );

        let one = r#"{"result":{"worktreePath":"/wt/x","copiedChanges":{"warnings":["copy a.sock: No such device or address (os error 6)"]}}}"#;
        let note = parse_create_response(one, Path::new("/repo"))
            .unwrap()
            .copy_notice
            .unwrap();
        assert!(note.contains("1 file had a copy problem"), "{note}");
        assert!(note.contains("copy a.sock"), "{note}");
        assert!(!note.contains('\n'), "{note}");

        let many = r#"{"result":{"worktreePath":"/wt/x","copiedChanges":{"warnings":["copy a: e","copy b: e","mode not preserved for c: e"]}}}"#;
        let note = parse_create_response(many, Path::new("/repo"))
            .unwrap()
            .copy_notice
            .unwrap();
        assert!(note.contains("3 files had copy problems"), "{note}");
        assert!(note.contains("first: copy a: e"), "{note}");
    }

    #[test]
    fn resume_response_carries_copy_warnings_as_one_line() {
        let raw = r#"{"result":{"worktreePath":"/wt/z","copyWarnings":["copy a: e","copy b: e"]}}"#;
        let note = parse_resume_response(raw, "orig")
            .unwrap()
            .copy_notice
            .unwrap();
        assert!(note.contains("2 files had copy problems"), "{note}");
        let none = parse_resume_response(r#"{"worktreePath":"/wt/z"}"#, "orig").unwrap();
        assert_eq!(none.copy_notice, None);
    }

    #[test]
    fn create_response_errors_surface() {
        assert_eq!(
            parse_create_response(r#"{"error":"disk full"}"#, Path::new("/repo")).unwrap_err(),
            "disk full"
        );
        assert_eq!(
            parse_create_response(r#"{"error":{"code":1}}"#, Path::new("/repo")).unwrap_err(),
            r#"{"code":1}"#
        );
        assert_eq!(
            parse_create_response(r#"{"result":{}}"#, Path::new("/repo")).unwrap_err(),
            "response missing worktreePath"
        );
        assert!(parse_create_response("not json", Path::new("/repo")).is_err());
        assert!(
            parse_create_response(r#"{"error":null,"worktreePath":"/wt"}"#, Path::new("/repo"))
                .is_ok()
        );
    }

    #[test]
    fn resume_response_adopts_agent_session_id_and_effective_cwd() {
        let raw = r#"{"result":{"sessionId":"forked","worktreePath":"/wt/z","effectiveCwd":"/wt/z/sub","codeRestored":true,"restoreSummary":"3 files"}}"#;
        let resumed = parse_resume_response(raw, "orig").unwrap();
        assert_eq!(resumed.session_id, "forked");
        assert_eq!(resumed.worktree_root, PathBuf::from("/wt/z"));
        assert_eq!(resumed.session_cwd, PathBuf::from("/wt/z/sub"));
        assert!(resumed.code_restored);
        assert_eq!(resumed.restore_summary.as_deref(), Some("3 files"));

        let minimal = parse_resume_response(r#"{"worktreePath":"/wt/z"}"#, "orig").unwrap();
        assert_eq!(minimal.session_id, "orig");
        assert_eq!(minimal.session_cwd, PathBuf::from("/wt/z"));
        assert!(!minimal.code_restored);
    }

    #[test]
    fn resume_response_requires_worktree_path() {
        assert_eq!(
            parse_resume_response(r#"{"result":{"sessionId":"x"}}"#, "x").unwrap_err(),
            "response missing worktreePath"
        );
    }

    #[test]
    fn orphan_note_names_the_path() {
        let msg = note_orphaned_worktree("Couldn't create session: boom", Path::new("/wt/q"));
        assert!(msg.starts_with("Couldn't create session: boom"));
        assert!(msg.contains("/wt/q"));
        assert!(msg.contains("fuigo worktree rm"));
    }
}
