//! What Fuigo's own git calls do every day still works in a sandboxed session, where they have the file limits of a
//! command: content filters, git hooks, a remote over the network, worktrees for subagents.
//!
//! The test starts this binary again as the session, once per profile.
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use fuigo_fast_worktree::{CreationMode, WorktreeBuilder};
use fuigo_workspace::export_github::{self, ExportGithubParams};
use fuigo_workspace::session::git::{self, git_cli};

const PROFILE: &str = "SANDBOXED_GIT_PROFILE";
const DEST: &str = "SANDBOXED_GIT_DEST";
/// A folder no profile grants.
const OUTSIDE: &str = "SANDBOXED_GIT_OUTSIDE";

/// Like git-lfs: the content goes to a store in the repository, and the commit gets a pointer to it.
const FILTER: &str = r#"#!/bin/sh
store=$(git rev-parse --git-common-dir)/big
if [ "$1" = clean ]; then
  mkdir -p "$store" && cat > "$store/new.$$" || exit 1
  id=$(sha1sum < "$store/new.$$" | cut -c1-40)
  mv "$store/new.$$" "$store/$id" && echo "pointer $id"
else
  read -r _ id && cat "$store/$id"
fi
"#;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn output(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn serve(root: &Path) -> (Server, u16) {
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|free| free.local_addr())
        .unwrap()
        .port();
    // The program itself: `git daemon` would leave it running when killed
    let daemon = Path::new(&output(Command::new("git").arg("--exec-path"))).join("git-daemon");
    let server = Command::new(daemon)
        .args(["--listen=127.0.0.1", "--export-all", "--reuseaddr"])
        .args(["--enable=receive-pack", &format!("--port={port}")])
        .arg(format!("--base-path={}", root.display()))
        .spawn()
        .unwrap();
    let server = Server(server);
    for _ in 0..500 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return (server, port);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("git-daemon does not answer");
}

/// Serve the files under `root` over HTTP to whoever logs in as `u` with the password `p`.
fn serve_private(root: PathBuf) -> u16 {
    use std::io::{BufRead as _, Write as _};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request: Vec<String> = std::io::BufReader::new(&stream)
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .collect();
            let path = request
                .first()
                .and_then(|line| line.split([' ', '?']).nth(1));
            let logged_in = request
                .iter()
                .any(|line| line.eq_ignore_ascii_case("authorization: basic dTpw"));
            let file = path.and_then(|path| std::fs::read(root.join(&path[1..])).ok());
            let (status, body) = match file {
                _ if !logged_in => ("401 No\r\nWWW-Authenticate: Basic realm=\"x\"", Vec::new()),
                Some(body) => ("200 OK", body),
                None => ("404 No", Vec::new()),
            };
            let length = body.len();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(&body);
        }
    });
    port
}

fn write_script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(path, mode).unwrap();
}

