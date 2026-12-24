use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use sha2::Digest as _;

pub const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_JOURNAL_ENTRIES: usize = crate::MAX_HOST_CALLS as usize;

pub(crate) const HOST_ERROR_KEY: &str = "__fuigo_workflow_host_error";
/// Marks a host error that came before the dispatch (R-12(f)): the effect never went out.
pub(crate) const NOT_DISPATCHED_KEY: &str = "__fuigo_workflow_not_dispatched";
pub(crate) const HOST_TERMINAL_KEY: &str = "__fuigo_workflow_parallel_terminal";
pub(crate) const PENDING_AGENT: &str = "limited";

pub(crate) fn pending_agent(result: &serde_json::Value) -> bool {
    result.get(HOST_TERMINAL_KEY).and_then(|kind| kind.as_str()) == Some(PENDING_AGENT)
}

const V2_HEADER: &[u8] = b"{\"fuigo_workflow_journal_version\":2}\n";

/// Whether the journal file at `path` starts with the v2 header. A missing, empty or header-less file is legacy.
pub fn is_v2_file(path: &Path) -> bool {
    let mut head = [0u8; V2_HEADER.len()];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && head == V2_HEADER
}

fn effect_bearing(kind: &str) -> bool {
    matches!(kind, "spawn_agent" | "write_scratch_file")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DispatchIntent {
    seq: u64,
    kind: String,
    req_hash: String,
    operation_id: String,
    state: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JournalEntry {
    pub seq: u64,
    pub kind: String,
    pub req_hash: String,
    pub result: serde_json::Value,
    pub at_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error(
        "workflow operation {operation_id} has unknown outcome; explicit intervention required before any retry"
    )]
    UnknownOutcome { operation_id: String },
    #[error(
        "legacy workflow journal cannot safely continue beyond completed results; explicit migration/intervention required"
    )]
    LegacyBoundary,
    #[error("journal io: {0}")]
    Io(#[from] std::io::Error),
    #[error("journal parse at line {line}: {error}")]
    Parse { line: usize, error: String },
    #[error("journal restore rejected (limit {limit}): {reason}")]
    UnsafeRestore { limit: u64, reason: String },
    #[error(
        "journal full: appending seq {seq} would exceed the {limit}-byte cap \
         that restore enforces, which would strand the run unresumable"
    )]
    Full { seq: u64, limit: u64 },
    #[error("journal is not dense at entry {index}: expected sequence {expected}, found {actual}")]
    Sequence {
        index: usize,
        expected: u64,
        actual: u64,
    },
    #[error(
        "replay divergence at seq {seq} ({kind}): the script issued a different call than the \
         recorded run — the workflow script is nondeterministic or was edited mid-run"
    )]
    Divergence { seq: u64, kind: String },
}

/// What the resume path may do with an unmatched `spawn_agent` intent (design F1 §3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconcile {
    /// The acked evidence names this child and its session is on disk: continue it.
    Resume(String),
    /// The acked evidence has no entry for the seq, so the child never started: spawn it.
    Fresh,
    /// Nothing durable says what happened: explicit intervention, as before.
    Unknown,
}

#[derive(Debug, Default)]
pub struct Journal {
    entries: Vec<JournalEntry>,
    path: Option<PathBuf>,
    bytes: u64,
    last_line_start: Option<u64>,
    versioned: bool,
    restored: bool,
    dispatched: Vec<DispatchIntent>,
    /// Set only by the resume path, and only when no child of the run can still be live.
    reconciling: bool,
    /// seq -> the acked child id when its session is on disk (`None` when it is not). `None` for the
    /// whole map: a legacy run with no acked evidence.
    spawn_evidence: Option<std::collections::BTreeMap<u64, Option<String>>>,
    /// Seqs of the `NotDispatched` entries [`Journal::recover_escaped`] selected (R-24, R-40): they replay as "not
    /// recorded" so the job is spawned fresh, while the completed results around them stay.
    redispatch: std::collections::BTreeSet<u64>,
}

