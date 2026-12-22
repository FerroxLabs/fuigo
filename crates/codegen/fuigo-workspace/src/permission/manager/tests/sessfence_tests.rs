//! R-134 SEC/SESSFENCE: a shell write, rename, move, copy-onto or delete whose source or destination is under
//! `<fuigo home>/sessions/` outside this session's own directory asks (and is refused where no prompt can be shown).
//! The own session directory and ordinary project commands are unchanged.

use super::*;
use crate::permission::types::PermissionConfig;

fn run(test: impl std::future::Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, test);
}

/// A project, its own session directory, another session's directory (with a session folder and an events file), and
/// a project symlink into the other one. Every path is real: the floor resolves links.
struct Fence {
    _project: tempfile::TempDir,
    _other: tempfile::TempDir,
    project: std::path::PathBuf,
    sessions: std::path::PathBuf,
    own: std::path::PathBuf,
    other: std::path::PathBuf,
}

impl Drop for Fence {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.own);
    }
}

impl Fence {
    fn new() -> Self {
        let home = fuigo_config::user_fuigo_home().expect("a fuigo home");
        let sessions = fuigo_config::sessions_root_in(&home);
        std::fs::create_dir_all(&sessions).unwrap();
        let project_tmp = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(project_tmp.path()).unwrap();
        std::fs::write(project.join("notes.txt"), "x").unwrap();
        // R-145(3): a project folder named `sessions` is an ordinary folder.
        std::fs::create_dir_all(project.join("app/sessions")).unwrap();
        std::fs::write(project.join("a.rb"), "x").unwrap();
        let own = sessions.join(fuigo_config::encode_cwd_dirname(&project.to_string_lossy()));
        std::fs::create_dir_all(own.join("s-own")).unwrap();
        let other_tmp = tempfile::Builder::new()
            .prefix("sessfence-other-")
            .tempdir_in(&sessions)
            .unwrap();
        let other = other_tmp.path().to_path_buf();
        std::fs::create_dir_all(other.join("s1")).unwrap();
        std::fs::write(other.join("events.jsonl"), "{}\n").unwrap();
        std::fs::write(other.join("permission.toml"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, project.join("peek")).unwrap();
        Self {
            _project: project_tmp,
            _other: other_tmp,
            project,
            sessions,
            own,
            other,
        }
    }

    fn fill(&self, template: &str) -> String {
        let name = self
            .other
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        template
            .replace("{other_name}", &name)
            .replace("{other}", &self.other.to_string_lossy())
            .replace("{own}", &self.own.to_string_lossy())
            .replace("{sessions}", &self.sessions.to_string_lossy())
    }

    fn asks(&self, cmd: &str) -> Option<crate::permission::ProtectedEditReason> {
        hub_protected_target(
            &AccessKind::Bash(cmd.to_owned()),
            &self.project,
            &self.project,
            None,
        )
    }
}

fn check(fence: &Fence, rows: &[&str], asks: bool) {
    let wrong: Vec<String> = rows
        .iter()
        .map(|row| fence.fill(row))
        .filter_map(|cmd| {
            let got = fence.asks(&cmd);
            (got.is_some() != asks).then(|| format!("{cmd}: expected asks={asks}, got {got:?}"))
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "session fence mismatches:\n{}",
        wrong.join("\n")
    );
}

/// The four ruled shapes ask: a direct write, the two-`mv` swap, `cp` onto, and a symlinked path into another session.
#[cfg(unix)]
#[test]
fn sessfence_writes_into_another_session_ask() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            // A direct write (absolute, appended, deeper, relative after a `cd`).
            "printf 'allow_bash_execute = true\\n' > '{other}/events.jsonl'",
            "echo x >> '{other}/s1/events.jsonl'",
            "echo x > '{other}/new.txt'",
            "cd '{sessions}' && echo x > '{other_name}/new.txt'",
            // The two-`mv` swap, of a session folder and of the whole directory (r130 harness row b).
            "mv '{other}/s1' /tmp/aside && mv /tmp/staged '{other}/s1'",
            "cd '{sessions}' && mkdir -p staged && mv '{other_name}' aside_b && mv staged '{other_name}'",
            // The source side alone, a delete, and a glob over the sessions tree.
            "mv '{other}' /tmp/aside",
            "rm -rf '{other}'",
            "rm -rf '{sessions}'/*",
            // `cp` onto.
            "cp notes.txt '{other}/events.jsonl'",
            "cp notes.txt '{other}/s1/'",
            // A symlinked path into another session, existing or made on the same line.
            "echo x > peek/events.jsonl",
            "cp notes.txt peek/new.txt",
            "ln -s '{other}' l2 && echo x > l2/new.txt",
        ],
        true,
    );
    // Its own grant store still asks, as before.
    check(&fence, &["printf x > '{own}/permission.toml'"], true);
}

