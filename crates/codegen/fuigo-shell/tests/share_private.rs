//! Private stdio launch witness recorded before the sharing transport changes.
//! The recorded hashes are Linux bytes (Python build, environment, paths), so the witness runs on Linux only.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fuigo_config_types::McpServerConfig;
use fuigo_mcp::servers::{McpSpawnCtx, McpState, OauthInteractivity, start_mcp_server};
use fuigo_mcp::tool_cache::{self, TOOL_CACHE_VERSION, Tool, ToolCacheEntry, sha256_hex};
use fuigo_session_events::EventWriter;
use fuigo_tty_utils::ProcessScope;
use serde_json::Value;

const SERVER: &str = "private-baseline";
const SESSION: &str = "synthetic-private-session";
const ENV_VALUE: &str = "synthetic-env-value";

async fn launch(
    root: &Path,
    flag: &str,
    cached: Option<Vec<Tool>>,
    kill: bool,
) -> (Vec<Tool>, Vec<u8>) {
    let script = root.join("fixture.py");
    let trace = root.join("trace.jsonl");
    let _ = std::fs::remove_file(&trace);
    let command = format!(
        "command = '/usr/bin/python3'\nargs = ['-I', '-S', '{}', '{}', '', 'two words']\n{flag}\n[env]\nFUIGO_PRIVATE_WITNESS = '{ENV_VALUE}'\n",
        script.display(),
        root.display()
    );
    let config: McpServerConfig = toml::from_str(&command).expect("fixture config");
    let server = config.to_acp_mcp_server(SERVER).expect("private stdio");
    let scope = ProcessScope::new();
    let events = EventWriter::noop();
    let state = Arc::new(tokio::sync::Mutex::new(McpState::new(vec![server.clone()])));
    let mut ctx = McpSpawnCtx::for_session(
        SESSION,
        &events,
        OauthInteractivity::NonInteractive,
        Some(&scope),
    );
    let deferred = cached.is_some();
    if let Some(tools) = cached {
        ctx = ctx.with_deferred(HashMap::from([(SERVER.into(), tools)]));
    }
    let client = start_mcp_server(server, None, None, None, &ctx)
        .await
        .expect("start");
    assert_eq!(client.is_deferred().await, deferred);
    if deferred {
        client
            .get_tool_registrations(state.clone())
            .await
            .expect("sealed tools");
        assert!(!trace.exists(), "listing a deferred server started it");
        client.ensure_initialized().await.expect("first use");
    }
    let (tools, _) = client
        .get_tools_and_registrations(state)
        .await
        .expect("live tools");
    client
        .call_tool("echo", serde_json::json!({}))
        .await
        .expect("call");
    let bytes = if kill {
        scope.kill_all();
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.is_healthy().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("private client observes the killed child");
        assert!(
            client
                .call_tool("echo", serde_json::json!({}))
                .await
                .is_err()
        );
        std::fs::read(&trace).expect("killed launch trace")
    } else {
        client
            .ensure_initialized()
            .await
            .expect("live client")
            .cancellation_token()
            .cancel();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let bytes = std::fs::read(&trace).expect("launch trace");
                if bytes.ends_with(b"{\"event\": \"eof\"}\n") {
                    break bytes;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child must see EOF before restart")
    };

    let rows: Vec<Value> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("fixture row"))
        .collect();
    let start = rows.first().expect("start event");
    let cwd = std::env::current_dir().expect("cwd");
    assert!(
        start["cwd"] == sha256_hex(cwd.as_os_str().as_bytes()),
        "private cwd changed"
    );
    assert!(
        start["argv"]
            == serde_json::json!([
                sha256_hex(b"/usr/bin/python3"),
                sha256_hex(b"-I"),
                sha256_hex(b"-S"),
                sha256_hex(script.as_os_str().as_bytes()),
                sha256_hex(root.as_os_str().as_bytes()),
                sha256_hex(b""),
                sha256_hex(b"two words")
            ]),
        "private argv changed"
    );
    for (name, value) in [
        ("FUIGO_SESSION_ID", SESSION),
        ("FUIGO_PRIVATE_WITNESS", ENV_VALUE),
    ] {
        let name: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
        assert!(
            start["env"][name] == sha256_hex(value.as_bytes()),
            "private env changed"
        );
    }
    assert!(rows.iter().any(|row| row["method"] == "initialize"));
    assert!(rows.iter().any(|row| row["method"] == "tools/list"));
    assert_eq!(
        rows.iter().filter(|row| row["event"] == "effect").count(),
        1
    );
    // The absolute paths vary by checkout. Their native bytes were verified above.
    let mut rows = rows;
    for name in ["TMPDIR", "HOME", "FUIGO_HOME"] {
        let encoded = name
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if let Some(value) = rows[0]["env"].get_mut(&encoded) {
            assert!(*value == sha256_hex(std::env::var_os(name).unwrap().as_bytes()));
            *value = Value::Null;
        }
    }
    rows[0]["cwd"] = Value::Null;
    rows[0]["argv"][3] = Value::Null;
    rows[0]["argv"][4] = Value::Null;
    (tools, serde_json::to_vec(&rows).expect("normalized trace"))
}

async fn witness(root: &Path, flag: &str) -> [Vec<u8>; 5] {
    let (tools, eager) = launch(root, flag, None, false).await;
    let entry = ToolCacheEntry {
        v: TOOL_CACHE_VERSION,
        digest: "synthetic-definition".into(),
        server: SERVER.into(),
        tools,
        instructions: None,
    };
    let (cache, seal) = tool_cache::encode(&entry).expect("encode cache");
    tool_cache::write_in(root, SERVER, &cache);
    let written = std::fs::read(tool_cache::entry_path_in(root, SERVER)).expect("cache write");
    let cached =
        tool_cache::load_in(root, SERVER, &entry.digest, Some(&seal)).expect("sealed cache load");
    let (_, deferred) = launch(root, flag, Some(cached.tools), false).await;
    let (_, killed) = launch(root, flag, None, true).await;
    let (_, restarted) = launch(root, flag, None, false).await;
    [eager, deferred, restarted, written, killed]
}

#[tokio::test]
async fn absent_and_false_have_the_same_private_launch_bytes() {
    if std::env::var_os("FUIGO_PRIVATE_CHILD").is_none() {
        let home = tempfile::tempdir().expect("private home");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env("FUIGO_PRIVATE_CHILD", "1")
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C")
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", home.path())
            .env("FUIGO_HOME", home.path().join(".fuigo"))
            .status()
            .expect("isolated witness");
        assert!(status.success());
        return;
    }
    let root = tempfile::tempdir().expect("fixture directory");
    std::fs::write(
        root.path().join("fixture.py"),
        include_str!("../../fuigo-mcp/tests/fixtures/share_stdio.py"),
    )
    .expect("write fixture");
    let absent = witness(root.path(), "").await;
    let fingerprint = absent.each_ref().map(|bytes| sha256_hex(bytes)).join("\n");
    // Recorded on 37a211b8e (before lane C) in eager, deferred, restart, cache and killed order, and re-pinned on
    // 4b810f607 when the fixture began masking the client version in every frame (it also rides in each request's
    // _meta), so the hashes no longer depend on the version. The hashes are of synthetic, normalized traces.
    assert!(
        fingerprint == include_str!("share_private.sha256").trim_end(),
        "private launch differs from the pre-pool fixture:\n{fingerprint}"
    );
    let disabled = witness(root.path(), "share = false").await;
    assert!(
        absent == disabled,
        "sharing off changed the private launch witness"
    );
    assert!(
        absent[0] == absent[2],
        "restart changed private launch bytes"
    );
}