impl Journal {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            entries: Vec::new(),
            path,
            bytes: 0,
            last_line_start: None,
            versioned: false,
            restored: false,
            dispatched: Vec::new(),
            reconciling: false,
            spawn_evidence: None,
            redispatch: std::collections::BTreeSet::new(),
        }
    }

    /// Start the durable journal of a NEW run: write the v2 header (and the empty dispatch sidecar)
    /// now, at run creation, before the engine runs a single step.
    ///
    /// That header is the positive evidence that tells a run created by this version apart from a
    /// legacy one. Without it a run paused or stopped before its first journaled step left no file at
    /// all, which [`Journal::load`] cannot tell from a legacy run whose first effect went out unrecorded
    /// (legacy journals record only after the effect), so its resume failed with
    /// [`JournalError::LegacyBoundary`]. With it, such a resume loads a header-only v2 journal and
    /// starts the run afresh with nothing to replay. A missing, empty, or header-less file is still
    /// legacy: absence alone is never read as "fresh".
    ///
    /// Refuses when the journal or its dispatch sidecar already exists, so it can never put a header
    /// in front of someone's entries or adopt an older run's dispatch intents. Both files are created
    /// exclusively (`O_EXCL`), sidecar first, so an interrupted creation leaves no header and stays
    /// fail-closed legacy, and two creators of one path cannot both succeed.
    pub fn create(path: PathBuf) -> Result<Self, JournalError> {
        let sidecar = path.with_extension("dispatch-v2.jsonl");
        // Up-front check so a refusal leaves nothing behind; the exclusive creates below are what
        // make the refusal race-free.
        for existing in [&path, &sidecar] {
            match std::fs::symlink_metadata(existing) {
                Ok(_) => {
                    return Err(JournalError::Io(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("journal file already exists: {}", existing.display()),
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        create_new_file(&sidecar, b"")?;
        create_new_file(&path, V2_HEADER)?;
        Ok(Self {
            bytes: V2_HEADER.len() as u64,
            versioned: true,
            ..Self::new(Some(path))
        })
    }

    pub fn load(path: PathBuf) -> Result<Self, JournalError> {
        let content = match read_journal_bounded(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                return Err(JournalError::UnsafeRestore {
                    limit: MAX_JOURNAL_BYTES,
                    reason: error.to_string(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut entries = Vec::new();
        let versioned = content.starts_with(V2_HEADER);
        let dispatched = if versioned {
            load_dispatched(&path.with_extension("dispatch-v2.jsonl"))?
        } else {
            Vec::new()
        };
        let mut offset = if versioned { V2_HEADER.len() } else { 0 };
        let mut line_number = 0usize;
        let mut bytes = content.len() as u64;
        let mut last_line_start = None;
        while offset < content.len() {
            line_number += 1;
            let Some(relative_newline) = content[offset..].iter().position(|byte| *byte == b'\n')
            else {
                let tail = &content[offset..];
                if tail.iter().all(u8::is_ascii_whitespace) {
                    truncate_tail(&path, offset as u64)?;
                    bytes = offset as u64;
                    break;
                }
                match serde_json::from_slice::<JournalEntry>(tail) {
                    Ok(entry) => {
                        if entries.len() >= MAX_JOURNAL_ENTRIES {
                            return Err(JournalError::UnsafeRestore {
                                limit: MAX_JOURNAL_ENTRIES as u64,
                                reason: "too many journal entries".into(),
                            });
                        }
                        validate_sequence(&entries, &entry)?;
                        entries.push(entry);
                        last_line_start = Some(offset as u64);
                        terminate_line(&path)?;
                        bytes = bytes.saturating_add(1);
                    }
                    Err(error) => {
                        tracing::warn!(
                            line = line_number,
                            %error,
                            "truncating torn workflow journal tail"
                        );
                        truncate_tail(&path, offset as u64)?;
                        bytes = offset as u64;
                    }
                }
                break;
            };
            let end = offset + relative_newline;
            let line = &content[offset..end];
            let line_start = offset as u64;
            offset = end + 1;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let entry = serde_json::from_slice::<JournalEntry>(line).map_err(|error| {
                JournalError::Parse {
                    line: line_number,
                    error: error.to_string(),
                }
            })?;
            if entries.len() >= MAX_JOURNAL_ENTRIES {
                return Err(JournalError::UnsafeRestore {
                    limit: MAX_JOURNAL_ENTRIES as u64,
                    reason: "too many journal entries".into(),
                });
            }
            validate_sequence(&entries, &entry)?;
            entries.push(entry);
            last_line_start = Some(line_start);
        }
        Ok(Self {
            entries,
            path: Some(path),
            bytes,
            last_line_start,
            versioned,
            restored: true,
            dispatched,
            reconciling: false,
            spawn_evidence: None,
            redispatch: std::collections::BTreeSet::new(),
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn agent_reservation_count(&self) -> u64 {
        u64::try_from(
            self.entries
                .iter()
                .filter(|entry| {
                    entry.kind == "spawn_agent" && !self.redispatch.contains(&entry.seq)
                })
                .count(),
        )
        .unwrap_or(u64::MAX)
    }

    /// Resume path only, and only when the coordinator holds no live child of the run: lets an
    /// unmatched intent continue on durable evidence (design F1 §3.2). `spawn_evidence` maps each acked
    /// seq to its child id when that child's session is on disk; `None` is a legacy run.
    pub fn enable_reconcile(
        &mut self,
        spawn_evidence: Option<std::collections::BTreeMap<u64, Option<String>>>,
    ) {
        self.reconciling = true;
        self.spawn_evidence = spawn_evidence;
        for entry in &self.entries {
            if entry.kind == "spawn_agent" && pending_agent(&entry.result) {
                self.redispatch.insert(entry.seq);
            }
        }
    }

    pub fn reconcile(&self, seq: u64) -> Reconcile {
        if !self.reconciling {
            return Reconcile::Unknown;
        }
        match self
            .spawn_evidence
            .as_ref()
            .map(|evidence| evidence.get(&seq))
        {
            Some(None) => Reconcile::Fresh,
            Some(Some(Some(child))) => Reconcile::Resume(child.clone()),
            None | Some(Some(None)) => Reconcile::Unknown,
        }
    }

    /// Whether an unmatched intent may go out again: a non-effect call always; a scratch write (same hash, same
    /// full content) and a reconciled agent only on the resume path. A divergent hash never.
    fn may_redispatch(&self, intent: &DispatchIntent, kind: &str, req_hash: &str) -> bool {
        intent.kind == kind
            && intent.req_hash == req_hash
            && (!effect_bearing(kind)
                || match kind {
                    "write_scratch_file" => self.reconciling,
                    _ => self.reconcile(intent.seq) != Reconcile::Unknown,
                })
    }

    pub fn covers(&self, seq: u64) -> bool {
        usize::try_from(seq).is_ok_and(|index| index < self.entries.len())
            && !self.redispatch.contains(&seq)
    }

    pub fn replay(
        &self,
        seq: u64,
        kind: &str,
        req_hash: &str,
    ) -> Result<Option<serde_json::Value>, JournalError> {
        let Some(entry) = usize::try_from(seq)
            .ok()
            .and_then(|seq| self.entries.get(seq))
        else {
            if let Some(intent) = self.dispatched.iter().find(|intent| intent.seq == seq) {
                if self.may_redispatch(intent, kind, req_hash) {
                    return Ok(None);
                }
                return Err(JournalError::UnknownOutcome {
                    operation_id: intent.operation_id.clone(),
                });
            }
            return Ok(None);
        };
        if entry.seq != seq || entry.kind != kind || entry.req_hash != req_hash {
            return Err(JournalError::Divergence {
                seq,
                kind: kind.to_string(),
            });
        }
        if kind == "spawn_agent"
            && pending_agent(&entry.result)
            && !matches!(self.reconcile(seq), Reconcile::Resume(_))
        {
            return Err(JournalError::UnknownOutcome {
                operation_id: format!("{seq}:{kind}:{req_hash}"),
            });
        }
        if self.redispatch.contains(&seq) {
            return Ok(None);
        }
        Ok(Some(entry.result.clone()))
    }

    /// Persist the crash boundary before an effect can reach the host. Completed
    /// entries are the completion state; unmatched intents become Unknown on load.
    pub fn dispatch(&mut self, seq: u64, kind: &str, req_hash: &str) -> Result<(), JournalError> {
        self.initialize_recovery()?;
        let intent = DispatchIntent {
            seq,
            kind: kind.into(),
            req_hash: req_hash.into(),
            operation_id: format!("{seq}:{kind}:{req_hash}"),
            state: "dispatched".into(),
        };
        if let Some(existing) = self.dispatched.iter().find(|intent| intent.seq == seq) {
            if self.may_redispatch(existing, kind, req_hash) {
                return Ok(());
            }
            return Err(JournalError::UnknownOutcome {
                operation_id: existing.operation_id.clone(),
            });
        }
        if let Some(path) = &self.path {
            let sidecar = path.with_extension("dispatch-v2.jsonl");
            let mut line = serde_json::to_string(&intent)
                .map_err(|e| JournalError::Io(std::io::Error::other(e)))?;
            line.push('\n');
            let length = match std::fs::metadata(&sidecar) {
                Ok(meta) => meta.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e.into()),
            };
            if length.saturating_add(line.len() as u64) > MAX_JOURNAL_BYTES {
                return Err(JournalError::Full {
                    seq,
                    limit: MAX_JOURNAL_BYTES,
                });
            }
            append_line(&sidecar, &line)?;
        }
        self.dispatched.push(intent);
        Ok(())
    }

    pub(crate) fn initialize_recovery(&mut self) -> Result<(), JournalError> {
        if self.versioned {
            return Ok(());
        }
        if self.restored || self.bytes != 0 {
            return Err(JournalError::LegacyBoundary);
        }
        if let Some(path) = &self.path {
            append_line(&path.with_extension("dispatch-v2.jsonl"), "")?;
            append_line(path, std::str::from_utf8(V2_HEADER).expect("ASCII header"))?;
            self.bytes = V2_HEADER.len() as u64;
        }
        self.versioned = true;
        Ok(())
    }

    pub fn record(
        &mut self,
        seq: u64,
        kind: &str,
        req_hash: String,
        result: serde_json::Value,
    ) -> Result<(), JournalError> {
        if self.redispatch.contains(&seq) {
            return self.replace_redispatched(seq, kind, req_hash, result);
        }
        let entry = JournalEntry {
            seq,
            kind: kind.to_string(),
            req_hash,
            result,
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        };
        validate_sequence(&self.entries, &entry)?;
        let mut line = serde_json::to_string(&entry)
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        line.push('\n');
        if self.bytes.saturating_add(line.len() as u64) > MAX_JOURNAL_BYTES {
            return Err(JournalError::Full {
                seq,
                limit: MAX_JOURNAL_BYTES,
            });
        }
        if let Some(path) = &self.path {
            append_line(path, &line)?;
        }
        self.last_line_start = Some(self.bytes);
        self.bytes = self.bytes.saturating_add(line.len() as u64);
        self.entries.push(entry);
        Ok(())
    }

    /// Resume of a failure recorded before R-40, with no escaped range: only the trailing entry is pruned, and only
    /// when it is the host error the failure names (the 6a391cf6 behaviour).
    pub fn prune_trailing_host_error(
        &mut self,
        failure_detail: &str,
    ) -> Result<bool, JournalError> {
        self.prune_trailing_entry(Some(failure_detail))
    }

    /// R-40: resume of a failure whose record names `escaped`, the seqs of the host call that ended the run (a
    /// `parallel()` batch: all of its jobs). Run on every load, so a restart before the replacement recovers again.
    /// The marked `NotDispatched` entries in that range are spawned fresh (and stop counting as reservations), and a
    /// trailing host error in it is pruned. Once the run has journaled or dispatched an effect (an agent or a scratch
    /// write) past the range, that failure is history and nothing is recovered (R-43); an agent the host proved it
    /// never dispatched, and its intent, is not such an effect (R-44), unless its seq has an acked child in
    /// `acked`, which proves an attempt went out (R-53). Read-only calls past it (a
    /// catch handler's `budget()`) are dropped, entries and intents, so the resumed run re-issues whatever it calls
    /// there.
    pub fn recover_escaped(
        &mut self,
        escaped: std::ops::Range<u64>,
        acked: &std::collections::BTreeSet<u64>,
    ) -> Result<bool, JournalError> {
        self.redispatch.clear();
        let never_ran = |seq: u64| {
            usize::try_from(seq)
                .ok()
                .and_then(|index| self.entries.get(index))
                .is_some_and(|entry| entry.seq == seq && is_not_dispatched(entry))
                && !acked.contains(&seq)
        };
        if escaped.is_empty()
            || self.entries.iter().any(|entry| {
                entry.seq >= escaped.end
                    && effect_bearing(&entry.kind)
                    && (!is_not_dispatched(entry) || acked.contains(&entry.seq))
            })
            || self.dispatched.iter().any(|intent| {
                intent.seq >= escaped.end && effect_bearing(&intent.kind) && !never_ran(intent.seq)
            })
        {
            return Ok(false);
        }
        let kept = usize::try_from(escaped.end)
            .unwrap_or(usize::MAX)
            .min(self.entries.len());
        let redispatch: std::collections::BTreeSet<u64> = self.entries[..kept]
            .iter()
            .filter(|entry| escaped.contains(&entry.seq) && is_not_dispatched(entry))
            .map(|entry| entry.seq)
            .collect();
        let prune_tail = kept
            .checked_sub(1)
            .and_then(|last| self.entries.get(last))
            .is_some_and(|last| {
                escaped.contains(&last.seq) && !is_not_dispatched(last) && self.prunable(last)
            });
        if redispatch.is_empty() && !prune_tail {
            return Ok(false);
        }
        if self
            .dispatched
            .iter()
            .any(|intent| intent.seq >= escaped.end)
        {
            self.dispatched.retain(|intent| intent.seq < escaped.end);
            if let Some(path) = &self.path {
                let mut content = Vec::new();
                for intent in &self.dispatched {
                    serde_json::to_writer(&mut content, intent)
                        .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
                    content.push(b'\n');
                }
                replace_file(&path.with_extension("dispatch-v2.jsonl"), &content)?;
            }
        }
        if kept < self.entries.len() {
            let entries = self.entries[..kept].to_vec();
            self.rewrite_entries(entries, escaped.start)?;
        }
        self.redispatch = redispatch;
        if prune_tail {
            self.prune_trailing_entry(None)?;
        }
        Ok(true)
    }

    /// Replace a pruned `NotDispatched` entry with the fresh job's result. The entries after it stay, so the
    /// file is rewritten whole and swapped in atomically.
    fn replace_redispatched(
        &mut self,
        seq: u64,
        kind: &str,
        req_hash: String,
        result: serde_json::Value,
    ) -> Result<(), JournalError> {
        let mut entries = self.entries.clone();
        let Some(slot) = usize::try_from(seq)
            .ok()
            .and_then(|index| entries.get_mut(index))
            .filter(|slot| slot.kind == kind)
        else {
            return Err(JournalError::Divergence {
                seq,
                kind: kind.to_string(),
            });
        };
        slot.req_hash = req_hash;
        slot.result = result;
        slot.at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.rewrite_entries(entries, seq)?;
        self.redispatch.remove(&seq);
        Ok(())
    }

    /// Swap `entries` in as the whole journal file, atomically. `seq` names the change in a `Full` error.
    fn rewrite_entries(
        &mut self,
        entries: Vec<JournalEntry>,
        seq: u64,
    ) -> Result<(), JournalError> {
        let mut content = if self.versioned {
            V2_HEADER.to_vec()
        } else {
            Vec::new()
        };
        let mut last_line_start = None;
        for entry in &entries {
            last_line_start = Some(content.len() as u64);
            serde_json::to_writer(&mut content, entry)
                .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
            content.push(b'\n');
        }
        let bytes = content.len() as u64;
        if bytes > MAX_JOURNAL_BYTES {
            return Err(JournalError::Full {
                seq,
                limit: MAX_JOURNAL_BYTES,
            });
        }
        if let Some(path) = &self.path {
            replace_file(path, &content)?;
        }
        self.entries = entries;
        self.bytes = bytes;
        self.last_line_start = last_line_start;
        Ok(())
    }

    /// Whether [`Self::prune_trailing_entry`] may remove `last`: a host error, and not a completion of an effect
    /// that went out.
    fn prunable(&self, last: &JournalEntry) -> bool {
        // A host failure may follow a partial effect. Never remove its durable
        // completion and silently redispatch an effect-bearing operation, unless the
        // host proved it failed before the dispatch (R-12(f)).
        !(effect_bearing(&last.kind)
            && self.dispatched.iter().any(|intent| intent.seq == last.seq)
            && last.result.get(NOT_DISPATCHED_KEY) != Some(&serde_json::Value::Bool(true)))
            && last
                .result
                .get(HOST_ERROR_KEY)
                .and_then(|v| v.as_str())
                .is_some_and(|message| !message.is_empty())
    }

    /// `failure_detail`: the legacy check that the failure names this entry's error; `None` when the escaped range
    /// already says so.
    fn prune_trailing_entry(&mut self, failure_detail: Option<&str>) -> Result<bool, JournalError> {
        let Some(last) = self.entries.last() else {
            return Ok(false);
        };
        if !self.prunable(last) {
            return Ok(false);
        }
        let message = last
            .result
            .get(HOST_ERROR_KEY)
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if failure_detail.is_some_and(|detail| !detail.contains(message)) {
            return Ok(false);
        }
        let Some(new_len) = self.last_line_start else {
            return Err(JournalError::Io(std::io::Error::other(
                "journal cannot locate the trailing entry's byte offset",
            )));
        };
        if let Some(path) = &self.path {
            truncate_tail(path, new_len)?;
        }
        self.entries.pop();
        self.bytes = new_len;
        self.last_line_start = None;
        Ok(true)
    }
}

/// An agent the host proved it never dispatched (R-12(f)).
fn is_not_dispatched(entry: &JournalEntry) -> bool {
    entry.kind == "spawn_agent"
        && entry.result.get(NOT_DISPATCHED_KEY) == Some(&serde_json::Value::Bool(true))
}

fn read_journal_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("journal is not a regular file: {}", path.display()),
        ));
    }
    if metadata.len() > MAX_JOURNAL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("journal exceeds {MAX_JOURNAL_BYTES} bytes"),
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
    if !opened.is_file() || opened.len() > MAX_JOURNAL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "journal changed during open",
        ));
    }
    let mut content = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_JOURNAL_BYTES.saturating_add(1))
        .read_to_end(&mut content)?;
    if content.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("journal exceeds {MAX_JOURNAL_BYTES} bytes"),
        ));
    }
    Ok(content)
}

