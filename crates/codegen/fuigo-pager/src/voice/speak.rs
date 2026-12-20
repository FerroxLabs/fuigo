//! Streams the active agent's live assistant text to the local player.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, LazyLock},
};

use agent_client_protocol::{ContentBlock, SessionUpdate};
use fuigo_voice::{
    SharedVoiceAuth, VoiceConfig,
    tts::{TtsClient, TtsError, speech_url},
};

use crate::app::{
    agent::{AgentId, AgentState},
    app_view::{ActiveView, AppView},
};

pub(crate) const NEEDS_KEY: &str = "Voice mode needs a Flux Router key. Get one at fluxrouter.ai, then run `fuigo login --provider flux` or set FUIGO_API_KEY.";
const NOTICE: &str = "Voice mode opens the mic only while recording. Cloud recordings go to Flux and Groq Whisper. Spoken reply text goes to Flux and OpenAI or xAI. Fuigo stores no audio. At the default cap, replies cost about $0.04 or less. A short cloud recording costs about $0.02, and longer recordings are billed by duration.";
const REST: &str = "The rest is on screen.";

type SpeechFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub(crate) trait Speak: Send + Sync {
    fn speak(
        self: Arc<Self>,
        config: VoiceConfig,
        auth: SharedVoiceAuth,
        text: String,
    ) -> SpeechFuture<Result<(), TtsError>>;
}

impl Speak for TtsClient {
    fn speak(
        self: Arc<Self>,
        config: VoiceConfig,
        auth: SharedVoiceAuth,
        text: String,
    ) -> SpeechFuture<Result<(), TtsError>> {
        Box::pin(async move { TtsClient::speak(&self, &config, &auth, &text).await })
    }
}

pub(crate) enum SpeakerEvent {
    Checked(Result<TtsClient, String>),
    Played(Result<(), TtsError>),
}

#[derive(Default)]
pub(crate) struct Speaker {
    check: Option<SpeechFuture<Result<TtsClient, String>>>,
    backend: Option<Arc<dyn Speak>>,
    playing: Option<SpeechFuture<Result<(), TtsError>>>,
    queued: VecDeque<String>,
    turn: Option<(AgentId, String, SpokenText)>,
    muted: HashMap<AgentId, String>,
    noticed: bool,
}

impl Speaker {
    pub(crate) fn enabled(&self) -> bool {
        self.backend.is_some()
    }

    pub(crate) fn checking(&self) -> bool {
        self.check.is_some()
    }

    #[cfg(test)]
    pub(crate) fn playing(&self) -> bool {
        self.playing.is_some()
    }

    pub(crate) fn esc_can_interrupt(&self) -> bool {
        self.playing.is_some()
            || !self.queued.is_empty()
            || self
                .turn
                .as_ref()
                .is_some_and(|(_, _, text)| !text.finished)
    }

    pub(crate) fn check(
        &mut self,
        config: &VoiceConfig,
        auth: SharedVoiceAuth,
    ) -> Result<(), String> {
        let endpoint = speech_url(config).map_err(|error| error.to_string())?;
        self.check = Some(Box::pin(async move {
            if auth.bearer_for(endpoint.as_str()).await.is_none() {
                return Err(NEEDS_KEY.to_owned());
            }
            TtsClient::new().map_err(|error| error.to_string())
        }));
        Ok(())
    }

    pub(crate) async fn next_event(&mut self) -> SpeakerEvent {
        if let Some(check) = self.check.as_mut() {
            SpeakerEvent::Checked(check.await)
        } else if let Some(playing) = self.playing.as_mut() {
            SpeakerEvent::Played(playing.await)
        } else {
            std::future::pending().await
        }
    }

    pub(crate) fn disable(&mut self) {
        self.check = None;
        self.backend = None;
        self.interrupt();
    }

    pub(crate) fn interrupt(&mut self) {
        if let Some((id, prompt, _)) = self.turn.take() {
            self.muted.insert(id, prompt);
        }
        self.playing = None;
        self.queued.clear();
    }

    pub(crate) fn mute(&mut self, id: AgentId, prompt: &str) {
        if self
            .turn
            .as_ref()
            .is_some_and(|(owner, pid, _)| *owner == id && pid == prompt)
        {
            self.interrupt();
        } else {
            self.muted.insert(id, prompt.to_owned());
        }
    }

