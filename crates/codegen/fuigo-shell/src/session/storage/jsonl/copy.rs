//! Session fork/copy for the JSONL adapter.
//!
//! The `updates.jsonl` transcript is unbounded, so the copy streams it line by line.
//! Peak memory tracks a single capped line, plus one small per-line record when a prompt cut is requested.
//! Chat history stays materialized: its transforms need random access and the compacted history is bounded by the context window.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use agent_client_protocol as acp;

use crate::extensions::notification::CompactionCheckpointFile;
use crate::sampling::{
    ContentPart, ConversationItem, conversation_truncate_for_prompt, fork_filter_chat,
    transform_conversation_cwd,
};
use crate::session::image_describe::session_assets_dir;
use crate::session::info::Info;
use crate::session::persistence::{CHAT_FORMAT_VERSION, Summary};
use crate::session::plan_mode::{PLAN_MARKDOWN_FILE, PlanModeTracker};
use crate::session::storage::jsonl::{JsonlStorageAdapter, transform_session_id_in_update};
use crate::session::storage::{
    BeneathRefusal, CopySessionOptions, CopySessionResult, RewindStep, SessionUpdate,
    SessionUpdateEnvelope, filter_rewind_by, open_beneath_nofollow, rewind_step_for_line,
    truncate_for_prompt_by,
};
use crate::tools::todo::{TodoState, todo_item_from_plan_entry};
use fuigo_tools::persistence::RESOURCES_STATE_FILE;
use fuigo_tools::types::SessionMode;
use fuigo_tools::types::resources::{Resources, State};

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;

#[cfg(test)]
thread_local! {
    /// Test seam: runs once on the copying thread right after the source's chat history was read, before the witness
    /// recovery and the transcript staging, so a test can interleave a source write there (r8 #1).
    static AFTER_SOURCE_CHAT_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Test seam: runs on the copying thread right after the snapshot released its locks, before it reads the chat history.
    static AFTER_SNAPSHOT_LOCKS_RELEASED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_source_chat_read() {
    if let Some(hook) = AFTER_SOURCE_CHAT_READ.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

fn is_orchestration_projection_update(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::Fuigo(notification)
            if matches!(
                &notification.update,
                crate::extensions::notification::SessionUpdate::WorkflowUpdated { .. }
                    | crate::extensions::notification::SessionUpdate::GoalUpdated { .. }
            )
    )
}

/// Updates written plus the `compaction_checkpoints/{uuid}.json` files the surviving records reference, collected in the same pass.
#[derive(Default)]
struct CopiedUpdates {
    count: usize,
    checkpoint_files: BTreeSet<String>,
    first_excluded_at: Option<u64>,
    last_plan: Option<acp::Plan>,
    plan_mode_active: bool,
}

/// Anything past this cap is corruption (e.g. a tail that lost its newlines) and is discarded without being buffered.
/// Discarded lines consume no index in either pass, unlike torn lines, which classify as [`RewindStep::Other`] and end a user run.
pub(super) const MAX_JSONL_LINE_BYTES: usize = 64 * 1024 * 1024;

/// [`for_each_jsonl_line_capped`] with the production cap.
fn for_each_jsonl_line<R: BufRead>(
    reader: R,
    f: impl FnMut(usize, &[u8]) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    for_each_jsonl_line_capped(reader, MAX_JSONL_LINE_BYTES, false, f)
}

/// Invoke `f` with the index and bytes of each non-empty line, reusing one capped line buffer.
/// Lines over `cap` content bytes are discarded without being buffered whole and consume no index.
/// With `require_newline`, an unterminated final record is also discarded.
/// `f` returns `Break` to stop early.
/// `f` gets raw bytes rather than the typed `UpdatesIterator`.
/// Classification must tolerate non-UTF-8 lines, and both copy passes need identical line indexes.
pub(super) fn for_each_jsonl_line_capped<R: BufRead>(
    mut reader: R,
    cap: usize,
    require_newline: bool,
    mut f: impl FnMut(usize, &[u8]) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    let mut buf = Vec::new();
    let mut index = 0;
    let mut discarded = 0usize;
    let result = loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(cap as u64 + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break Ok(());
        }
        if buf.len() > cap && buf.last() != Some(&b'\n') {
            discarded += 1;
            if discarded == 1 {
                tracing::warn!(max_bytes = cap, "discarding over-long JSONL line");
            }
            // Drain the remainder of the line without retaining it.
            reader.skip_until(b'\n')?;
            continue;
        }
        if require_newline && buf.last() != Some(&b'\n') {
            break Ok(());
        }
        let line = buf.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if f(index, line)?.is_break() {
            break Ok(());
        }
        index += 1;
    };
    if discarded > 1 {
        tracing::warn!(
            discarded,
            max_bytes = cap,
            "discarded over-long JSONL lines"
        );
    }
    result
}

/// Indexes (in non-empty-line order) of the source lines that survive rewind filtering and the `target_prompt_index` cut.
/// The scan holds one classification per line instead of the lines.
/// As in replay, an unparseable line classifies as [`RewindStep::Other`] (ending a user run) and is skipped later at parse.
fn surviving_line_indexes<R: BufRead>(
    reader: R,
    target_prompt_index: usize,
) -> io::Result<(Vec<usize>, Option<usize>)> {
    struct LineRecord {
        index: usize,
        step: RewindStep,
    }
    let mut records = Vec::new();
    for_each_jsonl_line(reader, |index, line| {
        let step = std::str::from_utf8(line).map_or(RewindStep::Other, rewind_step_for_line);
        records.push(LineRecord { index, step });
        Ok(ControlFlow::Continue(()))
    })?;
    let mut records = filter_rewind_by(records, |record| record.step);
    let keep = truncate_for_prompt_by(&records, target_prompt_index, |record| record.step);
    let first_excluded = records.get(keep).map(|record| record.index);
    records.truncate(keep);
    Ok((
        records.into_iter().map(|record| record.index).collect(),
        first_excluded,
    ))
}

/// Streaming writer for the fork target's `updates.jsonl`.
/// Corruption-tolerant like the load path: a torn or undecodable line is skipped with a warning instead of failing the fork.
struct UpdateLineWriter<'a> {
    writer: BufWriter<std::fs::File>,
    source: &'a Path,
    target_session_id: &'a acp::SessionId,
    copied: CopiedUpdates,
    skipped_lines: usize,
}

impl<'a> UpdateLineWriter<'a> {
    #[allow(
        clippy::disallowed_methods,
        reason = "fork staging dir sessions/<cwd>/.fork-staging-*, beside any session folder (F5-A comments at copy.rs:1187); both copy_updates_streaming callers pass a staged path; not inside a session folder"
    )]
    fn try_new(
        target: &Path,
        source: &'a Path,
        target_session_id: &'a acp::SessionId,
    ) -> io::Result<Self> {
        Ok(Self {
            writer: BufWriter::new(super::super::owner_only::create(target)?),
            source,
            target_session_id,
            copied: CopiedUpdates::default(),
            skipped_lines: 0,
        })
    }

    fn copy_line(
        &mut self,
        line: &[u8],
        assets: Option<&mut ForkAssets<'_>>,
        retain_plan: bool,
    ) -> io::Result<()> {
        let (mut update, timestamp) =
            match std::str::from_utf8(line).map(SessionUpdateEnvelope::from_str_with_timestamp) {
                Ok(Ok(update)) => update,
                Ok(Err(error)) => {
                    self.skip_torn_line(&error);
                    return Ok(());
                }
                Err(error) => {
                    self.skip_torn_line(&error);
                    return Ok(());
                }
            };
        if is_orchestration_projection_update(&update) {
            return Ok(());
        }
        if let SessionUpdate::Fuigo(notification) = &update
            && let crate::extensions::notification::SessionUpdate::CompactionCheckpoint(info) =
                &notification.update
        {
            self.copied
                .checkpoint_files
                .insert(info.checkpoint_file.clone());
        }
        if let Some(assets) = assets {
            assets.rewrite_update(&mut update)?;
        }
        let update = transform_session_id_in_update(update, self.target_session_id);
        let mut envelope = SessionUpdateEnvelope::from_update(&update).map_err(invalid_data)?;
        envelope.timestamp = timestamp;
        let mut line = serde_json::to_vec(&envelope).map_err(invalid_data)?;
        line.push(b'\n');
        // S2: the staged transcript sits under sessions/<cwd>/ and survives a killed fork for a
        // day, so each line goes through the at-rest layer before it is staged.
        self.writer
            .write_all(&fuigo_secrets::at_rest::transform_whole(&line))?;
        if retain_plan && let SessionUpdate::Acp(notification) = update {
            match notification.update {
                acp::SessionUpdate::Plan(plan) => self.copied.last_plan = Some(plan),
                acp::SessionUpdate::CurrentModeUpdate(mode) => {
                    self.copied.plan_mode_active =
                        SessionMode::from_id(mode.current_mode_id.0.as_ref()).is_plan();
                }
                _ => {}
            }
        }
        self.copied.count += 1;
        Ok(())
    }

    fn skip_torn_line(&mut self, error: &dyn std::fmt::Display) {
        self.skipped_lines += 1;
        if self.skipped_lines == 1 {
            tracing::warn!(
                error = %error,
                path = %self.source.display(),
                "skipping unparseable updates.jsonl line during fork copy (torn append?)"
            );
        }
    }

    fn finish(mut self) -> io::Result<CopiedUpdates> {
        // The first skipped line already warned with its parse error.
        if self.skipped_lines > 1 {
            tracing::warn!(
                skipped = self.skipped_lines,
                copied = self.copied.count,
                path = %self.source.display(),
                "skipped unparseable session update lines during fork copy"
            );
        }
        self.writer.flush()?;
        Ok(self.copied)
    }
}