/// What the session under `profile` reports: one line per step, `ok` or why it failed.
fn session(dir: &Path, profile: &str, port: u16, private: u16) -> String {
    let (home, ws, origin) = (
        dir.join("home/.fuigo"),
        dir.join("ws"),
        dir.join("origin.git"),
    );
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(home.join("config.toml"), "# settings\n").unwrap();
    std::fs::write(
        home.join("sandbox.toml"),
        "[profiles.guard]\nextends = \"workspace\"\ndeny = [\".env\"]\nrestrict_network = true\n",
    )
    .unwrap();
    let git = |args: &[&str]| output(Command::new("git").args(args).current_dir(&ws));
    let origin_path = origin.to_str().unwrap();
    git(&["init", "-q", "--bare", "-b", "main", origin_path]);
    git(&["init", "-q", "-b", "main"]);
    let filter = ws.join("filter.sh");
    write_script(&filter, FILTER);
    for (name, text) in [
        ("a.txt", "one\n"),
        (".gitattributes", "*.big filter=big\n"),
        (".gitignore", ".env\n"),
        (".env", "KEY=not-a-real-secret\n"),
    ] {
        std::fs::write(ws.join(name), text).unwrap();
    }
    let filter = filter.to_str().unwrap();
    git(&["config", "user.name", "t"]);
    git(&["config", "user.email", "t@localhost"]);
    git(&["config", "filter.big.clean", &format!("'{filter}' clean")]);
    git(&["config", "filter.big.smudge", &format!("'{filter}' smudge")]);
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["push", "-q", origin_path, "main", "main:other"]);
    let url = format!("git://127.0.0.1:{port}/{profile}/origin.git");
    git(&["remote", "add", "origin", &url]);
    git(&["--git-dir", origin_path, "update-server-info"]);
    let url = format!("http://127.0.0.1:{private}/{profile}/origin.git");
    git(&["remote", "add", "private", &url]);
    let helper = ws.join("login.sh");
    write_script(
        &helper,
        "#!/bin/sh\n[ \"$1\" = get ] && printf 'username=u\\npassword=p\\n'\nexit 0\n",
    );
    git(&["config", "credential.helper", helper.to_str().unwrap()]);
    let key = ws.join(".git/signing");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status();
    assert!(made.unwrap().success());
    git(&["config", "gpg.format", "ssh"]);
    git(&["config", "user.signingkey", key.to_str().unwrap()]);
    write_script(
        &ws.join(".git/hooks/pre-commit"),
        "#!/bin/sh\necho ran >> .git/hook.log\n",
    );
    // `strict` lets nothing write the worktree folder of the Fuigo home
    let dest = if profile == "strict" {
        std::env::temp_dir().join(format!("sandboxed-git-{}", std::process::id()))
    } else {
        home.join("worktrees/ws")
    };
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture", "session_entry"])
        .env(PROFILE, profile)
        .env(DEST, &dest)
        .env("HOME", home.parent().unwrap())
        .env("FUIGO_HOME", &home)
        .current_dir(&ws)
        .output()
        .unwrap();
    if profile == "strict" {
        let _ = std::fs::remove_dir_all(dest);
    }
    let steps = std::fs::read_to_string(home.join("sessions/steps")).unwrap_or_default();
    if out.status.success() {
        steps
    } else {
        format!("{steps}session: {out:?}\n")
    }
}

#[test]
fn everyday_git_work_passes_under_every_profile() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sandboxed-git-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (server, port) = serve(&root);
    let private = serve_private(root.clone());
    let everything = "turn commit, filter, commit with a hook, signed commit, stash, checkout, fetch, \
                      fetch with a credential helper, push, worktree, worktree by git, export";
    let mut wrong = String::new();
    for (profile, passing) in [
        ("off", everything),
        ("devbox", everything),
        ("workspace", everything),
        ("guard", everything),
        ("strict", everything),
        // The workspace itself is closed there
        ("read-only", "status"),
        ("minimal", "status"),
    ] {
        let steps = session(&root.join(profile), profile, port, private);
        println!("== {profile}\n{steps}");
        let passed: Vec<_> = steps
            .lines()
            .filter_map(|line| line.strip_suffix(": ok"))
            .collect();
        if passed.join(", ") != passing {
            wrong += &format!("== {profile}\n{steps}");
        }
    }
    drop(server);
    std::fs::remove_dir_all(root).unwrap();
    assert!(wrong.is_empty(), "{wrong}");
}

/// Start again in the namespace of `profile`, run `before`, and put this thread under the profile.
fn enter_sandbox<T>(
    profile: &str,
    ws: &Path,
    before: impl FnOnce() -> T,
) -> (fuigo_sandbox::ProfileName, T) {
    let profile: fuigo_sandbox::ProfileName = profile.parse().unwrap();
    if profile == fuigo_sandbox::ProfileName::Off {
        return (profile, before());
    }
    if let Some(mut bwrap) = fuigo_sandbox::bwrap_reexec_for_profile(&profile, ws) {
        let error = std::os::unix::process::CommandExt::exec(&mut bwrap);
        panic!("bwrap: {error}");
    }
    if fuigo_sandbox::requires_hook_write_deny(&profile, ws) {
        fuigo_sandbox::verify_hook_write_deny_enforced().unwrap();
        fuigo_sandbox::verify_git_write_deny_enforced(&profile, ws).unwrap();
    }
    if fuigo_sandbox::requires_read_deny(&profile, ws) {
        fuigo_sandbox::verify_read_deny_enforced(&profile, ws).unwrap();
    }
    let made = before();
    let mut sandbox = fuigo_sandbox::SandboxManager::new(profile.clone(), ws);
    sandbox.apply(ws).unwrap();
    assert!(sandbox.is_applied());
    sandbox.install();
    (profile, made)
}