fn validate_sequence(entries: &[JournalEntry], entry: &JournalEntry) -> Result<(), JournalError> {
    let expected = entries.len() as u64;
    if entry.seq != expected {
        return Err(JournalError::Sequence {
            index: entries.len(),
            expected,
            actual: entry.seq,
        });
    }
    Ok(())
}

/// Intents are synced before dispatch, so an unterminated tail that does not parse never reached the host.
fn load_dispatched(sidecar: &Path) -> Result<Vec<DispatchIntent>, JournalError> {
    let content = read_journal_bounded(sidecar)?;
    let mut intents = Vec::new();
    let mut offset = 0u64;
    for fragment in content.split_inclusive(|byte| *byte == b'\n') {
        let line = fragment.strip_suffix(b"\n");
        let terminated = line.is_some();
        let line = line.unwrap_or(fragment);
        if !line.is_empty() {
            match serde_json::from_slice::<DispatchIntent>(line) {
                Ok(intent) => {
                    intents.push(intent);
                    if !terminated {
                        terminate_line(sidecar)?;
                    }
                }
                Err(error) if !terminated => {
                    tracing::warn!(%error, "truncating torn workflow dispatch journal tail");
                    truncate_tail(sidecar, offset)?;
                }
                Err(error) => {
                    return Err(JournalError::Parse {
                        line: 0,
                        error: format!("dispatch journal: {error}"),
                    });
                }
            }
        }
        offset += fragment.len() as u64;
    }
    Ok(intents)
}

