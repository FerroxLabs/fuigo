use std::collections::{HashSet, VecDeque};

use similar::ChangeTag;
use unicode_segmentation::UnicodeSegmentation;

use crate::app::agent_view::CardId;
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::tool::ToolCallBlock;
use crate::scrollback::entry::EntryId;
use crate::scrollback::state::ScrollbackState;

const LIMIT: usize = 64 * 1024;

pub(crate) fn record(out: &mut String, label: &str, text: &str) {
    for line in text.split('\n') {
        out.push_str(label);
        out.push(' ');
        for c in line.chars() {
            if c == '\t' {
                out.push_str("    ");
            } else if ('\u{2500}'..='\u{257f}').contains(&c) {
                use std::fmt::Write as _;
                let _ = write!(out, "U+{:04X}", c as u32);
            } else if fuigo_tty_utils::is_unsafe_display_char(c) {
                out.extend(c.escape_unicode());
            } else {
                out.push(c);
            }
        }
        out.push_str("\r\n");
    }
}

pub(super) fn tool_name(tool: &ToolCallBlock) -> &str {
    match tool {
        ToolCallBlock::Execute(_) => "Execute",
        ToolCallBlock::Read(_) => "Read",
        ToolCallBlock::Edit(_) => "Edit",
        ToolCallBlock::ListDir(_) => "List directory",
        ToolCallBlock::Search(_) => "Search",
        ToolCallBlock::WebFetch(_) => "Fetch web page",
        ToolCallBlock::WebSearch(_) => "Search the web",
        ToolCallBlock::IntegrationSearch(_) => "Find server tool",
        ToolCallBlock::UseTool(b) => &b.tool_name,
        ToolCallBlock::MemorySearch(_) => "Search memory",
        ToolCallBlock::SentMessage(_) => "Send message",
        ToolCallBlock::Skill(b) | ToolCallBlock::Other(b) => &b.name,
        ToolCallBlock::Lifecycle(_) => "Hook",
    }
}

pub(super) fn diff(out: &mut String, hunks: &[fuigo_pager_diff::DiffHunk], limit: usize) {
    for (i, hunk) in hunks.iter().enumerate() {
        record(out, "Hunk", &(i + 1).to_string());
        for line in hunk {
            if out.len() >= limit {
                record(out, "Notice", "More changes in F7 review.");
                return;
            }
            let label = match line.tag {
                ChangeTag::Delete => format!("Removed old line {}", line.lo),
                ChangeTag::Insert => format!("Added new line {}", line.ln),
                ChangeTag::Equal => format!("Context line {}", line.ln),
            };
            record(
                out,
                &label,
                line.text.strip_suffix('\n').unwrap_or(&line.text),
            );
        }
    }
}