    pub(crate) fn recording_started(&mut self, id: AgentId, prompt: Option<&str>) {
        self.interrupt();
        if self.enabled()
            && let Some(prompt) = prompt
        {
            self.mute(id, prompt);
        }
    }

    /// `first` is true only for the chunk that starts the prompt's assistant text; a turn is
    /// never opened from any later chunk, so text the speaker did not see from the start stays silent.
    pub(crate) fn receive(
        &mut self,
        id: AgentId,
        prompt: &str,
        first: bool,
        update: &SessionUpdate,
        config: &VoiceConfig,
    ) {
        let SessionUpdate::AgentMessageChunk(chunk) = update else {
            return;
        };
        let ContentBlock::Text(chunk) = &chunk.content else {
            return;
        };
        if !self.enabled() || self.muted.get(&id).is_some_and(|muted| muted == prompt) {
            return;
        }
        self.muted.remove(&id);
        if !self
            .turn
            .as_ref()
            .is_some_and(|(owner, pid, _)| *owner == id && pid == prompt)
        {
            if !first {
                return;
            }
            if let Some((_, _, mut text)) = self.turn.take() {
                text.finish(&mut self.queued);
            }
            self.turn = Some((
                id,
                prompt.to_owned(),
                SpokenText::new(config.speak_max_chars),
            ));
        }
        if let Some((_, _, text)) = self.turn.as_mut() {
            text.push(&chunk.text, &mut self.queued);
        }
    }

    fn start_next(&mut self, config: &VoiceConfig, auth: Option<&SharedVoiceAuth>) {
        if self.playing.is_none()
            && let (Some(backend), Some(auth)) = (&self.backend, auth)
            && let Some(text) = self.queued.pop_front()
        {
            self.playing = Some(backend.clone().speak(config.clone(), auth.clone(), text));
        }
    }

    #[cfg(test)]
    pub(crate) fn enable_for_test(&mut self, backend: Arc<dyn Speak>) {
        self.backend = Some(backend);
    }
}

pub(crate) fn handle_event(app: &mut AppView, event: SpeakerEvent) {
    match event {
        SpeakerEvent::Checked(result) => {
            app.speaker.check = None;
            match result {
                Ok(client) => {
                    app.speaker.backend = Some(Arc::new(client));
                    for (&id, agent) in &app.agents {
                        if agent.session.state.is_turn_running()
                            && let Some(prompt) = &agent.session.current_prompt_id
                        {
                            app.speaker.mute(id, prompt);
                        }
                    }
                    app.show_toast("Voice mode on. Press Ctrl+Space or F8 to talk.");
                    show_notice(app);
                }
                Err(message) => app.show_toast(&message),
            }
        }
        SpeakerEvent::Played(result) => {
            app.speaker.playing = None;
            if let Err(error) = result {
                app.speaker.interrupt();
                if matches!(error, TtsError::PaidPlan) {
                    app.disable_voice_talk();
                }
                app.show_toast(&error.to_string());
            }
        }
    }
}

fn show_notice(app: &mut AppView) {
    if !app.speaker.noticed
        && let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        app.speaker.noticed = true;
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::system(
                NOTICE.to_owned(),
            ));
    }
}

/// Keep playback tied to the visible turn and flush its last fragment on completion.
pub(crate) fn advance(app: &mut AppView) {
    let speaker = &mut app.speaker;
    if !speaker.enabled() {
        return;
    }
    speaker.muted.retain(|id, _| app.agents.contains_key(id));
    if let Some((id, prompt, text)) = speaker.turn.as_mut() {
        if app.active_view != ActiveView::Agent(*id)
            || app.voice_state.listening()
            || app.voice_state.pending_cold_start()
            || app.reconnect_pending
            || app.agents.get(id).is_none_or(|agent| {
                agent.attached_as_viewer
                    || agent.active_subagent.is_some()
                    || matches!(agent.session.state, AgentState::TurnCancelling)
            })
        {
            speaker.interrupt();
        } else if app.agents[&*id].session.current_prompt_id.as_deref() != Some(prompt.as_str())
            || !app.agents[&*id].session.state.is_turn_running()
        {
            text.finish(&mut speaker.queued);
        }
    }
    speaker.start_next(&app.voice_config, app.voice_auth.as_ref());
    show_notice(app);
}