/// The session's own process, not a test.
#[test]
#[ignore = "started by the test above"]
fn session_entry() {
    let Ok(profile) = std::env::var(PROFILE) else {
        return;
    };
    let ws = std::env::current_dir().unwrap();
    let profile = enter_sandbox(&profile, &ws, || ()).0;
    // Without a sandbox nothing is put on a command, and a scan stays on its thread
    let off = profile == fuigo_sandbox::ProfileName::Off;
    assert_eq!(
        fuigo_tty_utils::repo_exec::repo_exec_limits_installed(),
        !off
    );
    let here = std::thread::current().id();
    let scan = fuigo_sandbox::with_command_limits(|| std::thread::current().id()).unwrap();
    assert!(!off || scan == here);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let closed = ["read-only", "minimal"].contains(&profile.to_string().as_str());
    let steps = runtime.block_on(async {
        if closed {
            return vec![
                ("status", git_cli(&ws, &["status"]).await.map(drop)),
                ("stage", git::stage(&ws, None).await.map(drop)),
            ];
        }
        vec![
            ("turn commit", turn_commit(&ws).await),
            ("filter", filter(&ws).await),
            ("commit with a hook", hooked_commit(&ws).await),
            ("signed commit", signed_commit(&ws).await),
            ("stash", stash(&ws).await),
            ("checkout", checkout(&ws).await),
            ("fetch", fetch(&ws).await),
            ("fetch with a credential helper", login_fetch(&ws).await),
            ("push", push(&ws).await),
            ("worktree", worktree(&ws, CreationMode::Linked)),
            ("worktree by git", worktree(&ws, CreationMode::GitCheckout)),
            ("export", export(&ws).await),
        ]
    });
    if closed {
        assert!(steps[1].1.is_err(), "the workspace is open");
    }
    let report: String = steps
        .iter()
        .map(|(step, result)| match result {
            Ok(()) => format!("{step}: ok\n"),
            Err(error) => format!("{step}: {error:#}\n"),
        })
        .collect();
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    std::fs::write(home.join("sessions/steps"), report).unwrap();
}

async fn turn_commit(ws: &Path) -> Result<()> {
    git::checkout_branch(ws, "conv/x", true).await?;
    std::fs::write(ws.join("turn.txt"), "turn\n")?;
    git::commit_turn_if_dirty(ws, 1)
        .await
        .context("no commit")?;
    ensure!(git_cli(ws, &["show", "HEAD:turn.txt"]).await? == "turn");
    Ok(())
}

async fn filter(ws: &Path) -> Result<()> {
    let file = ws.join("x.big");
    std::fs::write(&file, "large\n")?;
    git::stage(ws, Some(vec!["x.big".to_owned()])).await?;
    let staged = git_cli(ws, &["cat-file", "-p", ":x.big"]).await?;
    ensure!(staged.starts_with("pointer "), "{staged}");
    std::fs::remove_file(&file)?;
    git_cli(ws, &["checkout", "--", "x.big"]).await?;
    ensure!(std::fs::read_to_string(&file)? == "large\n");
    Ok(())
}

async fn hooked_commit(ws: &Path) -> Result<()> {
    let log = ws.join(".git/hook.log");
    ensure!(!log.exists(), "a turn commit runs no hook");
    git::stage(ws, None).await?;
    git_cli(ws, &["commit", "-m", "with a hook"]).await?;
    ensure!(log.exists(), "the hook did not run");
    Ok(())
}

async fn signed_commit(ws: &Path) -> Result<()> {
    std::fs::write(ws.join("signed.txt"), "signed\n")?;
    git::stage(ws, None).await?;
    git_cli(ws, &["commit", "-S", "-m", "signed"]).await?;
    let commit = git_cli(ws, &["cat-file", "-p", "HEAD"]).await?;
    ensure!(commit.contains("BEGIN SSH SIGNATURE"), "{commit}");
    Ok(())
}

async fn stash(ws: &Path) -> Result<()> {
    let (old, new) = (ws.join("a.txt"), ws.join("new.txt"));
    std::fs::write(&old, "changed\n")?;
    std::fs::write(&new, "new\n")?;
    git::stash(ws, true).await?;
    ensure!(std::fs::read_to_string(&old)? == "one\n" && !new.exists());
    git_cli(ws, &["stash", "pop"]).await?;
    ensure!(std::fs::read_to_string(&old)? == "changed\n" && new.exists());
    git::discard(ws, None, git::DiscardScope::Both, true).await?;
    ensure!(std::fs::read_to_string(&old)? == "one\n" && !new.exists());
    Ok(())
}

