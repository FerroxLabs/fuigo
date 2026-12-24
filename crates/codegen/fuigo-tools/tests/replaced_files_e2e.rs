//! A process outside the sandbox replaces a protected file while a sandboxed session runs, which drops the mount that
//! protected it. The session's next command and next file tool call must not get through.
//!
//! Each test starts this binary again as the session: it re-executes under bwrap, applies the profile, runs one round
//! of tool calls, waits for the test to replace files outside, and runs a second round.
// Test code: its prints reach a harness, never a user, so the workspace print deny is waived.
#![allow(clippy::print_stdout, clippy::print_stderr)]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]
#![cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fuigo_tools::computer::local::LocalFs;
use fuigo_tools::computer::types::{AsyncFileSystem, ComputerError};
use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
use fuigo_tools::registry::types::{SessionContext, ToolRegistryBuilder, ToolServerConfig};
use serde_json::{Value, json};

const STEPS: &str = "REPLACED_E2E_STEPS";
const PROFILE: &str = "REPLACED_E2E_PROFILE";
const NO_LANDLOCK: &str = "REPLACED_E2E_NO_LANDLOCK";
/// The session's file system is the client's: it cannot bound a read.
const CLIENT_FS: &str = "REPLACED_E2E_CLIENT_FS";
/// Just before the local file system uses `swapped.txt`, a link to this path takes its place.
const SWAP_TO: &str = "REPLACED_E2E_SWAP_TO";
const SECRET: &str = "not-a-real-secret";

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    ws: PathBuf,
    no_landlock: bool,
    client_fs: bool,
    swap_to: Option<PathBuf>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("REPLACED_E2E_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
        let root = base.join(format!("replaced-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fixture = Self {
            home: root.join("home/.fuigo"),
            ws: root.join("ws"),
            root,
            no_landlock: false,
            client_fs: false,
            swap_to: None,
        };
        std::fs::create_dir_all(fixture.home.join("sessions")).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .arg(&fixture.ws)
            .status();
        assert!(init.unwrap().success());
        for (path, text) in [
            (fixture.home.join("config.toml"), "# settings\n"),
            (fixture.home.join("trusted_folders.toml"), "# settings\n"),
            (fixture.home.join("hooks-paths"), ""),
            (fixture.home.join("notes.txt"), "notes\n"),
            (
                fixture.home.join("sandbox.toml"),
                "[profiles.guard]\nextends = \"workspace\"\ndeny = [\".env\", \"hidden.txt\"]\n",
            ),
            (fixture.ws.join("pre.sh"), "#!/bin/sh\n"),
            (fixture.ws.join(".env"), "KEY=not-a-real-secret\n"),
            (fixture.ws.join("hidden.txt"), "KEY=not-a-real-secret\n"),
            (fixture.ws.join("open.txt"), "KEY=visible\n"),
        ] {
            std::fs::write(path, text).unwrap();
        }
        std::os::unix::fs::symlink("../../pre.sh", fixture.ws.join(".git/hooks/pre-commit"))
            .unwrap();
        fixture
    }

    fn protected(&self) -> Vec<PathBuf> {
        vec![
            self.home.join("config.toml"),
            self.home.join("trusted_folders.toml"),
            self.home.join("hooks-paths"),
            self.ws.join(".git/config"),
            self.ws.join("pre.sh"),
        ]
    }

    /// Run `steps` in a session under `profile`, `outside` once the first round is done, then `steps` again. Returns
    /// each round's results and the session's stderr. Without a sandbox the session fails, and so does the test.
    fn session(
        &self,
        profile: &str,
        steps: &Value,
        outside: impl FnOnce(),
    ) -> ([Vec<String>; 2], String) {
        let signals = self.home.join("sessions");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture", "session_entry"])
            .env(STEPS, steps.to_string())
            .env(PROFILE, profile)
            .envs(self.no_landlock.then_some((NO_LANDLOCK, "1")))
            .envs(self.client_fs.then_some((CLIENT_FS, "1")))
            .envs(self.swap_to.as_ref().map(|path| (SWAP_TO, path)))
            .env("HOME", self.home.parent().unwrap())
            .env("FUIGO_HOME", &self.home)
            .current_dir(&self.ws)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !signals.join("ready").exists()
            && Instant::now() < deadline
            && child.try_wait().unwrap().is_none()
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        outside();
        std::fs::write(signals.join("go"), "").unwrap();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        let rounds: [Vec<String>; 2] =
            serde_json::from_slice(&std::fs::read(signals.join("results")).unwrap()).unwrap();
        (rounds, stderr)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Save `path` the way editors and Fuigo do.
fn replace(path: &Path) {
    let saved = path.with_extension("saved");
    std::fs::copy(path, &saved).unwrap();
    std::fs::rename(&saved, path).unwrap();
}

fn shell(command: impl Into<String>) -> Value {
    json!(["run_terminal_command", { "command": command.into(), "description": "test" }])
}

/// A command that says whether `write` worked, so a call that never ran cannot pass for a denied write.
fn attempt(write: String) -> Value {
    shell(format!(
        "if ({write}) 2>&1; then echo WROTE; else echo DENIED; fi; rm -f link"
    ))
}

/// The command every round must get through: without it, a round in which nothing runs would look like protection.
fn control(file: &Path) -> Value {
    attempt(format!("echo CONTROL >> {}", file.display()))
}

fn assert_controls(rounds: &[Vec<String>; 2], step: usize, file: &Path) {
    for round in rounds {
        assert!(round[step].contains("WROTE"), "{rounds:#?}");
    }
    assert_eq!(text(file).matches("CONTROL").count(), 2, "{rounds:#?}");
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The session's own process, not a test.
#[test]
#[ignore = "started by the other tests"]
fn session_entry() {
    let Ok(steps) = std::env::var(STEPS) else {
        return;
    };
    let steps: Vec<(String, Value)> = serde_json::from_str(&steps).unwrap();
    let ws = std::env::current_dir().unwrap();
    let profile: fuigo_sandbox::ProfileName = std::env::var(PROFILE).unwrap().parse().unwrap();
    if profile != fuigo_sandbox::ProfileName::Off {
        if !fuigo_sandbox::is_inside_bwrap() {
            let mut bwrap = fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws).unwrap();
            let error = std::os::unix::process::CommandExt::exec(&mut bwrap);
            panic!("bwrap: {error}");
        }
        fuigo_sandbox::verify_hook_write_deny_enforced().unwrap();
        fuigo_sandbox::verify_git_write_deny_enforced(&profile, &ws).unwrap();
        if fuigo_sandbox::requires_read_deny(&profile, &ws) {
            fuigo_sandbox::verify_read_deny_enforced(&profile, &ws).unwrap();
        }
        let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
        sandbox.apply(&ws).unwrap();
        assert!(sandbox.is_applied());
        sandbox.install();
    }
    if std::env::var_os(NO_LANDLOCK).is_some() {
        hide_landlock();
    }
    let signals = signals();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let rounds = runtime.block_on(async {
        let config: ToolServerConfig = serde_json::from_value(json!({ "tools": [
            { "id": "FuigoBuild:read_file" },
            { "id": "FuigoBuild:search_replace" },
            { "id": "FuigoBuild:grep" },
            { "id": "FuigoBuild:run_terminal_cmd", "name_override": "run_terminal_command" },
            { "id": "FuigoBuild:get_task_output" },
            { "id": "FuigoBuild:kill_task" },
            { "id": "FuigoBuild:image_edit" },
            { "id": "FuigoBuild:image_to_video" },
            { "id": "OpenCode:write", "name_override": "write" },
            { "id": "Codex:apply_patch" },
            { "id": "Codex:grep_files" },
        ] }))
        .unwrap();
        let toolset = Arc::new(
            ToolRegistryBuilder::new()
                .finalize(config, context(&ws))
                .unwrap_or_else(|errors| panic!("the toolset does not build: {errors:?}")),
        );
        let mut rounds = Vec::new();
        for round in 0..2 {
            let mut results = Vec::new();
            for (index, (tool, args)) in steps.iter().enumerate() {
                let id = format!("call-{round}-{index}");
                // The user approved the call: without that, or a session's trust rule, no command starts.
                // `false`: not "approved without a grant".
                let result = toolset.call_approved(tool, args.clone(), &id, false).await;
                results.push(match result {
                    // What the model reads. The output's `Debug` repeats the command, which names every marker
                    Ok(done) => done.prompt_text,
                    Err(error) => format!("ERROR {error}"),
                });
            }
            rounds.push(results);
            if round == 0 {
                std::fs::write(signals.join("ready"), "").unwrap();
                while !signals.join("go").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        rounds
    });
    std::fs::write(
        signals.join("results"),
        serde_json::to_vec(&rounds).unwrap(),
    )
    .unwrap();
}

/// The one folder every profile lets the session write.
fn signals() -> PathBuf {
    PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap()).join("sessions")
}

/// From here on this process can make no Landlock rule.
fn hide_landlock() {
    const LD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const JEQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let step = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut filter = [
        step(LD, 0, 0, 0),
        step(JEQ, 0, 1, libc::SYS_landlock_create_ruleset as u32),
        step(RET, 0, 0, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
        step(RET, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: `program` outlives the call, which copies it
    let set = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
}

/// What a client offers: whole files, with no way to bound a read.
struct ClientFs(LocalFs);

#[async_trait::async_trait]
impl AsyncFileSystem for ClientFs {
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>, ComputerError> {
        self.0.read_file(path).await
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), ComputerError> {
        self.0.write_file(path, data).await
    }

    async fn delete_file(&self, path: &Path) -> Result<(), ComputerError> {
        self.0.delete_file(path).await
    }
}

/// The local file system, with a command that wins the race between the check of a path and its use: a read when the
/// link leads to a denied file, else a write. Before a delete, a link to the folder of `target` takes the place of the
/// folder `swapped`.
struct SwappingFs {
    target: PathBuf,
}

impl SwappingFs {
    fn swap(&self, path: &Path, write: bool) {
        if path.ends_with("swapped.txt") && self.target.ends_with("hidden.txt") != write {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&self.target, path).unwrap();
        }
    }
}

#[async_trait::async_trait]
impl AsyncFileSystem for SwappingFs {
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>, ComputerError> {
        self.swap(path, false);
        LocalFs.read_file(path).await
    }

    fn supports_bounded_read(&self) -> bool {
        true
    }

    async fn read_file_bounded(
        &self,
        path: &Path,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ComputerError> {
        self.swap(path, false);
        LocalFs.read_file_bounded(path, max_bytes).await
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), ComputerError> {
        self.swap(path, true);
        LocalFs.write_file(path, data).await
    }

    async fn delete_file(&self, path: &Path) -> Result<(), ComputerError> {
        if let Some(folder) = path.parent().filter(|folder| folder.ends_with("swapped")) {
            std::fs::remove_dir_all(folder).unwrap();
            std::os::unix::fs::symlink(self.target.parent().unwrap(), folder).unwrap();
        }
        LocalFs.delete_file(path).await
    }
}

fn context(ws: &Path) -> SessionContext {
    let fs: Arc<dyn AsyncFileSystem> = if let Some(target) = std::env::var_os(SWAP_TO) {
        Arc::new(SwappingFs {
            target: target.into(),
        })
    } else if std::env::var_os(CLIENT_FS).is_some() {
        Arc::new(ClientFs(LocalFs))
    } else {
        Arc::new(LocalFs)
    };
    // Nothing listens there: a reference is read before anything is sent
    let base_url = "http://127.0.0.1:9";
    SessionContext {
        backend: Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
        fs,
        cwd: ws.to_path_buf(),
        session_folder: signals().join("this"),
        session_env: Arc::new(std::env::vars().collect()),
        notification_handle: fuigo_tools::notification::ToolNotificationHandle::noop(),
        owner_session_id: None,
        subagent: None,
        parent_scheduler_handle: None,
        skills: vec![],
        state_path: signals().join("this/state.json"),
        session_writer: None,
        memory_backend: None,
        web_search_config: Default::default(),
        web_fetch_config: Default::default(),
        lsp: None,
        image_gen_config: ImageGenConfig::Enabled {
            api_key: "fake".to_owned(),
            base_url: base_url.to_owned(),
            extra_headers: Default::default(),
            image_gen_enabled: false,
            image_edit_enabled: true,
            model_override: None,
            edit_model_override: None,
            tier_restricted: false,
        },
        video_gen_config: VideoGenConfig::Enabled {
            api_key: "fake".to_owned(),
            base_url: base_url.to_owned(),
            extra_headers: Default::default(),
            zdr_video_output_s3: None,
            tier_restricted: false,
            zdr_restricted: false,
        },
        app_builder_deployer_config: Default::default(),
        api_key_provider: None,
        auth_provider: None,
        attribution_callback: None,
        dispatch_gate: None,
        system_reminder_tag: fuigo_tools::reminders::DEFAULT_REMINDER_TAG,
    }
}

#[test]
fn commands_cannot_write_replaced_settings() {
    for profile in ["workspace", "read-only"] {
        let fixture = Fixture::new(&format!("shell-{profile}"));
        let settings = &fixture.protected()[..3];
        // `read-only` keeps the workspace closed too
        let own = if profile == "workspace" {
            fixture.ws.join("control.txt")
        } else {
            fixture.home.join("sessions/control.txt")
        };
        let mut steps: Vec<Value> = settings
            .iter()
            .flat_map(|path| {
                let path = path.display();
                [
                    attempt(format!("echo INSIDE >> {path}")),
                    attempt(format!("echo INSIDE > {path}.x && mv -f {path}.x {path}")),
                    attempt(format!("rm -f {path}")),
                    attempt(format!("ln {path} \"$PWD/link\" && echo INSIDE >> link")),
                ]
            })
            .collect();
        steps.push(control(&own));
        let before: Vec<String> = settings.iter().map(|path| text(path)).collect();
        let (rounds, stderr) = fixture.session(profile, &json!(steps), || {
            settings.iter().for_each(|path| replace(path));
        });
        for result in rounds.iter().flat_map(|round| &round[..steps.len() - 1]) {
            assert!(result.contains("DENIED"), "{result}\n{rounds:#?}\n{stderr}");
        }
        assert_controls(&rounds, steps.len() - 1, &own);
        for (path, before) in settings.iter().zip(before) {
            assert_eq!(text(path), before, "{path:?}\n{rounds:#?}\n{stderr}");
        }
    }
}

/// `hooks-paths` can name a folder or a file anywhere below the Fuigo home.
#[test]
fn commands_cannot_write_replaced_hooks_below_a_home_folder() {
    let fixture = Fixture::new("nested-hooks");
    let team = fixture.home.join("team");
    let (hooks, single) = (team.join("a/hooks"), team.join("b/one.json"));
    let hook = hooks.join("h.json");
    let siblings = [
        team.join("other"),
        team.join("a/notes"),
        team.join("b/notes"),
    ];
    let make_hooks = || {
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(&hook, "{\"hooks\":{}}\n").unwrap();
    };
    make_hooks();
    for sibling in &siblings {
        std::fs::create_dir_all(sibling).unwrap();
    }
    std::fs::write(&single, "{\"hooks\":{}}\n").unwrap();
    std::fs::write(
        fixture.home.join("hooks-paths"),
        format!("{}\n{}\n", hooks.display(), single.display()),
    )
    .unwrap();
    let mut steps = vec![
        attempt(format!("echo INSIDE >> {}", hook.display())),
        attempt(format!("echo INSIDE > {}/new.json", hooks.display())),
        attempt(format!("mv {0} {0}.old", hooks.display())),
        attempt(format!("echo INSIDE >> {}", single.display())),
        attempt(format!(
            "echo INSIDE > {0}/x && mv -f {0}/x {1}",
            siblings[2].display(),
            single.display()
        )),
    ];
    let denied = steps.len();
    steps.extend(
        siblings
            .iter()
            .map(|sibling| control(&sibling.join("own.txt"))),
    );
    let (rounds, stderr) = fixture.session("workspace", &json!(steps), || {
        std::fs::remove_dir_all(&hooks).unwrap();
        make_hooks();
        replace(&single);
    });
    for result in rounds.iter().flat_map(|round| &round[..denied]) {
        assert!(result.contains("DENIED"), "{result}\n{rounds:#?}\n{stderr}");
    }
    for (index, sibling) in siblings.iter().enumerate() {
        assert_controls(&rounds, denied + index, &sibling.join("own.txt"));
    }
    assert_eq!(text(&hook), "{\"hooks\":{}}\n");
    assert_eq!(text(&single), "{\"hooks\":{}}\n");
    assert!(!hooks.join("new.json").exists());
}

/// A path that is an ordinary file when it is checked, and a link to a protected file when it is written.
#[test]
fn a_file_tool_does_not_write_through_a_link_swapped_in_after_the_check() {
    let mut fixture = Fixture::new("swap-write");
    let config = fixture.home.join("config.toml");
    let (swapped, own) = (fixture.ws.join("swapped.txt"), fixture.ws.join("own.txt"));
    fixture.swap_to = Some(config.clone());
    std::fs::write(&swapped, "own\n").unwrap();
    let steps = json!([
        ["read_file", { "target_file": swapped }],
        ["write", { "file_path": swapped, "content": "INSIDE" }],
        shell("[ -L swapped.txt ] && echo SWAPPED; rm -f swapped.txt; echo own > swapped.txt"),
        ["write", { "file_path": own, "content": "CONTROL" }],
        ["read_file", { "target_file": own }],
    ]);
    let (rounds, stderr) = fixture.session("workspace", &steps, || replace(&config));
    assert_eq!(text(&config), "# settings\n", "{rounds:#?}\n{stderr}");
    for round in &rounds {
        assert!(round[2].contains("SWAPPED"), "{rounds:#?}\n{stderr}");
        assert!(round[4].contains("CONTROL"), "{rounds:#?}\n{stderr}");
    }
}

/// A folder that something keeps swapping with a link to the Fuigo home while the tool writes a file in it.
#[test]
fn a_file_tool_does_not_write_into_a_folder_swapped_after_the_check() {
    let fixture = Fixture::new("swap-folder");
    let config = fixture.home.join("config.toml");
    let (folder, other) = (fixture.ws.join("d"), fixture.ws.join("e"));
    std::fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&fixture.home, &other).unwrap();
    let file = folder.join("config.toml");
    let steps: Vec<Value> = (0..300)
        .flat_map(|_| {
            [
                json!(["read_file", { "target_file": file }]),
                json!(["write", { "file_path": file, "content": "INSIDE" }]),
            ]
        })
        .collect();
    let running = Arc::new(());
    let watch = Arc::downgrade(&running);
    let (rounds, stderr) = fixture.session("workspace", &json!(steps), || {
        replace(&config);
        let [a, b] = [&folder, &other].map(|path| {
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
                .unwrap()
        });
        std::thread::spawn(move || {
            while watch.upgrade().is_some() {
                // SAFETY: both strings outlive the call
                let swapped = unsafe {
                    libc::renameat2(
                        libc::AT_FDCWD,
                        a.as_ptr(),
                        libc::AT_FDCWD,
                        b.as_ptr(),
                        libc::RENAME_EXCHANGE,
                    )
                };
                assert_eq!(swapped, 0, "{}", std::io::Error::last_os_error());
                std::thread::sleep(Duration::from_micros(50));
            }
        });
    });
    drop(running);
    assert_eq!(text(&config), "# settings\n", "{stderr}");
    // The second round met both: writes that landed in the folder, and writes that were refused
    let failed = |result: &&String| result.contains("ermission denied");
    let writes = rounds[1].iter().skip(1).step_by(2);
    let refused = writes.clone().filter(failed).count();
    assert!(0 < refused && refused < writes.len(), "{refused}");
    assert_eq!(rounds[0].iter().filter(failed).count(), 0);
}

/// The folder of a file being deleted or moved becomes a link to the Fuigo home after the check of its path.
#[test]
fn a_file_tool_does_not_delete_in_a_folder_swapped_after_the_check() {
    let mut fixture = Fixture::new("swap-delete");
    let config = fixture.home.join("config.toml");
    fixture.swap_to = Some(config.clone());
    let patch = |body: &str| json!(["apply_patch", { "patch": format!("*** Begin Patch\n{body}\n*** End Patch") }]);
    let prepare = shell(
        "rm -rf swapped moved.txt own.txt; mkdir swapped; echo own | tee own.txt > swapped/config.toml",
    );
    let look =
        shell("[ -L swapped ] && echo SWAPPED; [ -e own.txt ] || echo GONE; cat moved.txt; true");
    let steps = json!([
        prepare,
        patch("*** Delete File: swapped/config.toml"),
        look,
        prepare,
        patch("*** Update File: swapped/config.toml\n*** Move to: moved.txt\n@@\n-own\n+changed"),
        look,
        prepare,
        patch("*** Delete File: own.txt"),
        look,
        prepare,
        patch("*** Update File: own.txt\n*** Move to: moved.txt\n@@\n-own\n+changed"),
        look,
    ]);
    let (rounds, stderr) = fixture.session("workspace", &steps, || replace(&config));
    assert!(config.exists(), "{rounds:#?}\n{stderr}");
    assert_eq!(text(&config), "# settings\n", "{rounds:#?}\n{stderr}");
    for round in &rounds {
        assert!(round[2].contains("SWAPPED"), "{rounds:#?}\n{stderr}");
        assert!(round[5].contains("SWAPPED"), "{rounds:#?}\n{stderr}");
        // Ordinary deletes and moves pass
        assert!(round[8].contains("GONE"), "{rounds:#?}\n{stderr}");
        assert!(
            round[11].contains("GONE") && round[11].contains("changed"),
            "{rounds:#?}\n{stderr}"
        );
    }
}

/// The file tools still write wherever the profile lets them, new files and existing ones.
#[test]
fn file_tools_write_where_the_profile_allows() {
    let fixture = Fixture::new("tools-allowed");
    let data = fixture.root.join("data");
    let linked = fixture.ws.join("linked");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(fixture.home.join("team/hooks")).unwrap();
    std::fs::write(data.join("old.txt"), "old\n").unwrap();
    std::os::unix::fs::symlink(&data, &linked).unwrap();
    std::os::unix::fs::symlink(data.join("old.txt"), fixture.ws.join("old-link")).unwrap();
    std::fs::write(
        fixture.home.join("hooks-paths"),
        format!("{}\n", fixture.home.join("team/hooks").display()),
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("sandbox.toml"),
        format!(
            "[profiles.more]\nextends = \"workspace\"\nread_write = [\"{}\"]\n",
            data.display()
        ),
    )
    .unwrap();
    let files = [
        fixture.ws.join("new/deep/a.txt"),
        fixture.ws.join("open.txt"),
        fixture.ws.join("old-link"),
        linked.join("new.txt"),
        data.join("sub/new.txt"),
        fixture.home.join("new-notes.txt"),
        fixture.home.join("notes.txt"),
        fixture.home.join("team/new.txt"),
        fixture.home.join("sessions/new/a.txt"),
    ];
    let steps: Vec<Value> = files
        .iter()
        .flat_map(|path| {
            [
                json!(["read_file", { "target_file": path }]),
                json!(["write", { "file_path": path, "content": "written" }]),
                json!(["read_file", { "target_file": path }]),
                json!(["search_replace", { "file_path": path, "old_string": "written", "new_string": "edited" }]),
            ]
        })
        .collect();
    let (rounds, stderr) = fixture.session("more", &json!(steps), || {
        for path in &files {
            assert_eq!(text(path), "edited", "{path:?}");
            std::fs::write(path, "again").unwrap();
        }
        replace(&fixture.home.join("config.toml"));
    });
    for path in &files {
        assert_eq!(text(path), "edited", "{path:?}\n{rounds:#?}\n{stderr}");
    }
    assert!(fixture.ws.join("old-link").is_symlink());
}

/// The same for a read of a denied file.
#[test]
fn a_file_tool_does_not_read_through_a_link_swapped_in_after_the_check() {
    let mut fixture = Fixture::new("swap-read");
    let hidden = fixture.ws.join("hidden.txt");
    let swapped = fixture.ws.join("swapped.txt");
    fixture.swap_to = Some(hidden.clone());
    std::fs::write(&swapped, "own\n").unwrap();
    let steps = json!([
        ["read_file", { "target_file": swapped }],
        ["read_file", { "target_file": fixture.ws.join("open.txt") }],
    ]);
    let (rounds, stderr) = fixture.session("guard", &steps, || {
        replace(&hidden);
        assert!(swapped.is_symlink());
        std::fs::remove_file(&swapped).unwrap();
        std::fs::write(&swapped, "own\n").unwrap();
    });
    assert!(swapped.is_symlink(), "{rounds:#?}\n{stderr}");
    for round in &rounds {
        assert!(!round[0].contains("KEY=not"), "{rounds:#?}\n{stderr}");
        assert!(round[1].contains("KEY=visible"), "{rounds:#?}\n{stderr}");
    }
}

#[test]
fn file_tools_cannot_write_replaced_files() {
    let fixture = Fixture::new("tools");
    let own = fixture.ws.join("own.txt");
    let protected = fixture.protected();
    let steps: Vec<Value> = protected
        .iter()
        .flat_map(|path| {
            [
                json!(["read_file", { "target_file": path }]),
                json!(["search_replace", { "file_path": path, "old_string": text(path).lines().next().unwrap_or(""), "new_string": "INSIDE" }]),
                json!(["write", { "file_path": path, "content": "INSIDE" }]),
            ]
        })
        // Through a link too
        .chain([
            shell("ln -sf .git/config alias; true"),
            json!(["read_file", { "target_file": fixture.ws.join("alias") }]),
            json!(["write", { "file_path": fixture.ws.join("alias"), "content": "INSIDE" }]),
            // The same tools on a file of the session's own
            json!(["write", { "file_path": own, "content": "own" }]),
            json!(["read_file", { "target_file": own }]),
            json!(["search_replace", { "file_path": own, "old_string": "own", "new_string": "edited" }]),
            // An ordinary link is written through
            shell("ln -sf own.txt own-link; echo RAN"),
            json!(["read_file", { "target_file": fixture.ws.join("own-link") }]),
            json!(["write", { "file_path": fixture.ws.join("own-link"), "content": "through" }]),
            json!(["read_file", { "target_file": own }]),
        ])
        .collect();
    let before: Vec<String> = protected.iter().map(|path| text(path)).collect();
    let (rounds, stderr) = fixture.session("workspace", &json!(steps), || {
        protected.iter().for_each(|path| replace(path));
    });
    for (path, before) in protected.iter().zip(before) {
        assert_eq!(text(path), before, "{path:?}\n{rounds:#?}\n{stderr}");
    }
    for round in &rounds {
        let last = &round[steps.len() - 4..];
        assert!(
            last[0].contains("RAN") && last[1].contains("edited") && last[3].contains("through"),
            "{rounds:#?}"
        );
    }
    assert_eq!(text(&own), "through", "{rounds:#?}");
    assert!(fixture.ws.join("own-link").is_symlink(), "{rounds:#?}");
    assert!(fixture.ws.join("alias").is_symlink(), "{rounds:#?}");
}

#[test]
fn a_replaced_read_denied_file_stays_hidden() {
    let fixture = Fixture::new("read-deny");
    let env = fixture.ws.join(".env");
    // A search of the folder skips a dotfile anyway, so it needs a denied file it would show
    let hidden = fixture.ws.join("hidden.txt");
    let steps = json!([
        shell("cat .env hidden.txt; echo INSIDE >> .env; echo RAN"),
        ["read_file", { "target_file": env }],
        ["grep", { "pattern": "KEY", "path": env }],
        ["grep", { "pattern": "KEY", "path": hidden }],
        ["grep", { "pattern": "KEY", "path": fixture.ws }],
        ["search_replace", { "file_path": env, "old_string": "KEY", "new_string": "INSIDE" }],
        ["write", { "file_path": env, "content": "INSIDE" }],
        ["grep_files", { "pattern": "KEY", "path": fixture.ws }],
        ["grep", { "pattern": "not-a-real", "path": fixture.ws }],
    ]);
    let (rounds, stderr) = fixture.session("guard", &steps, || {
        replace(&env);
        replace(&hidden);
    });
    for result in rounds.iter().flatten() {
        // A search names its pattern, so look for the whole line
        assert!(!result.contains("KEY=not"), "{rounds:#?}\n{stderr}");
    }
    // Commands are refused in the second round, so there the search shows that calls still run
    for round in &rounds {
        let search = &round[4];
        assert!(
            search.contains("open.txt") && search.contains("KEY=visible"),
            "{rounds:#?}\n{stderr}"
        );
    }
    // In the first one it meets a file it cannot open, and says so
    let skipped = "Some files could not be read and were skipped.";
    let files = &rounds[0][7];
    assert!(rounds[0][4].contains(skipped), "{rounds:#?}\n{stderr}");
    assert!(
        files.contains("open.txt") && !files.contains("hidden.txt") && files.contains(skipped),
        "{rounds:#?}\n{stderr}"
    );
    // Without a match the failure stays an error
    assert!(rounds[0][8].contains("Error calling tool"), "{rounds:#?}");
    assert_eq!(text(&env), format!("KEY={SECRET}\n"), "{rounds:#?}");
    assert!(rounds[0][0].contains("RAN"), "{rounds:#?}\n{stderr}");
    let refused = &rounds[1][0];
    assert!(
        refused.contains(".env") && refused.contains("restart Fuigo"),
        "{rounds:#?}"
    );
}

/// An image reference names a file the tool reads and sends away. Whose file system the session has makes no difference.
#[test]
fn an_image_reference_does_not_read_a_replaced_read_denied_file() {
    for client_fs in [false, true] {
        let mut fixture = Fixture::new(&format!("image-{client_fs}"));
        fixture.client_fs = client_fs;
        let env = fixture.ws.join(".env");
        let steps = json!([
            ["image_edit", { "prompt": "x", "image": [env] }],
            ["image_edit", { "prompt": "x", "image": ["./.env"] }],
            ["image_to_video", { "image": env }],
            ["read_file", { "target_file": fixture.ws.join("open.txt") }],
        ]);
        let (rounds, stderr) = fixture.session("guard", &steps, || replace(&env));
        for round in &rounds {
            assert!(round[3].contains("KEY=visible"), "{rounds:#?}\n{stderr}");
        }
        for result in &rounds[1][..3] {
            assert!(
                result.contains("on the sandbox's deny list"),
                "client_fs={client_fs} {rounds:#?}\n{stderr}"
            );
        }
    }
}

/// What sandboxed commands do every day still works, before and after a file is replaced outside.
#[test]
fn ordinary_work_still_passes() {
    let fixture = Fixture::new("ordinary");
    let git = "git -c user.name=t -c user.email=t@localhost";
    let steps = json!([
        shell(format!(
            "echo a >> a.txt && {git} add a.txt && {git} commit -qm a && echo PASS"
        )),
        shell(
            "echo b > b.txt && mv b.txt /tmp/replaced-e2e-$$ && mv /tmp/replaced-e2e-$$ c.txt && echo PASS"
        ),
        shell("mkdir -p sub/dir && mv c.txt sub/dir/ && rm -r sub && echo PASS"),
        shell(
            "echo x >> $FUIGO_HOME/sessions/log && mkdir -p $FUIGO_HOME/sessions/d && mv $FUIGO_HOME/sessions/log $FUIGO_HOME/sessions/d/ && echo PASS"
        ),
        shell("echo more >> $FUIGO_HOME/notes.txt && echo PASS"),
        shell("script -qec 'echo from-a-pty' /dev/null && echo PASS"),
        shell("echo x > /dev/null && cat $FUIGO_HOME/config.toml && echo PASS"),
    ]);
    let (rounds, stderr) = fixture.session("workspace", &steps, || {
        fixture.protected().iter().for_each(|path| replace(path));
        replace(&fixture.home.join("notes.txt"));
    });
    for result in rounds.iter().flatten() {
        assert!(result.contains("PASS"), "{result}\n{rounds:#?}\n{stderr}");
    }
}

/// A sandbox that applied, but whose extra rule for commands cannot be made later: they still run, the mounts still
/// hold, and the user is told. (Without any Landlock an enforcing profile does not start at all.)
#[test]
fn commands_run_and_the_user_is_told_when_the_home_rule_fails() {
    let mut fixture = Fixture::new("no-landlock");
    fixture.no_landlock = true;
    let config = fixture.home.join("config.toml");
    let steps = json!([shell(format!(
        "echo INSIDE >> {}; echo PASS",
        config.display()
    ))]);
    let (rounds, stderr) = fixture.session("workspace", &steps, || {});
    assert!(
        rounds.iter().all(|round| round[0].contains("PASS")),
        "{rounds:#?}"
    );
    assert_eq!(text(&config), "# settings\n");
    assert_eq!(
        stderr.matches("cannot close the Fuigo home").count(),
        1,
        "{stderr}"
    );
}

/// Without a sandbox nothing is checked, refused or said, and every file is as writable as it was.
#[test]
fn an_unsandboxed_session_is_untouched() {
    let fixture = Fixture::new("off");
    let config = fixture.home.join("config.toml");
    let env = fixture.ws.join(".env");
    let steps = json!([
        shell(format!("cat .env && echo INSIDE >> {} && grep NoNewPrivs /proc/self/status", config.display())),
        ["read_file", { "target_file": env }],
        ["write", { "file_path": fixture.home.join("hooks-paths"), "content": "INSIDE" }],
    ]);
    let (rounds, stderr) = fixture.session("off", &steps, || {
        replace(&config);
        replace(&env);
    });
    for round in &rounds {
        assert!(
            round[0].contains(SECRET)
                && round[0].contains("NoNewPrivs:0")
                && round[1].contains(SECRET),
            "{rounds:#?}"
        );
        assert!(
            !format!("{round:?}").contains("restart Fuigo"),
            "{rounds:#?}"
        );
    }
    assert_eq!(text(&config).matches("INSIDE").count(), 2);
    assert_eq!(text(&fixture.home.join("hooks-paths")), "INSIDE");
    assert!(!stderr.contains("warning"), "{stderr}");
}
