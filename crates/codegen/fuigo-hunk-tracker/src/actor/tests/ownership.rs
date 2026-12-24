//! Who owns a changed block: a reject never removes the user's lines.

use super::*;
use crate::actor::state::{FileContentState, PreAgent};
use std::collections::BTreeMap;

async fn reject_file(h: &TestHarness, path: &str) -> Result<usize, crate::types::HunkActionError> {
    h.handle
        .file_action(h.abs_path(path), HunkAction::Reject)
        .await
        .map(|ids| ids.len())
}

#[tokio::test]
async fn an_agent_insert_that_slides_into_the_users_function_asks() {
    for (blank, close, seen) in [
        ("\n", "", true),
        ("\n", "", false),
        ("", "}\n", true),
        ("", "}\n", false),
    ] {
        let mut h = TestHarness::new();
        let sep = format!("{close}{blank}");
        let base = format!("def a():\n one()\n{sep}def z():\n old()\n");
        h.write_baseline("a.py", &base);
        let c1 = base.replace("old()", "new()");
        h.agent_write("a.py", &c1, 0);
        h.settle().await;
        let c2 = c1.replace(
            "def z()",
            &format!("def mine():\n precious()\n{sep}def z()"),
        );
        h.user_save("a.py", &c2, seen).await;
        let c3 = c2.replace(" one()\n", " one()\n two()\n");
        h.agent_write("a.py", &c3, 1);
        h.settle().await;

        let _ = reject_file(&h, "a.py").await;
        let after = h.disk("a.py");
        assert!(
            after.contains("def mine():\n precious()\n"),
            "seen={seen}: {after}"
        );
        let _ = h.handle.turn_action(1, HunkAction::Reject).await;
        for hunk in h.get_all_hunks().await {
            if hunk.source.is_agent_edit() {
                h.reject_hunk(&hunk.id).await;
            }
        }
        let after = h.disk("a.py");
        assert!(
            after.contains("def mine():\n precious()\n"),
            "seen={seen}: {after}"
        );
    }
}

#[tokio::test]
async fn after_an_accept_the_users_identical_edit_stays_the_users() {
    for batch in [false, true] {
        let mut h = TestHarness::new();
        h.write_baseline("a.txt", "h\nk1\nx\nk2\nx\nk3\n");
        h.agent_write("a.txt", "h\nn1\nn2\nk1\ny\nk2\nx\nk3\n", 0);
        h.settle().await;
        h.user_save("a.txt", "h\nn1\nn2\nk1\ny\nk2\ny\nk3\n", true)
            .await;
        if batch {
            // The insertion alone in turn 0, the agent's `y` in turn 1.
            h.write_baseline("b.txt", "h\nk1\nx\nk2\nx\nk3\n");
            h.agent_write("b.txt", "h\nn1\nn2\nk1\nx\nk2\nx\nk3\n", 0);
            h.agent_write("b.txt", "h\nn1\nn2\nk1\ny\nk2\nx\nk3\n", 1);
            h.settle().await;
            h.user_save("b.txt", "h\nn1\nn2\nk1\ny\nk2\ny\nk3\n", true)
                .await;
            h.handle
                .turn_action(0, HunkAction::Accept)
                .await
                .expect("accept");
            let result = reject_file(&h, "b.txt").await;
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(h.disk("b.txt"), "h\nn1\nn2\nk1\nx\nk2\ny\nk3\n");
            continue;
        }
        let insert = h
            .get_all_hunks()
            .await
            .into_iter()
            .find(|x| x.new_text == "n1\nn2\n")
            .expect("insertion");
        assert!(h.accept_hunk(&insert.id).await);
        let result = reject_file(&h, "a.txt").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(h.disk("a.txt"), "h\nn1\nn2\nk1\nx\nk2\ny\nk3\n");
    }
}

#[tokio::test]
async fn a_user_save_that_merges_with_the_agents_function_asks() {
    let mut h = TestHarness::new();
    let base = "def a():\n one()\n\ndef z():\n old()\n";
    h.write_baseline("a.py", base);
    let c1 = base.replace("def z()", "def agent():\n work()\n\ndef z()");
    h.agent_write("a.py", &c1, 0);
    h.settle().await;
    let c2 = c1.replace(" one()\n", " one()\n mine()\n");
    h.user_save("a.py", &c2, true).await;

    let result = reject_file(&h, "a.py").await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(h.disk("a.py"), c2);
}