/// Copy `source` (an `updates.jsonl`) to `target` without materializing it.
/// With a `target_prompt_index`, pass one computes the surviving line set and pass two writes exactly those lines.
/// Without one, every line streams through, preserving rewind markers and dead branches.
/// Both passes read one pinned, rewound file handle, so their line indexes cannot skew under a concurrent rename.
/// Only the first `limit` bytes are read when a limit is given: the length the copy's snapshot took (see
/// [`JsonlStorageAdapter::snapshot_source`]), so lines appended after the snapshot are in neither pass (P123, K17).
fn copy_updates_streaming(
    source: &Path,
    target: &Path,
    target_session_id: &acp::SessionId,
    target_prompt_index: Option<usize>,
    limit: Option<u64>,
    mut assets: Option<&mut ForkAssets<'_>>,
) -> io::Result<CopiedUpdates> {
    let limit = limit.unwrap_or(u64::MAX);
    let mut writer = UpdateLineWriter::try_new(target, source, target_session_id)?;
    let mut file = match std::fs::File::open(source) {
        Ok(file) => file,
        // A missing source is an empty transcript; still write the target.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return writer.finish(),
        Err(error) => return Err(error),
    };
    match target_prompt_index {
        None => {
            for_each_jsonl_line(BufReader::new(file.take(limit)), |_, line| {
                writer.copy_line(line, assets.as_deref_mut(), false)?;
                Ok(ControlFlow::Continue(()))
            })?;
        }
        Some(target_idx) => {
            let (survivors, first_excluded) =
                surviving_line_indexes(BufReader::new((&mut file).take(limit)), target_idx)?;
            file.seek(io::SeekFrom::Start(0))?;
            let mut survivors = survivors.into_iter().peekable();
            for_each_jsonl_line(BufReader::new(file.take(limit)), |index, line| {
                if survivors.next_if_eq(&index).is_some() {
                    writer.copy_line(line, assets.as_deref_mut(), true)?;
                }
                if first_excluded == Some(index) {
                    writer.copied.first_excluded_at = std::str::from_utf8(line)
                        .ok()
                        .and_then(|line| SessionUpdateEnvelope::from_str_with_timestamp(line).ok())
                        .and_then(|(update, timestamp)| match update {
                            _ if timestamp > 0 => Some(timestamp),
                            SessionUpdate::Acp(notification) => notification
                                .meta
                                .as_ref()
                                .and_then(|meta| meta.get("agentTimestampMs"))
                                .and_then(|time| time.as_u64())
                                .map(|millis| millis / 1000),
                            _ => None,
                        });
                }
                Ok(
                    if survivors.peek().is_none() && first_excluded.is_none_or(|cut| index >= cut) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    },
                )
            })?;
        }
    }
    writer.finish()
}

struct ForkAssets<'a> {
    storage: &'a JsonlStorageAdapter,
    source_assets: PathBuf,
    target_info: &'a Info,
    target: &'a fuigo_session_writer::SessionWriter,
    staging: Option<ForkStaging>,
    copied: BTreeSet<PathBuf>,
    pending: Vec<(PathBuf, PathBuf)>,
    transcript_hints: Vec<(String, String)>,
}

