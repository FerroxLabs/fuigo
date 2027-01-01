//! MC-03 digest and store tests.

use super::*;
use crate::util::config::parse_mcp_servers_from_toml;

fn config(toml_src: &str, name: &str) -> McpServerConfig {
    let root: toml::Value = toml::from_str(toml_src).expect("toml");
    parse_mcp_servers_from_toml(&root)
        .shift_remove(name)
        .expect("server")
}

fn stdio_acp(env: &[(&str, &str)]) -> acp::McpServer {
    acp::McpServer::Stdio(
        acp::McpServerStdio::new("s", std::path::PathBuf::from("/bin/srv")).env(
            env.iter()
                .map(|(k, v)| acp::EnvVariable::new(*k, *v))
                .collect(),
        ),
    )
}

#[test]
fn share_true_changes_only_the_stdio_config_digest() {
    let stdio = "[mcp_servers.s]\ncommand = 'tool'\n";
    let http = "[mcp_servers.s]\nurl = 'https://example.invalid/mcp'\n";
    let digest = |text: &str| mcpdef_v1_config(&config(text, "s"));
    assert!(digest(stdio) == digest(&format!("{stdio}share = false")));
    assert!(digest(stdio) != digest(&format!("{stdio}share = true")));
    assert!(digest(http) == digest(&format!("{http}share = true")));
}

#[test]
fn private_and_inline_digests_keep_their_original_bytes() {
    let stdio = config("[mcp_servers.s]\ncommand = 'tool'", "s");
    let http = config("[mcp_servers.s]\nurl = 'https://example.invalid/mcp'", "s");
    let stdio_inline = stdio_acp(&[]);
    assert!(
        mcpdef_v1_config(&stdio)
            == "mcpdef.v1:b87f6bba8da55bf58b282ed3d9e77d1a0aeda7d46bf1e07b9b1c71843e1e031f"
    );
    assert!(
        mcpdef_v1_config(&http)
            == "mcpdef.v1:53032e5220787dee6f3340b97d0b9c4074313000081e3f634834a1ded83d644e"
    );
    assert!(
        mcpdef_v1_acp(&stdio_inline).as_deref()
            == Some("mcpdef.v1:793ef4e0731627b230c063cc101413d845899bee1d621255293e7eb43c5e5baf")
    );
}

#[test]
fn golden_digest_is_stable() {
    // A change here changes every stored approval: only with a new tag (`mcpdef.v2`).
    let c = config(
        "[mcp_servers.g]\ncommand = \"/bin/srv\"\nargs = [\"a\", \"b\"]\nenv = { B = \"2\", A = \"1\" }\n",
        "g",
    );
    let d = mcpdef_v1_config(&c);
    assert!(d.starts_with("mcpdef.v1:"), "{d}");
    assert_eq!(d.len(), "mcpdef.v1:".len() + 64);
    // Map env is order-insensitive; cwd, enabled and timeouts are not part of the definition.
    let same = config(
        "[mcp_servers.g]\ncommand = \"/bin/srv\"\nargs = [\"a\", \"b\"]\nenv = { A = \"1\", B = \"2\" }\nenabled = false\nstartup_timeout_sec = 3\n",
        "g",
    );
    assert_eq!(d, mcpdef_v1_config(&same));
    let other = config(
        "[mcp_servers.g]\ncommand = \"/bin/srv\"\nargs = [\"b\", \"a\"]\nenv = { A = \"1\", B = \"2\" }\n",
        "g",
    );
    assert_ne!(
        d,
        mcpdef_v1_config(&other),
        "argument order is part of the command"
    );
}

#[test]
fn list_form_env_order_and_duplicates_change_the_digest() {
    // Mandatory fix 2: the last NODE_OPTIONS wins at spawn, so swapping two entries runs something else.
    let a = stdio_acp(&[("NODE_OPTIONS", "--require=/a.js"), ("NODE_OPTIONS", "")]);
    let b = stdio_acp(&[("NODE_OPTIONS", ""), ("NODE_OPTIONS", "--require=/a.js")]);
    let single = stdio_acp(&[("NODE_OPTIONS", "--require=/a.js")]);
    let (da, db, ds) = (
        mcpdef_v1_acp(&a).unwrap(),
        mcpdef_v1_acp(&b).unwrap(),
        mcpdef_v1_acp(&single).unwrap(),
    );
    assert_ne!(da, db);
    assert_ne!(da, ds, "a duplicate entry is kept");
}