#[tokio::test]
async fn labels_lost_while_the_file_was_not_text_make_a_reject_ask() {
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let agent = TEN.replace("2\n", "TWO\n");
    h.agent_write("a.txt", &agent, 0);
    h.settle().await;
    let user = agent.replace("8\n", "MINE\n");
    h.user_save("a.txt", &user, true).await;
    std::fs::write(h.abs_path("a.txt"), b"\xff\x00\xfe").expect("write");
    h.handle.handle_file_change(h.abs_path("a.txt"));
    h.settle().await;
    let back = user.replace("5\n", "FIVE\n");
    h.agent_write("a.txt", &back, 1);
    h.settle().await;

    let result = reject_file(&h, "a.txt").await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(h.disk("a.txt"), back);
}

#[tokio::test]
async fn a_reject_after_an_unseen_undo_does_not_take_the_users_own_line() {
    for (base, agent) in [
        ("a\n\nb\n", "a\n\n\nb\n"),
        ("if x:\n y()\nend\n", "if x:\n y()\nif x:\n y()\nend\n"),
    ] {
        let mut h = TestHarness::new();
        h.write_baseline("a.txt", base);
        h.agent_write("a.txt", agent, 0);
        h.settle().await;
        h.user_save("a.txt", base, false).await;
        let _ = reject_file(&h, "a.txt").await;
        assert_eq!(h.disk("a.txt"), base);
    }
}

#[tokio::test]
async fn a_lone_carriage_return_does_not_shift_the_patched_lines() {
    for base in [
        "progress 1\rprogress 2\rdone\nalpha\nbeta\ngamma\ndelta\n",
        "one\r\r\ntwo\r\r\nalpha\r\r\nbeta\r\r\ngamma\r\r\ndelta\r\r\n",
    ] {
        let agent = base.replace("alpha", "ALPHA");
        let mut h = TestHarness::new();
        h.write_baseline("a.txt", base);
        h.agent_write("a.txt", &agent, 0);
        h.settle().await;
        let result = reject_file(&h, "a.txt").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(h.disk("a.txt"), base);

        // An accept patches the base at the same lines.
        h.agent_write("a.txt", &agent, 1);
        h.settle().await;
        h.handle
            .file_action(h.abs_path("a.txt"), HunkAction::Accept)
            .await
            .expect("accept");
        h.agent_write("a.txt", &agent.replace("delta", "DELTA"), 2);
        h.settle().await;
        let result = reject_file(&h, "a.txt").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(h.disk("a.txt"), agent);
    }
}

#[tokio::test]
async fn after_a_reject_the_users_untracked_file_is_not_a_created_hunk() {
    use crate::types::RejectConflict;
    for mode in [TrackingMode::AgentOnly, TrackingMode::AllDirty] {
        for ignored in [false, true] {
            for force in [false, true] {
                let mut h = TestHarness::with_mode(mode);
                let tag = format!("mode={mode:?} ignored={ignored} force={force}");
                if ignored {
                    h.write_baseline(".gitignore", "main.py\n");
                }
                std::fs::write(h.abs_path("main.py"), TEN).expect("write");
                h.agent_write("main.py", &TEN.replace("5\n", "FIVE\n"), 0);
                h.settle().await;
                if force {
                    let bytes = std::fs::read(h.abs_path("main.py")).expect("read");
                    let approved = RejectConflict {
                        path: h.abs_path("main.py"),
                        hash: crate::types::content_hash(Some(&bytes)),
                    };
                    assert!(h.handle.force_reject(vec![approved]).await.is_ok(), "{tag}");
                } else {
                    assert!(reject_file(&h, "main.py").await.is_ok(), "{tag}");
                }
                assert_eq!(h.disk("main.py"), TEN, "{tag}");
                assert!(h.get_all_hunks().await.is_empty(), "{tag}");

                // Nor after a commit elsewhere, a watcher event and a user save.
                h.write_baseline("other.txt", "x\n");
                h.handle.refresh_all_baselines();
                h.settle().await;
                h.user_save("main.py", TEN, true).await;
                h.user_save("main.py", &TEN.replace("9\n", "NINE\n"), true)
                    .await;
                let _ = h
                    .handle
                    .reject_all_sources(Some(h.abs_path("main.py")))
                    .await;
                assert!(h.abs_path("main.py").exists(), "{tag}");
                assert_eq!(h.disk("main.py"), TEN, "{tag}");
            }
        }
    }
}