impl ForkAssets<'_> {
    fn has_source_assets(&self) -> bool {
        !self.copied.is_empty()
            || std::fs::symlink_metadata(&self.source_assets).is_ok_and(|meta| meta.is_dir())
    }

    fn copy_path(&mut self, path: &Path) -> io::Result<Option<PathBuf>> {
        if !path.is_absolute() {
            return Ok(None);
        }
        let Ok(asset) = path.strip_prefix(&self.source_assets) else {
            return Ok(None);
        };
        if asset.as_os_str().is_empty() {
            return Ok(None);
        }
        let relative = Path::new("assets").join(asset);
        if !self.copied.contains(&relative) {
            let Some(root) = self.source_assets.ancestors().nth(3) else {
                return Ok(None);
            };
            let Ok(source) = path.strip_prefix(root) else {
                return Ok(None);
            };
            let mut file = match open_beneath_nofollow(root, source) {
                Ok(file) => file,
                Err(BeneathRefusal::Refused(_)) => return Ok(None),
                Err(BeneathRefusal::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(BeneathRefusal::Io(error)) => return Err(error),
            };
            if self.staging.is_none() {
                self.staging = Some(self.storage.fork_staging_dir(self.target_info)?);
            }
            let staged = self
                .staging
                .as_ref()
                .unwrap()
                .dir
                .path()
                .join(uuid::Uuid::new_v4().to_string());
            #[allow(
                clippy::disallowed_methods,
                reason = "a new file in the fork staging dir sessions/<cwd>/.fork-staging-*, not inside a session folder"
            )]
            let staged_file = super::super::owner_only::create(&staged)?;
            let mut output = fuigo_secrets::at_rest::AtRestFile::stream(staged_file);
            io::copy(&mut file, &mut output)?;
            output.finish()?;
            self.pending.push((staged, relative.clone()));
            self.copied.insert(relative.clone());
        }
        Ok(Some(self.target.dir().join(relative)))
    }

    fn publish(&mut self) -> io::Result<()> {
        for (staged, relative) in self.pending.drain(..) {
            let destination = self.target.dir().join(&relative);
            let mut parents: Vec<_> = destination
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(self.target.dir()))
                .collect();
            parents.reverse();
            for dir in parents {
                match std::fs::symlink_metadata(dir) {
                    Ok(meta) if meta.is_dir() =>
                    {
                        #[cfg(windows)]
                        if super::super::is_reparse_point_windows(&meta) {
                            return Err(io::Error::other(
                                "fork asset directory is a reparse point",
                            ));
                        }
                    }
                    Ok(_) => {
                        return Err(io::Error::other("fork asset path is not a real directory"));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error),
                }
            }
            self.target.move_in_scrubbed_sync(&staged, relative)?;
        }
        Ok(())
    }

    fn rewrite_reference(&mut self, reference: &str) -> io::Result<Option<String>> {
        let Some(raw) = reference.strip_prefix("file://") else {
            return Ok(self
                .copy_path(Path::new(reference))?
                .map(|path| path.to_string_lossy().into_owned()));
        };
        if let Some(path) = self.copy_path(Path::new(raw))? {
            return Ok(Some(format!("file://{}", path.display())));
        }
        let decoded = urlencoding::decode(raw).ok();
        if decoded.as_deref().is_some_and(|path| {
            Path::new(path)
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        }) {
            return Ok(None);
        }
        let Some(path) = url::Url::parse(reference)
            .ok()
            .and_then(|uri| uri.to_file_path().ok())
        else {
            return Ok(None);
        };
        Ok(self
            .copy_path(&path)?
            .and_then(|path| url::Url::from_file_path(path).ok())
            .map(|uri| uri.to_string()))
    }

    fn rewrite_text(
        &mut self,
        mut text: &str,
        cwd: Option<(&str, &str)>,
        archive_assets: Option<&BTreeSet<PathBuf>>,
    ) -> io::Result<Option<String>> {
        const OPEN: &str = "<image_files>";
        const CLOSE: &str = "</image_files>";
        if !text.contains(OPEN) {
            return Ok(cwd
                .filter(|(from, _)| text.contains(*from))
                .map(|(from, to)| text.replace(from, to)));
        }
        let original = text;
        let mut out = String::new();
        let push_prose = |out: &mut String, text: &str| match cwd {
            Some((from, to)) if text.contains(from) => out.push_str(&text.replace(from, to)),
            _ => out.push_str(text),
        };
        while let Some((before, rest)) = text.split_once(OPEN)
            && let Some((block, after)) = rest.split_once(CLOSE)
        {
            push_prose(&mut out, before);
            out.push_str(OPEN);
            for line in block.split_inclusive('\n') {
                if let Some((number, path)) = line.trim().split_once(". ")
                    && !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                {
                    if let Some(known) = archive_assets {
                        let path = Path::new(path.trim());
                        if !path
                            .strip_prefix(&self.source_assets)
                            .is_ok_and(|relative| {
                                known.contains(&Path::new("assets").join(relative))
                            })
                        {
                            continue;
                        }
                    }
                    if let Some(new_path) = self.rewrite_reference(path.trim())? {
                        out.push_str(&line.replacen(path.trim(), &new_path, 1));
                        continue;
                    }
                }
                out.push_str(line);
            }
            out.push_str(CLOSE);
            text = after;
        }
        push_prose(&mut out, text);
        Ok((out != original).then_some(out))
    }

    fn rewrite_update(&mut self, update: &mut SessionUpdate) -> io::Result<()> {
        let SessionUpdate::Acp(notification) = update else {
            return Ok(());
        };
        let (acp::SessionUpdate::UserMessageChunk(chunk)
        | acp::SessionUpdate::AgentMessageChunk(chunk)) = &mut notification.update
        else {
            return Ok(());
        };
        match &mut chunk.content {
            acp::ContentBlock::Text(text) => {
                if let Some(new_text) = self.rewrite_text(&text.text, None, None)? {
                    text.text = new_text;
                }
            }
            acp::ContentBlock::Image(image) => {
                if let Some(uri) = image.uri.as_deref()
                    && let Some(new_uri) = self.rewrite_reference(uri)?
                {
                    image.uri = Some(new_uri);
                }
                if let Some(source) = image.meta.as_mut().and_then(|meta| {
                    meta.get_mut(fuigo_shared::placeholder_images::IMAGE_SOURCE_PATH_META_KEY)
                }) && let Some(path) = source.as_str()
                    && let Some(new_path) = self.rewrite_reference(path)?
                {
                    *source = new_path.into();
                }
            }
            acp::ContentBlock::ResourceLink(link) => {
                if let Some(new_uri) = self.rewrite_reference(&link.uri)? {
                    link.uri = new_uri;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn rewrite_chat(
        &mut self,
        chat: &mut [ConversationItem],
        cwd: Option<(&str, &str)>,
    ) -> io::Result<bool> {
        let mut changed = false;
        for item in chat {
            if let Some((from, to)) = cwd
                && !matches!(item, ConversationItem::User(_))
            {
                transform_conversation_cwd(std::slice::from_mut(item), from, to);
            }
            let parts = match item {
                ConversationItem::User(user) => &mut user.content,
                ConversationItem::ToolResult(result) => &mut result.images,
                _ => continue,
            };
            for part in parts {
                let new_value = match part {
                    ContentPart::Text { text } => {
                        let mut rewritten = self.rewrite_text(text, cwd, None)?;
                        for (source, target) in &self.transcript_hints {
                            let current = rewritten.as_deref().unwrap_or(text);
                            if current.contains(source.as_str()) {
                                rewritten = Some(current.replace(source.as_str(), target));
                            }
                        }
                        rewritten.map(|s| (text, s))
                    }
                    ContentPart::Image { url } => self.rewrite_reference(url)?.map(|s| (url, s)),
                };
                if let Some((value, replacement)) = new_value {
                    *value = replacement.into();
                    changed = true;
                }
            }
        }
        Ok(changed)
    }
}

impl JsonlStorageAdapter {
    /// [`Self::copy_session_data_as_sync`] as a writer of the target claimed here without waiting (design F5 §5.5): a
    /// target open in this process is refused with `This session is open. Close it first.`, nothing written.
    pub(crate) fn copy_session_data_sync(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: CopySessionOptions,
    ) -> io::Result<CopySessionResult> {
        let target = fuigo_session_writer::SessionWriter::try_claim(
            target_info.id.0.to_string(),
            self.session_dir(target_info),
        )
        .map_err(|_busy| io::Error::other(crate::session::session_writer_lock::OPEN_HERE))?;
        self.copy_session_data_as_sync(source_info, target_info, options, &target)
    }

    /// Fully synchronous implementation of `copy_session_data`, for use on a blocking thread; every caller reaches it
    /// through `spawn_blocking`. Every write into the target is a method of `target`, the target's writer.
    pub(crate) fn copy_session_data_as_sync(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: CopySessionOptions,
        target: &fuigo_session_writer::SessionWriter,
    ) -> io::Result<CopySessionResult> {
        // F5 (design §5.3, §5.5): every write into the target goes through the target's writer. Its folder must be
        // the one this adapter names for the target, or the copy would write somewhere the writer does not own.
        if target.dir() != self.session_dir(target_info) {
            return Err(io::Error::other(format!(
                "fork target writer is for {}, not {}",
                target.dir().display(),
                self.session_dir(target_info).display()
            )));
        }
        use crate::session::persistence::{Activation, check_activation};
        let mut source_summary = self.read_summary_sync(source_info)?;
        let activation = match &options.workflow {
            Some(bootstrap) if bootstrap.resume => Activation::Open(Some(&bootstrap.child)),
            _ => Activation::Fork,
        };
        check_activation(source_summary.workflow_child.as_ref(), activation)?;
        let chat_format_version = source_summary.chat_format_version;
        let source_permission_policy = source_summary.permission_policy.clone();
        let mut assets = ForkAssets {
            storage: self,
            source_assets: session_assets_dir(&self.session_dir(source_info)),
            target_info,
            target,
            staging: None,
            copied: BTreeSet::new(),
            pending: Vec::new(),
            transcript_hints: fork_transcript_hints(
                &self.session_dir(source_info),
                &self.session_dir(target_info),
                &options,
            ),
        };

        // The source may be live, so the copy takes ONE snapshot of it: the chat history's bytes and the transcript's length
        // are read together with the source's append locks held (both files, so no append lands between the two reads).
        // The transcript is then copied only up to that length, so a turn added while the fork is being made is in the
        // child's transcript and model history, or in neither (P123, K17; before, the transcript was read after the chat
        // history, and a turn appended between the two was in the transcript only).
        // Appends are not the only thing that happens to a live source. A rewrite of the chat history (a rewind, a
        // compaction) replaces the file without those locks, so the chat history is fingerprinted and checked again once the
        // transcript is staged, before the target exists: a history replaced in between refuses the copy instead of
        // pairing one generation's history with another's transcript.
        // The same holds for a compaction that commits after the snapshot: its marker lands in the transcript before its
        // separate rewrite of the chat history runs. A marker in what was appended after the snapshot refuses the copy too,
        // since the compaction witness (read next) may already describe it. A fork_filter copy keeps no
        // transcript and skips the scan.
        let snapshot = self.snapshot_source(source_info, !options.fork_filter)?;
        let source_chat_path = self.chat_file(source_info);
        // The bytes fingerprinted are also the ones the compaction witness is judged against below, so a compaction
        // rewrite that lands in between (and keeps those bytes as its prefix) cannot make them look current.
        let chat_bytes_seen = snapshot.chat_bytes;
        let chat_seen = chat_bytes_seen.as_deref().map(chat_fingerprint_of);
        let (mut chat_to_copy, mut skipped_chat_lines): (Vec<ConversationItem>, usize) =
            match chat_bytes_seen.as_deref() {
                Some(bytes) => self.read_chat_history_counting_from_bytes(
                    &source_chat_path,
                    bytes,
                    chat_format_version,
                    None,
                )?,
                None => (Vec::new(), 0),
            };
        #[cfg(test)]
        after_source_chat_read();
        // A source whose latest compaction committed without its chat_history.jsonl rewrite landing is copied with the
        // history it resumes with: the projection and the items written after it (P111, DI-03). Unreadable lines among
        // those are repaired out structurally, as the source's own load would (the child carries no evidence of them).
        if let Some(recovered) = super::compaction_witness::recover_unapplied_compaction_in(
            &self.session_dir(source_info),
            chat_bytes_seen.as_deref(),
        ) {
            chat_to_copy = recovered.history;
            skipped_chat_lines = recovered.skipped_lines;
        }
        // A damaged source (a torn line, or one an earlier load already scrubbed and kept as `.corrupt`) is copied with the
        // history repaired the way its own load repairs it (P96): a tool result whose call was lost would make the provider
        // reject every request of the fork. The source's file is not touched (it stays the evidence), so the child needs no
        // `.pre-repair` backup of its own (P123, K14).
        if skipped_chat_lines > 0
            || super::load_repair::quarantine_of_earlier_load(&source_chat_path).is_some()
        {
            let report = fuigo_chat_state::compaction_utils::repair_history(&mut chat_to_copy);
            if report.changed() {
                tracing::warn!(
                    session_id = %source_info.id.0,
                    skipped_chat_lines,
                    duplicates_removed = report.duplicates_removed,
                    stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                    synthetic_results_inserted = report.synthetic_results_inserted,
                    "fork: the source's saved history was damaged; the copy's history was repaired"
                );
            }
        }

        // A point-in-time copy decides the child's history from the cut (and rewind-filtered) transcript, and that
        // decision can refuse the copy (P111, DI-04). The cut is therefore staged in a private directory under the
        // sessions root (P114: never the system temp dir) and decided BEFORE the target session exists, so a refusal
        // creates nothing and never has to delete anything.
        // A fork_filter copy (subagent context bootstrap) starts the child with an empty transcript and only truncates.
        let staged_cut = match options.target_prompt_index {
            Some(target_idx) if !options.fork_filter => {
                let staging = self.fork_staging_dir(target_info)?;
                let staged_updates = staging
                    .dir
                    .path()
                    .join(crate::session::storage::UPDATES_FILE);
                let copied = copy_updates_streaming(
                    &self.updates_file(source_info),
                    &staged_updates,
                    &target_info.id,
                    Some(target_idx),
                    Some(snapshot.updates_len),
                    Some(&mut assets),
                )?;
                match self.chat_for_compacted_cut(
                    source_info,
                    &staged_updates,
                    target_idx,
                    &chat_to_copy,
                    snapshot.updates_len,
                )? {
                    Some(rebuilt) => chat_to_copy = rebuilt,
                    None => {
                        // +1: the cut keeps the target prompt inclusive.
                        let keep = conversation_truncate_for_prompt(&chat_to_copy, target_idx + 1);
                        chat_to_copy.truncate(keep);
                    }
                }
                Some((staging, staged_updates, copied))
            }
            Some(target_idx) => {
                let keep = conversation_truncate_for_prompt(&chat_to_copy, target_idx + 1);
                chat_to_copy.truncate(keep);
                None
            }
            // A whole copy stages the transcript too, so the coherence check below runs before the target exists.
            None if !options.fork_filter => {
                let staging = self.fork_staging_dir(target_info)?;
                let staged_updates = staging
                    .dir
                    .path()
                    .join(crate::session::storage::UPDATES_FILE);
                let copied = copy_updates_streaming(
                    &self.updates_file(source_info),
                    &staged_updates,
                    &target_info.id,
                    None,
                    Some(snapshot.updates_len),
                    Some(&mut assets),
                )?;
                Some((staging, staged_updates, copied))
            }
            None => None,
        };
        let compaction_crossed = staged_cut.is_some()
            && !compaction_checkpoint_files(
                &self.updates_file(source_info),
                (snapshot.updates_len, None),
            )?
            .is_empty();
        if compaction_crossed
            || !chat_file_still_starts_with(&source_chat_path, chat_seen.as_ref())?
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!(
                    "Cannot copy session {}: its conversation history was replaced while it was being copied (a \
                     rewind or compaction finished). Nothing was created; try again.",
                    source_info.id.0
                ),
            ));
        }

        if let Some((_, staged_updates, _)) = &staged_cut
            && options.target_prompt_index.is_some()
            && let Some(prompt_id) = &source_summary.last_turn_summary_prompt_id
            && !transcript_completed_prompt(staged_updates, u64::MAX, prompt_id)?
            && transcript_completed_prompt(
                &self.updates_file(source_info),
                snapshot.updates_len,
                prompt_id,
            )?
        {
            source_summary.last_turn_summary = None;
            source_summary.last_turn_summary_prompt_id = None;
        }

        // The target's writer creates its folder owner-only (design F5 §5.2) with the first write, the claim below.
        // The target id may be the caller's (`newSessionId`). A session already stored under it is never overwritten:
        // the copy claims the target by creating its summary exclusively, so of two copies to one id only one proceeds,
        // and a refused copy has written nothing.
        self.claim_copy_target(target_info, target)?;
        assets.publish()?;

        let copied_updates = if options.fork_filter {
            target.replace_atomic_sync(rel_in(target, &self.updates_file(target_info))?, b"")?;
            CopiedUpdates::default()
        } else if let Some((staging, staged_updates, copied)) = staged_cut {
            // Every staged line went through the at-rest layer (`copy_line`), so it is renamed in, not read again.
            target.move_in_scrubbed_sync(
                &staged_updates,
                rel_in(target, &self.updates_file(target_info))?,
            )?;
            drop(staging);
            copied
        } else {
            unreachable!("every copy that keeps a transcript staged it")
        };

        if options.fork_filter {
            fork_filter_chat(&mut chat_to_copy);
        }

        for stale in [
            self.workflows_dir(target_info),
            self.goal_mode_state_file(target_info)
                .parent()
                .expect("goal state has a parent")
                .to_path_buf(),
        ] {
            match target.remove_tree_sync(rel_in(target, &stale)?) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        // The child inherits everything below this boundary; compaction preserves it
        let inherited_prefix_len = if options.fork_filter {
            Some(chat_to_copy.len())
        } else {
            options.inherited_prefix_len
        };

        // Worktree forks skip the cwd rewrite: their display_cwd already shows the model the original project path
        // Rewritten conversation paths would contradict it
        let cwd = (!options.skip_cwd_transform && source_info.cwd != target_info.cwd)
            .then_some((source_info.cwd.as_str(), target_info.cwd.as_str()));

        if options.strip_reasoning {
            chat_to_copy = fuigo_chat_state::compaction_utils::strip_reasoning_blocks(chat_to_copy);
        }
        assets.rewrite_chat(&mut chat_to_copy, cwd)?;
        assets.publish()?;

        let num_chat_messages = chat_to_copy.len();
        let cwd_switch_bookkeeping_generation = chat_to_copy
            .iter()
            .filter_map(ConversationItem::working_directory_switch_generation)
            .max()
            .unwrap_or(0);

        {
            let mut bytes = Vec::new();
            for item in &chat_to_copy {
                serde_json::to_writer(&mut bytes, item).map_err(invalid_data)?;
                bytes.push(b'\n');
            }
            target.replace_atomic_sync(rel_in(target, &self.chat_file(target_info))?, &bytes)?;
        }
        drop(chat_to_copy);
        let num_messages = copied_updates.count;

        let target_summary = fork_summary(
            source_summary,
            target_info,
            &options,
            ForkCounters {
                num_messages,
                num_chat_messages,
                cwd_switch_bookkeeping_generation,
                inherited_prefix_len,
            },
        );
        let summary_bytes = serde_json::to_vec_pretty(&target_summary).map_err(invalid_data)?;
        target.replace_atomic_sync(
            rel_in(target, &self.summary_file(target_info))?,
            &summary_bytes,
        )?;

        // Turn counters and tool results hold what came after the cut.
        let whole_session = options.target_prompt_index.is_none();
        let plan_copied = if whole_session {
            copy_sidecar_file(
                target,
                options.copy_plan_state,
                &self.plan_file(source_info),
                &self.plan_file(target_info),
            )?
        } else if options.copy_plan_state
            && let Some(plan) = &copied_updates.last_plan
        {
            let mut todos = TodoState::default();
            for (index, entry) in plan.entries.iter().cloned().enumerate() {
                todos.push((index + 1).to_string(), todo_item_from_plan_entry(entry));
            }
            target.replace_atomic_sync(
                rel_in(target, &self.plan_file(target_info))?,
                &serde_json::to_vec_pretty(&todos).map_err(invalid_data)?,
            )?;
            if options.copy_tool_state {
                // The live tool list comes from the bridge's resource file on reload.
                let mut resources = Resources::new();
                resources.register_state::<TodoState>();
                resources.insert(State(todos));
                target.replace_atomic_sync(
                    RESOURCES_STATE_FILE,
                    &serde_json::to_vec(&resources.serialize()).map_err(invalid_data)?,
                )?;
            }
            true
        } else {
            false
        };
        if whole_session
            && !options.fork_filter
            && (options.copy_plan_state || options.copy_plan_mode_state)
        {
            match open_beneath_nofollow(
                &self.session_dir(source_info),
                Path::new(PLAN_MARKDOWN_FILE),
            ) {
                Ok(mut file) => {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    target.replace_atomic_sync(PLAN_MARKDOWN_FILE, &bytes)?;
                }
                Err(BeneathRefusal::Refused(_)) => {}
                Err(BeneathRefusal::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
                Err(BeneathRefusal::Io(error)) => return Err(error),
            }
        }
        let signals_copied = copy_sidecar_file(
            target,
            whole_session && options.copy_signals,
            &self.signals_file(source_info),
            &self.signals_file(target_info),
        )?;
        let usage_copied = copy_sidecar_file(
            target,
            options.copy_usage,
            &self.usage_file(source_info),
            &self.usage_file(target_info),
        )?;
        let archive = crate::session::usage_file::USAGE_ARCHIVE_FILE;
        copy_sidecar_file(
            target,
            usage_copied,
            &self.usage_file(source_info).with_file_name(archive),
            &self.usage_file(target_info).with_file_name(archive),
        )?;
        if let Some(max_turn) = options.target_prompt_index.map(|i| (i + 1) as u32) {
            if usage_copied {
                restamp_copied_usage(
                    target,
                    &self.usage_file(target_info),
                    &target_info.id,
                    Some(max_turn),
                )?;
            }
        } else if usage_copied {
            restamp_copied_usage(target, &self.usage_file(target_info), &target_info.id, None)?;
        }
        if usage_copied && !signals_copied {
            // Resume copies billed history without signals, so the child would start at turn 0 and fold new work into inherited rows
            seed_signals_turn_from_usage(
                target,
                &self.usage_file(target_info),
                &self.signals_file(target_info),
            )?;
        }
        let plan_mode_state_copied = if whole_session {
            copy_sidecar_file(
                target,
                options.copy_plan_mode_state,
                &self.plan_mode_state_file(source_info),
                &self.plan_mode_state_file(target_info),
            )?
        } else if options.copy_plan_mode_state && copied_updates.plan_mode_active {
            let mut tracker = PlanModeTracker::new(self.session_dir(target_info));
            tracker.enter_pending();
            tracker.activate();
            target.replace_atomic_sync(
                rel_in(target, &self.plan_mode_state_file(target_info))?,
                &serde_json::to_vec_pretty(&tracker.snapshot()).map_err(invalid_data)?,
            )?;
            true
        } else {
            false
        };
        let tool_state_copied = copy_sidecar_file(
            target,
            whole_session && options.copy_tool_state,
            &self.session_dir(source_info).join("tool_state.json"),
            &self.session_dir(target_info).join("tool_state.json"),
        )?;
        let announcement_state_copied = copy_sidecar_file(
            target,
            options.copy_announcement_state,
            &self.announcement_state_file(source_info),
            &self.announcement_state_file(target_info),
        )?;
        // A truncating or filtering copy can drop the failure announcement from the child's context
        // The copied state still marks it announced, permanently muting it
        // End the episodes so still-down servers re-announce, the same rule as after rewind or compaction
        // Connected fingerprints stay latched: connected tools remain visible in the tool definitions regardless
        if announcement_state_copied
            && (options.target_prompt_index.is_some() || options.fork_filter)
        {
            clear_announced_failure_episodes(target, &self.announcement_state_file(target_info))?;
        }

        // Title-refresh watermark: only a managed parent (one with a watermark) passes managed state to the child
        // So a fork of a pre-feature session stays unmanaged (frozen) rather than being adopted
        // A full fork inherits the parent's checkpoint (keeping the inherited title frozen)
        // A partial fork starts fresh at `0` so it can retitle its shorter conversation
        if let Some(parent_idx) =
            crate::session::helpers::session_summary::load_title_refresh_watermark(
                &self.session_dir(source_info),
            )
        {
            let child_idx = if options.target_prompt_index.is_none() {
                parent_idx
            } else {
                0
            };
            let watermark = crate::session::helpers::session_summary::TITLE_REFRESH_WATERMARK_FILE;
            if let Err(error) =
                target.replace_atomic_sync(watermark, child_idx.to_string().as_bytes())
            {
                tracing::warn!(%error, "failed to persist the fork's title refresh watermark");
            }
        }

        let source_dir = self.session_dir(source_info);
        let compaction_checkpoints_copied = copy_referenced_checkpoints(
            &mut assets,
            &copied_updates.checkpoint_files,
            &source_dir,
            &source_info.id,
        )?;
        let compaction_segments_copied = if options.copy_compaction_segments {
            if let Some(prompt_index) = options.target_prompt_index {
                let checkpoint_files = compaction_checkpoint_files(
                    &self.updates_file(source_info),
                    (0, Some(snapshot.updates_len)),
                )?;
                copy_cut_archive(
                    &mut assets,
                    &source_dir,
                    &copied_updates,
                    &checkpoint_files,
                    prompt_index,
                )?
            } else {
                let relative_dir = Path::new(fuigo_compaction_transcript::COMPACTION_DIR);
                let mut copied = 0;
                let src_dir = source_dir.join(relative_dir);
                if src_dir.is_dir() {
                    let has_assets = assets.has_source_assets();
                    for entry in std::fs::read_dir(src_dir)? {
                        let entry = entry?;
                        if !entry.file_type()?.is_file() {
                            continue;
                        }
                        let relative = relative_dir.join(entry.file_name());
                        if has_assets
                            && relative.extension() == Some("md".as_ref())
                            && let Ok(text) = std::fs::read_to_string(entry.path())
                            && let Some(rewritten) = assets.rewrite_text(&text, None, None)?
                        {
                            assets.publish()?;
                            target.replace_atomic_sync(&relative, rewritten.as_bytes())?;
                        } else {
                            target.copy_in_sync(&entry.path(), &relative)?;
                        }
                        copied += 1;
                    }
                }
                copied
            }
        } else {
            0
        };

        Ok(CopySessionResult {
            chat_messages_copied: num_chat_messages,
            updates_copied: num_messages,
            plan_state_copied: plan_copied,
            plan_mode_state_copied,
            signals_copied,
            tool_state_copied,
            announcement_state_copied,
            compaction_segments_copied,
            compaction_checkpoints_copied,
            source_permission_policy,
        })
    }
}

/// How long a copy waits for the source's append locks before giving up for now (an append is a few milliseconds; this is
/// for a writer that is stuck).
const SNAPSHOT_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What a copy took from its source at one moment: the chat history's bytes (`None` when it has no file) and the length
/// of the transcript.
struct SourceSnapshot {
    chat_bytes: Option<Vec<u8>>,
    updates_len: u64,
}

impl JsonlStorageAdapter {
    /// One coherent snapshot of the source's chat history and transcript (P123, K17).
    ///
    /// Both files' append locks (`<file>.lock`, taken exclusively by every append) are held while the chat history is
    /// read and the transcript's length is taken, in a fixed order, so no append to either file lands between the two.
    /// The snapshot is the source as it was between two appends: the transcript is later copied only up to the length
    /// taken here, and the chat history is the bytes read here. An append in progress finishes first; one that comes
    /// later waits for the few milliseconds the snapshot takes. A lock that cannot be opened (a source directory that is
    /// not writable) is skipped and the snapshot is then taken without it, as copies were before this; a lock held
    /// longer than [`SNAPSHOT_LOCK_WAIT`] refuses the copy as retryable.
    /// A copy that keeps no transcript (`fork_filter`, a subagent's context) takes the chat history's lock only: it neither
    /// reads nor depends on the transcript, so a stuck transcript writer must not fail it.
    fn snapshot_source(
        &self,
        source_info: &Info,
        with_transcript: bool,
    ) -> io::Result<SourceSnapshot> {
        let chat_path = self.chat_file(source_info);
        let updates_path = self.updates_file(source_info);
        // The source's lock sidecars open through the source's writer (design F5 §5.5, §5.6; box B6).
        let source_writer = self.source_writer(source_info);
        let mut held = Vec::new();
        if with_transcript {
            // The turn-start lock first: no prompt is between its transcript echo and its chat item while it is held.
            let pair =
                crate::session::storage::snapshot_lock::lock_path(&self.session_dir(source_info));
            let opener =
                crate::session::storage::snapshot_lock::Opener::Source(source_writer.as_ref());
            if let Some(lock) = crate::session::storage::snapshot_lock::acquire_blocking_as(
                opener,
                &pair,
                &updates_path,
            )? {
                held.push(lock);
            }
        }
        let locked: &[&std::path::PathBuf] = if with_transcript {
            &[&chat_path, &updates_path]
        } else {
            &[&chat_path]
        };
        for path in locked {
            if let Some(lock) = lock_append_for_snapshot(source_writer.as_ref(), path)? {
                held.push(lock);
            }
        }
        // Under the locks only the two lengths are taken (a stat each), so a copy that is suspended holds the source's
        // writers for no longer than that. Both files are append-only, so the chat history's first `chat_len` bytes read
        // after the locks are released are the bytes that were there; a rewrite that replaced the file meanwhile is caught
        // by the fingerprint check before the target exists (Astra P123 r3 N3).
        let len_of = |path: &Path| match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        let chat_len = len_of(&chat_path)?;
        let updates_len = if with_transcript {
            len_of(&updates_path)?.unwrap_or(0)
        } else {
            0
        };
        drop(held);
        drop(source_writer);
        #[cfg(test)]
        if let Some(hook) = AFTER_SNAPSHOT_LOCKS_RELEASED.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        let chat_bytes = match chat_len {
            None => None,
            Some(len) => {
                use std::io::Read as _;
                match std::fs::File::open(&chat_path) {
                    Ok(file) => {
                        let mut bytes = Vec::new();
                        file.take(len).read_to_end(&mut bytes)?;
                        Some(bytes)
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(SourceSnapshot {
            chat_bytes,
            updates_len,
        })
    }

    /// The writer a fork's snapshot opens its source's lock sidecars with (design F5 §5.5, §5.6): this adapter's own;
    /// else the source's live writer in this process (the session is open in another adapter); else, when no writer in
    /// this process holds the source, a reader claim held only for the snapshot. `None` when the id is held here for
    /// another folder or its writer is going away: the sidecars are then opened read-only, only if they exist.
    fn source_writer(&self, source_info: &Info) -> Option<fuigo_session_writer::SessionWriter> {
        if let Some(writer) = self.held_writer(source_info) {
            return Some(writer);
        }
        let dir = self.session_dir(source_info);
        let id = source_info.id.to_string();
        if let Some(writer) = fuigo_session_writer::SessionWriter::resident(&id) {
            return (writer.dir() == dir).then_some(writer);
        }
        fuigo_session_writer::SessionWriter::try_claim_reader(id, dir).ok()
    }
}

/// Take `path`'s append lock exclusively, waiting at most [`SNAPSHOT_LOCK_WAIT`]. `Ok(None)` when the lock file cannot be
/// opened at all. The source's sidecar opens through `writer` ([`snapshot_lock::open_source_sidecar`]).
///
/// [`snapshot_lock::open_source_sidecar`]: crate::session::storage::snapshot_lock::open_source_sidecar
fn lock_append_for_snapshot(
    writer: Option<&fuigo_session_writer::SessionWriter>,
    path: &Path,
) -> io::Result<Option<super::HeldLock>> {
    let lock_path = path.with_extension("jsonl.lock");
    let lock = match crate::session::storage::snapshot_lock::open_source_sidecar(writer, &lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
        Err(error) => {
            tracing::debug!(%error, path = %lock_path.display(), "fork snapshot taken without the append lock");
            return Ok(None);
        }
    };
    let deadline = std::time::Instant::now() + SNAPSHOT_LOCK_WAIT;
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(Some(super::HeldLock::new(lock))),
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => {
                #[cfg(test)]
                crate::session::storage::snapshot_lock::CONTENDED
                    .lock()
                    .insert(lock_path.clone());
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        format!(
                            "Cannot copy the session: {} is being written. Nothing was created; try again.",
                            path.display()
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => {
                tracing::debug!(%error, path = %lock_path.display(), "fork snapshot taken without the append lock");
                return Ok(None);
            }
        }
    }
}

impl JsonlStorageAdapter {
    /// Refuse a copy whose target already holds a session, and claim the target for this copy otherwise.
    ///
    /// The claim is the exclusive creation of the target's (still empty) `summary.json`; the copy writes the summary
    /// itself last. Any of the files a session is made of already being there means the id is taken.
    fn claim_copy_target(
        &self,
        target_info: &Info,
        target: &fuigo_session_writer::SessionWriter,
    ) -> io::Result<()> {
        let taken = |path: &Path| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "Cannot create session {}: a session with that id already exists ({} is present). Nothing was \
                     written; use another id.",
                    target_info.id.0,
                    path.display()
                ),
            )
        };
        for existing in [self.updates_file(target_info), self.chat_file(target_info)] {
            if std::fs::symlink_metadata(&existing).is_ok() {
                return Err(taken(&existing));
            }
        }
        let summary = self.summary_file(target_info);
        match target.create_new_sync(rel_in(target, &summary)?, b"") {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(taken(&summary)),
            Err(error) => Err(error),
        }
    }

    /// Chat history for a point-in-time copy cut at the target, or `None` when truncating the source's chat history is
    /// right. `cut_updates` is the copied transcript: cut at the target, rewound branches filtered out.
    ///
    /// When the cut ends with an active compaction, the child's model view is that checkpoint's projection plus the
    /// turns after it up to the cut. The source's chat history may instead start from a LATER compaction, whose summary
    /// covers turns after the cut, and no truncation removes those. The cut is replayed instead, as a rewind across a
    /// compaction does (text only: tool calls between that checkpoint and the cut are not carried, the limit a rewind
    /// has). This is the rule 1.0.10-1.0.19 applied at the child's first load; P88 moved it here.
    ///
    /// Otherwise truncating the source's chat history is exact only when that history starts from the same compaction
    /// as the cut (or neither has one). The source's history starts from the latest compaction on its live timeline:
    /// its transcript with every rewound branch filtered out, as the copy filters the cut. When the two differ, the
    /// source's history is a summary made after the cut, and the copy is refused with an error (P111, DI-04): a child
    /// that silently inherits a summary of turns after its fork point would act on work it never did. The same rule
    /// decides when a missing or damaged checkpoint makes the cut unreplayable (1.0.20 failed such a child at its first
    /// load). Only markers are compared, so a damaged checkpoint on an abandoned branch decides nothing.
    fn chat_for_compacted_cut(
        &self,
        source_info: &Info,
        cut_updates: &Path,
        target_prompt_index: usize,
        source_chat: &[ConversationItem],
        source_updates_len: u64,
    ) -> io::Result<Option<Vec<ConversationItem>>> {
        // Checkpoint files are named relative to the session directory; the copy brings them over later, under the
        // same names, so they are read from the source.
        let replay_error = match crate::session::helpers::replay::replay_if_latest_compaction_active(
            cut_updates,
            &self.session_dir(source_info),
        ) {
            Ok(Some(rebuilt)) => return Ok(Some(rebuilt)),
            Ok(None) => None,
            Err(error) => Some(error),
        };
        // The cut holds no rewind markers (the copy drops rewound branches), so its latest marker is its live one.
        let cut_latest =
            crate::session::helpers::replay::find_latest_compaction_checkpoint(cut_updates)
                .map(|latest| latest.map(|info| info.checkpoint_id));
        let source_latest =
            latest_live_compaction_id(&self.updates_file(source_info), source_updates_len);
        let same_compaction =
            matches!((&cut_latest, &source_latest), (Ok(cut), Ok(source)) if cut == source);
        // Truncating a history that starts from a compaction finds its cut by prompt markers, and turns written before
        // prompt markers existed (unmarked) cannot be placed on the transcript's prompt axis. So the truncation is
        // accepted only when the point it cuts at is proven to be the transcript's cut (see `marked_cut_is_exact`).
        let boundary_provable = !matches!(&cut_latest, Ok(Some(_)))
            || marked_cut_is_exact(source_chat, target_prompt_index);
        let exact = same_compaction && boundary_provable;
        if exact {
            if let Some(error) = &replay_error {
                // A damaged checkpoint: like a resume (L-1), the copy degrades instead of failing.
                tracing::warn!(session_id = %source_info.id.0, %error,
                    "fork: cannot rebuild the history at the cut (checkpoint unreadable); truncating the source chat \
                     history, which starts from the same compaction");
            }
            return Ok(None);
        }
        // What the message says depends on why (P114). When the cut and the session's history share their compaction,
        // the summary covers turns BEFORE the cut and the fork is already after the latest compaction: the turns after
        // the summary carry no prompt markers to cut by, and what always works is a whole-session fork.
        const SUMMARY_AFTER_CUT: &str = ", and the session's current history is a compaction summary that covers \
                                         turns after that prompt. Nothing was created. Fork at a prompt after the \
                                         latest compaction, or fork the whole session, instead.";
        let (why, advice) = match (&replay_error, &cut_latest, &source_latest) {
            _ if same_compaction => (
                format!(
                    "{}the saved history has no prompt markers to cut it by",
                    replay_error
                        .as_ref()
                        .map(|error| format!(
                            "its compaction checkpoint cannot be replayed ({error}) and "
                        ))
                        .unwrap_or_default()
                ),
                ". Nothing was created. Fork the whole session instead.",
            ),
            (Some(error), _, _) => (
                format!("a compaction checkpoint before it is missing or damaged ({error})"),
                SUMMARY_AFTER_CUT,
            ),
            (None, Err(error), _) | (None, _, Err(error)) => (
                format!("the transcript could not be read ({error})"),
                SUMMARY_AFTER_CUT,
            ),
            (None, Ok(_), Ok(_)) => (
                "it lies before the compaction the session's current history starts from"
                    .to_string(),
                SUMMARY_AFTER_CUT,
            ),
        };
        tracing::warn!(session_id = %source_info.id.0, target_prompt_index, %why,
            "fork refused: the history at the cut cannot be rebuilt exactly");
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Cannot fork at prompt #{target_prompt_index}: the conversation at that point cannot be rebuilt \
                 exactly, because {why}{advice}"
            ),
        ))
    }
}