fn truncate_tail(path: &Path, len: u64) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_data()
}

fn terminate_line(path: &Path) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(b"\n")?;
    file.sync_data()
}

/// Create the journal's folder owner-only on Unix (P150, D6/S14): the journal holds tool results from the session.
fn create_parent_owner_only(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(parent)
}

/// Options that create a journal file 0600 on Unix (P150, D6/S14).
fn owner_only(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

/// Tighten a journal file an older version left looser (Unix). Best effort: a filesystem without modes must not stop
/// the run.
fn tighten_owner_only(file: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o777 != 0o600)
        {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
}

fn create_new_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    create_parent_owner_only(path)?;
    let mut file =
        owner_only(std::fs::OpenOptions::new().write(true).create_new(true)).open(path)?;
    file.write_all(content)?;
    file.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Atomically replace the file at `path` with `content`: temp file, fsync, rename, directory fsync.
fn replace_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("rewrite.tmp");
    match std::fs::remove_file(&tmp) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    create_new_file(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    create_parent_owner_only(path)?;
    let mut file = owner_only(std::fs::OpenOptions::new().create(true).append(true)).open(path)?;
    tighten_owner_only(&file);
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn canonical_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.clone(), canonical_json(v)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical_json).collect())
        }
        other => other.clone(),
    }
}