struct SpokenText {
    pending: String,
    sentence: String,
    fence: Option<(char, usize, usize, usize)>,
    continuation: bool,
    inline_code: Option<usize>,
    skipped: bool,
    remaining: usize,
    finished: bool,
}

impl SpokenText {
    fn new(max_chars: usize) -> Self {
        Self {
            pending: String::new(),
            sentence: String::new(),
            fence: None,
            continuation: false,
            inline_code: None,
            skipped: false,
            remaining: max_chars,
            finished: false,
        }
    }

    fn push(&mut self, text: &str, output: &mut VecDeque<String>) {
        if self.finished {
            return;
        }
        self.pending.push_str(text);
        while let Some(end) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=end).collect();
            self.line(&line, output);
            if self.finished {
                return;
            }
        }
        let (_, line) = container_text(&self.pending);
        let prose = if self.continuation {
            &self.pending
        } else {
            line
        };
        if self.fence.is_none()
            && self.inline_code.is_none()
            && !prose.contains(['`', '|'])
            && (self.continuation || (!prose.starts_with('~') && !indented_code(prose)))
            && let Some(end) = sentence_end(prose)
        {
            let end = self.pending.len() - prose.len() + end;
            let prefix: String = self.pending.drain(..end).collect();
            self.prose(
                if self.continuation {
                    &prefix
                } else {
                    container_text(&prefix).1
                },
                output,
            );
            self.continuation = true;
        }
    }

    fn line(&mut self, line: &str, output: &mut VecDeque<String>) {
        if std::mem::take(&mut self.continuation) {
            self.prose(line, output);
            return;
        }
        let (quotes, body) = if self.fence.is_some() {
            quote_text(line)
        } else {
            container_text(line)
        };
        let trimmed = body.trim();
        let marker = trimmed.chars().next().filter(|ch| matches!(*ch, '`' | '~'));
        let run = marker.map_or(0, |ch| {
            trimmed.bytes().take_while(|byte| *byte == ch as u8).count()
        });
        if let Some((fence, width, opening_quotes, closing_indent)) = self.fence {
            if quotes == opening_quotes
                && body.len() - body.trim_start_matches([' ', '\t']).len() <= closing_indent
                && marker == Some(fence)
                && run >= width
                && trimmed[run..].trim().is_empty()
            {
                self.fence = None;
            }
        } else if self.inline_code.is_none()
            && run >= 3
            && (marker == Some('~') || !trimmed[run..].contains('`'))
        {
            let quote_body = quote_text(line).1;
            let indent = body.len() - body.trim_start_matches([' ', '\t']).len();
            let closing_indent = (quote_body.len() - body.len() + 3).max(indent);
            self.fence = marker.map(|ch| (ch, run, quotes, closing_indent));
            if !self.skipped {
                self.flush_sentence(output);
                self.emit("(code is on screen)", output);
                self.skipped = true;
            }
        } else if !trimmed.contains('|') && !indented_code(body) {
            self.prose(trimmed, output);
        }
    }

    fn prose(&mut self, text: &str, output: &mut VecDeque<String>) {
        static LINKS: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
            regex::Regex::new(r"\[([^\[\]]+)\]\(https?://[^\s]+?\)|<?(?:https?://|www\.)[^\s<>]+>?")
                .map_err(|error| tracing::error!(%error, "voice link pattern did not compile"))
                .ok()
        });
        let mut visible = String::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once('`') {
            if self.inline_code.is_none() {
                visible.push_str(before);
                visible.push(' ');
            }
            let width = 1 + after.bytes().take_while(|byte| *byte == b'`').count();
            match self.inline_code {
                None => self.inline_code = Some(width),
                Some(open) if open == width => self.inline_code = None,
                Some(_) => {}
            }
            rest = &after[width - 1..];
        }
        if self.inline_code.is_none() {
            visible.push_str(rest);
        }
        let clean = match LINKS.as_ref() {
            Some(links) => links.replace_all(&visible, "$1"),
            None => std::borrow::Cow::Borrowed(visible.as_str()),
        };
        for word in clean.split_whitespace() {
            if !self.sentence.is_empty() {
                self.sentence.push(' ');
            }
            self.sentence.push_str(word);
            if sentence_terminator(word) {
                self.flush_sentence(output);
            }
            if self.finished {
                return;
            }
        }
    }

    fn emit(&mut self, text: &str, output: &mut VecDeque<String>) {
        if self.finished || text.is_empty() {
            return;
        }
        let stop = text.char_indices().nth(self.remaining).map(|(end, _)| end);
        let mut spoken = &text[..stop.unwrap_or(text.len())];
        self.remaining -= spoken.chars().count();
        // The Flux request limit also applies when the per-turn preference is higher.
        while let Some((end, _)) = spoken.char_indices().nth(4096) {
            output.push_back(spoken[..end].to_owned());
            spoken = &spoken[end..];
        }
        if !spoken.trim().is_empty() {
            output.push_back(spoken.trim().to_owned());
        }
        if stop.is_some() {
            output.push_back(REST.to_owned());
            self.finished = true;
        }
    }

    fn flush_sentence(&mut self, output: &mut VecDeque<String>) {
        let sentence = std::mem::take(&mut self.sentence);
        self.emit(&fuigo_secrets::redact_secrets(&sentence), output);
    }

    fn finish(&mut self, output: &mut VecDeque<String>) {
        if !self.finished {
            let last = std::mem::take(&mut self.pending);
            // Without a newline a closing fence is still a fence.
            self.line(&last, output);
            self.flush_sentence(output);
            self.finished = true;
        }
    }
}