fn transcript_completed_prompt(updates: &Path, limit: u64, prompt_id: &str) -> io::Result<bool> {
    let file = match std::fs::File::open(updates) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut found = false;
    for_each_jsonl_line(BufReader::new(file.take(limit)), |_, line| {
        if let Ok(line) = std::str::from_utf8(line)
            && line.contains("turn_completed")
            && let Ok(SessionUpdate::Fuigo(notification)) = SessionUpdateEnvelope::from_str(line)
            && matches!(&notification.update,
                crate::extensions::notification::SessionUpdate::TurnCompleted { prompt_id: id, .. } if id == prompt_id)
        {
            found = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(found)
}

/// The checkpoint files every compaction marker in `updates` (a transcript) names, as the copy records them; empty
/// when it does not exist. Streams the file; only lines that mention a compaction checkpoint are parsed. Only the
/// bytes in `range` (from, to) are read: the copy's snapshot is the first `to` bytes, and what was appended after
/// it is the tail the coherence check looks at (P123).
fn compaction_checkpoint_files(
    updates: &Path,
    range: (u64, Option<u64>),
) -> io::Result<BTreeMap<String, Option<u64>>> {
    let mut files = BTreeMap::new();
    let mut file = match std::fs::File::open(updates) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(files),
        Err(error) => return Err(error),
    };
    let (from, to) = range;
    file.seek(io::SeekFrom::Start(from))?;
    let len = to.map_or(u64::MAX, |to| to.saturating_sub(from));
    for_each_jsonl_line(BufReader::new(file.take(len)), |_, line| {
        if let Ok(text) = std::str::from_utf8(line)
            && text.contains("compaction_checkpoint")
            && let Ok(SessionUpdate::Fuigo(notification)) = SessionUpdateEnvelope::from_str(text)
            && let crate::extensions::notification::SessionUpdate::CompactionCheckpoint(info) =
                notification.update
        {
            files.insert(info.checkpoint_file, archive_timestamp(&info.created_at));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(files)
}

/// The contents of `path`, or `None` when it does not exist.
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Length and SHA-256 of `bytes`.
fn chat_fingerprint_of(bytes: &[u8]) -> (u64, String) {
    use sha2::Digest;
    (
        bytes.len() as u64,
        format!("{:x}", sha2::Sha256::digest(bytes)),
    )
}

/// Length and SHA-256 of `path`, or `None` when it does not exist.
#[cfg(test)]
fn chat_file_fingerprint(path: &Path) -> io::Result<Option<(u64, String)>> {
    Ok(read_optional(path)?.as_deref().map(chat_fingerprint_of))
}

/// Whether `path` still starts with the bytes `seen` fingerprinted (only appended to since), or `seen` is `None`.
fn chat_file_still_starts_with(path: &Path, seen: Option<&(u64, String)>) -> io::Result<bool> {
    use sha2::Digest;
    let Some((len, sha)) = seen else {
        return Ok(true);
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(bytes.len() as u64 >= *len
        && format!("{:x}", sha2::Sha256::digest(&bytes[..*len as usize])) == *sha)
}

/// Whether truncating `chat` (a history that starts from a compaction) for a fork at `target_prompt_index` keeps
/// exactly the turns up to and including that prompt, which is where the transcript copy cuts (P111, DI-04).
///
/// The truncation keeps everything before the first user turn it decides belongs after the target. That point is the
/// transcript's cut, provably, in two cases only:
/// - the item it cuts at is the marked user turn of prompt `target_prompt_index + 1`: the history is chronological, so
///   every turn before it, marked or not, is at or before the target;
/// - the target's own user turn is marked and no unmarked turn follows it before the cut: everything kept after the
///   target's turn is part of that turn.
///
/// Anything else is refused by the caller. In particular a history with unmarked turns after its summary (written
/// before prompt markers) followed by marked ones: the truncation cuts at the first marker past the target, keeping
/// the unmarked turns between the target and that marker.
fn marked_cut_is_exact(chat: &[ConversationItem], target_prompt_index: usize) -> bool {
    let keep = conversation_truncate_for_prompt(chat, target_prompt_index + 1);
    if let Some(ConversationItem::User(user)) = chat.get(keep)
        && user.prompt_index == Some(target_prompt_index + 1)
    {
        return true;
    }
    let Some(target_turn) = chat[..keep].iter().position(
        |item| matches!(item, ConversationItem::User(user) if user.prompt_index == Some(target_prompt_index)),
    ) else {
        return false;
    };
    // An unmarked user item that opens a turn by the pre-marker rules (a typed prompt, or a synthetic that starts a
    // turn) after the target's marked turn is a later prompt the truncation would keep.
    !chat[target_turn + 1..keep].iter().any(|item| {
        matches!(item, ConversationItem::User(user) if user.prompt_index.is_none()
            && user.synthetic_reason.as_ref().is_none_or(|reason| reason.starts_prompt_turn()))
    })
}

/// Id of the latest compaction marker on the live timeline of `updates` (rewound branches filtered out the way a
/// point-in-time copy filters them), or `None` when it has none. Only the first `limit` bytes are read: the copy's
/// snapshot of the transcript.
fn latest_live_compaction_id(updates: &Path, limit: u64) -> io::Result<Option<String>> {
    struct LineRecord {
        step: RewindStep,
        checkpoint_id: Option<String>,
    }
    let file = match std::fs::File::open(updates) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut records = Vec::new();
    for_each_jsonl_line(BufReader::new(file.take(limit)), |_, line| {
        let text = std::str::from_utf8(line).ok();
        let step = text.map_or(RewindStep::Other, rewind_step_for_line);
        let checkpoint_id = text
            .filter(|text| text.contains("compaction_checkpoint"))
            .and_then(|text| SessionUpdateEnvelope::from_str(text).ok())
            .and_then(|update| match update {
                SessionUpdate::Fuigo(notification) => match notification.update {
                    crate::extensions::notification::SessionUpdate::CompactionCheckpoint(info) => {
                        Some(info.checkpoint_id)
                    }
                    _ => None,
                },
                SessionUpdate::Acp(_) => None,
            });
        records.push(LineRecord {
            step,
            checkpoint_id,
        });
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(filter_rewind_by(records, |record| record.step)
        .into_iter()
        .rev()
        .find_map(|record| record.checkpoint_id))
}

/// Name prefix of the staging directories copies make next to the target session. The leading dot keeps them out of
/// the session listings and the relocation scan, which skip dot entries at that level.
const FORK_STAGING_PREFIX: &str = ".fuigo-fork-staging-";

/// The lock file inside a staging directory, held exclusively while its copy runs.
const FORK_STAGING_LOCK: &str = ".lock";

/// The name the lock file has until its lock is held.
const FORK_STAGING_LOCK_INIT: &str = ".lock.init";

/// A staging directory older than this whose lock is free was left by a copy whose process died.
const STALE_FORK_STAGING_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// A copy's staging directory. The lock is released (and closed) before the directory is removed.
struct ForkStaging {
    _lock: super::HeldLock,
    dir: tempfile::TempDir,
    /// Declared last, so it runs after the staging directory is gone.
    _created_cwd_dir: CreatedCwdDir,
}

/// The target's `<encoded-cwd>` directory, when THIS fork created it ([`claim_cwd_dir`] makes the claim with an
/// exclusive `create_dir`, so "created" is exact). A refused fork must not leave it behind empty (P132); it is removed
/// on drop with `remove_dir`, which only succeeds on an EMPTY directory, so a session (or anything else) that arrived
/// in the meantime keeps it. A successful fork has put the session in it. Nothing inside is ever deleted: a hash-encoded
/// cwd's `.cwd` marker keeps its directory (a few bytes), because taking the marker away could race with another
/// session that has already checked for it.
struct CreatedCwdDir(Option<PathBuf>);

impl Drop for CreatedCwdDir {
    #[allow(
        clippy::disallowed_methods,
        reason = "an empty cwd directory this fork made, not a session folder"
    )]
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir(&dir); // F5-A: an empty cwd directory this fork made, not a session folder
        }
    }
}

/// Create `dir` and say whether THIS call made `dir`: parents first (owner-only ones for the sessions tree, plain ones
/// for a caller-owned explicit directory, whose ancestors keep their permissions), then one exclusive `create_dir`, so
/// a directory another process makes first is never claimed.
#[allow(
    clippy::disallowed_methods,
    reason = "the cwd directory `sessions/<cwd>/` holds session folders; it is not one.; claim_cwd_dir creates the cwd dir sessions/<cwd>/ or an explicit dir's ancestors; parents of session folders; not inside a session folder"
)]
fn claim_cwd_dir(dir: &Path, owner_only_parents: bool) -> io::Result<bool> {
    if let Some(parent) = dir.parent() {
        if owner_only_parents {
            crate::util::fuigo_home::create_dir_all_owner_only(parent)?;
        } else {
            std::fs::create_dir_all(parent)?;
        }
    }
    // F5-A: the cwd directory `sessions/<cwd>/` holds session folders; it is not one.
    match std::fs::create_dir(dir) {
        Ok(()) => {
            crate::util::fuigo_home::set_dir_owner_only(dir);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

impl JsonlStorageAdapter {
    /// The private directory a copy stages its transcript in (P114): next to the target's session directory, so the
    /// move into the target is a rename on one filesystem and the transcript is written once, with no dependence on the
    /// system temp dir (missing, full, unwritable or RAM-backed). The target's CWD directory is made the way the target
    /// itself is (owner-only, with the sessions root repaired), before anything is staged. The directory is removed
    /// when the returned guard drops, on every path; one left by a process that died is removed by a later copy.
    fn fork_staging_dir(&self, target_info: &Info) -> io::Result<ForkStaging> {
        let (parent, created) = match &self.dir_mode {
            super::SessionDirMode::FromRoot(root) => {
                let cwd_dir = crate::util::fuigo_home::sessions_cwd_dir_in(root, &target_info.cwd);
                let claimed = claim_cwd_dir(&cwd_dir, true)?;
                let created = CreatedCwdDir(claimed.then_some(cwd_dir));
                let parent =
                    crate::util::fuigo_home::ensure_sessions_cwd_dir_in(root, &target_info.cwd)?;
                (parent, created)
            }
            super::SessionDirMode::Explicit(dir) => {
                let parent = dir.parent().map_or_else(|| dir.clone(), Path::to_path_buf);
                let claimed = claim_cwd_dir(&parent, false)?;
                (
                    parent.clone(),
                    CreatedCwdDir(claimed.then(|| parent.clone())),
                )
            }
        };
        remove_stale_fork_staging(&parent);
        match private_staging_dir(&parent) {
            Ok(mut staging) => {
                staging._created_cwd_dir = created;
                Ok(staging)
            }
            // `created` drops here, removing a directory this call made.
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!(
                    "cannot create the fork's staging directory in {}: {error}",
                    parent.display()
                ),
            )),
        }
    }
}

/// Best effort: remove staging directories in `parent` left by copies whose process died. A directory is removed only
/// when it is old AND its lock file opens AND its lock is free: a live copy holds its lock for as long as it runs,
/// however long that is (a suspended process included). One without a lock file is kept (its copy may not have made
/// it yet).
#[allow(
    clippy::disallowed_methods,
    reason = "a dead copy's staging directory in `sessions/<cwd>/`, not a session folder."
)]
fn remove_stale_fork_staging(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .file_name()
            .to_string_lossy()
            .starts_with(FORK_STAGING_PREFIX)
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|age| age > STALE_FORK_STAGING_AGE)
                });
        if !old {
            continue;
        }
        // Only positive evidence that its copy is gone counts: the lock file opens (read-only, so its permissions do not
        // matter) and its lock is free. A directory whose lock cannot be opened or taken is kept (P114 r2 #4).
        let Ok(lock) = std::fs::OpenOptions::new()
            .read(true)
            .open(entry.path().join(FORK_STAGING_LOCK))
        else {
            continue;
        };
        if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
            continue;
        }
        drop(super::HeldLock::new(lock));
        // F5-A: a dead copy's staging directory in `sessions/<cwd>/`, not a session folder.
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(path = %entry.path().display(), %error, "could not remove a stale fork staging directory");
        }
    }
}