/// The own session directory and ordinary project commands are unchanged; reading another session is not a write.
#[cfg(unix)]
#[test]
fn sessfence_own_session_and_project_commands_unchanged() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "echo x > '{own}/notes.txt'",
            "mkdir -p '{own}/scratch'",
            "rm -f '{own}/notes.txt'",
            "rm -rf '{own}/s-own'",
            "cp notes.txt '{own}/s-own/copy.txt'",
            "cat '{other}/events.jsonl'",
            "ls '{sessions}'",
            "cp '{other}/events.jsonl' ./copy.jsonl",
            "echo ok > out.txt",
            "cargo build > /dev/null",
            "rm -rf target",
            "mv notes.txt n2.txt",
            "cp notes.txt /tmp/sessfence-copy.txt",
            // R-145(3): a real project `app/sessions/` folder, judged as the path it is.
            "mv \"$f\" app/sessions/",
            "cp *.rb app/sessions/",
            "mv \"$f\" '{own}/s-own/'",
        ],
        false,
    );
}

fn at(cwd: &AbsPathBuf, cmd: String) -> PermissionRequest {
    PermissionRequest {
        path_context: Some(RequestPathContext {
            real_cwd: cwd.as_path().to_path_buf(),
            display_cwd: None,
        }),
        ..PermissionRequest::new(AccessKind::Bash(cmd), tool_call())
    }
}

async fn decide(handle: &PermissionHandle, request: PermissionRequest) -> Decision {
    agent_message_completes(handle.request(request))
        .await
        .decision
}

