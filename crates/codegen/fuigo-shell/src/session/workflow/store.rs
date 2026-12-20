use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fuigo_sampling_types::ReasoningEffort;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::session::persistence::PersistenceMsg;

use super::tracker::WorkflowRunState;

pub(crate) const WORKFLOW_RUN_MANIFEST_VERSION: u8 = 4;
pub(crate) const MAX_RESTORED_WORKFLOW_RUNS: usize = 128;
pub(crate) const MAX_WORKFLOW_MANIFEST_BYTES: u64 = 512 * 1024;
pub(crate) const MAX_WORKFLOW_ARGS_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_WORKFLOW_EFFORT_BYTES: u64 = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunManifest {
    pub version: u8,
    pub state: WorkflowRunState,
    pub script_revision: u32,
}

#[derive(Debug, Clone)]
pub struct RestoredWorkflowRun {
    pub manifest: WorkflowRunManifest,
    pub script: String,
    pub args: serde_json::Value,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone)]
struct RunSource {
    script: String,
    args: serde_json::Value,
    effort: Option<ReasoningEffort>,
    revision: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkflowRunStore {
    /// The session's writer (F5-C6): every run file is written in its folder through it. `None`: a session-less run,
    /// nothing persisted.
    writer: Option<fuigo_session_writer::SessionWriter>,
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    sources: Arc<parking_lot::Mutex<HashMap<String, RunSource>>>,
}

impl WorkflowRunStore {
    pub(crate) fn new(
        writer: Option<fuigo_session_writer::SessionWriter>,
        persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    ) -> Self {
        Self {
            writer,
            persistence_tx,
            sources: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn from_restored(
        writer: Option<fuigo_session_writer::SessionWriter>,
        persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
        restored: Vec<RestoredWorkflowRun>,
    ) -> (Self, Vec<WorkflowRunState>) {
        let store = Self::new(writer, persistence_tx);
        let mut states = Vec::with_capacity(restored.len());
        let mut restored: Vec<(RestoredWorkflowRun, usize)> = restored
            .into_iter()
            .enumerate()
            .map(|(i, run)| (run, i))
            .collect();
        restored.sort_by(|(a, ai), (b, bi)| {
            let at = a
                .manifest
                .state
                .history
                .first()
                .map(|event| event.at.as_str())
                .unwrap_or("");
            let bt = b
                .manifest
                .state
                .history
                .first()
                .map(|event| event.at.as_str())
                .unwrap_or("");
            at.cmp(bt).then(ai.cmp(bi))
        });
        {
            let mut sources = store.sources.lock();
            for (run, _) in restored {
                let run_id = run.manifest.state.run_id.clone();
                sources.insert(
                    run_id,
                    RunSource {
                        script: run.script,
                        args: run.args,
                        effort: run.effort,
                        revision: run.manifest.script_revision,
                    },
                );
                let mut state = run.manifest.state;
                if run.manifest.version < WORKFLOW_RUN_MANIFEST_VERSION
                    || state.agent_budget.is_none()
                {
                    state.status = super::tracker::WorkflowRunStatus::Interrupted;
                    state.pause_message = Some(
                        "this workflow predates agent-count accounting and cannot be resumed; start a new run"
                            .to_string(),
                    );
                    state.agent_budget = None;
                    state.agents_used = 0;
                    state.token_leases.clear();
                    state.agent_usage_incomplete = true;
                } else if state.status == super::tracker::WorkflowRunStatus::Active
                    && !store.journal_is_v2(&state)
                {
                    // Only a v2 journal can resume past a restart (F1 §3.2, R-12(e)); a pre-v2 one would stop at
                    // its legacy boundary, so it keeps the terminal path it had in 1.0.50.
                    state.status = super::tracker::WorkflowRunStatus::Interrupted;
                    state.pause_message = Some(
                        "the session ended while this workflow was active; start a new run"
                            .to_string(),
                    );
                    state.record_event(
                        "workflow_interrupted",
                        Some("restored_without_stable_operation_identity".into()),
                    );
                }
                states.push(state);
            }
        }
        (store, states)
    }

    pub(crate) fn register(
        &self,
        run_id: &str,
        script: &str,
        args: &serde_json::Value,
        effort: Option<ReasoningEffort>,
    ) -> io::Result<()> {
        validate_run_id(run_id)?;
        if self.sources.lock().contains_key(run_id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workflow source already registered: {run_id}"),
            ));
        }

        if let Some(writer) = &self.writer {
            let run_dir = run_rel(run_id);
            writer.create_dir_sync(run_dir.join("scripts"))?;
            let args_json = serde_json::to_vec_pretty(args).map_err(io::Error::other)?;
            atomic_write_new(writer, &run_dir.join("args.json"), &args_json)?;
            if let Some(effort) = effort {
                atomic_write_new(writer, &run_dir.join("effort"), effort.as_str().as_bytes())?;
            }
            atomic_write_new(
                writer,
                &script_revision_path(&run_dir, 0),
                script.as_bytes(),
            )?;
            writer.replace_atomic_sync(run_dir.join("script.rhai"), script.as_bytes())?;
        }

        self.sources.lock().insert(
            run_id.to_owned(),
            RunSource {
                script: script.to_owned(),
                args: args.clone(),
                effort,
                revision: 0,
            },
        );
        Ok(())
    }