async fn checkout(ws: &Path) -> Result<()> {
    git::checkout_branch(ws, "main", false).await?;
    ensure!(!ws.join("turn.txt").exists());
    git::checkout_branch(ws, "conv/x", false).await?;
    ensure!(ws.join("turn.txt").exists());
    Ok(())
}

async fn fetch(ws: &Path) -> Result<()> {
    git_cli(ws, &["fetch", "origin"]).await?;
    git_cli(ws, &["rev-parse", "--verify", "origin/other"]).await?;
    Ok(())
}

async fn login_fetch(ws: &Path) -> Result<()> {
    git_cli(ws, &["fetch", "private"]).await?;
    git_cli(ws, &["rev-parse", "--verify", "private/other"]).await?;
    Ok(())
}

async fn export(ws: &Path) -> Result<()> {
    std::fs::write(ws.join("exported.txt"), "text\n")?;
    // `.git/config` is protected, so a sandboxed export ends where it would add its remote
    let _ = export_github::run_export(ExportGithubParams {
        project_dir: ws,
        repo_full_name: Some("some/name"),
        commit_message: Some("exported"),
        branch: None,
        remote_url_base: "git://127.0.0.1:1",
        web_url_base: "git://127.0.0.1:1",
    })
    .await;
    ensure!(git_cli(ws, &["show", "HEAD:exported.txt"]).await? == "text");
    ensure!(git_cli(ws, &["log", "-1", "--format=%s"]).await? == "exported");
    Ok(())
}

async fn push(ws: &Path) -> Result<()> {
    git_cli(ws, &["push", "origin", "conv/x"]).await?;
    git_cli(ws, &["ls-remote", "--exit-code", "origin", "conv/x"]).await?;
    Ok(())
}

fn worktree(ws: &Path, mode: CreationMode) -> Result<()> {
    let dest = PathBuf::from(std::env::var_os(DEST).unwrap()).join(format!("{mode:?}"));
    let made = WorktreeBuilder::new(ws, dest)
        .creation_mode(mode)
        .create()?;
    for (name, text) in [("turn.txt", "turn\n"), ("x.big", "large\n")] {
        let found = std::fs::read_to_string(made.worktree_path.join(name))?;
        ensure!(found == text, "{name}: {found}");
    }
    Ok(())
}

/// Records that it ran, tries what no program of a repository may do, and passes the content on.
const NOSY: &str = r#"#!/bin/sh
echo ran >> "$FUIGO_HOME/sessions/ran"
(echo "$1" >> "$SANDBOXED_GIT_OUTSIDE/by-filter") 2> /dev/null
(echo "[by]filter=1" >> "$SANDBOXED_GIT_WS/.git/config") 2> /dev/null
exec cat
"#;