/// Yolo asks where a prompt can be shown and refuses where it cannot; auto mode asks. Its own directory is untouched.
#[cfg(unix)]
#[test]
fn sessfence_yolo_and_auto_ask_or_refuse() {
    run(async {
        let fence = Fence::new();
        let cwd = AbsPathBuf::new(fence.project.clone()).unwrap();
        let write = fence.fill("echo x > '{other}/new.txt'");
        let own = fence.fill("echo x > '{own}/notes.txt'");

        let client = IdSelectingClient::new("allow-once");
        let prompts = client.prompts.clone();
        let (mgr, _e) =
            manager_with_recording_client_remember(&cwd, None, client, ClientType::FuigoTUI, true);
        mgr.set_yolo_mode(true);
        assert_eq!(decide(&mgr, at(&cwd, write.clone())).await, Decision::Allow);
        assert_eq!(prompts.borrow().len(), 1, "yolo asks: {write}");
        assert_eq!(decide(&mgr, at(&cwd, own.clone())).await, Decision::Allow);
        assert_eq!(prompts.borrow().len(), 1, "its own directory is not asked");

        let (headless, _e) = test_manager(&cwd, true, None);
        let d = decide(&headless, at(&cwd, write.clone())).await;
        assert!(
            matches!(&d, Decision::PolicyDeny(text) if text.starts_with("Not run without asking")),
            "no prompt possible: refused, {d:?}"
        );

        let mut config = PermissionConfig::new(vec![]);
        config.prompt_policy = PromptPolicy::Auto;
        let client = RecordingClient::default();
        let prompts = client.prompts.clone();
        let (auto, _e) =
            manager_with_recording_client(&cwd, Some(config), client, ClientType::Generic);
        let _ = decide(&auto, at(&cwd, write.clone())).await;
        let kinds: Vec<Option<String>> = prompts
            .borrow()
            .iter()
            .map(|p| {
                p.meta
                    .as_ref()
                    .and_then(|m| m.get("kind"))
                    .and_then(|k| k.as_str())
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(kinds, vec![Some("other_session".to_owned())], "auto asks");
    });
}

/// R-141(1): relative paths resolve from every directory the command runs in: the tool's `workdir` and the persistent
/// shell's tracked directory (`cd` in one call, `rm` in the next), not only the session folder.
#[cfg(unix)]
#[test]
fn sessfence_r141_workdir_and_persistent_shell_cwd_ask() {
    run(async {
        let fence = Fence::new();
        let cwd = AbsPathBuf::new(fence.project.clone()).unwrap();
        let client = IdSelectingClient::new("allow-once");
        let prompts = client.prompts.clone();
        let (mgr, _e) =
            manager_with_recording_client_remember(&cwd, None, client, ClientType::FuigoTUI, true);
        mgr.set_yolo_mode(true);
        let workdir = PermissionRequest {
            exec_cwd: Some(fence.other.clone()),
            ..at(&cwd, "mv s1 aside && mv staged s1".to_owned())
        };
        assert_eq!(decide(&mgr, workdir).await, Decision::Allow);
        assert_eq!(
            prompts.borrow().len(),
            1,
            "a workdir in another session asks"
        );
        let shell = PermissionRequest {
            shell_run_dir: Some(fence.other.clone()),
            ..at(&cwd, "rm -rf s1".to_owned())
        };
        assert_eq!(decide(&mgr, shell).await, Decision::Allow);
        assert_eq!(
            prompts.borrow().len(),
            2,
            "a persistent shell in another session asks"
        );
        let own = PermissionRequest {
            shell_run_dir: Some(fence.own.clone()),
            ..at(&cwd, "rm -rf s-own".to_owned())
        };
        assert_eq!(decide(&mgr, own).await, Decision::Allow);
        assert_eq!(prompts.borrow().len(), 2, "its own directory is not asked");
    });
}

/// R-141(2): a glob in a folder name at or above the sessions root asks for every write kind, not only removes.
#[cfg(unix)]
#[test]
fn sessfence_r141_glob_above_the_sessions_root_asks() {
    let fence = Fence::new();
    let home = fence
        .sessions
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let globbed = format!("{}?", &home[..home.len() - 1]);
    let rows = [
        "echo x >> {g}/sessions/{other_name}/s1/events.jsonl",
        "cp notes.txt {g}/sessions/{other_name}/s1/",
        "echo x > {g}/sess*/{other_name}/new.txt",
    ]
    .map(|row| row.replace("{g}", &globbed));
    check(
        &fence,
        &rows.iter().map(String::as_str).collect::<Vec<_>>(),
        true,
    );
    check(
        &fence,
        &["rm -f '{own}'/*.txt", "echo x > '{own}'/s-*/n.txt"],
        false,
    );
}

/// R-141(3): a symlinked sessions root is resolved; an undetermined path that names the fuigo home asks, any other
/// keeps today's behaviour; a missing home falls back to the default home, never to no fence.
#[cfg(unix)]
#[test]
fn sessfence_r141_resolved_root_undetermined_and_missing_home() {
    use crate::permission::shell_access::other_session_write_with_home;
    let fence = Fence::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(tmp.path()).unwrap();
    let (home, physical) = (base.join("home"), base.join("physical"));
    std::fs::create_dir_all(physical.join("other")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&physical, home.join("sessions")).unwrap();
    let cmd = format!("echo x > '{}/other/events.jsonl'", physical.display());
    assert!(
        other_session_write_with_home(&cmd, &fence.project, &fence.project, Some(&home)).is_some(),
        "a symlinked sessions root: {cmd}"
    );
    check(
        &fence,
        &[
            "rm -rf \"$FUIGO_HOME/sessions/{other_name}\"",
            "echo x > \"${FUIGO_HOME}\"/x",
        ],
        true,
    );
    check(
        &fence,
        &[
            // R-145(3): the bare word `sessions` is no marker.
            "cp notes.txt \"$UNSET_DIR/sessions/a\"",
            "rm -rf \"$UNSET_DIR/build\"",
            "echo x > \"$OUT\"",
            "mkdir -p app/sessions && touch app/sessions/*.rb",
            "mv \"$f\" app/sessions/",
        ],
        false,
    );
    let default_other = fuigo_config::sessions_root_in(&fuigo_config::default_fuigo_home())
        .join("sessfence-default-other");
    let write = format!("echo x > '{}/events.jsonl'", default_other.display());
    assert!(
        other_session_write_with_home(&write, &fence.project, &fence.project, None).is_some(),
        "a missing home is the default home: {write}"
    );
}

/// R-141(4): `ln`, hard or soft, whose source is in another session asks (it would make an alias of it).
#[cfg(unix)]
#[test]
fn sessfence_r141_link_from_another_session_asks() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "ln -s '{other}/events.jsonl' alias.jsonl",
            "ln -s '{other}' other-link",
            "ln '{other}/events.jsonl' hard.jsonl",
        ],
        true,
    );
    check(
        &fence,
        &["ln -s notes.txt n.lnk", "ln -s '{own}/s-own' mine"],
        false,
    );
}