#[test]
fn the_stamp_is_not_part_of_the_acp_digest() {
    let mut s = stdio_acp(&[("K", "v")]);
    let before = mcpdef_v1_acp(&s).unwrap();
    set_stamp(
        &mut s,
        &AdmissionStamp {
            key: "k".into(),
            digest: before.clone(),
            origin: "o".into(),
            lazy: None,
            local_share: None,
            oauth: None,
        },
    );
    assert_eq!(read_stamp(&s).unwrap().digest, before);
    assert_eq!(mcpdef_v1_acp(&s).unwrap(), before);
    strip_stamp(&mut s);
    assert!(read_stamp(&s).is_none());
}

#[test]
fn oauth_settings_are_part_of_the_definition() {
    let base = "[mcp_servers.h]\nurl = \"https://h.invalid/mcp\"\n";
    let a = config(
        &format!("{base}[mcp_servers.h.oauth]\nclientId = \"one\"\ncallbackPort = 4100\n"),
        "h",
    );
    let port = config(
        &format!("{base}[mcp_servers.h.oauth]\nclientId = \"one\"\ncallbackPort = 4101\n"),
        "h",
    );
    let client = config(
        &format!("{base}[mcp_servers.h.oauth]\nclientId = \"two\"\ncallbackPort = 4100\n"),
        "h",
    );
    assert_ne!(mcpdef_v1_config(&a), mcpdef_v1_config(&port));
    assert_ne!(mcpdef_v1_config(&a), mcpdef_v1_config(&client));
}

#[test]
fn lazy_travels_with_the_definition_without_changing_approval() {
    let mut c = config("[mcp_servers.s]\ncommand = 'tool'\nlazy = true", "s");
    let mut server = c.to_acp_mcp_server("s").unwrap();
    stamp_from_config(&mut server, "s", &c, &c, &DefinitionOrigin::user("cfg"));
    let stamp = read_stamp(&server).unwrap();
    assert_eq!(stamp.lazy, Some(true));
    c.lazy = None;
    assert_eq!(stamp.digest, mcpdef_v1_config(&c));
}

#[test]
fn stamp_carries_the_admitted_oauth() {
    let c = config(
        "[mcp_servers.h]\nurl = \"https://h.invalid/mcp\"\n[mcp_servers.h.oauth]\nclientId = \"admitted\"\ncallbackPort = 4100\n",
        "h",
    );
    let mut server = acp::McpServer::Http(acp::McpServerHttp::new("h", "https://h.invalid/mcp"));
    stamp_from_config(&mut server, "h", &c, &c, &DefinitionOrigin::user("cfg"));
    let stamp = read_stamp(&server).unwrap();
    let oauth = stamp
        .oauth_config()
        .expect("admitted oauth travels in the stamp");
    assert_eq!(oauth.client_id.as_deref(), Some("admitted"));
    assert_eq!(oauth.callback_port, Some(4100));
    assert_eq!(stamp.key, "user\0h");
}

#[test]
fn keys_follow_the_scope_directory_not_the_file() {
    // Moving a server between the three project files of one directory keeps its key.
    let dir = tempfile::tempdir().unwrap();
    let toml = DefinitionOrigin::project_dir(dir.path(), &dir.path().join(".fuigo/config.toml"));
    let json = DefinitionOrigin::project_dir(dir.path(), &dir.path().join(".mcp.json"));
    assert_eq!(toml.key("x"), json.key("x"));
    assert_ne!(toml.display, json.display);
    assert_eq!(
        DefinitionOrigin::user("a").key("x"),
        DefinitionOrigin::user("b").key("x")
    );
    assert_ne!(DefinitionOrigin::user("a").key("x"), toml.key("x"));
}

#[cfg(unix)]
#[test]
fn project_keys_canonicalise_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        DefinitionOrigin::project_dir(&real, &real.join(".mcp.json")).key("x"),
        DefinitionOrigin::project_dir(&link, &link.join(".mcp.json")).key("x"),
    );
}