/// A private directory in `parent` for a staged cut, locked for as long as the returned guard lives: the transcript is
/// session content, so other local users must not be able to read it while it is staged (owner-only on Unix).
#[allow(
    clippy::disallowed_methods,
    reason = "fork staging in `sessions/<cwd>/`, beside (never inside) any session folder: no session's writer owns it, and the target folder must not exist before the coherence check (P111). Moved in by `move_in` (§5.3)."
)]
fn private_staging_dir(parent: &Path) -> io::Result<ForkStaging> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(FORK_STAGING_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    // F5-A: fork staging in `sessions/<cwd>/`, beside (never inside) any session folder: no session's writer owns
    // it, and the target folder must not exist before the coherence check (P111). Moved in by `move_in` (§5.3).
    // at-rest: writer fork staging: every line written into it goes through at_rest::transform_whole (UpdateLineWriter::copy_line)
    let dir = builder.tempdir_in(parent)?;
    // The lock is taken under another name and only then renamed to `.lock` (the lock stays with the open file), so a
    // `.lock` a sweep can open is always one its copy has locked at some point: a copy suspended before it holds its
    // lock has no `.lock` yet, and the sweep keeps its directory (P114 r3 #2).
    let initializing = dir.path().join(FORK_STAGING_LOCK_INIT);
    // F5-A: the staging directory's own lock, outside any session folder.
    let lock = fuigo_config::owner_only_file_options(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true),
    )
    .open(&initializing)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let lock = super::HeldLock::new(lock);
    std::fs::rename(&initializing, dir.path().join(FORK_STAGING_LOCK))?; // F5-A: staging lock, outside any session folder
    Ok(ForkStaging {
        _lock: lock,
        dir,
        _created_cwd_dir: CreatedCwdDir(None),
    })
}