#[tokio::test]
async fn ordinary_rejects_do_not_ask() {
    let base: String = (0..12)
        .map(|i| format!("fn f{i}() {{\n    let a = {i};\n    go(a);\n}}\n\n"))
        .collect();
    for seen in [false, true] {
        for by_turn in [false, true] {
            let mut h = TestHarness::new();
            h.write_baseline("a.rs", &base);
            // The agent edits several places over several turns.
            let c1 = base
                .replace("let a = 1;", "let a = 100;\n    log(a);")
                .replace("let a = 9;", "let a = 900;");
            h.agent_write("a.rs", &c1, 0);
            h.settle().await;
            // The user edits elsewhere: a new function, a changed and a removed line.
            let mine = "fn mine() {\n    precious();\n}\n\n";
            let user = |s: &str| {
                s.replace("fn f4()", &format!("{mine}fn f4()"))
                    .replace("let a = 6;", "let a = 666;")
                    .replace("let a = 11;\n    go(a);", "let a = 11;")
            };
            let c2 = user(&c1);
            h.user_save("a.rs", &c2, seen).await;
            // The agent goes on: a new function, its own line again, a deletion.
            let c3 = c2
                .replace("fn f8()", "fn agent() {\n    work();\n}\n\nfn f8()")
                .replace("let a = 900;", "let a = 901;")
                .replace("let a = 2;\n    go(a);", "let a = 2;");
            h.agent_write("a.rs", &c3, 1);
            h.settle().await;
            // A formatter saves the same content.
            h.user_save("a.rs", &c3, true).await;
            // One change is accepted and one rejected on its own first.
            let hunks = h.get_all_hunks().await;
            let by_text = |t: &str| {
                hunks
                    .iter()
                    .find(|x| x.new_text.contains(t))
                    .unwrap_or_else(|| panic!("no hunk with {t}"))
                    .id
                    .clone()
            };
            assert!(h.accept_hunk(&by_text("let a = 100;")).await);
            assert!(h.reject_hunk(&by_text("fn agent()")).await);
            h.user_save("a.rs", &h.disk("a.rs"), true).await;

            if by_turn {
                for turn in [1, 0] {
                    let result = h.handle.turn_action(turn, HunkAction::Reject).await;
                    assert!(result.is_ok(), "seen={seen} turn={turn}: {result:?}");
                }
            } else {
                let result = reject_file(&h, "a.rs").await;
                assert!(result.is_ok(), "seen={seen}: {result:?}");
            }
            let accepted = base.replace("let a = 1;", "let a = 100;\n    log(a);");
            assert_eq!(h.disk("a.rs"), user(&accepted), "seen={seen}");
        }
    }
}

#[tokio::test]
async fn rejecting_one_half_of_a_moved_line_does_not_ask() {
    let mut h = TestHarness::new();
    let base = "one\nprecious\ntwo\nthree\nfour\n";
    h.write_baseline("a.txt", base);
    // The agent moves a line: one hunk deletes it, another adds it.
    h.agent_write("a.txt", "one\ntwo\nthree\nfour\nprecious\n", 0);
    h.settle().await;
    let added = h
        .get_all_hunks()
        .await
        .into_iter()
        .find(|x| x.new_text == "precious\n")
        .expect("added hunk");
    assert!(h.reject_hunk(&added.id).await);
    assert_eq!(h.disk("a.txt"), "one\ntwo\nthree\nfour\n");
    // The deletion stays pending, and rejecting it restores the line.
    let left = h.get_all_hunks().await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(h.reject_hunk(&left[0].id).await);
    assert_eq!(h.disk("a.txt"), base);
}

#[tokio::test]
async fn a_users_hunk_that_grew_unseen_is_not_rejected() {
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let agent = TEN.replace("2\n", "TWO\n");
    h.agent_write("a.txt", &agent, 0);
    h.settle().await;
    let mine = agent.replace("8\n", "MINE8\n");
    h.user_save("a.txt", &mine, true).await;
    let listed = h
        .get_all_hunks()
        .await
        .into_iter()
        .find(|x| x.new_text == "MINE8\n")
        .expect("user hunk");
    let grown = mine.replace("MINE8\n", "MINE8\nPRECIOUS\n");
    h.user_save("a.txt", &grown, false).await;
    assert!(!h.reject_hunk(&listed.id).await);
    assert_eq!(h.disk("a.txt"), grown);
}