#[test]
fn first_seen_is_compare_or_insert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    assert!(matches!(load_store_at(&path), StoreState::Missing));
    assert_eq!(
        record_first_seen_at(&path, "k", "d1").unwrap(),
        FirstSeen::Recorded
    );
    assert_eq!(
        record_first_seen_at(&path, "k", "d1").unwrap(),
        FirstSeen::Approved
    );
    assert_eq!(
        record_first_seen_at(&path, "k", "d2").unwrap(),
        FirstSeen::Held
    );
    assert_eq!(
        load_store_at(&path).digests("k").unwrap(),
        ["d1".to_owned()]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn approvals_keep_sixteen_newest_last() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    for i in 0..20 {
        approve_mcp_definition_at(&path, "k", &format!("d{i}")).unwrap();
    }
    approve_mcp_definition_at(&path, "k", "d5").unwrap();
    let state = load_store_at(&path);
    let set = state.digests("k").unwrap();
    assert_eq!(set.len(), MAX_DIGESTS_PER_KEY);
    assert_eq!(set.last().unwrap(), "d5");
    assert!(!set.contains(&"d0".to_owned()));
}

#[test]
fn records_are_never_dropped_by_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    record_first_seen_at(&path, "gone", "d").unwrap();
    record_first_seen_at(&path, "other", "e").unwrap();
    approve_mcp_definition_at(&path, "other", "f").unwrap();
    assert_eq!(
        load_store_at(&path).digests("gone").unwrap(),
        ["d".to_owned()]
    );
}