    fn manifest_for(&self, state: &WorkflowRunState) -> Option<WorkflowRunManifest> {
        let revision = self
            .sources
            .lock()
            .get(&state.run_id)
            .map(|source| source.revision)?;
        Some(WorkflowRunManifest {
            version: WORKFLOW_RUN_MANIFEST_VERSION,
            state: state.clone(),
            script_revision: revision,
        })
    }

    pub(crate) fn persist_now(&self, state: &WorkflowRunState) -> io::Result<()> {
        let Some(manifest) = self.manifest_for(state) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            ));
        };
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
        writer.replace_atomic_sync(run_rel(&state.run_id).join("state.json"), &json)
    }

    pub(crate) fn persist(&self, state: &WorkflowRunState) -> io::Result<()> {
        let manifest = self.manifest_for(state).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            )
        })?;
        self.persistence_tx
            .send(PersistenceMsg::WorkflowRunState(manifest))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "workflow persistence channel closed",
                )
            })
    }

    pub(crate) async fn persist_ack(&self, state: &WorkflowRunState) -> io::Result<()> {
        let manifest = self.manifest_for(state).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            )
        })?;
        let (respond_to, response) = oneshot::channel();
        self.persistence_tx
            .send(PersistenceMsg::WorkflowRunStateAndAck {
                manifest,
                respond_to,
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "workflow persistence channel closed",
                )
            })?;
        response.await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "workflow persistence actor dropped acknowledgement",
            )
        })?
    }

    pub(crate) fn remove(&self, run_id: &str) {
        self.sources.lock().remove(run_id);
        if let Some(writer) = &self.writer
            && validate_run_id(run_id).is_ok()
        {
            let run_dir = run_rel(run_id);
            if let Err(error) = writer.replace_atomic_sync(run_dir.join("cleared"), b"") {
                tracing::warn!(run_id, %error, "failed to tombstone cleared workflow run");
            }
            if let Err(error) = writer.remove_sync(run_dir.join("state.json"))
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(run_id, %error, "failed to remove workflow manifest during clear");
            }
        }
        if self
            .persistence_tx
            .send(PersistenceMsg::DeleteWorkflowRunState(run_id.to_owned()))
            .is_err()
        {
            tracing::warn!(run_id, "workflow persistence channel closed during clear");
        }
    }

    pub(crate) fn script_for(&self, run_id: &str) -> Option<String> {
        self.sources
            .lock()
            .get(run_id)
            .map(|source| source.script.clone())
    }

    pub(crate) fn args_for(&self, run_id: &str) -> Option<serde_json::Value> {
        self.sources
            .lock()
            .get(run_id)
            .map(|source| source.args.clone())
    }

    pub(crate) fn effort_for(&self, run_id: &str) -> Option<ReasoningEffort> {
        self.sources
            .lock()
            .get(run_id)
            .and_then(|source| source.effort)
    }

    pub(crate) fn script_copy_path(&self, run_id: &str) -> Option<PathBuf> {
        validate_run_id(run_id).ok()?;
        self.sources.lock().contains_key(run_id).then_some(())?;
        Some(self.run_dir(run_id)?.join("script.rhai"))
    }

    fn run_dir(&self, run_id: &str) -> Option<PathBuf> {
        self.writer
            .as_ref()
            .map(|writer| writer.dir().join(run_rel(run_id)))
    }

    /// Whether the run's journal, at the path the resume would load, starts with the v2 header.
    fn journal_is_v2(&self, state: &WorkflowRunState) -> bool {
        let (Some(writer), Some(relative)) = (&self.writer, &state.journal_path) else {
            return false;
        };
        *relative == format!("workflows/{}/journal.jsonl", state.run_id)
            && fuigo_workflow::journal::is_v2_file(&writer.dir().join(relative))
    }

    /// The session writer run files are written through (`None`: a session-less run).
    pub(crate) fn writer(&self) -> Option<&fuigo_session_writer::SessionWriter> {
        self.writer.as_ref()
    }
}