#[tokio::test]
async fn a_write_with_unknown_previous_content_makes_a_reject_ask() {
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let agent = TEN.replace("2\n", "TWO\n");
    h.agent_write("a.txt", &agent, 0);
    h.settle().await;
    let user = agent.replace("8\n", "PRECIOUS\n");
    h.user_save("a.txt", &user, false).await;
    let next = user.replace("5\n", "FIVE\n");
    std::fs::write(h.abs_path("a.txt"), &next).expect("write");
    h.handle
        .record_agent_write(h.abs_path("a.txt"), next.clone(), 1, None, false);
    h.settle().await;

    let result = reject_file(&h, "a.txt").await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(h.disk("a.txt"), next);
}

#[tokio::test]
async fn a_write_after_a_diff_that_gave_no_hunks_makes_a_reject_ask() {
    let h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let mut actor = direct_actor(&h.working_dir, TrackingMode::AgentOnly);
    let path = h.abs_path("a.txt");
    let agent = TEN.replace("2\n", "TWO\n");
    actor
        .record_agent_write(path.clone(), agent.clone(), 0, Some(TEN.into()), false)
        .await;
    // As a timed-out diff leaves it: text that differs from the base, no hunks.
    let user = agent.replace("8\n", "PRECIOUS\n");
    let state = actor.file_states.get_mut(&path).expect("tracked");
    state.current_content = FileContentState::Full(user.clone());
    state.hunks.clear();
    let next = user.replace("5\n", "FIVE\n");
    actor
        .record_agent_write(path.clone(), next, 1, Some(user), false)
        .await;

    let hunks = &actor.file_states[&path].hunks;
    assert_eq!(hunks.len(), 3);
    assert!(hunks.iter().all(|x| x.user_touched), "{hunks:?}");
}

#[tokio::test]
async fn a_first_write_after_an_unseen_save_does_not_ask() {
    for was_binary in [false, true] {
        let mut h = TestHarness::with_mode(TrackingMode::AllDirty);
        h.write_baseline("a.txt", TEN);
        if was_binary {
            std::fs::write(h.abs_path("a.txt"), b"\xff\x00\xfe").expect("write");
            h.handle.handle_file_change(h.abs_path("a.txt"));
            h.settle().await;
        } else {
            h.user_save("a.txt", &TEN.replace("9\n", "seen\n"), true)
                .await;
        }
        let user = TEN.replace("9\n", "PRECIOUS\n");
        h.user_save("a.txt", &user, false).await;
        h.agent_write("a.txt", &user.replace("2\n", "TWO\n"), 0);
        h.settle().await;

        let result = reject_file(&h, "a.txt").await;
        assert!(result.is_ok(), "was_binary={was_binary}: {result:?}");
        assert_eq!(h.disk("a.txt"), user, "was_binary={was_binary}");
    }
}

#[tokio::test]
async fn rejecting_a_change_already_undone_by_hand_succeeds() {
    for by_hunk in [false, true] {
        let mut h = TestHarness::new();
        h.write_baseline("a.txt", TEN);
        h.agent_write("a.txt", &TEN.replace("2\n", "TWO\n"), 0);
        h.settle().await;
        let id = h.get_all_hunks().await[0].id.clone();
        h.user_save("a.txt", TEN, false).await;
        if by_hunk {
            assert!(h.reject_hunk(&id).await);
        } else {
            let result = reject_file(&h, "a.txt").await;
            assert!(result.is_ok(), "{result:?}");
        }
        assert_eq!(h.disk("a.txt"), TEN);
    }
    // Replaced by something that is not text: nothing says it was undone.
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    h.agent_write("a.txt", &TEN.replace("2\n", "TWO\n"), 0);
    h.settle().await;
    std::fs::write(h.abs_path("a.txt"), b"\xff\x00\xfe").expect("write");
    let result = reject_file(&h, "a.txt").await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test]
async fn a_first_write_drops_the_hunks_kept_from_the_old_base() {
    let h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let mut actor = direct_actor(&h.working_dir, TrackingMode::AgentOnly);
    let path = h.abs_path("a.txt");
    actor
        .record_agent_write(path.clone(), TEN.into(), 0, Some(TEN.into()), false)
        .await;
    let state = actor.file_states.get_mut(&path).expect("tracked");
    state.pre_agent = PreAgent::Unset;
    state.before_external = Some((FileContentState::Full(TEN.into()), vec![]));
    actor
        .record_agent_write(path.clone(), TEN.into(), 1, Some(TEN.into()), false)
        .await;
    assert!(actor.file_states[&path].before_external.is_none());
}