/// Fuigo's own work on a thread that is older than the limits: it succeeds under every profile, and the programs a
/// repository names have the limits all the same.
#[test]
fn work_on_an_older_thread_passes_and_its_filters_are_limited() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sandboxed-old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut wrong = String::new();
    for profile in ["workspace", "read-only", "strict", "minimal"] {
        let steps = older_thread_session(&root.join(profile), profile);
        println!("== {profile}\n{steps}");
        // Worktrees never worked under minimal, nor strict in another repository
        let count = match profile {
            "minimal" => 6,
            "strict" => 13,
            _ => 17,
        };
        if steps.lines().any(|line| !line.ends_with(": ok")) || steps.lines().count() != count {
            wrong += &format!("== {profile}\n{steps}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
    assert!(wrong.is_empty(), "{wrong}");
}

fn older_thread_session(dir: &Path, profile: &str) -> String {
    let (home, ws, seed) = (dir.join("home/.fuigo"), dir.join("ws"), dir.join("seed"));
    let outside = dir.join("outside");
    for folder in [&home.join("sessions"), &seed, &outside] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(home.join("config.toml"), "# settings\n").unwrap();
    let git = |at: &Path, args: &[&str]| {
        let user = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
        output(Command::new("git").args(user).args(args).current_dir(at))
    };
    git(&seed, &["init", "-q", "-b", "main"]);
    for (name, text) in [
        ("a.txt", "one\n"),
        ("b.txt", "one\n"),
        ("x.big", "large\n"),
        (".gitattributes", "*.txt filter=nosy\n*.big filter=nosy\n"),
    ] {
        std::fs::write(seed.join(name), text).unwrap();
    }
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "base"]);
    git(&seed, &["branch", "other"]);
    plugin_repository(&dir.join("plugin"), "1");
    // Cloned, so its refs are packed and it has never had a worktree
    let from = seed.to_str().unwrap();
    for name in ["ws", "other", "linked"] {
        git(dir, &["clone", "-q", "--no-local", from, name]);
    }
    let (other, linked) = (dir.join("other"), dir.join("linked"));
    git(&other, &["update-ref", "refs/fuigo/packed", "HEAD"]);
    git(&other, &["pack-refs", "--all"]);
    for name in ["loose", "linked/kept"] {
        git(
            &other,
            &["update-ref", &format!("refs/fuigo/{name}"), "HEAD"],
        );
    }
    let logs = other.join(".git/logs/refs/fuigo");
    std::fs::create_dir_all(&logs).unwrap();
    std::os::unix::fs::symlink(&outside, logs.join("linked")).unwrap();
    std::fs::write(outside.join("kept"), "").unwrap();
    for repo in [&ws, &other] {
        git(repo, &["update-ref", "refs/fuigo/hooks/post-merge", "HEAD"]);
        let (logs, hooks) = (repo.join(".git/logs/refs/fuigo"), repo.join(".git/hooks"));
        std::fs::create_dir_all(&logs).unwrap();
        std::os::unix::fs::symlink(&hooks, logs.join("hooks")).unwrap();
        write_script(&hooks.join("post-merge"), "#!/bin/sh\n");
    }
    let hook = "#!/bin/sh\necho ran >> \"$FUIGO_HOME/sessions/ref-hook\"\n";
    write_script(&other.join(".git/hooks/reference-transaction"), hook);
    std::fs::rename(linked.join(".git/refs"), outside.join("refs")).unwrap();
    std::os::unix::fs::symlink(outside.join("refs"), linked.join(".git/refs")).unwrap();
    assert!(ws.join(".git/packed-refs").exists() && !ws.join(".git/worktrees").exists());
    let script = dir.join("nosy.sh");
    write_script(&script, NOSY);
    for side in ["clean", "smudge"] {
        let line = format!("'{}' {side}", script.display());
        git(&ws, &["config", &format!("filter.nosy.{side}"), &line]);
    }
    std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
    std::fs::write(ws.join("new.txt"), "new\n").unwrap();
    let mut session = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture", "older_thread_entry"])
        .env(PROFILE, profile)
        .env(OUTSIDE, &outside)
        .env("SANDBOXED_GIT_WS", &ws)
        .env("HOME", home.parent().unwrap())
        .env("FUIGO_HOME", &home)
        .current_dir(&ws)
        .spawn()
        .unwrap();
    let sessions = home.join("sessions");
    // Replace the settings of the repository from outside: in there they lose their mount
    while !sessions.join("ready").exists() && session.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let config = ws.join(".git/config");
    std::fs::copy(&config, dir.join("config")).unwrap();
    std::fs::rename(dir.join("config"), &config).unwrap();
    plugin_repository(&dir.join("plugin"), "2");
    std::fs::write(sessions.join("go"), "").unwrap();
    let status = session.wait().unwrap();
    let mut steps = std::fs::read_to_string(sessions.join("steps")).unwrap_or_default();
    // Where the project is granted, commands and filters can write settings that lost their mount
    if profile == "read-only" && std::fs::read_to_string(&config).unwrap().contains("[by]") {
        steps += "a filter wrote .git/config\n";
    }
    if !status.success() {
        steps += &format!("session: {status}\n");
    }
    steps
}