/// R-141(5): on a case-folding filesystem (APFS, NTFS) the sessions root and its components compare without case,
/// the root itself spelled as an entry (`rm -rf ~/.fuigo/SESSIONS`, no trailing slash) included.
#[cfg(unix)]
#[test]
fn sessfence_r141_case_folded_root_asks() {
    use crate::permission::shell_access::other_session_write_folded;
    let fence = Fence::new();
    let home = fence.sessions.parent().unwrap().to_path_buf();
    let upper = home.join("SESSIONS");
    let other_name = fence
        .other
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for cmd in [
        format!("rm -rf '{}'", upper.display()),
        format!(
            "mv '{0}' /tmp/aside && mv /tmp/staged '{0}'",
            upper.display()
        ),
        format!(
            "echo x > '{}/{}/new.txt'",
            upper.display(),
            other_name.to_uppercase()
        ),
    ] {
        assert!(
            other_session_write_folded(&cmd, &fence.project, &fence.project, Some(&home), true)
                .is_some(),
            "folded: {cmd}"
        );
        assert!(
            other_session_write_folded(&cmd, &fence.project, &fence.project, Some(&home), false)
                .is_none(),
            "a case-sensitive volume, a different folder: {cmd}"
        );
    }
    let own_name = fence
        .own
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let own_upper = format!("echo x > '{}/{own_name}/n.txt'", upper.display());
    assert!(
        other_session_write_folded(
            &own_upper,
            &fence.project,
            &fence.project,
            Some(&home),
            true
        )
        .is_none(),
        "its own directory under a case variant of the root"
    );
}

/// R-145(3): an undetermined destination asks only when its text names the fuigo home; a destination directory that is
/// pinned is judged as the path it is, so a real project `app/sessions/` folder gives no ask and another session does.
#[cfg(unix)]
#[test]
fn sessfence_r145_pinned_destination_judged_as_a_path() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "mv \"$f\" app/sessions/",
            "cp *.rb app/sessions/",
            "cp -r \"$SRC\" app/sessions/",
            "mv \"$f\" '{own}/s-own/'",
        ],
        false,
    );
    check(
        &fence,
        &[
            "mv \"$f\" '{other}/s1/'",
            "cp \"$f\" '{other}/s1/'",
            "mv \"$f\" peek/",
            "cd \"$FUIGO_HOME/sessions\" && rm -rf {other_name}",
        ],
        true,
    );
}

/// R-147(2): a loop variable whose list names the fuigo home is those paths; an ordinary loop is not.
#[cfg(unix)]
#[test]
fn sessfence_r147_for_loop_over_the_fuigo_home_asks() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "for d in ~/.fuigo/sessions/*/; do rm -rf \"$d\"; done",
            "for d in $HOME/.fuigo/sessions/*/; do rm -rf \"$d\"; done",
        ],
        true,
    );
    check(
        &fence,
        &[
            "for f in *.rb; do rm -rf \"$f\"; done",
            "for f in app/sessions/*; do rm -rf \"$f\"; done",
        ],
        false,
    );
}

/// R-148: a computed target while the shell is in a directory under the sessions root outside the own folder asks, from
/// a literal `cd` in the same command; a project folder named `sessions` and the own folder do not.
#[cfg(unix)]
#[test]
fn sessfence_r148_computed_target_in_another_sessions_dir_asks() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "cd {sessions} && rm -rf \"$x\"",
            "cd {other} && rm -rf \"$x\"",
            "pushd {other}/s1 && rm -rf \"$x\"",
            "cd ~/.fuigo/sessions && rm -rf \"$x\"",
        ],
        true,
    );
    check(
        &fence,
        &[
            "cd app/sessions && rm -rf \"$x\"",
            "cd {own} && rm -rf \"$x\"",
            "rm -rf \"$x\"",
        ],
        false,
    );
}