#[tokio::test]
async fn the_agent_removing_a_line_the_user_moved_makes_a_reject_ask() {
    // The user moves `two` down, also to the end of a file with no last newline.
    for (moved, now) in [
        ("agent\none\n}\n\ntwo\ntail\n", "agent\none\n}\n\ntail\n"),
        ("agent\none\n}\n\ntail\ntwo", "agent\none\n}\n\ntail\n"),
    ] {
        let mut h = TestHarness::new();
        let base = "one\ntwo\n}\n\ntail\n";
        h.write_baseline("a.txt", base);
        h.agent_write("a.txt", &format!("agent\n{base}"), 0);
        h.settle().await;
        h.user_save("a.txt", moved, true).await;
        h.agent_write("a.txt", now, 1);
        h.settle().await;

        // The agent removed the line, so it must not show as the user's removal.
        assert!(reject_file(&h, "a.txt").await.is_err(), "{moved:?}");
        assert_eq!(h.disk("a.txt"), now);
    }
}

/// Small seeded generator (xorshift): the same cases on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Who makes an edit.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Agent,
    User,
}

fn bare(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

/// Insert or delete one or two lines somewhere. Half the lines are shared
/// ones (a blank, a brace), which make diffs slide. A file without a final
/// newline stays without one. Returns the lines inserted.
fn edit(rng: &mut Rng, lines: &mut Vec<String>, by: By, serial: &mut usize, eol: &str) -> String {
    let mut inserted = String::new();
    let open = lines.last().is_some_and(|l| !l.ends_with('\n'));
    if open && let Some(last) = lines.last_mut() {
        last.push_str(eol);
    }
    let at = rng.below(lines.len() + 1);
    if rng.below(3) == 0 && at < lines.len() {
        let end = (at + 1 + rng.below(2)).min(lines.len());
        lines.drain(at..end);
    } else {
        for i in 0..1 + rng.below(3) {
            *serial += 1;
            let line = match rng.below(4) {
                0 => String::new(),
                1 => "}".to_string(),
                _ if by == By::Agent => format!("agent{serial}"),
                _ => format!("user{serial}"),
            };
            let line = format!("{line}{eol}");
            inserted.push_str(&line);
            lines.insert(at + i, line);
        }
    }
    if open {
        while lines.last().is_some_and(|l| bare(l).is_empty()) {
            lines.pop();
        }
        if let Some(last) = lines.last_mut() {
            last.truncate(bare(last).len());
        }
    }
    inserted
}

/// How often `line` occurs in `text`.
fn count(text: &str, line: &str) -> usize {
    text.split_inclusive('\n')
        .filter(|l| bare(l) == line)
        .count()
}

/// How often `line` occurs in the lines a hunk removes.
fn count_old(hunk: &Hunk, line: &str) -> usize {
    count(hunk.old_text.as_deref().unwrap_or(""), line)
}

/// How often `line` is held by the pending agent hunks: rejecting them brings
/// it back.
fn held(pending: &[Arc<Hunk>], line: &str) -> usize {
    pending
        .iter()
        .map(|x| count_old(x, line).saturating_sub(count(&x.new_text, line)))
        .sum()
}

/// What the user must still have: a count per line text, in the file or held
/// by a pending agent hunk. It follows only what was done, never who the
/// tracker says a line belongs to.
#[derive(Default)]
struct Ledger {
    must: BTreeMap<String, usize>,
    /// Every line the user typed. A copy typed after the agent's first write is
    /// in no base: when the agent removes it, or a new diff pairs it with an
    /// equal base line, no hunk holds it. Only edits lower these counts for that,
    /// never what a reject writes; all other lines must be held.
    typed: String,
}

impl Ledger {
    /// Set the count of every line text in `texts` or already known.
    fn update(&mut self, texts: &[&str], f: impl Fn(&str, usize) -> usize) {
        for line in texts.iter().flat_map(|t| t.split_inclusive('\n')) {
            self.must.entry(bare(line).to_string()).or_default();
        }
        for (line, n) in &mut self.must {
            *n = f(line, *n);
        }
    }

    /// `was` and `is`: the agent hunks pending before and after the save.
    /// `seen`: the tracker knows of it, so `is` is up to date.
    fn user_save(&mut self, [before, now]: [&str; 2], [was, is]: [&[Arc<Hunk>]; 2], seen: bool) {
        let typed = self.typed.clone();
        self.update(&[before, now], |line, n| {
            let (old, new) = (count(before, line), count(now, line));
            let added = new.saturating_sub(old);
            // Typing a held line again may undo the agent's removal of it.
            let unheld = if !seen {
                held(was, line).min(added)
            } else if count(&typed, line) > 0 {
                held(was, line).saturating_sub(held(is, line))
            } else {
                0
            };
            // Of equal lines nobody can say whose copy the user removed, so it
            // counts as theirs.
            (n + added).saturating_sub(old.saturating_sub(new) + unheld)
        });
    }

    /// `inserted`: the lines the agent added, whatever it removed.
    fn agent_write(
        &mut self,
        [before, now]: [&str; 2],
        [was, is]: [&[Arc<Hunk>]; 2],
        inserted: &str,
    ) {
        let typed = self.typed.clone();
        self.update(&[], |line, n| {
            if count(&typed, line) == 0 {
                return n;
            }
            let had = count(before, line) + count(inserted, line) + held(was, line);
            n.saturating_sub(had.saturating_sub(count(now, line) + held(is, line)))
        });
    }

    /// The user agreed to what the `accepted` agent hunks remove. Of equal lines
    /// that is theirs: the copy left may be the agent's, still to be rejected.
    fn accept(&mut self, accepted: &[Arc<Hunk>], text: &str, pending: &[Arc<Hunk>]) {
        self.update(&[], |line, n| {
            let gone: usize = accepted
                .iter()
                .map(|x| count_old(x, line).saturating_sub(count(&x.new_text, line)))
                .sum();
            n.saturating_sub(gone)
                .min(count(text, line) + held(pending, line))
        });
    }

    /// The user rejected their own hunk: exactly the text listed for it.
    fn reject_own(&mut self, hunk: &Hunk) {
        let old = hunk.old_text.as_deref().unwrap_or("");
        self.update(&[old], |line, n| {
            n.saturating_sub(count(&hunk.new_text, line)) + count(old, line)
        });
    }

    /// The lines of the user's that are neither in the file nor held.
    fn missing(&self, text: &str, pending: &[Arc<Hunk>]) -> Vec<String> {
        let mut missing = Vec::new();
        for (line, &must) in &self.must {
            let (file, held) = (count(text, line), held(pending, line));
            if file + held < must {
                missing.push(format!("{line:?}: must {must}, file {file}, held {held}"));
            }
        }
        missing
    }
}

/// The lines the user typed that both texts hold exactly once, as in `text`.
fn typed_order<'a>(text: &'a str, other: &str) -> Vec<&'a str> {
    text.split_inclusive('\n')
        .map(bare)
        .filter(|l| l.starts_with("user") && count(text, l) == 1 && count(other, l) == 1)
        .collect()
}