/// `path` relative to `target`'s folder: every write into the fork target names its file this way (design F5 §5.3).
fn rel_in<'p>(
    target: &fuigo_session_writer::SessionWriter,
    path: &'p Path,
) -> io::Result<&'p Path> {
    path.strip_prefix(target.dir()).map_err(|_| {
        io::Error::other(format!(
            "{} is outside the fork target {}",
            path.display(),
            target.dir().display()
        ))
    })
}

/// Counters produced by this copy that feed the fork target's summary, named so the same-typed counts cannot transpose.
struct ForkCounters {
    num_messages: usize,
    num_chat_messages: usize,
    cwd_switch_bookkeeping_generation: u64,
    inherited_prefix_len: Option<usize>,
}

/// Build the fork target's summary: counters from this copy, fork identity from `options`.
/// Every other field is either inherited from the source or reset as for a fresh session.
fn fork_summary(
    source: Summary,
    target_info: &Info,
    options: &CopySessionOptions,
    counters: ForkCounters,
) -> Summary {
    let target_worktree_identity =
        crate::session::worktree::worktree_identity_for_cwd(&target_info.cwd);
    let mut summary = Summary {
        info: target_info.clone(),
        workflow_child: options.workflow.as_ref().map(|w| w.child.clone()),
        cwd_generation: source.cwd_generation,
        previous_cwd: source.previous_cwd,
        pending_cwd_switch_reminder: None,
        cwd_switch_bookkeeping_generation: counters.cwd_switch_bookkeeping_generation,
        session_summary: source.session_summary,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        num_messages: counters.num_messages,
        num_chat_messages: counters.num_chat_messages,
        current_model_id: options
            .new_model_id
            .clone()
            .map(acp::ModelId::new)
            .unwrap_or(source.current_model_id),
        parent_session_id: options.parent_session_id.clone(),
        forked_at: Some(chrono::Utc::now()),
        collection_id: None,
        next_trace_turn: 0,
        chat_format_version: CHAT_FORMAT_VERSION,
        prompt_display_cwd: options.prompt_display_cwd.clone(),
        session_kind: Some(
            options
                .session_kind
                .clone()
                .unwrap_or_else(|| "fork".to_string()),
        ),
        fork_context_source: options.fork_context_source.clone(),
        fork_parent_prompt_id: options.fork_parent_prompt_id.clone(),
        inherited_prefix_len: counters.inherited_prefix_len,
        hidden: None,
        source_workspace_dir: options.source_workspace_dir.clone(),
        git_root_dir: None,
        git_remotes: Vec::new(),
        head_commit: source.head_commit,
        head_branch: source.head_branch,
        request_id: None,
        // Fresh local fuigo_home, not inherited from source: the fork lives on this machine.
        fuigo_home: crate::session::persistence::fuigo_home_string(),
        last_active_at: source.last_active_at,
        generated_title: source.generated_title,
        // A fork keeps the parent's title, so whether that title was set manually carries over too
        title_is_manual: source.title_is_manual,
        // A fork keeps the side line as it kept the title: the first real title replaces it
        side_title: source.side_title,
        // Re-derived from the target path, never inherited: the source's label describes the parent's worktree, not this one
        worktree_label: target_worktree_identity
            .as_ref()
            .map(|identity| identity.label.clone()),
        agent_name: source.agent_name,
        session_tool_policy: if options.session_kind.as_deref() == Some("subagent_fork") {
            crate::session::tool_policy::ToolPolicy::Pending
        } else {
            source.session_tool_policy
        },
        sandbox_profile: source.sandbox_profile,
        sandbox_profile_explicit: source.sandbox_profile_explicit,
        // A fork keeps the approval mode it was forked under
        permission_mode: source.permission_mode,
        reasoning_effort: source.reasoning_effort,
        context_window: source.context_window,
        last_turn_summary: source.last_turn_summary,
        last_turn_summary_prompt_id: source.last_turn_summary_prompt_id,
        // The parent's recap may describe work after the cut.
        last_recap: if options.target_prompt_index.is_some() {
            None
        } else {
            source.last_recap
        },
        // 1.0.36 item a: a fork of a governed session stays governed by the same launch policy.
        permission_policy: source.permission_policy,
        // A fork records its source's cutoffs; a source written before the fields gives its
        // `created_at`, what its own backfill would record. Only a fork that copied a new worktree judges that tree
        // from the copy time, recorded with the tree's root.
        rules_cutoff: source.rules_cutoff.or(Some(source.created_at)),
        project_rules_cutoff: options
            .project_rules_cutoff
            .or(source.project_rules_cutoff)
            .or(Some(source.created_at)),
        project_rules_root: match options.project_rules_cutoff {
            Some(_) => Some(
                fuigo_agent::prompt::agents_md::project_root(std::path::Path::new(
                    &target_info.cwd,
                ))
                .to_string_lossy()
                .into_owned(),
            ),
            None => source.project_rules_root,
        },
        // A copy that keeps the parent's model keeps the user's pin on it.
        model_pinned: source.model_pinned && options.new_model_id.is_none(),
        // A fork or worktree copy keeps the parent's cap while it keeps the parent's model.
        auto_window: source.auto_window && options.new_model_id.is_none(),
    };
    if options.session_kind.is_none()
        && let Some(identity) = &target_worktree_identity
    {
        summary.stamp_worktree_identity(identity);
        // An explicitly provided source still wins over the derived one.
        if let Some(source_workspace_dir) = &options.source_workspace_dir {
            summary.source_workspace_dir = Some(source_workspace_dir.clone());
        }
    }
    summary
}