pub(super) fn describe(out: &mut String, block: &RenderBlock, review: bool) {
    let (label, text) = match block {
        RenderBlock::Stub(b) => ("Notice", b.text.clone()),
        RenderBlock::UserPrompt(b) if !review => {
            let kind = if b.is_bash {
                "command"
            } else if !b.skill_token_ranges.is_empty() {
                "skill prompt"
            } else {
                "message"
            };
            (
                "You sent",
                format!(
                    "{kind}, {} characters, {} images",
                    b.text.chars().count(),
                    b.sent_image_numbers.len()
                ),
            )
        }
        RenderBlock::UserPrompt(b) => ("You sent", b.text.clone()),
        RenderBlock::AgentMessage(b) => ("Assistant", b.copy_text(false)),
        RenderBlock::Thinking(b) => ("Working", b.copy_text(false)),
        RenderBlock::System(b) => ("Notice", b.text.clone()),
        RenderBlock::SessionEvent(b) => {
            use crate::scrollback::blocks::SessionEvent;
            match &b.event {
                SessionEvent::TurnCompleted { .. } => ("Reply", "complete".into()),
                SessionEvent::TurnFailed { .. } => ("Error", b.event.message()),
                _ => ("Notice", b.event.message()),
            }
        }
        RenderBlock::BgTask(_) => (
            "Background task",
            block.searchable_text().unwrap_or_default(),
        ),
        RenderBlock::Subagent(_) => ("Agent", block.searchable_text().unwrap_or_default()),
        RenderBlock::Workflow(_) => ("Workflow", block.searchable_text().unwrap_or_default()),
        RenderBlock::Btw(_) => ("Side answer", block.searchable_text().unwrap_or_default()),
        RenderBlock::ContextInfo(_) => ("Context", block.searchable_text().unwrap_or_default()),
        RenderBlock::ToolCall(tool) => {
            let target = block.copy_meta().unwrap_or_default();
            if let ToolCallBlock::Edit(edit) = tool {
                record(out, "File changes", &edit.path);
                if edit.hunks.is_empty() {
                    record(out, "Notice", "Diff unavailable.");
                } else {
                    diff(out, &edit.hunks, if review { usize::MAX } else { 4096 });
                }
            } else if let Some(output) = block.copy_text(false) {
                let text = if review {
                    &output
                } else {
                    output
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or_default()
                };
                if !text.is_empty() {
                    record(out, "Tool output", text);
                }
            }
            ("Tool", format!("{} {target}", tool_name(tool)))
        }
    };
    record(out, label, &text);
}

#[derive(Debug)]
pub(crate) enum Delta {
    Row(EntryId),
    Text(EntryId, &'static str, String),
    End(EntryId),
    Discard(EntryId),
    Record(String),
}

#[derive(Debug, Default)]
pub(crate) struct Transcript {
    queue: VecDeque<Delta>,
    bytes: usize,
    gap: bool,
    waiting: Option<(CardId, bool)>,
    spoken: HashSet<EntryId>,
    tail: Option<(EntryId, &'static str, String)>,
}

impl Transcript {
    pub(crate) fn push(&mut self, delta: Delta) {
        let bytes = match &delta {
            Delta::Text(_, _, text) | Delta::Record(text) => text.len(),
            _ => 0,
        } + std::mem::size_of::<Delta>();
        if bytes > LIMIT || self.bytes.saturating_add(bytes) > LIMIT {
            self.queue.clear();
            self.bytes = 0;
            self.tail = None;
            self.gap = true;
        }
        if bytes <= LIMIT {
            self.queue.push_back(delta);
            self.bytes += bytes;
        }
    }

    pub(super) fn close(&mut self, out: &mut String) {
        if let Some((id, label, tail)) = self.tail.take()
            && !tail.is_empty()
        {
            record(out, label, &tail);
            self.spoken.insert(id);
        }
    }

    pub(super) fn drain(&mut self, sb: &ScrollbackState, out: &mut String) {
        if std::mem::take(&mut self.gap) {
            record(
                out,
                "Notice",
                "Output skipped. Use /transcript to review the saved text.",
            );
        }
        let discarded: HashSet<_> = self
            .queue
            .iter()
            .filter_map(|delta| match delta {
                Delta::Discard(id) => Some(*id),
                _ => None,
            })
            .collect();
        while let Some(delta) = self.queue.pop_front() {
            if out.len() >= LIMIT {
                self.queue.clear();
                self.tail = None;
                record(out, "Notice", "More output in /transcript.");
                break;
            }
            match delta {
                Delta::Row(id) if !discarded.contains(&id) => {
                    if let Some(entry) = sb.get_by_id(id) {
                        self.close(out);
                        describe(out, &entry.block, false);
                    }
                }
                Delta::Record(line) => {
                    self.close(out);
                    out.push_str(&line);
                }
                Delta::End(id) => {
                    if self
                        .tail
                        .as_ref()
                        .is_some_and(|(active, _, _)| *active == id)
                    {
                        self.close(out);
                    }
                }
                Delta::Discard(id) => {
                    if self
                        .tail
                        .as_ref()
                        .is_some_and(|(active, _, _)| *active == id)
                    {
                        self.tail = None;
                    }
                    if self.spoken.remove(&id) {
                        record(out, "Notice", "Previous answer attempt withdrawn.");
                    }
                }
                Delta::Text(id, label, text) if !discarded.contains(&id) => {
                    if self
                        .tail
                        .as_ref()
                        .is_some_and(|(active, _, _)| *active != id)
                    {
                        self.close(out);
                    }
                    let (_, _, tail) = self.tail.get_or_insert_with(|| (id, label, String::new()));
                    tail.push_str(&text);
                    while let Some((cut, skip)) = boundary(tail) {
                        record(out, label, &tail[..cut]);
                        tail.drain(..cut + skip);
                        self.spoken.insert(id);
                    }
                }
                _ => {}
            }
        }
        self.bytes = 0;
    }