fn quote_text(mut line: &str) -> (usize, &str) {
    let mut quotes = 0;
    while let Some(quoted) = line.trim_start_matches([' ', '\t']).strip_prefix('>') {
        line = quoted.strip_prefix(' ').unwrap_or(quoted);
        quotes += 1;
    }
    (quotes, line)
}

fn container_text(mut line: &str) -> (usize, &str) {
    let mut quotes = 0;
    loop {
        let (depth, body) = quote_text(line);
        quotes += depth;
        if indented_code(body) {
            return (quotes, body);
        }
        let trimmed = body.trim_start_matches([' ', '\t']);
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        let item = if (1..=9).contains(&digits) {
            trimmed[digits..].strip_prefix(['.', ')'])
        } else {
            trimmed.strip_prefix(['-', '+', '*'])
        };
        match item.and_then(|item| item.strip_prefix([' ', '\t'])) {
            Some(body) => line = body,
            None => return (quotes, body),
        }
    }
}

fn indented_code(line: &str) -> bool {
    line.starts_with("    ") || line.trim_start_matches(' ').starts_with('\t')
}

fn sentence_terminator(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', '”', '’', ')', ']', '*'])
        .ends_with(['.', '!', '?', '。', '！', '？'])
}

fn sentence_end(text: &str) -> Option<usize> {
    let mut end = None;
    let mut start = 0;
    for (offset, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if sentence_terminator(&text[start..offset]) {
                end = Some(offset + ch.len_utf8());
            }
            start = offset + ch.len_utf8();
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::{ContentChunk, ToolCall, ToolCallId};

    #[test]
    fn spoken_text_omits_fences_tables_and_urls() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        for chunk in [
            "The fix is ready.\n``",
            "`rust\nsecret();\n```\n",
            "> ~~~\n> also_hidden();\n> ~~~~\n",
            "Name | Result\n--- | ---\n",
            "| private | output |\n",
            "See [the docs](https://example.test/docs) or https://example.test/path\n",
        ] {
            text.push(chunk, &mut output);
        }
        text.finish(&mut output);

        assert_eq!(
            output,
            [
                "The fix is ready.",
                "(code is on screen)",
                "See the docs or"
            ]
        );
    }

    #[test]
    fn the_first_complete_sentence_can_play_before_the_turn_finishes() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        text.push("The number is 3.", &mut output);
        assert!(output.is_empty());
        text.push("14. The next", &mut output);
        assert_eq!(output.pop_front().as_deref(), Some("The number is 3.14."));
        text.push(" sentence is here! ", &mut output);
        assert_eq!(
            output.pop_front().as_deref(),
            Some("The next sentence is here!")
        );
    }

    #[test]
    fn inline_code_after_a_spoken_sentence_is_skipped_without_opening_a_fence() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        text.push("The first sentence. ", &mut output);
        text.push(
            "```inline``` is still on the same line.\nThe next line follows.\n",
            &mut output,
        );
        assert_eq!(
            output,
            [
                "The first sentence.",
                "is still on the same line.",
                "The next line follows."
            ]
        );
    }

    #[test]
    fn the_character_cap_spans_sentences_and_adds_one_notice() {
        let mut text = SpokenText::new(8);
        let mut output = VecDeque::new();
        text.push("Oui. café noir! ", &mut output);
        text.push("Still over the limit.", &mut output);
        text.finish(&mut output);
        assert_eq!(output, ["Oui.", "café", REST]);
    }

    #[test]
    fn the_speaker_uses_assistant_output_only() {
        let mut speaker = Speaker::default();
        speaker.enable_for_test(Arc::new(SilentPlayer));
        let config = VoiceConfig::default();
        let id = AgentId(0);
        let chunk = || {
            ContentChunk::new(ContentBlock::Text(agent_client_protocol::TextContent::new(
                "Do not read this out. ",
            )))
        };
        speaker.receive(
            id,
            "turn",
            true,
            &SessionUpdate::AgentThoughtChunk(chunk()),
            &config,
        );
        speaker.receive(
            id,
            "turn",
            true,
            &SessionUpdate::UserMessageChunk(chunk()),
            &config,
        );
        speaker.receive(
            id,
            "turn",
            true,
            &SessionUpdate::ToolCall(ToolCall::new(ToolCallId::new("tool"), "Tool output.")),
            &config,
        );
        assert!(speaker.queued.is_empty());
        speaker.receive(
            id,
            "turn",
            true,
            &SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                agent_client_protocol::TextContent::new("Read this. "),
            ))),
            &config,
        );
        assert_eq!(speaker.queued, ["Read this."]);
    }
}