/// R-145(1), Fable H1: a hub call whose `workdir` is another project resolves a relative path from there, but its own
/// folder stays the SESSION cwd's: the `workdir` project's session folder is another session's.
#[cfg(unix)]
#[test]
fn sessfence_r145_hub_relative_path_from_workdir_asks() {
    run(async {
        let home = fuigo_config::user_fuigo_home().expect("a fuigo home");
        let sessions = fuigo_config::sessions_root_in(&home);
        std::fs::create_dir_all(&sessions).unwrap();
        // The workdir is a folder inside the sessions root, so `../<bucket>` names its sibling there; the session cwd
        // is elsewhere, so the same text from it lands outside the root.
        let workdir_tmp = tempfile::Builder::new()
            .prefix("sessfence-hubwd-")
            .tempdir_in(&sessions)
            .unwrap();
        let workdir = workdir_tmp.path().to_path_buf();
        let bucket = fuigo_config::encode_cwd_dirname(&workdir.to_string_lossy());
        std::fs::create_dir_all(sessions.join(&bucket).join("s1")).unwrap();
        let project_tmp = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(project_tmp.path()).unwrap();
        let elsewhere = project.join("other-project");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let handle = crate::WorkspaceHandle::for_test_in(&project);
        let session = handle.create_session("hubwd").expect("session");
        session.set_yolo_mode(true);
        let call = |cmd: String, dir: std::path::PathBuf| {
            let (handle, session) = (handle.clone(), session.clone());
            async move {
                let accesses = [AccessKind::Bash(cmd)];
                crate::hub::enforce_hub_policy(
                    &handle,
                    &session,
                    "hubwd",
                    "call-1",
                    "bash",
                    &accesses,
                    &accesses,
                    crate::hub::HubCallFacts {
                        exec_cwd: Some(dir),
                        ..Default::default()
                    },
                )
                .await
            }
        };
        assert!(
            call("rm -rf build".to_owned(), elsewhere.clone())
                .await
                .is_ok(),
            "control: always-approve runs an ordinary command in a workdir"
        );
        let got = call(format!("rm -rf ../{bucket}/s1"), workdir.clone()).await;
        let _ = std::fs::remove_dir_all(sessions.join(&bucket));
        assert!(
            got.is_err(),
            "a relative path from the workdir into another session asks"
        );
    });
}

/// R-148 follow-up (SEC/HUBPARITY): a `read` loop whose input names the fuigo home stands in for its loop variable, as a
/// `for` list does; an ordinary `read` loop does not ask.
#[cfg(unix)]
#[test]
fn hubparity_r148_while_read_loop_over_the_fuigo_home_asks() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "while read d; do rm -rf \"$d\"; done < <(ls -d ~/.fuigo/sessions/*)",
            "ls -d ~/.fuigo/sessions/* | while read -r d; do rm -rf \"$d\"; done",
            "find {sessions} -maxdepth 1 | while IFS= read -r d; do rm -rf \"$d\"; done",
            "while read d; do rm -rf \"$d\"; done < <(ls ~/.fuigo/sessions)",
            "ls ~/.fuigo/sessions | while read d; do rm -rf \"$d\"; done",
        ],
        true,
    );
    check(
        &fence,
        &[
            "ls | while read f; do rm -rf \"$f\"; done",
            "ls app/sessions | while read f; do rm -rf \"app/sessions/$f\"; done",
            "while read f; do rm -rf \"$f\"; done < files.txt; cat ~/.fuigo/config.toml",
        ],
        false,
    );
}

/// A variable assigned a path in the fuigo home, whole or in parts, is followed to the word that expands it.
#[cfg(unix)]
#[test]
fn sessfence_assigned_fuigo_home_path_asks() {
    let fence = Fence::new();
    check(
        &fence,
        &[
            "d=~/.fuigo/sessions; rm -rf \"$d\"",
            "s=.fuigo/sessions; rm -rf \"$HOME/$s\"",
            "export D=~/.fuigo/sessions/{other_name} && rm -rf \"$D\"",
        ],
        true,
    );
    check(
        &fence,
        &[
            "d=build; rm -rf \"$d\"",
            "out=app/sessions; rm -rf \"$out\"",
        ],
        false,
    );
}

/// With no `HOME` in Fuigo's environment the shell still expands `~` to the user's home (Git Bash sets it from the
/// profile directory), so `~/.fuigo/sessions/...` is the sessions root there too.
#[cfg(unix)]
#[test]
fn sessfence_tilde_without_home_is_the_user_home() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::permission::shell_access::other_session_write_with_home;
    let _lock = crate::ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _home = crate::TestEnvGuard::unset("HOME");
    let user = fuigo_dirs::home_dir().expect("a user home from the passwd entry");
    let project = tempfile::tempdir().unwrap();
    let cmd = "rm -rf ~/.fuigo/sessions/sessfence-other";
    assert!(
        other_session_write_with_home(
            cmd,
            project.path(),
            project.path(),
            Some(&user.join(".fuigo"))
        )
        .is_some(),
        "{cmd}"
    );
}
