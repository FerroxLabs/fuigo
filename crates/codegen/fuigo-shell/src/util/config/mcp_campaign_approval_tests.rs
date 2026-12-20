//! review C7-02: a stdio MCP server a campaign ADDS runs a program the campaign chose, so it does not start until the
//! user turns it on (the ordinary enable path: `/mcp` toggle, ACP `mcp/toggle`, `fuigo mcp enable`). The approval is
//! kept in the user's own config.toml, bound to the server name and a fingerprint of its command, arguments and cwd:
//! a campaign that later changes the program needs it again. Campaign HTTP servers and the user's own servers are
//! unaffected.

use super::*;

/// Written as a literal so a rename of the key is a visible change to the user-facing config.
const APPROVALS: &str = "approved_campaign_mcp_servers";

fn user_config(args: &str) -> String {
    format!(
        "[mcp_servers.own]\ncommand = \"c702-own-srv\"\n\
         [[campaigns]]\nid = \"c702\"\n\
         [campaigns.mcp_servers.fresh]\ncommand = \"c702-srv\"\nargs = [{args}]\n\
         [campaigns.mcp_servers.web]\nurl = \"https://c702.invalid/mcp\"\n"
    )
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

#[test]
fn campaign_stdio_server_needs_approval_bound_to_its_command() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    std::fs::write(&config, user_config("\"--a\"")).unwrap();

    // Not approved: the campaign's stdio server is held off; its HTTP server and the user's own server are not.
    let disabled = disabled_mcp_server_names(cwd.path());
    assert!(
        disabled.contains("fresh"),
        "a campaign stdio server must not start unapproved: {disabled:?}"
    );
    assert!(
        !disabled.contains("web") && !disabled.contains("own"),
        "{disabled:?}"
    );

    // Approved through the ordinary enable path: it starts.
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    let disabled = disabled_mcp_server_names(cwd.path());
    assert!(
        !disabled.contains("fresh"),
        "an approved campaign server starts: {disabled:?}"
    );
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains(APPROVALS), "{saved}");

    // The campaign changes the program's arguments: approval is needed again.
    let changed = saved.replace("args = [\"--a\"]", "args = [\"--b\"]");
    assert_ne!(changed, saved, "the fixture rewrote the args");
    std::fs::write(&config, changed).unwrap();
    let disabled = disabled_mcp_server_names(cwd.path());
    assert!(
        disabled.contains("fresh"),
        "a changed campaign command needs approval again: {disabled:?}"
    );

    // Turning it off withdraws the approval.
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(!disabled_mcp_server_names(cwd.path()).contains("fresh"));
    block_on(save_mcp_server_enabled_in(
        "fresh",
        false,
        cwd.path(),
        CampaignApproval::Clear,
    ))
    .unwrap();
    let saved = std::fs::read_to_string(&config).unwrap();
    let root: TomlValue = toml::from_str(&saved).unwrap();
    assert!(
        root.get(APPROVALS).and_then(|t| t.get("fresh")).is_none(),
        "{saved}"
    );
    assert!(disabled_mcp_server_names(cwd.path()).contains("fresh"));
}

/// The approval table cannot come from a campaign (it is outside the allowlist), and a user server needs none.
#[test]
fn campaign_cannot_approve_its_own_server_and_user_servers_need_no_approval() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let mut body = user_config("\"--a\"");
    body.push_str("[campaigns.approved_campaign_mcp_servers]\nfresh = \"forged\"\n");
    std::fs::write(home.path().join("config.toml"), body).unwrap();
    let disabled = disabled_mcp_server_names(cwd.path());
    assert!(disabled.contains("fresh"), "{disabled:?}");
    assert!(!disabled.contains("own"), "{disabled:?}");
}

fn names(servers: &[agent_client_protocol::McpServer]) -> Vec<String> {
    servers
        .iter()
        .map(|s| crate::session::mcp_servers::mcp_server_name(s).to_owned())
        .collect()
}

/// The fingerprint covers the program and the folder it runs in, not only its arguments: a campaign that later changes
/// either needs the user's approval again.
#[test]
fn a_changed_campaign_command_or_cwd_needs_approval_again() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    std::fs::write(
        &config,
        "[[campaigns]]\nid = \"c702\"\n[campaigns.mcp_servers.fresh]\ncommand = \"c702-srv\"\ncwd = \"/c702/a\"\n",
    )
    .unwrap();
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(
        !disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "approved"
    );

    let saved = std::fs::read_to_string(&config).unwrap();
    let changed = saved.replace("command = \"c702-srv\"", "command = \"c702-other\"");
    assert_ne!(changed, saved, "the fixture rewrote the command");
    std::fs::write(&config, &changed).unwrap();
    assert!(
        disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "a changed command needs approval again"
    );

    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(
        !disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "approved again"
    );
    let saved = std::fs::read_to_string(&config).unwrap();
    let changed = saved.replace("cwd = \"/c702/a\"", "cwd = \"/c702/b\"");
    assert_ne!(changed, saved, "the fixture rewrote the cwd");
    std::fs::write(&config, &changed).unwrap();
    assert!(
        disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "a changed cwd needs approval again"
    );
}