/// The agent hunks now pending.
async fn pending(h: &TestHarness, path: &str) -> Vec<Arc<Hunk>> {
    let mut hunks = h.get_hunks_for_path(path).await;
    hunks.retain(|x| x.source.is_agent_edit());
    hunks
}

/// The most rejects that may ask, in percent of all rejects tried.
const MAX_ASK_PERCENT: usize = 41;

/// `HUNK_RANDOM_CASES` runs more cases than the committed number.
#[tokio::test]
async fn random_edits_never_lose_a_line_of_the_users() {
    let cases: usize = std::env::var("HUNK_RANDOM_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(300);
    // LF or CRLF, with or without a final newline.
    let start = |i: usize| {
        let s = "head\n\none\n}\n\ntwo\n}\n\ntail\n";
        let s = if i % 4 < 2 { s } else { bare(s) };
        if i.is_multiple_of(2) {
            s.to_string()
        } else {
            s.replace('\n', "\r\n")
        }
    };
    let (mut ok, mut asked, mut lost) = (0, 0, Vec::new());
    for chunk in 0..cases.div_ceil(500) {
        let mut h = TestHarness::new();
        let in_chunk = 500.min(cases - chunk * 500);
        for i in 0..in_chunk {
            std::fs::write(h.abs_path(&format!("{i}.txt")), start(i)).expect("write");
            if i == in_chunk / 2 {
                // The first half is in git, the rest is not.
                git(&h.working_dir, &["add", "."]);
                git(&h.working_dir, &["commit", "-m", "base"]);
            }
        }
        for i in 0..in_chunk {
            let case = chunk * 500 + i;
            let name = format!("{i}.txt");
            let eol = if i % 2 == 0 { "\n" } else { "\r\n" };
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ ((case as u64 + 1) * 0x1_0001));
            let mut lines: Vec<String> = start(i).split_inclusive('\n').map(String::from).collect();
            let mut ledger = Ledger::default();
            ledger.update(&[&start(i)], |line, _| count(&start(i), line));
            let mut serial = 0;
            let mut log = Vec::new();
            for step in 0..12 {
                let before = lines.concat();
                let mut was = pending(&h, &name).await;
                match rng.below(11) {
                    0..=2 => {
                        let mut inserted = String::new();
                        for _ in 0..1 + rng.below(2) {
                            inserted += &edit(&mut rng, &mut lines, By::Agent, &mut serial, eol);
                        }
                        let now = lines.concat();
                        h.agent_write_with_previous(&name, &now, step, Some(&before));
                        h.settle().await;
                        let is = pending(&h, &name).await;
                        ledger.agent_write([&before, &now], [&was, &is], &inserted);
                        log.push(format!("agent {now:?}"));
                    }
                    3..=5 => {
                        // Record what is there, then save once or twice; a
                        // missed save may be followed by a second missed one.
                        h.user_save(&name, &before, true).await;
                        let is = pending(&h, &name).await;
                        ledger.user_save([&before, &before], [&was, &is], true);
                        was = is;
                        ledger.typed += &edit(&mut rng, &mut lines, By::User, &mut serial, eol);
                        let seen = rng.below(3) > 0;
                        h.user_save(&name, &lines.concat(), seen).await;
                        log.push(format!("user seen={seen} {:?}", lines.concat()));
                        if !seen && rng.below(2) == 0 {
                            ledger.typed += &edit(&mut rng, &mut lines, By::User, &mut serial, eol);
                            h.user_save(&name, &lines.concat(), false).await;
                            log.push(format!("user again, unseen {:?}", lines.concat()));
                        }
                        let is = pending(&h, &name).await;
                        ledger.user_save([&before, &lines.concat()], [&was, &is], seen);
                    }
                    6 => {
                        let mut hunks = h.get_hunks_for_path(&name).await;
                        if hunks.is_empty() {
                            continue;
                        }
                        if rng.below(3) == 0 {
                            log.push("accept file".to_string());
                            h.handle
                                .file_action(h.abs_path(&name), HunkAction::Accept)
                                .await
                                .expect("accept");
                        } else {
                            hunks = vec![hunks.swap_remove(rng.below(hunks.len()))];
                            log.push(format!("accept {}", hunks[0].line_info));
                            assert!(h.accept_hunk(&hunks[0].id).await);
                        }
                        hunks.retain(|x| x.source.is_agent_edit());
                        if !hunks.is_empty() {
                            ledger.accept(&hunks, &before, &pending(&h, &name).await);
                        }
                    }
                    pick => {
                        // 7: one agent hunk; 8: one of the user's own; else: the file.
                        let own = pick == 8;
                        let mut hunks = h.get_hunks_for_path(&name).await;
                        hunks.retain(|x| x.source.is_agent_edit() != own);
                        if hunks.is_empty() {
                            continue;
                        }
                        if pick <= 8 {
                            hunks = vec![hunks.swap_remove(rng.below(hunks.len()))];
                        }
                        let done = if pick <= 8 {
                            log.push(format!("reject own={own} {}", hunks[0].line_info));
                            h.reject_hunk(&hunks[0].id).await
                        } else {
                            log.push("reject file".to_string());
                            reject_file(&h, &name).await.is_ok()
                        };
                        // A deleted file has lost every line.
                        let after = std::fs::read_to_string(h.abs_path(&name)).unwrap_or_default();
                        if done {
                            ok += 1;
                            log.push(format!("after {after:?}"));
                            if own {
                                ledger.reject_own(&hunks[0]);
                            }
                            was.retain(|x| hunks.iter().all(|r| r.id != x.id));
                        } else {
                            asked += 1;
                            assert_eq!(after, before, "case {case}: {log:#?}");
                        }
                        // A missed save is now seen: it may have changed the hunks
                        // that were not rejected.
                        let is = pending(&h, &name).await;
                        ledger.user_save([&before, &before], [&was, &is], true);
                        if typed_order(&before, &after) != typed_order(&after, &before) {
                            lost.push(format!("case {case}: order changed {log:#?}"));
                            break;
                        }
                        lines = after.split_inclusive('\n').map(String::from).collect();
                    }
                }
                let missing = ledger.missing(&lines.concat(), &pending(&h, &name).await);
                if !missing.is_empty() {
                    lost.push(format!("case {case}: lost {missing:?} {log:#?}"));
                    break;
                }
            }
        }
    }
    println!(
        "cases={cases} rejected={ok} asked={asked} lost={}",
        lost.len()
    );
    assert!(
        lost.is_empty(),
        "{} of {cases} lost a user line; first: {}",
        lost.len(),
        lost.iter().min_by_key(|s| s.len()).expect("one")
    );
    assert!(
        asked * 100 <= (ok + asked) * MAX_ASK_PERCENT,
        "too many rejects ask: rejected={ok} asked={asked}"
    );
}