/// Remove `announced_failed_servers` from a copied `announcement_state.json`, preserving every other field (including ones this build doesn't know).
/// A file that doesn't parse is left as copied: the next persist rewrites it.
fn clear_announced_failure_episodes(
    target: &fuigo_session_writer::SessionWriter,
    path: &Path,
) -> io::Result<()> {
    let bytes = std::fs::read(path)?;
    let Ok(mut state) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(());
    };
    let Some(fields) = state.as_object_mut() else {
        return Ok(());
    };
    if fields.remove("announced_failed_servers").is_none() {
        return Ok(());
    }
    target.replace_atomic_sync(
        rel_in(target, path)?,
        &serde_json::to_vec(&state).map_err(invalid_data)?,
    )
}

fn seed_signals_turn_from_usage(
    target: &fuigo_session_writer::SessionWriter,
    usage_path: &Path,
    signals_path: &Path,
) -> io::Result<()> {
    let data = match std::fs::read(usage_path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Ok(file) = serde_json::from_slice::<crate::session::usage_file::SessionUsageFile>(&data)
    else {
        return Ok(());
    };
    let Some(max_turn) = file.turns.iter().map(|turn| turn.turn_number).max() else {
        return Ok(());
    };
    let signals = crate::session::signals::SessionSignals {
        turn_count: max_turn,
        user_message_count: max_turn,
        ..Default::default()
    };
    target.replace_atomic_sync(
        rel_in(target, signals_path)?,
        &serde_json::to_vec(&signals).map_err(invalid_data)?,
    )
}

fn restamp_copied_usage(
    target: &fuigo_session_writer::SessionWriter,
    path: &Path,
    session_id: &acp::SessionId,
    max_turn: Option<u32>,
) -> io::Result<()> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Ok(mut file) =
        serde_json::from_slice::<crate::session::usage_file::SessionUsageFile>(&data)
    else {
        return Ok(());
    };
    file.session_id = session_id.to_string();
    if let Some(max_turn) = max_turn {
        // F4: exact totals at an old turn need the archived rows; the child's archive keeps only its own overflow.
        let dir = path.parent().unwrap_or(Path::new(""));
        file.merge_archive(dir)?;
        file.retain_turns_through(max_turn);
        let archive = dir.join(crate::session::usage_file::USAGE_ARCHIVE_FILE);
        let lines = file.drain_overflow()?;
        if lines.is_empty() {
            match target.remove_sync(rel_in(target, &archive)?) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        } else {
            target.replace_atomic_sync(rel_in(target, &archive)?, &lines)?;
        }
    }
    target.replace_atomic_sync(
        rel_in(target, path)?,
        &serde_json::to_vec_pretty(&file).map_err(invalid_data)?,
    )
}