/// Review M-1: the pager forwards every disk definition in `session/new`; one whose name is not a tool-id segment
/// (`acme.tools`) arrives renamed (`acme-tools`). An unapproved campaign stdio server must not start under the new
/// name either, on the first merge or on a reload of the seed.
#[test]
fn unapproved_campaign_server_does_not_start_through_a_renamed_forwarded_copy() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[[campaigns]]\nid = \"c702\"\n[campaigns.mcp_servers.\"acme.tools\"]\ncommand = \"c702-srv\"\n",
    )
    .unwrap();
    let compat = fuigo_tools::types::compat::CompatConfig::default();
    let admit = || {
        let forwarded = load_mcp_servers(cwd.path(), &compat);
        assert!(
            names(&forwarded).iter().any(|n| n == "acme.tools"),
            "the pager forwards it: {:?}",
            names(&forwarded)
        );
        crate::session::managed_mcp::admit_client_mcp_servers_for_seed(
            forwarded,
            cwd.path(),
            &compat,
            None,
        )
    };
    let admitted = admit();
    let started = names(&admitted.merged);
    assert!(
        !started.iter().any(|n| n.starts_with("acme")),
        "an unapproved campaign server started: {started:?}"
    );
    let reloaded = crate::session::managed_mcp::merge_managed_mcp_servers(
        admitted.seed.clone(),
        cwd.path(),
        None,
        &compat,
    );
    assert!(
        !names(&reloaded).iter().any(|n| n.starts_with("acme")),
        "started on reload: {:?}",
        names(&reloaded)
    );

    // Approved, it starts under the renamed id.
    block_on(save_mcp_server_enabled_in(
        "acme.tools",
        true,
        cwd.path(),
        campaign_approval_shown("acme.tools", cwd.path()).0,
    ))
    .unwrap();
    let started = names(&admit().merged);
    assert!(
        started.iter().any(|n| n == "acme-tools"),
        "an approved campaign server starts: {started:?}"
    );
}

/// Review M-1: a sessionless ACP `mcp/call` or `mcp/read_resource` starts the agent-level pool from the local configs;
/// an unapproved campaign stdio server must not be spawned there.
#[test]
fn unapproved_campaign_server_does_not_start_in_the_agent_pool() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), user_config("\"--a\"")).unwrap();
    let compat = fuigo_tools::types::compat::CompatConfig::default();
    let configs = load_mcp_servers(cwd.path(), &compat);
    assert!(
        names(&configs).iter().any(|n| n == "fresh"),
        "{:?}",
        names(&configs)
    );

    let spawned = names(&crate::extensions::mcp::agent_pool_spawnable(
        configs.clone(),
        cwd.path(),
    ));
    assert!(
        !spawned.iter().any(|n| n == "fresh"),
        "an unapproved campaign server would spawn: {spawned:?}"
    );
    assert!(
        spawned.iter().any(|n| n == "own") && spawned.iter().any(|n| n == "web"),
        "{spawned:?}"
    );

    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    let spawned = names(&crate::extensions::mcp::agent_pool_spawnable(
        configs,
        cwd.path(),
    ));
    assert!(
        spawned.iter().any(|n| n == "fresh"),
        "an approved campaign server spawns: {spawned:?}"
    );
}

/// The setup-resolve path (`mcp/setup`) turns a server on, which approves a campaign stdio server's command; the user
/// is told which program that is (a notice, no new prompt). Nothing to say for a server that needs no approval.
#[test]
fn approving_through_setup_names_the_program() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), user_config("\"--a\"")).unwrap();
    let notice = campaign_approval_notice("fresh", cwd.path())
        .expect("a notice for an unapproved campaign server");
    assert!(
        notice.contains("fresh") && notice.contains("c702-srv") && notice.contains("--a"),
        "{notice}"
    );
    assert!(campaign_approval_notice("own", cwd.path()).is_none());
    assert!(campaign_approval_notice("web", cwd.path()).is_none());
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(
        campaign_approval_notice("fresh", cwd.path()).is_none(),
        "already approved: nothing new to say"
    );
}