/// `workflows/<run_id>`, relative to the session folder.
fn run_rel(run_id: &str) -> PathBuf {
    Path::new("workflows").join(run_id)
}

/// Tests: a writer claimed for `dir` (`None` stays `None`).
#[cfg(test)]
pub(crate) fn test_writer_for(dir: Option<PathBuf>) -> Option<fuigo_session_writer::SessionWriter> {
    dir.map(|dir| {
        fuigo_session_writer::SessionWriter::try_claim(uuid::Uuid::now_v7().to_string(), dir)
            .unwrap()
    })
}

pub(crate) fn validate_run_id(run_id: &str) -> io::Result<()> {
    if run_id.is_empty()
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid workflow run id",
        ));
    }
    Ok(())
}

pub(crate) fn script_revision_path(run_dir: &Path, revision: u32) -> PathBuf {
    run_dir.join("scripts").join(format!("{revision:04}.rhai"))
}

pub(crate) fn read_bounded_nofollow(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact is not a regular file: {}",
                path.display()
            ),
        ));
    }
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact exceeds {limit} bytes: {}",
                path.display()
            ),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workflow artifact changed during open: {}", path.display()),
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact exceeds {limit} bytes: {}",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

/// Write an immutable run file `rel` atomically and durably as `writer`; `AlreadyExists` when it is there.
fn atomic_write_new(
    writer: &fuigo_session_writer::SessionWriter,
    rel: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    if writer.dir().join(rel).exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("immutable workflow file already exists: {}", rel.display()),
        ));
    }
    writer.replace_atomic_sync(rel, bytes)
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::workflow::tracker::WorkflowTracker;

    #[test]
    fn script_and_args_are_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(test_writer_for(Some(dir.path().to_path_buf())), tx);
        let args = serde_json::json!({"objective": "ship"});

        store
            .register("wf_1", "complete(1);", &args, Some(ReasoningEffort::High))
            .unwrap();
        std::fs::write(
            dir.path().join("workflows/wf_1/script.rhai"),
            "complete(2);",
        )
        .unwrap();

        let run_dir = dir.path().join("workflows/wf_1");
        assert_eq!(
            std::fs::read_to_string(run_dir.join("scripts/0000.rhai")).unwrap(),
            "complete(1);"
        );
        assert!(!run_dir.join("scripts/0001.rhai").exists());
        assert_eq!(store.script_for("wf_1").as_deref(), Some("complete(1);"));
        assert_eq!(store.args_for("wf_1"), Some(args));
        assert_eq!(store.effort_for("wf_1"), Some(ReasoningEffort::High));
        assert_eq!(
            std::fs::read_to_string(run_dir.join("effort")).unwrap(),
            "high"
        );
    }

    #[test]
    fn register_serializes_canonical_effort() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(test_writer_for(Some(dir.path().to_path_buf())), tx);

        store
            .register(
                "wf_xhigh",
                "complete(1);",
                &serde_json::json!({}),
                Some(ReasoningEffort::Xhigh),
            )
            .unwrap();
        assert_eq!(store.effort_for("wf_xhigh"), Some(ReasoningEffort::Xhigh));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("workflows/wf_xhigh/effort")).unwrap(),
            "xhigh"
        );
    }

    #[tokio::test]
    async fn acknowledged_persist_returns_storage_failure() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(None, tx);
        store
            .register("wf_1", "complete(1);", &serde_json::json!({}), None)
            .unwrap();
        let state = WorkflowTracker::default().start_run(
            "wf_1".into(),
            "demo".into(),
            "objective".into(),
            Vec::new(),
            None,
            None,
        );
        let writer = tokio::spawn(async move {
            let Some(PersistenceMsg::WorkflowRunStateAndAck { respond_to, .. }) = rx.recv().await
            else {
                panic!("expected acknowledged workflow manifest");
            };
            let _ = respond_to.send(Err(io::Error::other("disk full")));
        });

        assert_eq!(
            store.persist_ack(&state).await.unwrap_err().to_string(),
            "disk full"
        );
        writer.await.unwrap();
    }

    /// R-12(e): a run active at the restart restores as resumable only when its journal is v2. A pre-v2
    /// journal keeps the terminal `Interrupted` path, since its resume would stop at the legacy boundary.
    #[test]
    fn restore_pauses_only_runs_with_a_v2_journal() {
        use crate::session::workflow::tracker::WorkflowRunStatus;
        let dir = tempfile::tempdir().unwrap();
        let mut restored = Vec::new();
        for (run_id, v2) in [("wf_v2", true), ("wf_legacy", false)] {
            let rel = format!("workflows/{run_id}/journal.jsonl");
            let path = dir.path().join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if v2 {
                fuigo_workflow::Journal::create(path).unwrap();
            } else {
                std::fs::write(
                    &path,
                    "{\"seq\":0,\"kind\":\"spawn_agent\",\"req_hash\":\"h\",\"result\":1,\"at_ms\":0}\n",
                )
                .unwrap();
            }
            let state = WorkflowTracker::default().start_run(
                run_id.into(),
                run_id.into(),
                "objective".into(),
                Vec::new(),
                Some(1_000),
                Some(rel),
            );
            restored.push(RestoredWorkflowRun {
                manifest: WorkflowRunManifest {
                    version: WORKFLOW_RUN_MANIFEST_VERSION,
                    state,
                    script_revision: 0,
                },
                script: "complete(1);".into(),
                args: serde_json::json!({}),
                effort: None,
            });
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_store, states) = WorkflowRunStore::from_restored(
            test_writer_for(Some(dir.path().to_path_buf())),
            tx,
            restored,
        );
        let tracker = WorkflowTracker::from_snapshot(states);
        assert_eq!(
            tracker.get("wf_v2").unwrap().status,
            WorkflowRunStatus::InfraPaused
        );
        let legacy = tracker.get("wf_legacy").unwrap();
        assert_eq!(legacy.status, WorkflowRunStatus::Interrupted);
        assert!(!legacy.status.is_resumable());
    }

    #[test]
    fn output_budget_manifest_is_interrupted_after_total_budget_upgrade() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let state = WorkflowTracker::default().start_run(
            "wf_legacy".into(),
            "demo".into(),
            "objective".into(),
            Vec::new(),
            Some(1_000),
            None,
        );
        let restored = RestoredWorkflowRun {
            manifest: WorkflowRunManifest {
                version: WORKFLOW_RUN_MANIFEST_VERSION - 1,
                state,
                script_revision: 0,
            },
            script: "complete(1);".into(),
            args: serde_json::json!({}),
            effort: None,
        };

        let (_store, states) = WorkflowRunStore::from_restored(None, tx, vec![restored]);
        let state = &states[0];
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::Interrupted
        );
        assert_eq!(state.agent_budget, None);
        assert!(state.agent_usage_incomplete);
        assert!(
            state
                .pause_message
                .as_deref()
                .is_some_and(|message| message.contains("predates agent-count accounting"))
        );
    }
}
