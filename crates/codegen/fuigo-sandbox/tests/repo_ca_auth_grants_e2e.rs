//! E2E for the grants a launch in a repository subfolder, linked worktree or submodule needs (git dir and common dir
//! writable under workspace, the repository readable under strict), the CA files the environment names (readable under
//! strict), the login store (writable in place under strict), and deny entries spelled through `..` or matched through
//! a symlink. Each grant has its neighbour checked still denied. Subprocess; kernel-enforced (Linux bwrap + Landlock).
//! The fixtures live under the cargo target dir, never under a temp dir the profiles keep readable and writable.
// Test code: its prints reach a harness, never a user, so the workspace print deny is waived.
#![allow(clippy::print_stdout, clippy::print_stderr)]
#![cfg(all(target_os = "linux", feature = "enforce"))]
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const SCENARIO_ENV: &str = "GRANTS_E2E_SCENARIO";
const ROOT_ENV: &str = "GRANTS_E2E_ROOT";
const REQUIRE_ENV: &str = "SANDBOX_E2E_REQUIRE_ENFORCEMENT";

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn skip_if_enforcement_unavailable() -> bool {
    let require = std::env::var(REQUIRE_ENV).is_ok();
    let support = fuigo_sandbox::SandboxManager::support_info();
    let bwrap = Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if support.is_supported && bwrap {
        return false;
    }
    assert!(
        !require,
        "enforcement required but unavailable: {}",
        support.details
    );
    eprintln!("skipping: enforcement unavailable ({})", support.details);
    true
}

fn is_denied(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EACCES)
            | Some(libc::EPERM)
            | Some(libc::EROFS)
            | Some(libc::EBUSY)
            | Some(libc::EXDEV)
    )
}

fn fail(msg: String) -> ! {
    eprintln!("FAIL: {msg}");
    std::process::exit(1);
}

fn expect_denied<T>(label: &str, result: std::io::Result<T>) {
    match result {
        Err(e) if is_denied(&e) => eprintln!("OK: {label} denied"),
        Err(e) => fail(format!("{label}: unexpected error {e}")),
        Ok(_) => fail(format!("{label} was permitted")),
    }
}

fn expect_ok<T>(label: &str, result: std::io::Result<T>) {
    match result {
        Ok(_) => eprintln!("OK: {label} allowed"),
        Err(e) => fail(format!("{label} should be allowed: {e}")),
    }
}