    pub(super) fn background(
        &mut self,
        sb: &ScrollbackState,
        waiting: Option<(CardId, bool)>,
    ) -> Option<(&'static str, bool)> {
        use crate::scrollback::blocks::SessionEvent;
        let ended = self
            .queue
            .drain(..)
            .filter_map(|delta| {
                let Delta::Row(id) = delta else { return None };
                let RenderBlock::SessionEvent(event) = &sb.get_by_id(id)?.block else {
                    return None;
                };
                match &event.event {
                    SessionEvent::TurnCompleted { .. } => Some("Reply complete"),
                    SessionEvent::TurnFailed { .. } => Some("Error. Open the session to review."),
                    SessionEvent::TurnCancelled { .. } => Some("Stopped"),
                    _ => None,
                }
            })
            .next_back();
        self.bytes = 0;
        self.tail = None;
        let newly_waiting = waiting.is_some() && waiting != self.waiting;
        self.waiting = waiting;
        if newly_waiting {
            Some(("Waiting for your answer", true))
        } else {
            ended.map(|status| (status, false))
        }
    }

    pub(crate) fn new_attempt(&mut self) {
        self.spoken.clear();
    }
}

fn boundary(text: &str) -> Option<(usize, usize)> {
    let mut word = None;
    for (position, (i, grapheme)) in text.grapheme_indices(true).enumerate() {
        if grapheme == "\n" || grapheme == "\r\n" {
            return Some((i, grapheme.len()));
        }
        if grapheme == " " {
            if i > 0 && text[..i].ends_with(['.', '?', '!']) {
                return Some((i, 1));
            }
            if i > 0 {
                word = Some(i);
            }
        }
        if position >= 240
            && let Some(i) = word
        {
            return Some((i, 1));
        }
        if position >= 1024 || i >= 4096 {
            return Some((i, 0));
        }
    }
    if text.len() >= 8192 {
        let mut cut = 4096;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return Some((cut, 0));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarding_an_attempt_drops_its_unspoken_tail() {
        let sb = ScrollbackState::new();
        let mut transcript = Transcript::default();
        let mut spoken = String::new();
        let prior = EntryId::new(1);
        transcript.push(Delta::Text(
            prior,
            "Assistant",
            "First attempt\nUnfinished".into(),
        ));
        transcript.drain(&sb, &mut spoken);
        assert_eq!(spoken, "Assistant First attempt\r\n");

        let next = EntryId::new(2);
        transcript.push(Delta::Discard(prior));
        transcript.push(Delta::Text(next, "Assistant", "Try ".into()));
        transcript.push(Delta::Text(next, "Assistant", "again.\n".into()));
        transcript.drain(&sb, &mut spoken);
        assert_eq!(
            spoken,
            concat!(
                "Assistant First attempt\r\n",
                "Notice Previous answer attempt withdrawn.\r\n",
                "Assistant Try again.\r\n",
            )
        );
    }
}