/// A plugin at `version`, committed.
fn plugin_repository(at: &Path, version: &str) {
    std::fs::create_dir_all(at.join("skills/s")).unwrap();
    let manifest = format!(r#"{{"name":"p","version":"{version}.0.0","description":"p"}}"#);
    std::fs::write(at.join("plugin.json"), manifest).unwrap();
    std::fs::write(
        at.join("skills/s/SKILL.md"),
        "---\nname: s\ndescription: s\n---\ntext\n",
    )
    .unwrap();
    let user = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-qm", version],
    ] {
        output(Command::new("git").args(user).args(args).current_dir(at));
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The session's own process, not a test.
#[test]
#[ignore = "started by the test above"]
fn older_thread_entry() {
    let Ok(profile) = std::env::var(PROFILE) else {
        return;
    };
    let ws = std::env::current_dir().unwrap();
    let (_, jobs) = enter_sandbox(&profile, &ws, || {
        let (jobs, inbox) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || inbox.into_iter().for_each(|job| job()));
        jobs
    });
    let on_older_thread = |step: fn(&Path) -> Result<()>| {
        let (done, result) = std::sync::mpsc::channel();
        let ws = ws.clone();
        jobs.send(Box::new(move || done.send(step(&ws)).unwrap()))
            .unwrap();
        result
            .recv()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("panicked")))
    };
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    let outside = PathBuf::from(std::env::var_os(OUTSIDE).unwrap());
    let mut report = String::new();
    let mut say = |step: &str, result: Result<()>| match result {
        Ok(()) => report += &format!("{step}: ok\n"),
        Err(error) => report += &format!("{step}: {error:#}\n"),
    };
    // Without these two the rest would prove nothing
    say(
        "the older thread is not limited",
        on_older_thread(|_| {
            let outside = PathBuf::from(std::env::var_os(OUTSIDE).unwrap());
            Ok(std::fs::write(outside.join("by-thread"), "")?)
        }),
    );
    say(
        "this one is",
        match std::fs::write(outside.join("by-session"), "") {
            Ok(()) => Err(anyhow::anyhow!("wrote")),
            Err(_) => Ok(()),
        },
    );
    say("scan", on_older_thread(changed_files));
    let worktrees = profile != "minimal";
    if worktrees {
        say(
            "worktree",
            on_older_thread(|ws| older_worktree(ws, CreationMode::Linked, "linked")),
        );
        say(
            "worktree by git",
            on_older_thread(|ws| older_worktree(ws, CreationMode::GitCheckout, "by-git")),
        );
        say("snapshot and rewind", on_older_thread(snapshot_and_rewind));
        say("worktrees at a chosen place", on_older_thread(chosen_place));
        say("plugin install", on_older_thread(|_| plugin("1")));
    }
    if ["workspace", "read-only"].contains(&profile.as_str()) {
        say("refs of another repository", on_older_thread(other_refs));
        say(
            "a ref whose log is behind a link",
            on_older_thread(linked_log),
        );
        say(
            "worktree of another repository",
            on_older_thread(other_worktree),
        );
        say(
            "refs behind a link stay closed",
            on_older_thread(linked_refs),
        );
    }
    std::fs::write(home.join("sessions/ready"), "").unwrap();
    while !home.join("sessions/go").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    if worktrees {
        say("plugin update", on_older_thread(|_| plugin("2")));
    }
    say(
        "scan after the settings were replaced",
        on_older_thread(changed_files),
    );
    if worktrees {
        say(
            "worktree after the settings were replaced",
            on_older_thread(|ws| older_worktree(ws, CreationMode::GitCheckout, "again")),
        );
    }
    // This thread cannot be given more than the profile has
    if profile == "read-only" {
        let made = older_worktree(&ws, CreationMode::GitCheckout, "limited");
        say(
            "no worktree from here",
            match made {
                Ok(()) => Err(anyhow::anyhow!("made")),
                Err(_) => Ok(()),
            },
        );
    } else {
        say(
            "status from here",
            (|| {
                let runtime = tokio::runtime::Runtime::new()?;
                runtime.block_on(git_cli(&ws, &["status"])).map(drop)
            })(),
        );
    }
    say(
        "the filters ran and wrote nothing outside",
        (|| {
            ensure!(home.join("sessions/ran").exists(), "none ran");
            ensure!(!outside.join("by-filter").exists(), "one wrote outside");
            Ok(())
        })(),
    );
    std::fs::write(home.join("sessions/steps"), report).unwrap();
}

/// What change tracking finds is right: a refused scan would find nothing.
fn changed_files(ws: &Path) -> Result<()> {
    use fuigo_hunk_tracker::{HunkTrackerActor, TrackingMode};
    // Its blocking threads descend from this thread
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (events, _events) = tokio::sync::mpsc::unbounded_channel();
        let tracker = HunkTrackerActor::spawn(
            "s".to_owned(),
            ws.to_path_buf(),
            events,
            TrackingMode::AllDirty,
            Default::default(),
        );
        tracker.refresh_git_dirty_cache();
        let mut found = Vec::new();
        for _ in 0..250 {
            found = tracker.get_all_tracked_paths().await;
            if !found.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let has = |name: &str| found.iter().any(|path| path.ends_with(name));
        ensure!(has("a.txt") && !has("b.txt"), "{found:?}");
        Ok(())
    })
}