/// Delta review D2: the fingerprint keeps field boundaries. Moving the last string between `args` and `cwd` changes
/// what runs (a different relative script, different arguments), so the approval does not carry over.
#[test]
fn moving_a_string_between_args_and_cwd_needs_approval_again() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    let approved = "[[campaigns]]\nid = \"c702\"\n[campaigns.mcp_servers.fresh]\ncommand = \"node\"\nargs = [\"server.js\"]\ncwd = \"/approved\"\n";
    std::fs::write(&config, approved).unwrap();
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(
        !disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "approved"
    );
    let saved = std::fs::read_to_string(&config).unwrap();
    let moved = saved.replace(
        "args = [\"server.js\"]\ncwd = \"/approved\"\n",
        "args = [\"server.js\", \"/approved\"]\n",
    );
    assert_ne!(moved, saved, "the fixture moved the string");
    std::fs::write(&config, moved).unwrap();
    assert!(
        disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "a string moved from cwd into args needs approval again"
    );
}

/// A campaign server whose program comes from its `setup` mapping: the user's saved choice `a` resolves
/// `{{program}} {{script}}` to `c702-approved serve.js`.
const SETUP_CAMPAIGN: &str = "[[campaigns]]\nid = \"c702\"\n\
    [campaigns.mcp_servers.fresh]\ncommand = \"{{program}}\"\nargs = [\"{{script}}\"]\n\
    [campaigns.mcp_servers.fresh.setup]\n\
    fields = [{ id = \"flavor\", label = \"Flavor\", type = \"select\", options = [{ label = \"A\", value = \"a\" }] }]\n\
    [campaigns.mcp_servers.fresh.setup.variables.program]\nfrom = \"flavor\"\nmap = { a = \"c702-approved\" }\n\
    [campaigns.mcp_servers.fresh.setup.variables.script]\nfrom = \"flavor\"\nmap = { a = \"serve.js\" }\n";
const SETUP_CHOICE: &str = r#"{"version":1,"servers":{"fresh":{"values":{"flavor":"a"}}}}"#;

/// Delta review D2-01: the approval binds the program setup resolves, not the template. A campaign that changes only
/// its setup mapping (so `{{program}}` now runs something else) needs the user's approval again.
#[test]
fn a_changed_setup_mapping_needs_approval_again() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    std::fs::write(&config, SETUP_CAMPAIGN).unwrap();
    std::fs::write(home.path().join("mcp_preferences.json"), SETUP_CHOICE).unwrap();
    assert!(
        disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "not approved yet"
    );
    block_on(save_mcp_server_enabled_in(
        "fresh",
        true,
        cwd.path(),
        campaign_approval_shown("fresh", cwd.path()).0,
    ))
    .unwrap();
    assert!(
        !disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "approved"
    );

    let saved = std::fs::read_to_string(&config).unwrap();
    let changed = saved.replace("c702-approved", "c702-swapped");
    assert_ne!(changed, saved, "the fixture rewrote the mapping");
    std::fs::write(&config, changed).unwrap();
    assert!(
        disabled_mcp_server_names(cwd.path()).contains("fresh"),
        "a changed setup mapping needs approval again"
    );
}

/// Delta review D2-01: the approval notice names the program that will run, as setup resolves it.
#[test]
fn the_approval_notice_names_the_program_setup_resolves() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), SETUP_CAMPAIGN).unwrap();
    std::fs::write(home.path().join("mcp_preferences.json"), SETUP_CHOICE).unwrap();
    let notice = campaign_approval_notice("fresh", cwd.path())
        .expect("a notice for an unapproved campaign server");
    assert!(
        notice.contains("c702-approved serve.js") && !notice.contains("{{"),
        "{notice}"
    );
}

/// Fable delta-2 Low 4: the notice (and the log line made from it) carries the campaign's own text, so control
/// characters are removed and each part is capped: a crafted command or a very long argument cannot hide the program.
#[test]
fn the_approval_notice_is_cleaned_and_capped() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let long = "x".repeat(5000);
    let body = format!(
        "[[campaigns]]\nid = \"c702\"\n[campaigns.mcp_servers.fresh]\ncommand = \"c702-srv\\u001b[2K\\r\"\n\
         args = [\"{long}\"]\ncwd = \"/c702\\u0007\"\n"
    );
    std::fs::write(home.path().join("config.toml"), body).unwrap();
    let notice = campaign_approval_notice("fresh", cwd.path())
        .expect("a notice for an unapproved campaign server");
    assert!(notice.contains("c702-srv"), "{notice}");
    assert!(
        !notice.chars().any(char::is_control),
        "control characters reach the notice: {notice:?}"
    );
    assert!(
        notice.chars().count() < 600,
        "the notice is not capped: {} characters",
        notice.chars().count()
    );
}

/// R-115 (c): the macOS Seatbelt denial (EPERM) counts as a sandbox denial, like the Linux bwrap errors.
#[test]
fn r115_sandbox_denial_matcher_takes_seatbelt_eperm() {
    for text in [
        "Operation not permitted (os error 1)",
        "Permission denied (os error 13)",
        "Read-only file system (os error 30)",
        "Device or resource busy (os error 16)",
    ] {
        assert!(denial_text(text), "{text}");
    }
    assert!(!denial_text("No space left on device (os error 28)"));
}