#[cfg(test)]
pub(crate) struct SilentPlayer;

#[cfg(test)]
impl Speak for SilentPlayer {
    fn speak(
        self: Arc<Self>,
        _: VoiceConfig,
        _: SharedVoiceAuth,
        _: String,
    ) -> SpeechFuture<Result<(), TtsError>> {
        Box::pin(std::future::pending())
    }
}

#[cfg(test)]
mod r383_tests {
    use super::*;

    #[test]
    fn r383_redacts_a_secret_split_across_chunks_before_queueing() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        let body = "a".repeat(32);
        text.push("The value is gh", &mut output);
        text.push(&format!("p_{}", &body[..16]), &mut output);
        assert!(output.is_empty(), "partial sentence was queued");
        text.push(&format!("{}. ", &body[16..]), &mut output);
        assert_eq!(output.len(), 1);
        assert!(
            !output[0].contains(&body),
            "speech queue kept the fixture token"
        );
    }

    #[test]
    fn r383_ordered_list_prefix_does_not_finish_a_sentence() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        text.push("1. ", &mut output);
        text.push("~~~sh\n   This is code. \n   ~~~\nProse. ", &mut output);
        text.finish(&mut output);
        assert_eq!(output, ["(code is on screen)", "Prose."]);
    }

    #[test]
    fn r383_quoted_markers_inside_a_plain_fence_do_not_close_it() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        text.push("```sh\n> ```\nThis is code. \n```\nProse. ", &mut output);
        text.finish(&mut output);
        assert_eq!(output, ["(code is on screen)", "Prose."]);
    }

    #[test]
    fn r383_fences_in_lists_and_quotes_never_queue_code() {
        let mut text = SpokenText::new(1200);
        let mut output = VecDeque::new();
        for chunk in [
            "Opening prose.\n> 1. - `",
            "``bash\n>      Never speak this code. ",
            "\n>      ```\nClosing prose.\n",
        ] {
            text.push(chunk, &mut output);
        }
        text.finish(&mut output);
        assert_eq!(
            output,
            ["Opening prose.", "(code is on screen)", "Closing prose."]
        );
    }
}