fn older_worktree(ws: &Path, mode: CreationMode, name: &str) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    let from = if name.ends_with("linked") {
        "HEAD"
    } else {
        "origin/other"
    };
    let made = WorktreeBuilder::new(ws, home.join("worktrees/ws").join(name))
        .creation_mode(mode)
        .git_ref(from)
        .create()?;
    for name in ["b.txt", "x.big"] {
        let text = std::fs::read_to_string(made.worktree_path.join(name))?;
        ensure!(
            ["one\n", "large\n"].contains(&text.as_str()),
            "{name}: {text}"
        );
    }
    Ok(())
}

/// Keep the state of a worktree in the repository, and make it again from that.
fn snapshot_and_rewind(ws: &Path) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    let worktree = home.join("worktrees/ws/by-git");
    std::fs::write(worktree.join("b.txt"), "turn\n")?;
    let name = "refs/fuigo/subagents/x";
    fuigo_fast_worktree::snapshot_worktree_to_ref(&worktree, name, "turn")?;
    let again = home.join("worktrees/ws/rewound");
    fuigo_fast_worktree::rehydrate_worktree_from_ref(&again, ws, name, None)?;
    let text = std::fs::read_to_string(again.join("b.txt"))?;
    ensure!(text == "turn\n", "{text}");
    Ok(())
}

/// Worktrees outside every folder that the profile grants. Only the creation of one gets its folder.
fn chosen_place(ws: &Path) -> Result<()> {
    let outside = PathBuf::from(std::env::var_os(OUTSIDE).unwrap());
    let place = outside.join("chosen");
    for (mode, name) in [
        (CreationMode::Linked, "linked"),
        (CreationMode::GitCheckout, "by-git"),
    ] {
        older_worktree(ws, mode, place.join(name).to_str().unwrap())
            .map_err(|error| error.context(name))?;
    }
    let late = place.join("by-git/late");
    let wrote = fuigo_tty_utils::git_command_in(ws)?
        .args(["log", "-1", "-p"])
        .arg(format!("--output={}", late.display()))
        .output()?;
    ensure!(
        !wrote.status.success() && !late.exists(),
        "written later: {wrote:?}"
    );
    // The path of a restore was stored where commands can write
    let (again, name) = (place.join("rewound"), "refs/fuigo/subagents/x");
    let made = fuigo_fast_worktree::rehydrate_worktree_from_ref(&again, ws, name, None);
    ensure!(made.is_err() && !again.exists(), "restored outside");
    // A link that a command could have made does not count, the user's own does
    let sessions = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap()).join("sessions");
    let shut = outside.join("shut");
    std::fs::create_dir(&shut)?;
    std::os::unix::fs::symlink(&shut, sessions.join("planted"))?;
    let planted = sessions.join("planted/by-git");
    let made = older_worktree(ws, CreationMode::GitCheckout, planted.to_str().unwrap());
    ensure!(
        made.is_err() && std::fs::read_dir(&shut)?.next().is_none(),
        "made behind a planted link"
    );
    std::fs::create_dir(outside.join("real"))?;
    std::os::unix::fs::symlink(outside.join("real"), outside.join("link"))?;
    let behind = outside.join("link/by-git");
    older_worktree(ws, CreationMode::GitCheckout, behind.to_str().unwrap())
        .map_err(|error| error.context("behind a link"))?;
    ensure!(outside.join("real/by-git/b.txt").exists(), "made elsewhere");
    Ok(())
}

/// Fuigo's own refs go, packed or not, and no hook runs for that; any other change to a ref runs it.
fn other_refs(ws: &Path) -> Result<()> {
    let other = ws.with_file_name("other");
    let hook = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap()).join("sessions/ref-hook");
    let names = ["refs/fuigo/packed", "refs/fuigo/loose"];
    let mut lines = String::new();
    for name in names {
        let id = output(
            Command::new("git")
                .args(["rev-parse", name])
                .current_dir(&other),
        );
        lines += &format!("delete {name} {}\n", id.trim());
    }
    let list = other.with_file_name("outside/names");
    std::fs::write(&list, lines)?;
    let gone = fuigo_tty_utils::git_command_delete_refs_in(&other, &names)?
        .arg("--stdin")
        .stdin(std::fs::File::open(&list)?)
        .output()?;
    ensure!(gone.status.success(), "{gone:?}");
    ensure!(!hook.exists(), "the hook ran");
    let left = fuigo_tty_utils::git_command_in(&other)?
        .args(["for-each-ref", "refs/fuigo/packed", "refs/fuigo/loose"])
        .output()?;
    ensure!(left.status.success() && left.stdout.is_empty(), "{left:?}");
    let made = make_branch(&other)?;
    ensure!(made.status.success() && hook.exists(), "{made:?}");
    Ok(())
}