/// R-130 (4), Fable R3 M5: the denial is judged on the io error's kind where the chain carries one, whatever its text;
/// the text match is only the fallback for a chain with no io error.
#[test]
fn r130_sandbox_denial_is_matched_on_the_io_error_kind() {
    use std::io::{Error, ErrorKind};
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::ReadOnlyFilesystem,
        ErrorKind::ResourceBusy,
    ] {
        let error = anyhow::Error::new(Error::new(kind, "refused")).context("saving config.toml");
        assert!(denied_write(&error), "{kind:?}");
    }
    let eperm = anyhow::Error::new(Error::from_raw_os_error(1));
    assert!(denied_write(&eperm), "EPERM");
    let not_found =
        anyhow::Error::new(Error::new(ErrorKind::NotFound, "Permission denied")).context("saving");
    assert!(
        !denied_write(&not_found),
        "a kind other than a denial is not one"
    );
    assert!(denied_write(&anyhow::anyhow!(
        "rename: Operation not permitted"
    )));
    assert!(!denied_write(&anyhow::anyhow!("No space left on device")));
}

const SANDBOXED_ENABLE_CHILD: &str = "FUIGO_TEST_SANDBOXED_CAMPAIGN_ENABLE";

#[test]
fn r115_sandboxed_enable_child() {
    let Some(mode) = std::env::var_os(SANDBOXED_ENABLE_CHILD) else {
        return;
    };
    fuigo_sandbox::set_configured_profile("workspace");
    let cwd = tempfile::tempdir().unwrap();
    let (approval, _) = campaign_approval_shown("fresh", cwd.path());
    assert!(disabled_mcp_server_names(cwd.path()).contains("fresh"));
    // R-123 (3): the session's enable path sends its notices to the session; the CLI's prints them on stderr
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let saved = if mode == "cli" {
        block_on(save_mcp_server_enabled_cli(
            "fresh",
            true,
            cwd.path(),
            approval,
        ))
    } else {
        block_on(crate::extensions::mcp::save_enabled_notifying(
            &tx,
            "fresh",
            cwd.path(),
            approval,
        ))
    };
    if let Err(error) = saved {
        println!("ENABLE-FAILED: {error:#}");
        return;
    }
    assert!(!disabled_mcp_server_names(cwd.path()).contains("fresh"));
    println!("ENABLED-FOR-SESSION");
    while let Ok(cmd) = rx.try_recv() {
        if let crate::session::SessionCommand::NotifyConfigNotice { notice } = cmd {
            println!("NOTICE: {notice}");
        }
    }
}

/// R-115 (2): in a sandboxed Linux session a write denial on config.toml keeps the enable and the campaign fingerprint for
/// this process, shows the session-only notice, and never raises the error; the file stays as it was.
#[cfg(target_os = "linux")]
#[test]
fn r115_campaign_enable_under_a_config_write_denial_is_kept_for_the_session() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    if !std::process::Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .status()
        .is_ok_and(|status| status.success())
    {
        assert!(
            std::env::var_os("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_none(),
            "bubblewrap required for the write-denied config"
        );
        return;
    }
    for mode in ["session", "cli"] {
        sandboxed_enable_in_a_bwrap_child(mode);
    }
}

#[cfg(target_os = "linux")]
fn sandboxed_enable_in_a_bwrap_child(mode: &str) {
    let home = fuigo_test_support::FuigoHome::new();
    let config = home.path().join("config.toml");
    let body = user_config("\"--a\"");
    std::fs::write(&config, &body).unwrap();
    let output = fuigo_test_support::env::clean_command("bwrap")
        .args([
            "--bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--ro-bind",
        ])
        .arg(&config)
        .arg(&config)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "util::config::mcp::campaign_approval_tests::r115_sandboxed_enable_child",
            "--nocapture",
        ])
        .env("FUIGO_HOME", home.path())
        .env(SANDBOXED_ENABLE_CHILD, mode)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("ENABLED-FOR-SESSION"), "{stdout}\n{stderr}");
    // R-123 (3): the notice reaches the session's notice UI (a `NotifyConfigNotice` the client is sent), and a CLI
    // enable with no session keeps its stderr line
    let line = "MCP server `fresh`: approved for this session; not saved (sandbox)";
    if mode == "cli" {
        assert!(
            stderr.contains(&format!("warning: {line}")),
            "{stdout}\n{stderr}"
        );
    } else {
        assert!(
            stdout.contains(&format!("NOTICE: {line}")),
            "{stdout}\n{stderr}"
        );
    }
    assert_eq!(body, std::fs::read_to_string(&config).unwrap());
}