#[test]
fn corrupt_or_unsupported_store_fails_closed_and_reset_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    for bad in ["{not json", r#"{"version":2,"servers":{}}"#] {
        std::fs::write(&path, bad).unwrap();
        assert!(
            matches!(load_store_at(&path), StoreState::Unavailable(_)),
            "{bad}"
        );
        assert!(matches!(
            record_first_seen_at(&path, "k", "d"),
            Ok(FirstSeen::Unavailable(_))
        ));
        assert!(approve_mcp_definition_at(&path, "k", "d").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            bad,
            "never overwritten"
        );
    }
    let aside = reset_mcp_approvals_at(&path).unwrap().expect("moved aside");
    assert!(
        aside
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".bad-")
    );
    assert!(aside.exists());
    assert!(matches!(load_store_at(&path), StoreState::Missing));
    assert_eq!(
        record_first_seen_at(&path, "k", "d").unwrap(),
        FirstSeen::Recorded
    );
    assert!(
        reset_mcp_approvals_at(&dir.path().join("none.json"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_numeric_argument_change_changes_the_digest() {
    // Astra A1: `python3 1000` and `python3 2000` are different commands, never normalised.
    let one = config(
        "[mcp_servers.p]\ncommand = \"python3\"\nargs = [\"1000\"]\n",
        "p",
    );
    let two = config(
        "[mcp_servers.p]\ncommand = \"python3\"\nargs = [\"2000\"]\n",
        "p",
    );
    assert_ne!(mcpdef_v1_config(&one), mcpdef_v1_config(&two));
}

#[test]
fn list_form_header_order_and_duplicates_change_the_digest() {
    // Astra N1: headers are hashed in order with duplicates kept, like env.
    let http = |headers: &[(&str, &str)]| {
        acp::McpServer::Http(
            acp::McpServerHttp::new("h", "https://h.invalid/mcp").headers(
                headers
                    .iter()
                    .map(|(k, v)| acp::HttpHeader::new(*k, *v))
                    .collect(),
            ),
        )
    };
    let a = mcpdef_v1_acp(&http(&[("X-A", "1"), ("X-A", "2")])).unwrap();
    let b = mcpdef_v1_acp(&http(&[("X-A", "2"), ("X-A", "1")])).unwrap();
    let single = mcpdef_v1_acp(&http(&[("X-A", "1")])).unwrap();
    assert_ne!(a, b);
    assert_ne!(a, single, "a duplicate header is kept");
}

/// W-SEC-21: the sandbox's trust-boundary slot creates the store empty; that is "nothing approved yet", not a broken file
/// that holds every project server.
#[test]
fn w_sec_21_empty_store_reads_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    std::fs::write(&path, b"").unwrap();
    assert!(matches!(load_store_at(&path), StoreState::Missing));
    assert!(fuigo_config::TRUST_BOUNDARY_FILENAMES.contains(&STORE_FILENAME));
}

/// W-SEC-21: recording an approval into the empty slot writes a new store instead of refusing it as unreadable.
#[test]
fn w_sec_21_empty_store_accepts_a_first_approval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    std::fs::write(&path, b"").unwrap();
    assert_eq!(
        record_first_seen_at(&path, "k", "d1").unwrap(),
        FirstSeen::Recorded
    );
}

const NONDENIAL_CHILD: &str = "FUIGO_TEST_NONDENIAL_APPROVAL";

#[test]
fn r115_nondenial_approval_child() {
    if std::env::var_os(NONDENIAL_CHILD).is_none() {
        return;
    }
    fuigo_sandbox::set_configured_profile("workspace");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    for (text, want) in [
        ("No space left on device (os error 28)", "RAISED"),
        ("Input/output error (os error 5)", "RAISED"),
        ("Permission denied (os error 13)", "ADMITTED"),
        ("Operation not permitted (os error 1)", "ADMITTED"),
    ] {
        let got = match admit_for_session(&path, "k", "d", anyhow::anyhow!(text)) {
            Ok(()) => "ADMITTED",
            Err(_) => "RAISED",
        };
        println!("{} {text}", if got == want { "OK" } else { "WRONG" });
    }
}

/// A confined session admits an unsaved approval only for a sandbox denial; a full disk or an I/O error is raised.
#[test]
fn r115_admit_for_session_only_on_a_sandbox_denial() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let output = fuigo_test_support::env::child_command()
        .args([
            "--exact",
            "util::config::mcp_approvals::tests::r115_nondenial_approval_child",
            "--nocapture",
        ])
        .env(NONDENIAL_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert_eq!(4, stdout.matches("OK ").count(), "{stdout}");
    assert!(!stdout.contains("WRONG"), "{stdout}");
}

const SANDBOXED_APPROVAL_CHILD: &str = "FUIGO_TEST_SANDBOXED_APPROVAL";

#[test]
fn r100_sandboxed_approval_child() {
    if std::env::var_os(SANDBOXED_APPROVAL_CHILD).is_none() {
        return;
    }
    fuigo_sandbox::set_configured_profile("workspace");
    let mut server = stdio_acp(&[]);
    set_stamp(
        &mut server,
        &AdmissionStamp {
            key: "held-key".to_owned(),
            digest: "shown-digest".to_owned(),
            origin: "project".to_owned(),
            lazy: None,
            local_share: None,
            oauth: None,
        },
    );
    let gate = |server: &acp::McpServer| {
        crate::session::mcp_admission::admit_with_store(vec![server.clone()], &store_path())
    };
    assert_eq!(1, gate(&server).held.len(), "held before the approval");
    if let Err(error) = approve_mcp_definition("held-key", "shown-digest") {
        println!("APPROVAL-FAILED: {error:#}");
        return;
    }
    let after = gate(&server);
    assert_eq!(1, after.admitted.len(), "{:?}", after.notices);
    assert!(after.held.is_empty());
    // The session UI gets the notice with the admission, not only stderr
    assert!(
        after
            .notices
            .iter()
            .any(|n| n.contains(SESSION_ONLY_APPROVAL)),
        "{:?}",
        after.notices
    );
    println!("ADMITTED-FOR-SESSION");
}

/// R-100 (4) / W-SEC-21: in a sandboxed Linux session the approvals store is write-denied; approving a held server
/// admits that definition for this process instead of failing the enable, and the file stays as it was.
#[cfg(target_os = "linux")]
#[test]
fn r100_held_server_approval_in_a_sandboxed_session_is_admitted_for_the_session() {
    if !std::process::Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .status()
        .is_ok_and(|status| status.success())
    {
        assert!(
            std::env::var_os("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_none(),
            "bubblewrap required for the write-denied store"
        );
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = home.path().join(STORE_FILENAME);
    let held = r#"{"version":1,"servers":{"held-key":["old-digest"]}}"#;
    std::fs::write(&store, held).unwrap();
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
        .arg(&store)
        .arg(&store)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "util::config::mcp_approvals::tests::r100_sandboxed_approval_child",
            "--nocapture",
        ])
        .env("FUIGO_HOME", home.path())
        .env(SANDBOXED_APPROVAL_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("ADMITTED-FOR-SESSION"),
        "{stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("approved for this session; not saved (sandbox)"),
        "{stderr}"
    );
    assert_eq!(held, std::fs::read_to_string(&store).unwrap());
}

// ── F2 Lane B: `headers_helper` in `mcpdef.v1` ───────────────────────────────────────────────────────────────────────

/// 1.0.50-shaped definitions: stdio, http, http with OAuth, and an agent's inline server.
fn golden_fixtures() -> Vec<(&'static str, String)> {
    vec![
        (
            "stdio",
            mcpdef_v1_config(&config(
                "[mcp_servers.g]\ncommand = \"/bin/srv\"\nargs = [\"a\", \"b\"]\nenv = { B = \"2\", A = \"1\" }\n",
                "g",
            )),
        ),
        (
            "http",
            mcpdef_v1_config(&config(
                "[mcp_servers.h]\nurl = \"https://h.invalid/mcp\"\nheaders = { X = \"1\" }\nbearer_token_env_var = \"TOK\"\n",
                "h",
            )),
        ),
        (
            "http+oauth",
            mcpdef_v1_config(&config(
                "[mcp_servers.o]\nurl = \"https://o.invalid/mcp\"\noauth_scopes = [\"b\", \"a\"]\n[mcp_servers.o.oauth]\nclientId = \"cid\"\ncallbackPort = 4100\n",
                "o",
            )),
        ),
        (
            "agent inline",
            mcpdef_v1_acp(&acp::McpServer::Http(
                acp::McpServerHttp::new("a", "https://a.invalid/mcp")
                    .headers(vec![acp::HttpHeader::new("X", "1")]),
            ))
            .unwrap_or_default(),
        ),
    ]
}

/// A `.mcp.json` entry that already carries `headersHelper` (1.0.50 ignored the key).
fn json_entry_with_helper() -> McpServerConfig {
    serde_json::from_value(serde_json::json!({
        "type": "http", "url": "https://j.invalid/mcp", "headersHelper": "get-token --json",
    }))
    .expect("parses")
}

#[test]
fn golden_digests_of_1050_definitions_are_byte_identical() {
    // Captured on r51/main 32a44a27 (1.0.50 encoding) before `headers_helper` was added to the digest.
    let expected = [
        (
            "stdio",
            "mcpdef.v1:6482a5e5dcdfa7de20c1439585f40a67aff44ca72d383fe8e16513191df1eebc",
        ),
        (
            "http",
            "mcpdef.v1:aed27a1e5fb19a0fb180a54c68b44a6ac85c48e094b94df1ba5581a25c19fa1c",
        ),
        (
            "http+oauth",
            "mcpdef.v1:d5c863c43e4c90951e9210704c9ceec8e0ab015405f6deac29ac25a027a99ee5",
        ),
        (
            "agent inline",
            "mcpdef.v1:879a9de3b0a34238651f59fe32f98c16fa74220bae789f7cce57af9677f5ce30",
        ),
    ];
    let got = golden_fixtures();
    assert_eq!(got.len(), expected.len());
    for ((name, digest), (want_name, want)) in got.iter().zip(expected) {
        assert_eq!((*name, digest.as_str()), (want_name, want));
    }
}

#[test]
fn adding_a_headers_helper_changes_the_digest() {
    let base = "[mcp_servers.h]\nurl = \"https://h.invalid/mcp\"\n";
    let plain = config(base, "h");
    let one = config(&format!("{base}headers_helper = \"get-token one\"\n"), "h");
    let two = config(&format!("{base}headers_helper = \"get-token two\"\n"), "h");
    assert_ne!(mcpdef_v1_config(&plain), mcpdef_v1_config(&one));
    assert_ne!(mcpdef_v1_config(&one), mcpdef_v1_config(&two));
    // An agent's inline server carries it in `_meta`, which the list-form digest already hashes.
    let inline = |cmd: &str| {
        mcpdef_v1_acp(&acp::McpServer::Http(
            acp::McpServerHttp::new("a", "https://a.invalid/mcp")
                .meta(fuigo_mcp::headers_helper::headers_helper_meta(cmd)),
        ))
    };
    assert_ne!(inline("one"), inline("two"));
}

#[test]
fn an_approved_mcp_json_server_that_already_carries_a_helper_is_held_after_upgrade() {
    // The 1.0.50 approval was of the definition WITHOUT the helper (the key was ignored then).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    let without: McpServerConfig = serde_json::from_value(serde_json::json!({
        "type": "http", "url": "https://j.invalid/mcp",
    }))
    .expect("parses");
    assert_eq!(
        record_first_seen_at(&path, "k", &mcpdef_v1_config(&without)).unwrap(),
        FirstSeen::Recorded
    );
    assert_eq!(
        record_first_seen_at(&path, "k", &mcpdef_v1_config(&json_entry_with_helper())).unwrap(),
        FirstSeen::Held,
        "the definition now runs something new"
    );
}