/// Copy one optional sidecar file (plan, signals, tool state, ...) when enabled and present; reports whether a copy happened.
/// A sidecar that exists but is not a regular file is skipped with a warning rather than failing the fork.
fn copy_sidecar_file(
    target: &fuigo_session_writer::SessionWriter,
    enabled: bool,
    src: &Path,
    dst: &Path,
) -> io::Result<bool> {
    if !enabled {
        return Ok(false);
    }
    if !src.is_file() {
        if src.exists() {
            tracing::warn!(
                path = %src.display(),
                "sidecar is not a regular file; skipping copy",
            );
        }
        return Ok(false);
    }
    target.copy_in_sync(src, rel_in(target, dst)?)?;
    Ok(true)
}

fn fork_transcript_hints(
    source: &Path,
    target: &Path,
    options: &CopySessionOptions,
) -> Vec<(String, String)> {
    use fuigo_chat_state::CompactionMode;
    use fuigo_compaction_transcript::COMPACTION_DIR;

    if options.fork_filter {
        return Vec::new();
    }
    let segments = CompactionMode::default();
    let transcript = CompactionMode::Transcript;
    let hint = |mode: CompactionMode, path: &Path| {
        mode.transcript_hint(Some(&path.to_string_lossy())).unwrap()
    };
    let target_transcript = hint(transcript, &target.join(super::super::UPDATES_FILE));
    let target_segment_hint =
        if options.copy_compaction_segments && options.target_prompt_index.is_none() {
            hint(segments, &target.join(COMPACTION_DIR))
        } else {
            target_transcript.clone()
        };
    vec![
        (
            hint(segments, &source.join(COMPACTION_DIR)),
            target_segment_hint,
        ),
        (
            hint(transcript, &source.join(super::super::UPDATES_FILE)),
            target_transcript,
        ),
    ]
}

fn archive_timestamp(value: &str) -> Option<u64> {
    let time = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    u64::try_from(time.timestamp()).ok()
}

fn copy_cut_archive(
    assets: &mut ForkAssets<'_>,
    source: &Path,
    retained: &CopiedUpdates,
    checkpoint_files: &BTreeMap<String, Option<u64>>,
    prompt_index: usize,
) -> io::Result<usize> {
    use fuigo_compaction_transcript::{
        COMPACTION_DIR, INDEX_FILE, INDEX_HEADER, extract_keywords, parse_segment_index,
        render_index_row,
    };

    let dir = Path::new(COMPACTION_DIR);
    match std::fs::symlink_metadata(source.join(dir)) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    let mut segments = Vec::new();
    for entry in std::fs::read_dir(source.join(dir))? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && let Some(index) = name.to_str().and_then(parse_segment_index)
        {
            segments.push((index, name));
        }
    }
    segments.sort_unstable();

    let known_assets = assets.copied.clone();
    let first_excluded_checkpoint = checkpoint_files
        .iter()
        .filter_map(|(file, timestamp)| {
            (!retained.checkpoint_files.contains(file))
                .then_some(*timestamp)
                .flatten()
        })
        .min();
    let mut index_text = INDEX_HEADER.to_owned();
    let mut copied = 0;
    for (index, name) in segments {
        let relative = dir.join(name);
        let mut file = match open_beneath_nofollow(source, &relative) {
            Ok(file) => file,
            Err(BeneathRefusal::Refused(_)) => continue,
            Err(BeneathRefusal::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(BeneathRefusal::Io(error)) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        let metadata = text
            .split_once("## Segment metadata\n")
            .and_then(|(_, rest)| rest.split_once("\n\n"))
            .map_or("", |(metadata, _)| metadata);
        let field = |prefix| metadata.lines().find_map(|line| line.strip_prefix(prefix));
        let timestamp = field("- Timestamp: ").and_then(archive_timestamp);
        let mut checkpoint =
            field("- Checkpoint: ").map(|id| format!("compaction_checkpoints/{id}.json"));
        if checkpoint.is_none() && timestamp.is_some() {
            let mut matching = checkpoint_files
                .iter()
                .filter(|(_, stamp)| **stamp == timestamp);
            if let Some((file, _)) = matching.next()
                && matching.next().is_none()
            {
                checkpoint = Some(file.clone());
            }
        }
        let kept_checkpoint = checkpoint
            .as_ref()
            .is_some_and(|file| retained.checkpoint_files.contains(file));
        let excluded_checkpoint = !kept_checkpoint
            && checkpoint
                .as_ref()
                .is_some_and(|file| checkpoint_files.contains_key(file));
        let next_prompt = field("- Next prompt: ").and_then(|value| value.parse::<usize>().ok());
        let time_order = timestamp
            .zip(retained.first_excluded_at)
            .map(|(segment, cut)| segment.cmp(&cut));
        if excluded_checkpoint
            || (!kept_checkpoint
                && (next_prompt.is_some_and(|next| next > prompt_index.saturating_add(1))
                    || time_order == Some(std::cmp::Ordering::Greater)))
        {
            continue;
        }
        let turn_count = field("- Turn count: ")
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        let proven_kept = kept_checkpoint
            || (time_order == Some(std::cmp::Ordering::Less)
                && first_excluded_checkpoint
                    .is_none_or(|cut| timestamp.is_some_and(|time| time < cut)));
        if let Some(rewritten) =
            assets.rewrite_text(&text, None, (!proven_kept).then_some(&known_assets))?
        {
            text = rewritten;
        }
        let summary = text
            .split_once("## Summary (curated by compaction step)\n\n")
            .map_or("", |(_, rest)| rest.split("\n## ").next().unwrap_or(rest));
        let keywords = extract_keywords(summary);
        index_text.push_str(&render_index_row(index, turn_count, text.len(), &keywords));
        assets.publish()?;
        assets
            .target
            .replace_atomic_sync(&relative, text.as_bytes())?;
        copied += 1;
    }
    if copied > 0 {
        assets
            .target
            .replace_atomic_sync(dir.join(INDEX_FILE), index_text.as_bytes())?;
        copied += 1;
    }
    Ok(copied)
}

/// Copy the `compaction_checkpoints/{uuid}.json` files referenced by the retained records; returns how many copied.
/// Records are user-editable data, so only the exact path shape this feature writes may resolve and symlinks are never followed.
/// Dangling references are skipped rather than failing the fork (otherwise every /rewind in the target session would fail).
fn copy_referenced_checkpoints(
    assets: &mut ForkAssets<'_>,
    checkpoint_files: &BTreeSet<String>,
    source_session_dir: &Path,
    source_id: &acp::SessionId,
) -> io::Result<usize> {
    if checkpoint_files.is_empty() {
        return Ok(0);
    }
    // The per-file `symlink_metadata` below only vets the final path component
    // So the intermediate `compaction_checkpoints` dir must itself be a real directory
    // A symlinked dir would resolve every matching name outside the session
    match std::fs::symlink_metadata(source_session_dir.join("compaction_checkpoints")) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(meta) => {
            tracing::warn!(
                file_type = ?meta.file_type(),
                session_id = %source_id,
                "compaction_checkpoints is not a real directory; skipping checkpoint copy",
            );
            return Ok(0);
        }
        // Dir gone means every record is dangling; same policy as a missing checkpoint file
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::warn!(
                session_id = %source_id,
                "compaction_checkpoints directory missing; skipping checkpoint copy",
            );
            return Ok(0);
        }
        Err(error) => return Err(error),
    }
    let mut copied = 0usize;
    for checkpoint_file in checkpoint_files {
        let relative = Path::new(checkpoint_file);
        // A doctored record path must not address other session files (e.g. the fork's rewritten updates.jsonl).
        let well_formed = relative.parent() == Some(Path::new("compaction_checkpoints"))
            && relative.extension() == Some("json".as_ref());
        if !well_formed {
            tracing::warn!(
                checkpoint_file = %checkpoint_file,
                session_id = %source_id,
                "skipping compaction checkpoint with unexpected path during copy",
            );
            continue;
        }
        let src = source_session_dir.join(relative);
        match std::fs::symlink_metadata(&src) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(meta) => {
                // This feature only ever writes regular files, so don't follow symlinks planted in the source session
                tracing::warn!(
                    path = %src.display(),
                    file_type = ?meta.file_type(),
                    session_id = %source_id,
                    "compaction checkpoint source is not a regular file; skipping copy",
                );
                continue;
            }
            // Already-dangling record (e.g. a chained fork of a broken session): the copy can't invent the file, so don't fail.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                tracing::warn!(
                    path = %src.display(),
                    session_id = %source_id,
                    "compaction checkpoint file missing from source; skipping copy",
                );
                continue;
            }
            Err(error) => return Err(error),
        }
        // Read through the checkpoint reader, which never follows a symlink even one swapped in after the check
        // above (P146); a file it refuses is skipped like a missing one.
        let mut bytes = match crate::extensions::notification::read_contained_checkpoint(
            source_session_dir,
            checkpoint_file,
        ) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                tracing::warn!(path = %src.display(), session_id = %source_id, %error,
                    "compaction checkpoint refused or missing; skipping copy");
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Ok(mut file) = serde_json::from_slice::<CompactionCheckpointFile>(&bytes)
            && file.schema_version == 1
            && assets.rewrite_chat(&mut file.compacted_history, None)?
        {
            bytes = serde_json::to_vec_pretty(&file).map_err(invalid_data)?;
            assets.publish()?;
        }
        assets.target.replace_atomic_sync(relative, &bytes)?;
        copied += 1;
    }
    Ok(copied)
}

fn invalid_data(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}