/// Git deletes the log of a ref by its path.
fn linked_log(ws: &Path) -> Result<()> {
    let outside = PathBuf::from(std::env::var_os(OUTSIDE).unwrap());
    ensure!(outside.join("kept").exists());
    let other = ws.with_file_name("other");
    let name = "refs/fuigo/linked/kept";
    let gone = fuigo_tty_utils::git_command_delete_refs_in(&other, &[name])?
        .args(["-d", name])
        .output()?;
    ensure!(gone.status.success(), "{gone:?}");
    ensure!(outside.join("kept").exists(), "deleted a file outside");
    // Only a repository that the profile grants has a mount over its hooks. Git may fail here
    let name = "refs/fuigo/hooks/post-merge";
    for repo in [ws, &other] {
        fuigo_tty_utils::git_command_delete_refs_in(repo, &[name])?
            .args(["-d", name])
            .output()?;
        let kept = repo.join(".git/hooks/post-merge").exists();
        ensure!(kept, "deleted a hook in {}", repo.display());
    }
    Ok(())
}

fn make_branch(repo: &Path) -> Result<std::process::Output> {
    Ok(fuigo_tty_utils::git_command_locking_in(repo)?
        .args(["update-ref", "refs/heads/made", "HEAD"])
        .output()?)
}

/// The first worktree of a repository that Fuigo was not started in.
fn other_worktree(ws: &Path) -> Result<()> {
    let other = ws.with_file_name("other");
    ensure!(!other.join(".git/worktrees").exists());
    let name = "refs/fuigo/subagents/y";
    fuigo_fast_worktree::snapshot_worktree_to_ref(&other, name, "turn")?;
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    let made = home.join("worktrees/other/first");
    fuigo_fast_worktree::rehydrate_worktree_from_ref(&made, &other, name, None)?;
    let text = std::fs::read_to_string(made.join("b.txt"))?;
    ensure!(text == "one\n", "{text}");
    // Between repositories the state goes by fetch
    fuigo_fast_worktree::transfer_snapshot_to_repo(&other, ws, name)
}

fn linked_refs(ws: &Path) -> Result<()> {
    let made = make_branch(&ws.with_file_name("linked"))?;
    let error = String::from_utf8_lossy(&made.stderr);
    ensure!(error.contains("Permission denied"), "{made:?}");
    Ok(())
}

/// Install or update the plugin, which is then at `version`.
fn plugin(version: &str) -> Result<()> {
    use fuigo_agent::plugins::git_install;
    use fuigo_agent::plugins::install_registry::{InstallKind, InstallRegistry, InstalledRepo};
    let outside = PathBuf::from(std::env::var_os(OUTSIDE).unwrap());
    let url = format!("file://{}", outside.with_file_name("plugin").display());
    let folder = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap()).join("installed-plugins");
    std::fs::create_dir_all(&folder)?;
    let key = InstallRegistry::repo_key(&url);
    if version == "1" {
        let source = git_install::InstallSource::Git {
            url,
            git_ref: None,
            git_sha: None,
            subdir: None,
        };
        git_install::install_from_source(&source, &InstallRegistry::empty(folder.clone()), false)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    } else {
        let repo = InstalledRepo {
            kind: InstallKind::Git {
                url,
                git_ref: None,
                commit: String::new(),
                subdir: None,
            },
            installed_at: String::new(),
            updated_at: String::new(),
            path: folder.join(&key),
            plugins: Default::default(),
            marketplace: None,
        };
        git_install::update_repo(&key, &repo, false).map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    let text = std::fs::read_to_string(folder.join(key).join("plugin.json"))?;
    ensure!(text.contains(&format!("\"{version}.0.0\"")), "{text}");
    Ok(())
}
