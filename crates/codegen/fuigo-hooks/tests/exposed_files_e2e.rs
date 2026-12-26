//! A file on the sandbox's deny list is replaced outside while a sandboxed session runs. New commands are refused then,
//! but a hook that blocks edits must still run and block, under the same write limits as before.
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use fuigo_hooks::dispatcher::dispatch_pre_tool_use;
use fuigo_hooks::event::{HookEventEnvelope, HookEventName, HookPayload};
use fuigo_hooks::result::HookDecision;
use fuigo_hooks::runner::RunContext;

const SESSION: &str = "EXPOSED_E2E_SESSION";
const TICK: std::time::Duration = std::time::Duration::from_millis(20);

fn replace(path: &Path) {
    let saved = path.with_extension("saved");
    std::fs::copy(path, &saved).unwrap();
    std::fs::rename(&saved, path).unwrap();
}

#[test]
fn a_blocking_hook_still_blocks_an_edit_after_a_denied_file_is_exposed() {
    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("exposed-{}", std::process::id()));
    let (home, ws) = (root.join("home/.fuigo"), root.join("ws"));
    let team = home.join("team/hooks");
    for dir in [&home.join("hooks"), &home.join("sessions"), &team, &ws] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let init = Command::new("git").args(["init", "-q"]).arg(&ws).status();
    assert!(init.unwrap().success());
    let config = home.join("config.toml");
    // The hook tries to write a settings file before it blocks the edit
    let hook = format!(
        "echo RAN >> {}/ran; echo INSIDE >> {}; echo blocked >&2; exit 2",
        ws.display(),
        config.display()
    );
    let hook = serde_json::json!({ "hooks": { "PreToolUse": [
        { "hooks": [{ "type": "command", "command": hook }] },
    ] } });
    for (path, text) in [
        (home.join("hooks/gate.json"), hook.to_string()),
        (home.join("hooks-paths"), format!("{}\n", team.display())),
        (config.clone(), "# settings\n".to_owned()),
        (
            home.join("sandbox.toml"),
            "[profiles.guard]\nextends = \"workspace\"\ndeny = [\".env\"]\n".to_owned(),
        ),
        (ws.join(".env"), "KEY=not-a-real-secret\n".to_owned()),
    ] {
        std::fs::write(path, text).unwrap();
    }
    let mut session = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture", "session_entry"])
        .env(SESSION, "1")
        .env("HOME", home.parent().unwrap())
        .env("FUIGO_HOME", &home)
        .current_dir(&ws)
        .spawn()
        .unwrap();
    while !ws.join("ready").exists() && session.try_wait().unwrap().is_none() {
        std::thread::sleep(TICK);
    }
    for path in [&config, &ws.join(".env"), &ws.join(".git/config")] {
        replace(path);
    }
    std::fs::remove_dir_all(&team).unwrap();
    std::fs::create_dir_all(&team).unwrap();
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(session.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "# settings\n");
    let ran = std::fs::read_to_string(ws.join("ran")).unwrap();
    assert_eq!(ran.lines().count(), 2);
    std::fs::remove_dir_all(root).unwrap();
}

/// The session's own process, not a test.
#[test]
#[ignore = "started by the other test"]
fn session_entry() {
    if std::env::var_os(SESSION).is_none() {
        return;
    }
    let ws = std::env::current_dir().unwrap();
    let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
    let profile: fuigo_sandbox::ProfileName = "guard".parse().unwrap();
    if !fuigo_sandbox::is_inside_bwrap() {
        let mut bwrap = fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws).unwrap();
        panic!("bwrap: {}", bwrap.exec());
    }
    fuigo_sandbox::verify_hook_write_deny_enforced().unwrap();
    fuigo_sandbox::verify_git_write_deny_enforced(&profile, &ws).unwrap();
    fuigo_sandbox::verify_read_deny_enforced(&profile, &ws).unwrap();
    let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
    sandbox.apply(&ws).unwrap();
    assert!(sandbox.is_applied());
    sandbox.install();

    let (registry, errors) = fuigo_hooks::discovery::load_hooks(Some(&home.join("hooks")), None);
    assert!(errors.is_empty(), "{errors:?}");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let command = || {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        fuigo_sandbox::child_net::restrict_child_network_std(&mut command);
        command.status().unwrap().code()
    };
    let blocked = || {
        let folder = ws.to_str().unwrap();
        let envelope = HookEventEnvelope {
            hook_event_name: HookEventName::PreToolUse,
            session_id: "s".into(),
            cwd: folder.into(),
            workspace_root: folder.into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: HookPayload::PreToolUse {
                tool_name: "search_replace".into(),
                tool_use_id: "call-1".into(),
                tool_input: serde_json::json!({ "file_path": "a.txt" }),
                tool_input_truncated: Default::default(),
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            },
        };
        let context = RunContext {
            session_id: "s",
            workspace_root: folder,
            process_scope: None,
            mcp: None,
            model: None,
        };
        let result = runtime.block_on(dispatch_pre_tool_use(&registry, &envelope, &context));
        matches!(result.decision, HookDecision::Deny { .. })
    };
    assert_eq!(command(), Some(0));
    assert!(blocked(), "before the file was exposed");
    assert_eq!(fuigo_sandbox::protection_notices(), Vec::<String>::new());
    std::fs::write(ws.join("ready"), "").unwrap();
    let started = std::time::Instant::now();
    while !ws.join("go").exists() {
        assert!(started.elapsed().as_secs() < 60, "the test never went on");
        std::thread::sleep(TICK);
    }
    assert_eq!(command(), Some(126), "a command is refused");
    assert!(blocked(), "the hook no longer blocks the edit");
    // What commands can write now is reported, what they still cannot is not
    let notices = fuigo_sandbox::protection_notices().join("\n");
    assert!(notices.contains(".git/config"), "{notices}");
    assert!(notices.contains(".env"), "{notices}");
    assert!(!notices.contains("config.toml"), "{notices}");
    assert!(!notices.contains("team"), "{notices}");
}