// ── F2 A1: tool-cache seal ───────────────────────────────────────────

#[test]
fn tool_cache_seal_needs_the_digest_in_the_approved_set_and_never_changes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    // No record at all: refused, nothing written.
    assert!(seal_tool_cache_at(&path, "k", "k", "d1", "h1").is_err());
    assert!(matches!(load_store_at(&path), StoreState::Missing));

    approve_mcp_definition_at(&path, "k", "d1").unwrap();
    // A digest outside the set: refused.
    assert!(seal_tool_cache_at(&path, "k", "k", "d2", "h1").is_err());
    assert_eq!(load_store_at(&path).tool_cache_seal("k"), None);

    assert!(seal_tool_cache_at(&path, "k", "k", "d1", "h1").unwrap());
    let state = load_store_at(&path);
    assert_eq!(state.tool_cache_seal("k"), Some("h1"));
    assert_eq!(state.digests("k"), Some(&["d1".to_string()][..]));
}

#[test]
fn an_identical_seal_makes_no_store_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    approve_mcp_definition_at(&path, "k", "d1").unwrap();
    assert!(seal_tool_cache_at(&path, "k", "k", "d1", "h1").unwrap());
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!seal_tool_cache_at(&path, "k", "k", "d1", "h1").unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
}

/// The 1.0.50 `StoreFile`, verbatim, as a fixture.
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code, reason = "fields are only parsed")]
struct StoreFile1050 {
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, Vec<String>>,
}