pub fn request_hash(kind: &str, payload: &serde_json::Value) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update([0u8]);
    hasher.update(canonical_json(payload).to_string().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_dispatch_unknown_completed_replay_and_rollback_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal.dispatch(0, "spawn_agent", "hash").unwrap();
        let mut restored = Journal::load(path.clone()).unwrap();
        assert!(matches!(
            restored.replay(0, "spawn_agent", "hash"),
            Err(JournalError::UnknownOutcome { .. })
        ));
        assert!(matches!(
            restored.dispatch(0, "spawn_agent", "hash"),
            Err(JournalError::UnknownOutcome { .. })
        ));
        restored
            .record(0, "spawn_agent", "hash".into(), serde_json::json!("done"))
            .unwrap();
        assert_eq!(
            Journal::load(path.clone())
                .unwrap()
                .replay(0, "spawn_agent", "hash")
                .unwrap(),
            Some(serde_json::json!("done"))
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            serde_json::from_str::<JournalEntry>(content.lines().next().unwrap()).is_err(),
            "old readers must reject v2"
        );
        std::fs::remove_file(path.with_extension("dispatch-v2.jsonl")).unwrap();
        assert!(
            Journal::load(path).is_err(),
            "missing recovery metadata must fail closed"
        );
    }

    /// F1 §3.2: on the resume path an unmatched intent continues only on acked evidence. A child whose
    /// session is on disk resumes, a seq the acked map lacks never started, anything else stays Unknown, and a
    /// divergent hash (an edited script) still refuses.
    #[test]
    fn reconcile_resumes_or_spawns_fresh_only_on_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::create(path.clone()).unwrap();
        for seq in 0..4 {
            journal.dispatch(seq, "spawn_agent", "h").unwrap();
        }
        journal.dispatch(4, "write_scratch_file", "w").unwrap();
        drop(journal);

        let mut restored = Journal::load(path.clone()).unwrap();
        assert_eq!(
            restored.reconcile(0),
            Reconcile::Unknown,
            "off until enabled"
        );
        restored.enable_reconcile(Some(std::collections::BTreeMap::from([
            (0, Some("child-0".to_string())),
            (1, None),
        ])));
        assert_eq!(restored.reconcile(0), Reconcile::Resume("child-0".into()));
        assert_eq!(
            restored.reconcile(1),
            Reconcile::Unknown,
            "no session on disk"
        );
        assert_eq!(
            restored.reconcile(2),
            Reconcile::Fresh,
            "absent from the acked map"
        );
        assert_eq!(restored.replay(0, "spawn_agent", "h").unwrap(), None);
        assert!(matches!(
            restored.replay(1, "spawn_agent", "h"),
            Err(JournalError::UnknownOutcome { .. })
        ));
        assert_eq!(restored.replay(2, "spawn_agent", "h").unwrap(), None);
        assert!(
            matches!(
                restored.replay(3, "spawn_agent", "edited"),
                Err(JournalError::UnknownOutcome { .. })
            ),
            "a divergent hash still refuses"
        );
        assert_eq!(restored.replay(4, "write_scratch_file", "w").unwrap(), None);
        restored.dispatch(0, "spawn_agent", "h").unwrap();
        restored.dispatch(2, "spawn_agent", "h").unwrap();
        restored.dispatch(4, "write_scratch_file", "w").unwrap();
        let sidecar = std::fs::read_to_string(path.with_extension("dispatch-v2.jsonl")).unwrap();
        assert_eq!(
            sidecar.lines().count(),
            5,
            "a re-dispatch appends no second intent"
        );
        restored
            .record(0, "spawn_agent", "h".into(), serde_json::json!("done"))
            .unwrap();

        let mut legacy = Journal::load(path).unwrap();
        legacy.enable_reconcile(None);
        assert_eq!(
            legacy.reconcile(2),
            Reconcile::Unknown,
            "a legacy run has no evidence"
        );
        assert!(matches!(
            legacy.replay(2, "spawn_agent", "h"),
            Err(JournalError::UnknownOutcome { .. })
        ));
    }

    /// P45: a run paused or stopped before its first journaled step resumes as a fresh start. The
    /// header written at creation is what makes the reload v2; nothing is replayed.
    #[test]
    fn created_journal_with_no_step_reloads_as_v2_and_dispatches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("workflows")
            .join("wf_x")
            .join("journal.jsonl");
        let created = Journal::create(path.clone()).unwrap();
        assert!(created.is_empty());
        drop(created);
        assert_eq!(std::fs::read(&path).unwrap(), V2_HEADER);
        assert_eq!(
            std::fs::read(path.with_extension("dispatch-v2.jsonl")).unwrap(),
            b""
        );

        let mut restored = Journal::load(path.clone()).unwrap();
        assert!(restored.is_empty());
        assert_eq!(restored.replay(0, "spawn_agent", "hash").unwrap(), None);
        restored.dispatch(0, "spawn_agent", "hash").unwrap();
        restored
            .record(0, "spawn_agent", "hash".into(), serde_json::json!("done"))
            .unwrap();
        let content = std::fs::read(&path).unwrap();
        assert!(content.starts_with(V2_HEADER));
        assert_eq!(
            content[V2_HEADER.len()..]
                .iter()
                .filter(|b| **b == b'\n')
                .count(),
            1,
            "resume appends after the one header; it must not write a second"
        );
        assert_eq!(
            Journal::load(path)
                .unwrap()
                .replay(0, "spawn_agent", "hash")
                .unwrap(),
            Some(serde_json::json!("done"))
        );
    }

    /// P150 (D6/S14, Astra r3): the workflow journal and its dispatch sidecar hold tool results from the session, so
    /// they are owner-only on Unix, and a journal an older version left 0644 is tightened on the next append.
    #[cfg(unix)]
    #[test]
    fn p150_journal_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("workflows")
            .join("wf_x")
            .join("journal.jsonl");
        let sidecar = path.with_extension("dispatch-v2.jsonl");
        drop(Journal::create(path.clone()).unwrap());
        assert_eq!(mode(&path), 0o600, "new journal");
        assert_eq!(mode(&sidecar), 0o600, "new sidecar");
        assert_eq!(mode(path.parent().unwrap()) & 0o077, 0, "journal folder");
        for p in [&path, &sidecar] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut restored = Journal::load(path.clone()).unwrap();
        restored.dispatch(0, "spawn_agent", "hash").unwrap();
        restored
            .record(0, "spawn_agent", "hash".into(), serde_json::json!("done"))
            .unwrap();
        assert_eq!(mode(&path), 0o600, "appended journal is tightened");
        assert_eq!(mode(&sidecar), 0o600, "appended sidecar is tightened");
    }

    #[test]
    fn create_refuses_an_existing_journal_or_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let legacy =
            "{\"seq\":0,\"kind\":\"log\",\"req_hash\":\"x\",\"result\":null,\"at_ms\":1}\n";
        std::fs::write(&path, legacy).unwrap();
        assert!(matches!(
            Journal::create(path.clone()),
            Err(JournalError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        assert!(!path.with_extension("dispatch-v2.jsonl").exists());

        // An older run's dispatch intents must never be adopted by a "fresh" journal.
        let other = dir.path().join("other.jsonl");
        let sidecar = other.with_extension("dispatch-v2.jsonl");
        let intent = "{\"seq\":0,\"kind\":\"spawn_agent\",\"req_hash\":\"h\",\"operation_id\":\"0:spawn_agent:h\",\"state\":\"dispatched\"}\n";
        std::fs::write(&sidecar, intent).unwrap();
        assert!(matches!(
            Journal::create(other.clone()),
            Err(JournalError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert!(!other.exists(), "a refused create must not write a header");
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), intent);

        // The second of two creators of one path fails; the first's header stays single.
        let raced = dir.path().join("raced.jsonl");
        Journal::create(raced.clone()).unwrap();
        assert!(Journal::create(raced.clone()).is_err());
        assert_eq!(std::fs::read(&raced).unwrap(), V2_HEADER);
    }

    /// P45: only the header is evidence of v2. A missing file, an empty file, and a torn header are
    /// all still legacy on load and fail closed at the first boundary.
    #[test]
    fn journal_without_a_v2_header_is_still_a_legacy_boundary() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("missing.jsonl");
        let mut journal = Journal::load(missing.clone()).unwrap();
        assert!(matches!(
            journal.dispatch(0, "spawn_agent", "hash"),
            Err(JournalError::LegacyBoundary)
        ));
        assert!(
            !missing.exists(),
            "a refused boundary must not write a header"
        );

        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, b"").unwrap();
        let mut journal = Journal::load(empty.clone()).unwrap();
        // The engine runs this before every record and dispatch (`Ctx::record`, `dispatch`).
        assert!(matches!(
            journal.initialize_recovery(),
            Err(JournalError::LegacyBoundary)
        ));
        assert_eq!(std::fs::read(&empty).unwrap(), b"");

        let torn = dir.path().join("torn.jsonl");
        std::fs::write(&torn, &V2_HEADER[..V2_HEADER.len() - 5]).unwrap();
        let mut journal = Journal::load(torn).unwrap();
        assert!(matches!(
            journal.dispatch(0, "spawn_agent", "hash"),
            Err(JournalError::LegacyBoundary)
        ));
    }

    #[test]
    fn legacy_completed_replays_but_cannot_cross_unprotected_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal
            .record(0, "spawn_agent", "hash".into(), serde_json::json!("done"))
            .unwrap();
        let mut restored = Journal::load(path).unwrap();
        assert!(restored.replay(0, "spawn_agent", "hash").unwrap().is_some());
        assert!(matches!(
            restored.dispatch(1, "spawn_agent", "next"),
            Err(JournalError::LegacyBoundary)
        ));
    }

    #[test]
    fn process_exit_after_effect_preserves_unknown_dispatch() {
        const CHILD_DIR: &str = "FUIGO_T08_CRASH_FIXTURE_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            let mut journal = Journal::new(Some(dir.join("journal.jsonl")));
            journal.dispatch(0, "spawn_agent", "crash-hash").unwrap();
            append_line(&dir.join("effect.txt"), "effect\n").unwrap();
            std::process::exit(77);
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "journal::tests::process_exit_after_effect_preserves_unknown_dispatch",
                "--nocapture",
            ])
            .env(CHILD_DIR, dir.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77));
        let journal = Journal::load(dir.path().join("journal.jsonl")).unwrap();
        assert!(matches!(
            journal.replay(0, "spawn_agent", "crash-hash"),
            Err(JournalError::UnknownOutcome { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("effect.txt")).unwrap(),
            "effect\n"
        );
    }

    #[test]
    fn record_and_replay_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        let hash = request_hash("spawn_agent", &serde_json::json!({"prompt": "hi"}));
        journal
            .record(
                0,
                "spawn_agent",
                hash.clone(),
                serde_json::json!({"ok": true}),
            )
            .unwrap();

        let loaded = Journal::load(path).unwrap();
        assert_eq!(loaded.len(), 1);
        let replayed = loaded.replay(0, "spawn_agent", &hash).unwrap();
        assert_eq!(replayed, Some(serde_json::json!({"ok": true})));
        assert!(loaded.replay(1, "spawn_agent", &hash).unwrap().is_none());
    }

    #[test]
    fn divergence_on_hash_mismatch() {
        let mut journal = Journal::new(None);
        journal
            .record(0, "spawn_agent", "aaaa".into(), serde_json::json!(1))
            .unwrap();
        assert!(matches!(
            journal.replay(0, "spawn_agent", "bbbb"),
            Err(JournalError::Divergence { seq: 0, .. })
        ));
        assert!(matches!(
            journal.replay(0, "budget", "aaaa"),
            Err(JournalError::Divergence { seq: 0, .. })
        ));
    }

    #[test]
    fn torn_tail_is_truncated_before_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let first = "{\"seq\":0,\"kind\":\"log\",\"req_hash\":\"x\",\"result\":null,\"at_ms\":1}\n";
        std::fs::write(&path, format!("{first}{{\"seq\":1,\"kind")).unwrap();

        let mut journal = Journal::load(path.clone()).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        journal
            .record(1, "log", "y".into(), serde_json::Value::Null)
            .unwrap();

        assert_eq!(Journal::load(path).unwrap().len(), 2);
    }

    #[test]
    fn valid_unterminated_tail_is_kept_and_terminated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let line = "{\"seq\":0,\"kind\":\"log\",\"req_hash\":\"x\",\"result\":null,\"at_ms\":1}";
        std::fs::write(&path, line).unwrap();

        assert_eq!(Journal::load(path.clone()).unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{line}\n"));
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlink_journal() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.jsonl");
        let linked = dir.path().join("journal.jsonl");
        std::fs::write(&target, "").unwrap();
        symlink(&target, &linked).unwrap();
        assert!(matches!(
            Journal::load(linked),
            Err(JournalError::UnsafeRestore { .. })
        ));
    }

    #[test]
    fn load_rejects_oversize_journal_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_JOURNAL_BYTES + 1).unwrap();
        assert!(matches!(
            Journal::load(path),
            Err(JournalError::UnsafeRestore { .. })
        ));
    }

    #[test]
    fn record_refuses_to_grow_past_the_restore_cap() {
        let mut journal = Journal::new(None);
        let big = "x".repeat(MAX_JOURNAL_BYTES as usize + 1);
        let hash = request_hash("spawn_agent", &serde_json::json!({}));
        let err = journal
            .record(0, "spawn_agent", hash.clone(), serde_json::json!(big))
            .unwrap_err();
        assert!(matches!(err, JournalError::Full { seq: 0, .. }), "{err}");
        journal
            .record(0, "spawn_agent", hash, serde_json::json!({"ok": true}))
            .unwrap();
        assert_eq!(journal.len(), 1);
    }

    #[test]
    fn torn_dispatch_tail_is_truncated_before_the_next_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let sidecar = path.with_extension("dispatch-v2.jsonl");
        Journal::create(path.clone())
            .unwrap()
            .dispatch(0, "log", "x")
            .unwrap();
        let first = std::fs::read_to_string(&sidecar).unwrap();
        std::fs::write(&sidecar, format!("{first}{{\"seq\":1,\"ki")).unwrap();

        let mut journal = Journal::load(path.clone()).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), first);
        journal.dispatch(1, "log", "y").unwrap();
        Journal::load(path).unwrap();
    }

    #[test]
    fn valid_unterminated_dispatch_tail_is_kept_and_terminated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let sidecar = path.with_extension("dispatch-v2.jsonl");
        Journal::create(path.clone())
            .unwrap()
            .dispatch(0, "log", "x")
            .unwrap();
        let first = std::fs::read_to_string(&sidecar).unwrap();
        std::fs::write(&sidecar, first.trim_end()).unwrap();

        let journal = Journal::load(path).unwrap();
        assert_eq!(journal.dispatched.len(), 1);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), first);
    }

    #[test]
    fn malformed_complete_dispatch_line_is_still_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let sidecar = path.with_extension("dispatch-v2.jsonl");
        Journal::create(path.clone())
            .unwrap()
            .dispatch(0, "log", "x")
            .unwrap();
        let first = std::fs::read_to_string(&sidecar).unwrap();
        std::fs::write(&sidecar, format!("not-json\n{first}")).unwrap();
        assert!(matches!(
            Journal::load(path),
            Err(JournalError::Parse { .. })
        ));
    }

    #[test]
    fn complete_malformed_line_is_not_treated_as_torn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        std::fs::write(&path, b"not-json\n").unwrap();
        assert!(matches!(
            Journal::load(path),
            Err(JournalError::Parse { .. })
        ));
    }

    #[test]
    fn load_and_record_require_dense_sequences() {
        let mut journal = Journal::new(None);
        assert!(matches!(
            journal.record(1, "log", "x".into(), serde_json::Value::Null),
            Err(JournalError::Sequence {
                expected: 0,
                actual: 1,
                ..
            })
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        std::fs::write(
            &path,
            "{\"seq\":1,\"kind\":\"log\",\"req_hash\":\"x\",\"result\":null,\"at_ms\":1}\n",
        )
        .unwrap();
        assert!(matches!(
            Journal::load(path),
            Err(JournalError::Sequence {
                expected: 0,
                actual: 1,
                ..
            })
        ));
    }

    #[test]
    fn persistence_error_does_not_advance_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::new(Some(dir.path().join("journal.jsonl")));
        std::fs::create_dir(dir.path().join("journal.jsonl")).unwrap();
        assert!(matches!(
            journal.record(0, "log", "x".into(), serde_json::Value::Null),
            Err(JournalError::Io(_))
        ));
        assert!(journal.is_empty());
    }

    #[test]
    fn prune_removes_trailing_host_error_sentinel_and_truncates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal
            .record(
                0,
                "spawn_agent",
                "aaaa".into(),
                serde_json::json!({"ok": true}),
            )
            .unwrap();
        journal
            .record(
                1,
                "write_scratch_file",
                "bbbb".into(),
                serde_json::json!({ HOST_ERROR_KEY: "scratch byte quota exceeded" }),
            )
            .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before.lines().count(), 2);

        let mut loaded = Journal::load(path.clone()).unwrap();
        assert!(
            loaded
                .prune_trailing_host_error("Runtime error: scratch byte quota exceeded")
                .unwrap()
        );
        assert_eq!(loaded.len(), 1);

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after.lines().count(), 1);
        assert!(!after.contains(HOST_ERROR_KEY));
        assert!(before.starts_with(&after), "prune must only truncate");

        loaded
            .record(
                1,
                "write_scratch_file",
                "bbbb".into(),
                serde_json::json!("ok"),
            )
            .unwrap();
        let reloaded = Journal::load(path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(
            reloaded.replay(1, "write_scratch_file", "bbbb").unwrap(),
            Some(serde_json::json!("ok"))
        );
    }

    #[test]
    fn prune_after_in_memory_record_truncates_and_allows_reappend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal
            .record(
                0,
                "read_scratch_file",
                "cccc".into(),
                serde_json::json!({ HOST_ERROR_KEY: "boom" }),
            )
            .unwrap();
        assert!(journal.prune_trailing_host_error("boom").unwrap());
        assert!(journal.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        journal
            .record(
                0,
                "read_scratch_file",
                "cccc".into(),
                serde_json::json!("live"),
            )
            .unwrap();
        assert_eq!(Journal::load(path).unwrap().len(), 1);
    }

    #[test]
    fn prune_is_a_noop_when_last_entry_is_a_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal
            .record(
                0,
                "spawn_agent",
                "aaaa".into(),
                serde_json::json!({ HOST_ERROR_KEY: "caught mid-journal error" }),
            )
            .unwrap();
        journal
            .record(
                1,
                "spawn_agent",
                "bbbb".into(),
                serde_json::json!({"ok": true}),
            )
            .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(
            !journal
                .prune_trailing_host_error("caught mid-journal error")
                .unwrap()
        );
        assert_eq!(journal.len(), 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn prune_is_a_noop_when_trailing_sentinel_was_caught_and_run_died_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::new(Some(path.clone()));
        journal
            .record(
                0,
                "read_scratch_file",
                "aaaa".into(),
                serde_json::json!({ HOST_ERROR_KEY: "scratch file not found: data.txt" }),
            )
            .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(
            !journal
                .prune_trailing_host_error("Runtime error: array index out of bounds (line 9)")
                .unwrap(),
            "a caught trailing sentinel must keep replaying when the run failed elsewhere"
        );
        assert_eq!(journal.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    /// R-53 (Fable R7 H1, second guard): a marked entry past the range whose seq has an acked child did go out (an
    /// earlier attempt of that call dispatched), so it blocks recovery like any other effect.
    #[test]
    fn recover_escaped_is_blocked_by_a_marked_entry_with_an_acked_child() {
        let marked = serde_json::json!({ HOST_ERROR_KEY: "boom", NOT_DISPATCHED_KEY: true });
        let mut journal = Journal::new(None);
        for seq in [0, 1] {
            journal
                .dispatch(seq, "spawn_agent", &format!("h{seq}"))
                .unwrap();
            journal
                .record(seq, "spawn_agent", format!("h{seq}"), marked.clone())
                .unwrap();
        }
        assert!(
            !journal
                .recover_escaped(0..1, &std::collections::BTreeSet::from([1]))
                .unwrap(),
            "seq 1 has an acked child"
        );
        assert!(journal.covers(0) && journal.covers(1));
        assert!(
            journal.recover_escaped(0..1, &Default::default()).unwrap(),
            "no acked child: seq 1 never ran (R-44(b))"
        );
    }

    /// R-40: only marked entries inside the escaped range are selected, and once the run journaled past the range
    /// the failure is history: nothing is selected and the reservation count is whole again.
    #[test]
    fn recover_escaped_selects_only_marked_entries_in_range_until_the_run_moves_past_it() {
        let not_dispatched =
            serde_json::json!({ HOST_ERROR_KEY: "boom", NOT_DISPATCHED_KEY: true });
        let mut journal = Journal::new(None);
        for (seq, result) in [
            (0, not_dispatched.clone()),
            (1, serde_json::json!({"ok": true})),
            (2, not_dispatched.clone()),
            (3, serde_json::json!({"ok": true})),
        ] {
            journal
                .record(seq, "spawn_agent", format!("h{seq}"), result)
                .unwrap();
        }
        assert!(journal.recover_escaped(2..4, &Default::default()).unwrap());
        assert!(journal.covers(0) && journal.covers(1) && !journal.covers(2));
        assert_eq!(journal.agent_reservation_count(), 3);
        assert!(
            !journal.recover_escaped(1..2, &Default::default()).unwrap(),
            "no marked entry in range"
        );
        assert!(journal.covers(2));
        assert!(
            !journal.recover_escaped(0..1, &Default::default()).unwrap(),
            "the run moved past seq 0"
        );
        assert_eq!(journal.agent_reservation_count(), 4);
    }

    /// R-43 (Fable R5 M2): the guard's intent arm. An agent intent past the range means the run dispatched past the
    /// failure, so nothing is recovered.
    #[test]
    fn recover_escaped_is_blocked_by_an_agent_intent_past_the_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(dir.path().join("journal.jsonl")).unwrap();
        journal.dispatch(0, "spawn_agent", "h0").unwrap();
        journal
            .record(
                0,
                "spawn_agent",
                "h0".into(),
                serde_json::json!({ HOST_ERROR_KEY: "boom", NOT_DISPATCHED_KEY: true }),
            )
            .unwrap();
        journal.dispatch(1, "spawn_agent", "h1").unwrap();
        assert!(!journal.recover_escaped(0..1, &Default::default()).unwrap());
        assert!(journal.covers(0));
    }

    /// R-43: read-only calls past the range (a catch handler's `budget()`, one still in flight) do not block recovery.
    /// They are dropped, entries and intents, durably, so the resumed run's next call at that seq does not diverge.
    #[test]
    fn recover_escaped_drops_read_only_calls_past_the_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut journal = Journal::create(path.clone()).unwrap();
        journal.dispatch(0, "spawn_agent", "h0").unwrap();
        journal
            .record(
                0,
                "spawn_agent",
                "h0".into(),
                serde_json::json!({ HOST_ERROR_KEY: "boom", NOT_DISPATCHED_KEY: true }),
            )
            .unwrap();
        journal.dispatch(1, "budget", "hb").unwrap();
        journal
            .record(1, "budget", "hb".into(), serde_json::json!({"spent": 0}))
            .unwrap();
        journal.dispatch(2, "budget", "hb").unwrap();
        assert!(journal.recover_escaped(0..1, &Default::default()).unwrap());
        assert_eq!(journal.len(), 1);
        assert!(!journal.covers(0));
        for mut journal in [journal, Journal::load(path.clone()).unwrap()] {
            assert_eq!(journal.len(), 1);
            assert!(
                journal.recover_escaped(0..1, &Default::default()).unwrap(),
                "recomputed on load"
            );
            assert!(!journal.covers(0));
            for seq in [1, 2] {
                assert_eq!(
                    journal
                        .replay(seq, "spawn_agent", &format!("other{seq}"))
                        .unwrap(),
                    None
                );
            }
        }
    }

    #[test]
    fn prune_is_a_noop_on_empty_journal() {
        let mut journal = Journal::new(None);
        assert!(!journal.prune_trailing_host_error("boom").unwrap());

        let dir = tempfile::tempdir().unwrap();
        let mut loaded = Journal::load(dir.path().join("missing.jsonl")).unwrap();
        assert!(!loaded.prune_trailing_host_error("boom").unwrap());
    }

    #[test]
    fn request_hash_is_stable() {
        let a = request_hash("k", &serde_json::json!({"b": 2, "a": 1}));
        let b = request_hash("k", &serde_json::json!({"a": 1, "b": 2}));
        assert_eq!(a, b, "map key order must not affect the hash");
    }
}