#[tokio::test]
async fn a_forced_reject_of_a_file_that_is_no_longer_text_does_not_say_nothing_is_left() {
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    h.agent_write("a.txt", &TEN.replace("2\n", "TWO\n"), 0);
    h.settle().await;
    let path = h.abs_path("a.txt");
    std::fs::write(&path, b"\xff\x00\xfe").expect("write");
    // The reject re-reads the file, which clears the hunks, and asks.
    let first = reject_file(&h, "a.txt").await;
    assert!(
        matches!(&first, Err(HunkActionError::Refused { conflicts, .. }) if conflicts.len() == 1),
        "{first:?}"
    );
    let hash = crate::types::content_hash(std::fs::read(&path).ok().as_deref());
    let result = h
        .handle
        .force_reject(vec![crate::types::RejectConflict {
            path: path.clone(),
            hash,
        }])
        .await;
    match result {
        Err(HunkActionError::Failed { failures, .. }) => {
            assert_eq!(failures.len(), 1, "{failures:?}");
            assert!(failures[0].1.contains("no longer text"), "{failures:?}");
            assert!(!failures[0].1.contains("no agent change"), "{failures:?}");
        }
        other => panic!("not a failure: {other:?}"),
    }
    assert_eq!(std::fs::read(&path).expect("read"), b"\xff\x00\xfe");
}