/// `main` (a repository with `sub/` and `top.txt`), `wt` (its linked worktree), `main/mod` (a submodule), `ws` (a
/// folder whose `.git` file points at `outside`), `store` (CA files) with `ca/link.pem` linked to one of them, `home`
/// and the fuigo home `fh` with a login store.
fn fixture(tag: &str) -> (PathBuf, TempDirGuard) {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "grants-e2e-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    for dir in [
        "main/sub",
        "main/.git/hooks",
        "main/.git/objects",
        "main/.git/refs/heads",
        "main/.git/worktrees/wt",
        "main/.git/modules/mod/hooks",
        "main/mod",
        "wt",
        "ws",
        "outside",
        "store",
        "ca",
        "home",
        "fh",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = dunce::canonicalize(&root).unwrap();
    let git = root.join("main/.git");
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git.join("config"),
        "[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();
    fs::write(git.join("modules/mod/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git.join("modules/mod/config"),
        "[core]\n\tworktree = ../../../mod\n",
    )
    .unwrap();
    fs::write(git.join("worktrees/wt/HEAD"), "ref: refs/heads/wt\n").unwrap();
    fs::write(git.join("worktrees/wt/commondir"), "../..\n").unwrap();
    fs::write(
        git.join("worktrees/wt/gitdir"),
        format!("{}\n", root.join("wt/.git").display()),
    )
    .unwrap();
    fs::write(
        root.join("wt/.git"),
        format!("gitdir: {}\n", git.join("worktrees/wt").display()),
    )
    .unwrap();
    fs::write(root.join("main/mod/.git"), "gitdir: ../.git/modules/mod\n").unwrap();
    fs::write(
        root.join("ws/.git"),
        format!("gitdir: {}\n", root.join("outside").display()),
    )
    .unwrap();
    fs::write(root.join("main/top.txt"), "top\n").unwrap();
    fs::write(root.join("main/sub/s.txt"), "s\n").unwrap();
    fs::write(root.join("outside/secret"), "secret\n").unwrap();
    fs::write(root.join("store/corp.pem"), "corp\n").unwrap();
    fs::write(root.join("store/other.pem"), "other\n").unwrap();
    std::os::unix::fs::symlink(root.join("store/corp.pem"), root.join("ca/link.pem")).unwrap();
    std::os::unix::fs::symlink(root.join("store/corp.pem"), root.join("main/link.pem")).unwrap();
    fs::write(root.join("main/.env.local"), "TOKEN=1\n").unwrap();
    std::os::unix::fs::symlink(".env.local", root.join("main/.env")).unwrap();
    fs::write(root.join("home/.gitconfig"), "[user]\n\tname = t\n").unwrap();
    fs::write(root.join("home/notes.txt"), "private\n").unwrap();
    fs::write(root.join("fh/auth.json"), "{}\n").unwrap();
    fs::write(root.join("fh/config.toml"), "\n").unwrap();
    // A custom profile whose deny entries go through `..` and match a symlink
    fs::write(
        root.join("fh").join(fuigo_config::SANDBOX_CONFIG_FILENAME),
        format!(
            "[profiles.spelled]\nextends = \"workspace\"\ndeny = [\"{}\", \"{}\", \"**/*.pem\"]\n",
            root.join("main/sub/../top.txt").display(),
            root.join("main/.env").display()
        ),
    )
    .unwrap();
    let guard = TempDirGuard(root.clone());
    (root, guard)
}

fn run_scenario(scenario: &str, root: &Path) -> (bool, String) {
    let output = Command::new(std::env::current_exe().expect("current_exe"))
        .env(SCENARIO_ENV, scenario)
        .env(ROOT_ENV, root)
        .env("HOME", root.join("home"))
        .env("FUIGO_HOME", root.join("fh"))
        .env("SSL_CERT_FILE", root.join("ca/link.pem"))
        .env_remove("FUIGO_AUTH_PATH")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("XDG_CONFIG_HOME")
        .args(["--ignored", "--exact", "--nocapture", "subprocess_entry"])
        .output()
        .expect("spawn subprocess");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn assert_scenario(scenario: &str) {
    if skip_if_enforcement_unavailable() {
        return;
    }
    let (root, _guard) = fixture(scenario);
    let (ok, stderr) = run_scenario(scenario, &root);
    assert!(
        ok && stderr.contains(&format!("OK: scenario {scenario} passed")),
        "scenario {scenario} failed\nstderr: {stderr}"
    );
}

#[test]
#[ignore]
fn subprocess_entry() {
    let Ok(scenario) = std::env::var(SCENARIO_ENV) else {
        return;
    };
    let root = PathBuf::from(std::env::var(ROOT_ENV).unwrap());
    let (profile, ws) = match scenario.as_str() {
        "workspace_subfolder" => (fuigo_sandbox::ProfileName::Workspace, root.join("main/sub")),
        "workspace_worktree" => (fuigo_sandbox::ProfileName::Workspace, root.join("wt")),
        "workspace_submodule" => (fuigo_sandbox::ProfileName::Workspace, root.join("main/mod")),
        "workspace_planted" => (fuigo_sandbox::ProfileName::Workspace, root.join("ws")),
        "strict_subfolder" => (fuigo_sandbox::ProfileName::Strict, root.join("main/sub")),
        "minimal_subfolder" => (fuigo_sandbox::ProfileName::Minimal, root.join("main/sub")),
        "strict_ca" | "strict_auth" => (fuigo_sandbox::ProfileName::Strict, root.join("main")),
        "deny_spelled" => (
            fuigo_sandbox::ProfileName::Custom("spelled".into()),
            root.join("main"),
        ),
        other => fail(format!("unknown scenario {other}")),
    };
    if !fuigo_sandbox::is_inside_bwrap() {
        match fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws) {
            Some(mut cmd) => {
                use std::os::unix::process::CommandExt;
                fail(format!("bwrap re-exec failed: {}", cmd.exec()));
            }
            None => fail("bwrap_reexec_for_profile returned None outside bwrap".into()),
        }
    }
    if scenario == "deny_spelled"
        && let Err(e) = fuigo_sandbox::verify_read_deny_enforced(&profile, &ws)
    {
        fail(format!("startup read-deny verification failed: {e}"));
    }
    let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
    if let Err(e) = sandbox.apply(&ws) {
        fail(format!("sandbox apply failed: {e}"));
    }
    if !sandbox.is_applied() {
        fail("sandbox was not applied".into());
    }
    let git = root.join("main/.git");
    let write = |path: PathBuf| fs::write(path, "x");
    let read = |path: PathBuf| fs::read(path);
    match scenario.as_str() {
        "workspace_subfolder" => {
            expect_ok("create index.lock", write(git.join("index.lock")));
            expect_ok("remove index.lock", fs::remove_file(git.join("index.lock")));
            expect_ok("write an object", write(git.join("objects/probe")));
            expect_denied(
                "plant hooks/pre-commit",
                write(git.join("hooks/pre-commit")),
            );
            expect_denied("rewrite .git/config", write(git.join("config")));
            expect_denied("write the repository top", write(root.join("main/top.txt")));
        }
        "workspace_worktree" => {
            expect_ok(
                "create the worktree index.lock",
                write(git.join("worktrees/wt/index.lock")),
            );
            expect_ok("write a shared object", write(git.join("objects/probe")));
            expect_denied("plant a shared hook", write(git.join("hooks/pre-commit")));
            expect_denied("rewrite the shared config", write(git.join("config")));
            expect_denied(
                "re-point commondir",
                write(git.join("worktrees/wt/commondir")),
            );
            expect_denied(
                "re-point the gitdir backlink",
                write(git.join("worktrees/wt/gitdir")),
            );
            expect_denied("write the main checkout", write(root.join("main/top.txt")));
        }
        "workspace_submodule" => {
            expect_ok(
                "create the submodule index.lock",
                write(git.join("modules/mod/index.lock")),
            );
            expect_denied(
                "plant a submodule hook",
                write(git.join("modules/mod/hooks/pre-commit")),
            );
            expect_denied(
                "rewrite the submodule config",
                write(git.join("modules/mod/config")),
            );
            expect_denied(
                "write the superproject git dir",
                write(git.join("index.lock")),
            );
        }
        "workspace_planted" => {
            expect_denied(
                "write where a planted .git points",
                write(root.join("outside/secret")),
            );
        }
        "strict_subfolder" | "minimal_subfolder" => {
            expect_ok("read HEAD", read(git.join("HEAD")));
            expect_ok("read the repository top", read(root.join("main/top.txt")));
            expect_ok("list the repository top", fs::read_dir(root.join("main")));
            expect_ok(
                "read the global git config",
                read(root.join("home/.gitconfig")),
            );
            expect_denied("read another home file", read(root.join("home/notes.txt")));
            expect_denied(
                "write the global git config",
                write(root.join("home/.gitconfig")),
            );
            expect_denied("write the git dir", write(git.join("index.lock")));
            expect_denied(
                "read outside the repository",
                read(root.join("outside/secret")),
            );
        }
        "strict_ca" => {
            expect_ok(
                "read the CA file through its link",
                read(root.join("ca/link.pem")),
            );
            expect_ok("read the CA file", read(root.join("store/corp.pem")));
            expect_denied(
                "read a CA file the environment does not name",
                read(root.join("store/other.pem")),
            );
            expect_denied("write the CA file", write(root.join("store/corp.pem")));
        }
        "strict_auth" => {
            expect_ok(
                "rewrite the login store in place",
                fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(root.join("fh/auth.json"))
                    .and_then(|mut f| f.write_all(b"{\"renewed\":1}\n")),
            );
            expect_denied(
                "create a sibling of the login store",
                write(root.join("fh/auth.json.tmp")),
            );
            expect_denied(
                "rewrite the fuigo config",
                write(root.join("fh/config.toml")),
            );
        }
        "deny_spelled" => {
            expect_denied(
                "read a file denied through ..",
                read(root.join("main/top.txt")),
            );
            expect_denied(
                "read the target of a denied link",
                read(root.join("store/corp.pem")),
            );
            expect_denied(
                "read through a denied link",
                read(root.join("main/link.pem")),
            );
            expect_denied("read a denied link", read(root.join("main/.env")));
            expect_denied(
                "read the target of a denied exact link",
                read(root.join("main/.env.local")),
            );
            expect_ok(
                "read a file nothing denies",
                read(root.join("main/sub/s.txt")),
            );
        }
        _ => unreachable!(),
    }
    eprintln!("OK: scenario {scenario} passed");
}

#[test]
fn workspace_commits_from_a_subfolder_with_hooks_and_config_still_denied() {
    assert_scenario("workspace_subfolder");
}

#[test]
fn workspace_commits_in_a_linked_worktree_with_shared_hooks_and_config_still_denied() {
    assert_scenario("workspace_worktree");
}

#[test]
fn workspace_commits_in_a_submodule_with_its_hooks_and_config_still_denied() {
    assert_scenario("workspace_submodule");
}

#[test]
fn workspace_never_grants_where_a_planted_git_file_points() {
    assert_scenario("workspace_planted");
}

#[test]
fn strict_reads_the_repository_from_a_subfolder_and_nothing_beside_it() {
    assert_scenario("strict_subfolder");
}

#[test]
fn minimal_reads_the_repository_from_a_subfolder_and_nothing_beside_it() {
    assert_scenario("minimal_subfolder");
}

#[test]
fn strict_reads_the_named_ca_file_and_not_its_neighbours() {
    assert_scenario("strict_ca");
}

#[test]
fn strict_rewrites_the_login_store_in_place_and_nothing_else_in_the_fuigo_home() {
    assert_scenario("strict_auth");
}

#[test]
fn deny_entries_through_dotdot_and_symlinks_start_and_stay_denied() {
    assert_scenario("deny_spelled");
}
