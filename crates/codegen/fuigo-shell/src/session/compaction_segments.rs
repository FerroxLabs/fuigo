//! Shell-side dispatch on [`CompactionMode`].
//!
//! Layering (do NOT collapse): the mode decision and hint text sit in [`CompactionMode`].
//! The markdown render sits in `fuigo-compaction-transcript`, disk I/O in `StorageAdapter`.
use super::SessionActor;
use crate::extensions::notification::CompactionSegmentFile;
use fuigo_chat_state::CompactionMode;
use fuigo_chat_state::compaction_utils::format_compact_summary;
use fuigo_compaction_transcript::COMPACTION_DIR;
use fuigo_sampling_types::ConversationItem;
impl SessionActor {
    /// Prepare a segment write for the epoch-checked commit.
    pub(super) fn compaction_segment(
        &self,
        items: Vec<ConversationItem>,
        summary: &str,
    ) -> Option<CompactionSegmentFile> {
        let detail = self.compaction.compaction_mode.segment_detail()?;
        Some(CompactionSegmentFile {
            items,
            summary: format_compact_summary(summary),
            detail,
            checkpoint: None,
            timestamp: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        })
    }
    /// Pointer appended to the summary: where pre-compaction history lives (`updates.jsonl` for `Transcript`, the `compaction/` store otherwise).
    pub(crate) fn transcript_hint(&self) -> Option<String> {
        let mode = self.compaction.compaction_mode;
        let location = match mode {
            CompactionMode::Summary => None,
            CompactionMode::Transcript => self.get_transcript_path(),
            CompactionMode::Segments(_) => Some(
                crate::session::persistence::session_dir(&self.session_info)
                    .join(COMPACTION_DIR)
                    .to_string_lossy()
                    .into_owned(),
            ),
        };
        mode.transcript_hint(location.as_deref())
    }
}