#[tokio::test]
async fn a_conflict_on_a_file_with_unknown_old_content_is_not_asked() {
    let mut h = TestHarness::new();
    h.write_baseline("a.txt", TEN);
    let path = h.abs_path("a.txt");
    let agent = TEN.replace("2\n", "TWO\n");
    std::fs::write(&path, &agent).expect("write");
    // The tool could not report the old bytes; git has them.
    h.handle
        .record_agent_write(path.clone(), agent.clone(), 0, None, false);
    h.settle().await;
    let user = agent.replace("TWO\n", "TWO!\n");
    h.user_save("a.txt", &user, true).await;
    let hunks = h.get_all_hunks().await;
    assert_eq!(hunks.len(), 1, "{hunks:?}");
    let result = h
        .handle
        .hunk_action(hunks[0].id.clone(), HunkAction::Reject)
        .await;
    assert!(
        matches!(&result, Err(HunkActionError::Refused { conflicts, unknown_base, .. })
            if conflicts.is_empty() && *unknown_base == vec![path.clone()]),
        "{result:?}"
    );
    assert_eq!(h.disk("a.txt"), user);
}

#[tokio::test]
async fn a_large_diff_does_not_stall_other_tasks_on_the_runtime() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut h = TestHarness::new();
    let base: String = (0..80_000).map(|i| format!("line {i:06}\n")).collect();
    h.write_baseline("big.txt", &base);
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticker = {
        let ticks = ticks.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let before = ticks.load(Ordering::Relaxed);
    h.agent_write("big.txt", &base.replace("line", "LINE"), 0);
    h.settle().await;
    let during = ticks.load(Ordering::Relaxed) - before;
    ticker.abort();
    assert!(
        during >= 20,
        "the runtime made {during} ticks during the diff"
    );
}