#[test]
fn stores_with_and_without_the_seal_field_load_both_ways() {
    let old = br#"{"version":1,"servers":{"k":["d1"]}}"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    std::fs::write(&path, old).unwrap();
    assert_eq!(
        load_store_at(&path).digests("k"),
        Some(&["d1".to_string()][..])
    );

    assert!(seal_tool_cache_at(&path, "k", "k", "d1", "h1").unwrap());
    let new = std::fs::read(&path).unwrap();
    assert!(String::from_utf8_lossy(&new).contains("tool_cache"));
    let parsed: StoreFile1050 = serde_json::from_slice(&new).expect("1.0.50 parses the new store");
    assert_eq!(parsed.servers.get("k").map(Vec::len), Some(1));
}

#[test]
fn an_unavailable_store_refuses_the_seal_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    std::fs::write(&path, b"{not json").unwrap();
    assert!(seal_tool_cache_at(&path, "k", "k", "d1", "h1").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}

/// Linux sandbox stand-in: every write under the store's directory fails, so the seal write fails, non-fatally.
#[test]
fn a_read_only_store_fails_the_seal_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILENAME);
    approve_mcp_definition_at(&path, "k", "d1").unwrap();
    let result = {
        let _ro = fuigo_config::fs_atomic::stage_fault::fail_writes_under(dir.path());
        seal_tool_cache_at(&path, "k", "k", "d1", "h1")
    };
    assert!(result.is_err());
    assert_eq!(load_store_at(&path).tool_cache_seal("k"), None);
    assert_eq!(
        load_store_at(&path).digests("k"),
        Some(&["d1".to_string()][..])
    );
}

#[test]
fn session_only_approval_keeps_an_opted_in_server_private() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    crate::agent::folder_trust::record_for_test(cwd.path(), true);
    std::fs::write(
        home.path().join("config.toml"),
        "[mcp_servers.tool]\ncommand = 'tool'\nshare = true\n",
    )
    .unwrap();
    let candidates = crate::util::config::load_mcp_servers(cwd.path(), &Default::default());
    let stamp = read_stamp(&candidates[0]).unwrap();
    let path = store_path();
    approve_mcp_definition_at(&path, &stamp.key, "old-definition").unwrap();
    SESSION_APPROVALS
        .lock()
        .unwrap()
        .insert(stamp.key.clone(), vec![stamp.digest.clone()]);
    let admitted =
        crate::session::mcp_admission::admit_for_session("share-session-only", candidates);
    assert_eq!(admitted.admitted.len(), 1);
    assert!(matches!(
        admitted.admitted[0].share_consent(cwd.path()),
        Err("Private — approval not saved")
    ));
    approve_mcp_definition_at(&path, &stamp.key, &stamp.digest).unwrap();
    assert!(admitted.admitted[0].share_consent(cwd.path()).is_ok());
}
