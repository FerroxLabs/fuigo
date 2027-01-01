use std::collections::VecDeque;
use std::fs;
use std::io::{self, Error};
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use fuigo_config::fs_atomic;
use fuigo_shell::session::memory::{MemoryStorage, check_suggested_rule, dream_insights};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use serde_json::{Value, json};

use crate::theme::Theme;

const STALE: &str = "File changed. Reopen /memory to review the current version.";

fn read(path: &Path) -> io::Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Err(Error::other("Expected a regular file, without links.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn permission(old: &str, action: &str, rule: &str) -> io::Result<String> {
    use toml_edit::{Array, DocumentMut, Item, Table, value};

    let invalid = || Error::other("Cannot safely add this rule to the project config.");
    let mut doc = old.parse::<DocumentMut>().map_err(|_| invalid())?;
    let table = doc
        .entry("permission")
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(invalid)?;
    let rules = table
        .entry(action)
        .or_insert(value(Array::new()))
        .as_array_mut()
        .ok_or_else(invalid)?;
    if rules.iter().any(|r| r.as_str() == Some(rule)) {
        return Err(Error::other("This rule is already present."));
    }
    rules.push(rule);
    let mut new = doc.to_string().replace("\r\n", "\n");
    if old.contains("\r\n") {
        new = new.replace('\n', "\r\n");
    }
    if !old.is_empty() && !old.ends_with('\n') && !new.starts_with(old) {
        new.truncate(new.trim_end_matches(['\r', '\n']).len());
    }
    Ok(new)
}

struct Change {
    path: PathBuf,
    project: (u64, u64),
    before: Option<String>,
    after: String,
    receipt: Value,
    description: String,
}

impl Change {
    fn preview(storage: &MemoryStorage, cwd: &Path, item: &Value) -> io::Result<Self> {
        let invalid = || Error::other("Invalid suggestion or undo record.");
        let text = dream_insights::review_text(item).ok_or_else(invalid)?;
        let payload = &item["payload"];
        let path = match item["kind"].as_str() {
            Some("agents_md") => cwd.join("AGENTS.md"),
            Some("memory_note") => storage.workspace_memory_file(),
            Some("permission") => cwd.join(".fuigo/config.toml"),
            _ => return Err(invalid()),
        };
        if item["kind"] == "permission"
            && path
                .parent()
                .and_then(|dir| dunce::canonicalize(dir).ok())
                .is_some_and(|dir| {
                    dunce::canonicalize(fuigo_config::fuigo_home())
                        .ok()
                        .as_ref()
                        == Some(&dir)
                })
        {
            return Err(Error::other(
                "This would change permissions for every project.",
            ));
        }
        if path.parent().is_some_and(|p| p.is_symlink()) {
            return Err(Error::other("The target folder is a link."));
        }
        let project = fs_atomic::directory_id(cwd)?;
        let undo = item["status"] == "applied";
        let current = read(&path)?;
        let before = if undo {
            let receipt = &item["undo"];
            let mut original = current.clone().ok_or_else(|| Error::other(STALE))?;
            let start = receipt["start"].as_u64().ok_or_else(invalid)? as usize;
            let end = receipt["end"].as_u64().ok_or_else(invalid)? as usize;
            if original.get(start..end).is_none() {
                return Err(Error::other(STALE));
            }
            original.replace_range(start..end, "");
            (receipt["created"] != true).then_some(original)
        } else {
            current.clone()
        };
        let old = before.as_deref().unwrap_or_default();
        let (after, summary) = if item["kind"] == "permission" {
            let rule = payload["rule"].as_str().ok_or_else(invalid)?;
            let action = payload["action"].as_str().ok_or_else(invalid)?;
            let broad = check_suggested_rule(rule, action).ok_or_else(invalid)?;
            let scope = if broad {
                " (covers the entire tool)"
            } else {
                ""
            };
            (
                permission(old, action, rule)?,
                format!(
                    "[permission] {action} {rule}{scope}\nApplies to this project from the next session."
                ),
            )
        } else {
            if old.lines().any(|line| line.trim() == text) {
                return Err(Error::other("This line is already present."));
            }
            let newline = if old.contains("\r\n") { "\r\n" } else { "\n" };
            let separator = if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                newline
            };
            (
                format!("{old}{separator}{text}{newline}"),
                "Append one line".to_string(),
            )
        };
        // One insertion is reversible without ever copying a user's config into the queue.
        let start = old
            .char_indices()
            .zip(after.chars())
            .find_map(|((i, a), b)| (a != b).then_some(i))
            .unwrap_or(old.len());
        let end = after
            .len()
            .checked_sub(old.len() - start)
            .ok_or_else(invalid)?;
        let addition = after.get(start..end).ok_or_else(invalid)?;
        if after.get(end..) != old.get(start..) || addition.is_empty() {
            return Err(Error::other("This would also reformat existing settings."));
        }
        let receipt = json!({
            "start": start, "end": end, "created": before.is_none(),
            "hash": blake3::hash(after.as_bytes()).to_hex().to_string(),
            "project": project,
            "target": blake3::hash(path.as_os_str().as_encoded_bytes()).to_hex().to_string(),
        });
        let shared = item["kind"] == "memory_note";
        #[cfg(unix)]
        let mut receipt = receipt;
        #[cfg(unix)]
        if !shared && (!undo || item["undo"].get("project_origin").is_some()) {
            // Inodes can coincide on different volumes. Some network filesystems lack birth times.
            receipt["project_origin"] = match fs::metadata(cwd)?
                .created()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            {
                Some(created) => json!(created),
                None => json!(nix::sys::statvfs::statvfs(cwd)?.filesystem_id()),
            };
        }
        if undo {
            let mut saved = item["undo"].clone();
            // Worktrees share notes. Only a receipt with independent proof of the project
            // can tolerate a renumbered device between reviews.
            if shared {
                saved["project"] = json!(project);
            } else if receipt.get("project_origin").is_some() && saved["project"][0].is_u64() {
                saved["project"][0] = json!(project.0);
            }
            if receipt != saved || current.as_deref() != Some(after.as_str()) {
                return Err(Error::other(STALE));
            }
        }
        let operation = match (undo, before.is_none()) {
            (false, true) => "Create",
            (false, false) => "Insert in",
            (true, true) => "Undo by removing the new file",
            (true, false) => "Undo insertion in",
        };
        let description = format!(
            "{operation} {path:?}\n{summary}\nExact text (escaped) {addition:?}\n\nReason given by the model\n{}",
            item["why"].as_str().ok_or_else(invalid)?
        );
        Ok(Self {
            path,
            project,
            before,
            after,
            receipt,
            description,
        })
    }

    fn write(&self, storage: &MemoryStorage, undo: bool) -> io::Result<()> {
        let path = &self.path;
        let (expected, desired) = if undo {
            (Some(self.after.as_str()), self.before.as_deref())
        } else {
            (self.before.as_deref(), Some(self.after.as_str()))
        };
        let check = || {
            if fs_atomic::directory_id(storage.workspace_path())? != self.project
                || path.parent().is_some_and(|p| p.is_symlink())
                || read(path)?.as_deref() != expected
            {
                return Err(Error::other(STALE));
            }
            Ok(())
        };
        let Some(desired) = desired else {
            let _lock = fs_atomic::lock_state_file(path)?;
            check()?;
            return fs::remove_file(path);
        };
        if *path == storage.workspace_memory_file() {
            check()?;
            if fuigo_secrets::at_rest::contains_any(desired.as_bytes()) {
                return Err(Error::other(
                    "Cannot save this note without changing the text.",
                ));
            }
            return storage.replace_dream_memory(expected.unwrap_or_default(), desired);
        }
        let _lock = fs_atomic::lock_state_file(path)?;
        check()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let staged = fs_atomic::stage_atomically_keeping_mode(path, desired.as_bytes())?;
        check()?;
        staged.commit()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Review {
    storage: MemoryStorage,
    cwd: PathBuf,
    items: VecDeque<Value>,
    receipt: Option<Value>,
    body: String,
    scroll: usize,
    bottom: usize,
    pub(crate) frame: Option<u64>,
    pub(crate) shown: Option<std::time::Instant>,
}

impl Review {
    pub(crate) fn open(cwd: &Path) -> Self {
        Self::load(MemoryStorage::new(cwd, None), cwd)
    }

    fn load(storage: MemoryStorage, cwd: &Path) -> Self {
        let mut review = Self {
            storage,
            cwd: cwd.to_owned(),
            items: VecDeque::new(),
            receipt: None,
            body: String::new(),
            scroll: 0,
            bottom: 0,
            frame: None,
            shown: None,
        };
        match dream_insights::load_queue(&review.storage) {
            Ok(queue) => {
                if let Some(items) = queue["items"].as_array() {
                    review
                        .items
                        .extend(items.iter().filter(|i| i["status"] == "pending").cloned());
                    review.items.extend(
                        items
                            .iter()
                            .rev()
                            .filter(|i| i["status"] == "applied" && i["undo"].is_object())
                            .cloned(),
                    );
                }
                review.preview();
            }
            Err(error) => review.body = format!("Could not read the suggestions. {error}"),
        }
        review
    }

    fn preview(&mut self) {
        self.scroll = 0;
        self.bottom = 0;
        self.frame = None;
        self.shown = None;
        self.receipt = None;
        let Some(item) = self.items.front() else {
            self.body =
                "Review finished. Reopen /memory to revisit deferred fixes or undo changes.".into();
            return;
        };
        match Change::preview(&self.storage, &self.cwd, item) {
            Ok(change) => {
                self.receipt = Some(change.receipt);
                self.body = change.description;
            }
            Err(error) => self.body = format!("Cannot apply this suggestion. {error}"),
        }
    }

    fn decide(&mut self, key: char) -> io::Result<()> {
        let Some(item) = self.items.front() else {
            return Ok(());
        };
        let undo = item["status"] == "applied";
        if key == 'l' {
            self.items.pop_front();
            self.preview();
            return Ok(());
        }
        if self.receipt.is_none() {
            return Ok(());
        }
        if !matches!((key, undo), ('a' | 'r', false) | ('u', true)) {
            return Ok(());
        }
        let mut next = item.clone();
        let storage = &self.storage;
        storage.with_generation(storage.generation()?, || {
            if key == 'r' {
                next["status"] = json!("rejected");
                return dream_insights::record_review(storage, item, &next);
            }
            let change = Change::preview(storage, &self.cwd, item)?;
            if self.receipt.as_ref() != Some(&change.receipt) {
                return Err(Error::other(STALE));
            }
            if undo {
                if !dream_insights::load_queue(storage)?["items"]
                    .as_array()
                    .is_some_and(|v| v.contains(item))
                {
                    return Err(Error::other(STALE));
                }
                change.write(storage, true)?;
                next["status"] = json!("undone");
                return dream_insights::record_review(storage, item, &next)
                    .map_err(|_| Error::other("Undone, but could not update the review history."));
            }
            next["status"] = json!("applied");
            next["undo"] = change.receipt.clone();
            // The undo record must survive even if the pager exits just after publishing the edit.
            dream_insights::record_review(storage, item, &next)?;
            if let Err(error) = change.write(storage, false) {
                dream_insights::record_review(storage, &next, item)?;
                return Err(error);
            }
            Ok(())
        })?;
        self.items.pop_front();
        if key == 'a' {
            self.items.push_front(next);
        }
        self.preview();
        Ok(())
    }

    pub(crate) fn key(
        &mut self,
        key: &KeyEvent,
        arrived: Option<std::time::Instant>,
        reader_decision: Option<bool>,
    ) {
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return;
        }
        if reader_decision.is_some() {
            self.bottom = self.body.lines().count().saturating_sub(1);
        }
        let ready = reader_decision.unwrap_or_else(|| {
            self.shown
                .is_some_and(|at| arrived.is_some_and(|t| t >= at))
        });
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.scroll = (self.scroll + 1).min(self.bottom),
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char(ch) if ready || ch == 'l' && reader_decision.is_some() => {
                if let Err(error) = self.decide(ch) {
                    self.body = error.to_string();
                    self.scroll = 0;
                    self.receipt = None;
                    self.frame = None;
                    self.shown = None;
                }
            }
            _ => {}
        }
    }

    pub(super) fn render(&mut self, buf: &mut Buffer, area: Rect, theme: &Theme) {
        let lines = textwrap::wrap(&self.body, usize::from(area.width));
        self.bottom = lines.len().saturating_sub(usize::from(area.height));
        self.scroll = self.scroll.min(self.bottom);
        for (y, line) in (area.y..area.bottom()).zip(lines.iter().skip(self.scroll)) {
            buf.set_stringn(
                area.x,
                y,
                line.as_ref(),
                usize::from(area.width),
                Style::default().fg(theme.text_primary),
            );
        }
        if self.scroll == self.bottom && self.frame.is_none() && self.shown.is_none() {
            self.frame = Some(0);
        }
    }

    pub(crate) fn reader_target(&self) -> Option<String> {
        self.items.front().map(Value::to_string)
    }

    pub(crate) fn reader_focus(&self) -> String {
        format!(
            "Memory review. Line {} of {}. {}.\n{}\n{}",
            self.scroll + 1,
            self.body.lines().count(),
            self.body.lines().nth(self.scroll).unwrap_or_default(),
            self.body,
            self.available_choices(),
        )
    }

    pub(super) fn choices(&self) -> &'static str {
        if self.scroll < self.bottom && self.shown.is_none() {
            "↓ scroll to read the full change   Esc close"
        } else {
            self.available_choices()
        }
    }

    fn available_choices(&self) -> &'static str {
        if self.receipt.is_none() && !self.items.is_empty() {
            "l later   ↑/↓ scroll   Esc close"
        } else if self.items.is_empty() {
            "Esc close"
        } else if self.items[0]["status"] == "applied" {
            "u undo   l next   ↑/↓ scroll   Esc close"
        } else {
            "a accept   r reject   l later   ↑/↓ scroll   Esc close"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_shell::session::memory::dream::DreamMessage;

    fn review(dir: &Path, mut suggestions: Value) -> Review {
        for proposal in suggestions.as_array_mut().unwrap() {
            proposal["sessions"] = json!([]);
        }
        let storage = MemoryStorage::new_flat(dir, &dir.join("memory"));
        let message = DreamMessage {
            content: String::new(),
            processed_stems: Vec::new(),
            source_snapshots: Vec::new(),
            signals: Default::default(),
        };
        dream_insights::save_insights(
            &storage,
            &json!({"suggestions": suggestions}).to_string(),
            &message,
            &check_suggested_rule,
        )
        .unwrap();
        Review::load(storage, dir)
    }

    #[test]
    fn dream_review_defers_rejects_and_reopens_only_the_deferred_fix() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([
                {"kind":"agents_md","text":"Run unit tests.","why":"Missed regressions."},
                {"kind":"memory_note","text":"Use local fixtures.","why":"Network failures."}
            ]),
        );
        fixes.decide('l').unwrap();
        assert!(fixes.body.contains("Use local fixtures."));
        fixes.decide('r').unwrap();
        let mut reopened = Review::load(fixes.storage, tmp.path());
        assert!(reopened.body.contains("Run unit tests."));
        reopened.decide('l').unwrap();
        assert!(reopened.body.contains("Review finished"));
        assert!(!tmp.path().join("AGENTS.md").exists());
        assert!(!reopened.storage.workspace_memory_file().exists());
    }

    #[test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    fn dream_review_accepts_only_the_shown_instruction_and_undo_removes_the_new_file() {
        use crate::app::app_view::tests::{paint_welcome_for_regression, test_app_with_agent};
        use crate::views::memory_modal::MemoryModalState;
        use crate::views::modal::ActiveModal;

        let tmp = tempfile::tempdir().unwrap();
        let fixes = review(
            tmp.path(),
            json!([
                {"kind":"agents_md","text":"Use local fixtures.","why":"Network failures."}
            ]),
        );
        let storage = fixes.storage.clone();
        let path = tmp.path().join("AGENTS.md");
        let mut app = test_app_with_agent();
        let mut state = MemoryModalState::new(Vec::new());
        state.review = Some(fixes);
        app.agents.values_mut().next().unwrap().active_modal = Some(ActiveModal::MemoryBrowser {
            state: Box::new(state),
        });
        let accept = crossterm::event::Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            crossterm::event::KeyModifiers::NONE,
        ));
        let _ = app.handle_input(&accept);
        assert!(!path.exists());
        paint_welcome_for_regression(&mut app);
        let _ = app.handle_input(&accept);
        assert_eq!(fs::read_to_string(&path).unwrap(), "Use local fixtures.\n");
        let mut reopened = Review::load(storage, tmp.path());
        reopened.decide('u').unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn dream_review_memory_undo_preserves_existing_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("memory/MEMORY.md");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, "Prior note").unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([
                {"kind":"memory_note","text":"Run tests locally.","why":"Slow connections."}
            ]),
        );
        fixes.decide('a').unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "Prior note\nRun tests locally.\n"
        );
        fixes.decide('u').unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "Prior note");
    }

    #[test]
    fn dream_review_undoes_a_shared_note_from_another_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([{"kind":"memory_note","text":"Use local fixtures.","why":"Slow connections."}]),
        );
        fixes.decide('a').unwrap();
        let path = fixes.storage.workspace_memory_file();
        assert_eq!(fs::read_to_string(&path).unwrap(), "Use local fixtures.\n");
        let storage = MemoryStorage::new_flat(other.path(), fixes.storage.workspace_dir());
        Review::load(storage, other.path()).decide('u').unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn dream_review_undoes_an_instruction_after_device_renumbering() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([{"kind":"agents_md","text":"Run unit tests.","why":"Missed regressions."}]),
        );
        fixes.decide('a').unwrap();
        let path = tmp.path().join("AGENTS.md");
        assert_eq!(fs::read_to_string(&path).unwrap(), "Run unit tests.\n");
        let item = &fixes.items[0];
        let mut prior = item.clone();
        let device = item["undo"]["project"][0].as_u64().unwrap();
        prior["undo"]["project"][0] = json!(device.wrapping_add(1));
        dream_insights::record_review(&fixes.storage, item, &prior).unwrap();
        Review::load(fixes.storage, tmp.path()).decide('u').unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn dream_review_permission_updates_only_the_displayed_project_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".fuigo/config.toml");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let old = "# Keep this comment\n[permission]\nask = [\"Read\"]\n";
        fs::write(&path, old).unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([
                {"kind":"permission","action":"ask","rule":"Bash(git status:*)","text":"Check first.","why":"Repeated cancellations."}
            ]),
        );
        assert!(fixes.body.contains("[permission] ask Bash(git status:*)"));
        fixes.decide('a').unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        let config: toml::Value = toml::from_str(&raw).unwrap();
        assert_eq!(
            config["permission"]["ask"][1].as_str(),
            Some("Bash(git status:*)")
        );
        fixes.decide('u').unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), old);
    }

    #[test]
    fn dream_review_rejects_stale_previews_and_preserves_later_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        let mut fixes = review(
            tmp.path(),
            json!([
                {"kind":"agents_md","text":"Check the formatter.","why":"Repeated formatting errors."}
            ]),
        );
        fs::write(&path, "Other instructions").unwrap();
        assert!(fixes.decide('a').is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "Other instructions");
        let mut current = Review::load(fixes.storage, tmp.path());
        current.decide('a').unwrap();
        fs::write(&path, "Edited afterwards").unwrap();
        assert!(current.decide('u').is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "Edited afterwards");
    }

    #[test]
    fn dream_review_cannot_accept_a_concurrently_rejected_fix() {
        let tmp = tempfile::tempdir().unwrap();
        let mut first = review(
            tmp.path(),
            json!([
                {"kind":"agents_md","text":"Check spelling.","why":"Repeated edits."}
            ]),
        );
        let mut second = Review::load(first.storage.clone(), tmp.path());
        first.decide('r').unwrap();
        assert!(second.decide('a').is_err());
        assert!(!tmp.path().join("AGENTS.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn dream_review_rejects_a_redirected_project_before_creating_a_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let other = tmp.path().join("other");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&other).unwrap();
        let mut fixes = review(
            &project,
            json!([{"kind":"permission","action":"ask","rule":"Bash","text":"Ask first.","why":"Check commands."}]),
        );
        assert!(fixes.body.contains("[permission] ask Bash"));
        let original = tmp.path().join("original");
        fs::rename(&project, &original).unwrap();
        fs::rename(original.join("memory"), other.join("memory")).unwrap();
        std::os::unix::fs::symlink(&other, &project).unwrap();
        assert!(fixes.decide('a').is_err());
        assert!(!other.join(".fuigo/config.toml").exists());
    }

    #[test]
    fn dream_review_undo_rejects_an_identical_rule_in_a_replacement_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir(&project).unwrap();
        let mut fixes = review(
            &project,
            json!([{"kind":"permission","action":"deny","rule":"Bash","text":"Block commands.","why":"Repeated cancellations."}]),
        );
        fixes.decide('a').unwrap();
        let path = project.join(".fuigo/config.toml");
        let config = fs::read_to_string(&path).unwrap();
        let undo = Change::preview(&fixes.storage, &project, &fixes.items[0]).unwrap();
        let original = tmp.path().join("original");
        fs::rename(&project, &original).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::rename(original.join("memory"), project.join("memory")).unwrap();
        fs::write(&path, &config).unwrap();
        assert!(undo.write(&fixes.storage, true).is_err());
        let reopened = Review::load(fixes.storage, &project);
        assert!(reopened.body.contains(STALE));
        assert_eq!(fs::read_to_string(path).unwrap(), config);
    }

    #[cfg(unix)]
    #[test]
    fn dream_review_does_not_follow_a_replaced_project_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fixes = review(
            tmp.path(),
            json!([
                {"kind":"permission","action":"deny","rule":"Bash","text":"Block commands.","why":"Repeated cancellations."}
            ]),
        );
        assert!(fixes.body.contains("covers the entire tool"));
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, tmp.path().join(".fuigo")).unwrap();
        assert!(fixes.decide('a').is_err());
        assert!(!other.join("config.toml").exists());
    }
}
