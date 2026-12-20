//! L-164: `fuigo mcp disable <name>` from another process stops the server inside a session that is already running,
//! and `fuigo mcp enable <name>` starts it again.
//!
//! Real path: the real binary over stdio with an open session, a user `config.toml` stdio server that records its
//! start and its end, and the real `fuigo mcp` command against the same `FUIGO_HOME`.
#![cfg(unix)]

use std::path::Path;
use std::time::{Duration, Instant};

use fuigo_test_support::acp_client::{AgentSpawnSpec, RawReply, RawStdioClient};
use fuigo_test_support::{MockInferenceServer, TestSandbox};
use serde_json::{Value, json};

const RPC: Duration = Duration::from_secs(60);

/// A minimal MCP stdio server: appends its pid to the marker file, then answers the handshake and an empty tool list.
const SERVER: &str = r#"import json, os, sys
with open(sys.argv[1], "a") as f:
    f.write("%d\n" % os.getpid())
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m.get("method") == "initialize":
        r = {"protocolVersion": m.get("params", {}).get("protocolVersion", "2024-11-05"),
             "capabilities": {"tools": {}}, "serverInfo": {"name": "l164", "version": "0"}}
    else:
        r = {"tools": []}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n")
    sys.stdout.flush()
"#;

/// Pids the server has run as, oldest first.
fn pids(marker: &Path) -> Vec<i32> {
    std::fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.parse().ok())
        .collect()
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn refuse(_: &Value) -> RawReply {
    RawReply::Refuse
}

/// Keep the agent's stdout drained until `done` holds, for at most `secs`.
async fn drain_until(client: &mut RawStdioClient, secs: u64, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        let _ = client
            .wait_for_message("drain", Duration::from_millis(250), |_| false, refuse)
            .await;
    }
    done()
}

fn fuigo_mcp(fuigo_home: &Path, workspace: &Path, action: &str) {
    let out = fuigo_test_support::env::clean_command(fuigo_test_support::env::fuigo_binary())
        .args(["mcp", action, "l164"])
        .current_dir(workspace)
        .env("FUIGO_HOME", fuigo_home)
        .env("HOME", fuigo_home)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("fuigo mcp");
    assert!(out.status.success(), "fuigo mcp {action}: {out:?}");
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create files in a test FUIGO_HOME; no product session writer runs there"
)]
#[tokio::test(flavor = "current_thread")]
async fn mcp_disable_from_another_process_stops_the_server_in_a_running_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let sandbox = TestSandbox::new();
            let fuigo_home = sandbox.fuigo_home().to_path_buf();
            let workspace = sandbox.workspace().to_path_buf();
            let script = fuigo_home.join("l164_mcp.py");
            let marker = fuigo_home.join("l164_marker.txt");
            std::fs::write(&script, SERVER).expect("server script");
            std::fs::write(
                fuigo_home.join("config.toml"),
                format!(
                    "[mcp_servers.l164]\ncommand = \"/usr/bin/python3\"\nargs = [\"{}\", \"{}\"]\n",
                    script.display(),
                    marker.display()
                ),
            )
            .expect("config.toml");

            let spec = AgentSpawnSpec {
                agent_args: &["--no-leader"],
                ..AgentSpawnSpec::default()
            };
            let mut client =
                RawStdioClient::spawn_with_spec(&server, &workspace, sandbox, &spec).await;
            for (id, method, params) in [
                (
                    "1",
                    "initialize",
                    json!({
                        "protocolVersion": 1,
                        "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                        "_meta": { "startupHints": { "nonInteractive": true, "skipGitStatus": true, "skipProjectLayout": true } }
                    }),
                ),
                ("2", "authenticate", json!({ "methodId": "fuigo.api_key" })),
                ("3", "session/new", json!({ "cwd": workspace, "mcpServers": [] })),
            ] {
                let reply = client.request(id, method, params, RPC, refuse).await;
                assert!(reply.get("result").is_some(), "{method}: {reply}");
            }
            assert!(
                drain_until(&mut client, 30, || !pids(&marker).is_empty()).await,
                "premise: the server starts with the session"
            );
            let first = pids(&marker)[0];
            assert!(alive(first));

            fuigo_mcp(&fuigo_home, &workspace, "disable");
            assert!(
                drain_until(&mut client, 20, || !alive(first)).await,
                "the running session must stop the disabled server; stderr:\n{}",
                client.stderr()
            );
            assert_eq!(pids(&marker), [first], "it is not started again");

            fuigo_mcp(&fuigo_home, &workspace, "enable");
            assert!(
                drain_until(&mut client, 30, || pids(&marker).len() == 2).await,
                "the running session must start the enabled server; stderr:\n{}",
                client.stderr()
            );
        })
        .await;
}
