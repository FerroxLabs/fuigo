use super::*;

const ALLOWED: &str = "open read snapshot click fill type press check uncheck select scroll wait_ms \
    wait_for_selector wait_for_text wait_for_load screenshot get_text get_url get_title close back \
    forward reload tab_new tab_list tab_switch tab_close";

#[test]
fn only_known_names_and_arguments_survive_discovery() {
    assert_eq!(ALLOWED.split_whitespace().count(), 27);
    let field = json!({"type":"string","description":"Declare what happens"});
    for suffix in ALLOWED.split_whitespace().chain([
        "eval", "flow_run", "upload", "download", "session", "future",
    ]) {
        let name = format!("agent_browser_{suffix}");
        let tool = expose(
            json!({
                "name":name, "description":"Driver description",
                "inputSchema":{"type":"object","properties":{
                    "session":{}, "namespace":{}, "restore":{}, "capture":{}, "extraArgs":{},
                    "profile":{}, "path":{}, "screenshotDir":{}, "all":{}, "future":{}
                }}
            }),
            &field,
        );
        if ALLOWED.split_whitespace().any(|s| s == suffix) {
            let tool = tool.unwrap();
            assert_eq!(tool["name"], name);
            assert_eq!(tool["description"], "Driver description");
            let (props, required) = if can_act(&name) {
                (json!({"consequence":field}), json!(["consequence"]))
            } else {
                (json!({}), Value::Null)
            };
            assert_eq!(tool["inputSchema"]["properties"], props);
            assert_eq!(tool["inputSchema"]["required"], required);
        } else {
            assert!(tool.is_none());
        }
    }
}

#[cfg(windows)]
mod job {
    use super::*;

    #[test]
    fn blocked_driver() {
        if std::env::var_os("SCREEN_TEST_BLOCK").is_some() {
            std::thread::sleep(Duration::from_secs(20));
        }
    }

    fn driver() -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "web::tests::job::blocked_driver"])
            .env("SCREEN_TEST_BLOCK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn losing_the_job_owner_ends_the_assigned_drivers() {
        let mut daemon = driver();
        let mut mcp = driver();
        let job = Children::track([&daemon, &mcp]).unwrap();
        assert!(!job.sweep(false).await.unwrap());
        drop(job);
        let (a, b) = timeout(GRACE * 3, async { tokio::join!(daemon.wait(), mcp.wait()) })
            .await
            .unwrap();
        // Ending before the 20 s sleep is the proof: Windows reports exit code 0 for a process ended by closing its job
        a.unwrap();
        b.unwrap();
    }

    #[tokio::test]
    async fn stop_before_the_port_exists_drains_only_its_job() {
        let daemon = driver();
        let mcp = driver();
        let mut other = driver();
        let children = Children::track([&daemon, &mcp]).unwrap();
        let mut session = Session {
            dir: tempfile::tempdir().unwrap(),
            daemon,
            mcp,
            children,
        };
        timeout(GRACE * 4, session.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(session.daemon.try_wait().unwrap().is_some());
        assert!(session.mcp.try_wait().unwrap().is_some());
        assert!(session.children.sweep(false).await.unwrap());
        assert!(other.try_wait().unwrap().is_none());
        other.kill().await.unwrap();
    }
}

#[cfg(unix)]
mod process {
    use std::fs;
    use std::path::PathBuf;

    use nix::errno::Errno;

    use super::*;

    const PROGRAM: &str = include_str!("fixture.py");

    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let driver = dir.path().join("driver");
            crate::write_program(&driver, PROGRAM);
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        async fn start(&self, mode: &str, stop: CancellationToken) -> Result<Web> {
            Web::start(
                &self.path("driver"),
                &self.path(mode),
                json!({"type":"string"}),
                stop,
            )
            .await
        }

        async fn wait(&self, name: &str) {
            timeout(GRACE * 5, async {
                while !self.path(name).exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        fn pid(&self, name: &str) -> u32 {
            fs::read_to_string(self.path(name))
                .unwrap()
                .parse()
                .unwrap()
        }

        fn gone(&self, name: &str) {
            assert_eq!(
                getsid(Some(Pid::from_raw(self.pid(name) as i32))),
                Err(Errno::ESRCH)
            );
        }
    }

    async fn unexpected(_: String) -> Result<()> {
        panic!("permission after stop")
    }

    async fn yes(_: String) -> Result<()> {
        Ok(())
    }

    fn plain() -> Value {
        json!({"consequence":"none"})
    }

    #[tokio::test]
    async fn permissions_and_tool_boundaries_apply_before_dispatch() {
        let f = Fixture::new();
        let web = f.start("policy", CancellationToken::new()).await.unwrap();
        assert_eq!(web.tools().len(), 10);
        assert_eq!(
            web.tools()[1]["inputSchema"]["required"],
            json!(["selector"])
        );
        for (tool, args) in [
            ("new_tool", plain()),
            ("eval", plain()),
            ("future", plain()),
            ("open", json!({})),
            ("open", json!({"consequence":" "})),
            ("open", json!({"consequence":false})),
            (
                "open",
                json!({"consequence":"none","url":"data:text/html,test"}),
            ),
            (
                "open",
                json!({"consequence":"none","url":"javascript:void(0)"}),
            ),
            (
                "tab_new",
                json!({"consequence":"none","url":"javascript:1"}),
            ),
            ("read", json!({"consequence":"none","url":"file:///page"})),
            ("read", json!({"consequence":"none","url":"--raw"})),
            ("tab_switch", json!({"consequence":"none","tab":"close"})),
            ("tab_switch", json!({"consequence":"none","tab":"new"})),
            (
                "wait_for_selector",
                json!({"consequence":"none","selector":"--download"}),
            ),
            (
                "wait_for_selector",
                json!({"consequence":"none","selector":"--fn"}),
            ),
            ("close", json!({"consequence":"none","all":true})),
            ("screenshot", json!({"consequence":"none","path":"out.png"})),
            (
                "screenshot",
                json!({"consequence":"none","screenshotDir":"elsewhere"}),
            ),
        ] {
            assert!(
                web.call(&format!("agent_browser_{tool}"), args, yes)
                    .await
                    .is_err()
            );
        }
        for key in [
            "capture",
            "session",
            "namespace",
            "extraArgs",
            "restore",
            "profile",
            "future",
        ] {
            let mut args = plain();
            args[key] = json!(true);
            assert!(web.call("agent_browser_open", args, yes).await.is_err());
        }
        let no = web
            .call(
                "agent_browser_open",
                json!({"consequence":"send"}),
                |words| async move {
                    assert_eq!(words, "send");
                    bail!("No")
                },
            )
            .await;
        assert_eq!(no.unwrap_err().to_string(), "No");
        assert!(!f.path("policy.called").exists());
        let reply = web
            .call(
                "agent_browser_fill",
                json!({"selector":"@e1","text":"--session","consequence":"none"}),
                |words| async move {
                    assert_eq!(words, "none");
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(
            reply["arguments"],
            json!({"selector":"@e1","text":"--session"})
        );
        assert_eq!(reply["content"][0]["text"], "untouched");
        let shot = web
            .call(
                "agent_browser_screenshot",
                json!({"selector":"../out.png","consequence":"none"}),
                yes,
            )
            .await
            .unwrap();
        assert_eq!(shot["arguments"]["path"], "./capture.png");
        let key = web
            .call(
                "agent_browser_press",
                json!({"key":"-","consequence":"none"}),
                yes,
            )
            .await
            .unwrap();
        assert_eq!(key["arguments"]["key"], "-");
        web.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_urls_and_driver_timeouts_reach_the_driver() {
        let f = Fixture::new();
        let web = f.start("local", CancellationToken::new()).await.unwrap();
        for (tool, url, expected) in [
            ("open", "localhost:3000/Page", "localhost:3000/Page"),
            ("read", "127.0.0.1:8080", "127.0.0.1:8080"),
            ("tab_new", "[::1]:8000/Page", "https://[::1]:8000/Page"),
            ("tab_new", "http://localhost:3000", "http://localhost:3000"),
        ] {
            let args = json!({"url":url,"timeoutMs":150000,"consequence":"none"});
            let reply = web
                .call(&format!("agent_browser_{tool}"), args, yes)
                .await
                .unwrap();
            assert_eq!(
                reply["arguments"],
                json!({"url":expected,"timeoutMs":150000})
            );
        }
        web.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_edit_finishes_before_the_next_request() {
        let f = Fixture::new();
        let web = f
            .start("pending_fill", CancellationToken::new())
            .await
            .unwrap();
        let args = json!({"selector":"@e1","text":"draft","consequence":"none"});
        tokio::select! {
            _ = f.wait("pending_fill.waiting") => (),
            _ = web.call("agent_browser_fill", args, yes) => panic!("edit returned early"),
        }
        let next = web.call("agent_browser_get_url", plain(), yes);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("read overtook the edit"),
            _ = tokio::task::yield_now() => (),
        }
        fs::write(f.path("pending_fill.resume"), "").unwrap();
        let reply = timeout(GRACE * 5, next).await.unwrap().unwrap();
        assert_eq!(reply["draft"], "draft");
        assert_eq!(reply["arguments"], json!({}));
        assert!(!f.path("pending_fill.close").exists());
        web.close().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_the_address_read_keeps_the_unsent_draft() {
        let f = Fixture::new();
        let web = f
            .start("pending_url", CancellationToken::new())
            .await
            .unwrap();
        let args = json!({"selector":"@e1","text":"draft"});
        let before = web.call("agent_browser_fill", args, yes).await.unwrap();
        let send = web.call(
            "agent_browser_press",
            json!({"consequence":"Send"}),
            |_| async {
                web.call("agent_browser_get_url", plain(), yes).await?;
                Ok(())
            },
        );
        tokio::select! {
            _ = f.wait("pending_url.waiting") => (),
            _ = send => panic!("address returned early"),
        }
        fs::write(f.path("pending_url.resume"), "").unwrap();
        let after = web
            .call("agent_browser_get_url", plain(), yes)
            .await
            .unwrap();
        assert_eq!(after["profile"], before["profile"]);
        assert_eq!(after["draft"], "draft");
        assert!(!f.path("pending_url.pressed").exists());
        web.close().await.unwrap();
    }

    #[tokio::test]
    async fn sessions_are_private_and_closing_one_leaves_the_other_usable() {
        let f = Fixture::new();
        let a = f.start("first", CancellationToken::new()).await.unwrap();
        let b = f.start("second", CancellationToken::new()).await.unwrap();
        let first = a.call("agent_browser_get_url", plain(), yes).await.unwrap();
        a.call("agent_browser_close", plain(), yes).await.unwrap();
        a.close().await.unwrap();
        f.gone("first.browser");
        let second = b.call("agent_browser_get_url", plain(), yes).await.unwrap();
        assert_ne!(first["session"], second["session"]);
        assert_ne!(first["profile"], second["profile"]);
        assert!(
            !Path::new(first["profile"].as_str().unwrap())
                .parent()
                .unwrap()
                .exists()
        );
        b.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_foreign_control_endpoint_never_receives_close() {
        let f = Fixture::new();
        assert!(f.start("foreign", CancellationToken::new()).await.is_err());
        assert!(f.path("foreign.disconnected").exists());
        assert!(!f.path("foreign.unexpected").exists());
        f.gone("foreign.daemon");
        f.gone("foreign.server");
    }

    #[tokio::test]
    async fn stop_during_startup_reaps_the_driver() {
        let f = Fixture::new();
        let other = f.start("other", CancellationToken::new()).await.unwrap();
        let stop = CancellationToken::new();
        let (result, ()) = tokio::join!(f.start("starting", stop.clone()), async {
            f.wait("starting.daemon").await;
            f.wait("starting.server").await;
            stop.cancel();
        });
        assert!(result.is_err());
        f.gone("starting.daemon");
        f.gone("starting.server");
        assert!(!Path::new(&fs::read_to_string(f.path("starting.root")).unwrap()).exists());
        other
            .call("agent_browser_get_url", plain(), yes)
            .await
            .unwrap();
        other.close().await.unwrap();
    }

    #[tokio::test]
    async fn repeated_stop_during_browser_launch_reaps_both_trees_without_devtools() {
        let f = Fixture::new();
        let web = f
            .start("launching", CancellationToken::new())
            .await
            .unwrap();
        let (call, ()) = timeout(GRACE * 6, async {
            tokio::join!(web.call("agent_browser_open", plain(), yes), async {
                f.wait("launching.browser").await;
                f.wait("launching.cli").await;
                web.stop();
                web.stop();
                let (first, second) = tokio::join!(web.close(), web.close());
                first.and(second).unwrap();
            })
        })
        .await
        .unwrap();
        assert!(call.is_err());
        assert!(f.path("launching.close").exists());
        for name in [
            "launching.daemon",
            "launching.browser",
            "launching.server",
            "launching.cli",
        ] {
            f.gone(name);
        }
        assert!(!Path::new(&fs::read_to_string(f.path("launching.root")).unwrap()).exists());
    }

    #[tokio::test]
    async fn reused_candidate_pid_is_checked_again_before_signalling() {
        let f = Fixture::new();
        let a = f.start("first", CancellationToken::new()).await.unwrap();
        let b = f.start("second", CancellationToken::new()).await.unwrap();
        let children = Children([f.pid("first.daemon"), f.pid("first.server")]);
        f.wait("second.browser").await;
        // Simulate a candidate from the scan now belonging to the other session.
        let reused = Pid::from_raw(f.pid("second.browser") as i32);
        children.terminate(reused).unwrap();
        a.close().await.unwrap();
        assert_eq!(
            getsid(Some(reused)).unwrap().as_raw(),
            f.pid("second.daemon") as i32
        );
        b.call("agent_browser_get_url", plain(), yes).await.unwrap();
        b.close().await.unwrap();
    }

    #[tokio::test]
    async fn stop_bypasses_a_hung_page_and_refuses_new_work() {
        let f = Fixture::new();
        let web = f.start("hanging", CancellationToken::new()).await.unwrap();
        let (result, ()) = timeout(GRACE * 6, async {
            tokio::join!(web.call("agent_browser_open", plain(), yes), async {
                f.wait("hanging.called").await;
                web.stop();
                assert!(
                    web.call("agent_browser_get_url", plain(), unexpected)
                        .await
                        .is_err()
                );
                web.close().await.unwrap();
            })
        })
        .await
        .unwrap();
        assert!(result.is_err());
        for name in ["hanging.daemon", "hanging.browser", "hanging.server"] {
            f.gone(name);
        }
    }

    #[tokio::test]
    async fn stop_cancels_pending_permission_without_dispatch() {
        let f = Fixture::new();
        let web = f.start("waiting", CancellationToken::new()).await.unwrap();
        let (ready, waiting) = oneshot::channel();
        let call = web.call("agent_browser_open", plain(), |_| async move {
            ready.send(()).unwrap();
            std::future::pending::<Result<()>>().await
        });
        let (result, ()) = timeout(GRACE * 2, async {
            tokio::join!(call, async {
                waiting.await.unwrap();
                web.stop()
            })
        })
        .await
        .unwrap();
        assert!(result.is_err());
        web.close().await.unwrap();
        assert!(!f.path("waiting.called").exists());
    }

    #[tokio::test]
    async fn idle_daemon_exit_is_visible_before_the_heartbeat_or_another_call() {
        let f = Fixture::new();
        let task = CancellationToken::new();
        let web = f.start("idle_exit", task.clone()).await.unwrap();
        assert!(web.alive());
        fs::write(f.path("idle_exit.exit"), "").unwrap();
        timeout(GRACE * 3, async {
            while web.alive() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            web.call("agent_browser_open", plain(), unexpected)
                .await
                .is_err()
        );
        assert!(!f.path("idle_exit.called").exists());
        web.close().await.unwrap();
        let fresh = f.start("fresh", task).await.unwrap();
        fresh
            .call("agent_browser_open", plain(), yes)
            .await
            .unwrap();
        fresh.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_timeout_with_forced_exit_ends_only_the_browser() {
        let f = Fixture::new();
        let task = CancellationToken::new();
        let web = f.start("stuck", task.clone()).await.unwrap();
        let args = json!({"timeoutMs":1,"consequence":"none"});
        let error = web.call("agent_browser_fill", args, yes).await.unwrap_err();
        assert!(error.to_string().contains("uncertain"));
        assert!(!web.alive() && !task.is_cancelled());
        web.close().await.unwrap();
        f.gone("stuck.daemon");
        f.gone("stuck.server");
        f.gone("stuck.browser");
        let fresh = f.start("fresh", task).await.unwrap();
        fresh
            .call("agent_browser_open", plain(), yes)
            .await
            .unwrap();
        fresh.close().await.unwrap();
    }

    #[tokio::test]
    async fn closing_is_bounded_and_ends_leftovers() {
        let f = Fixture::new();
        let web = f.start("stuck", CancellationToken::new()).await.unwrap();
        // A forced exit leaves nothing running, so it is no reason for a warning.
        timeout(GRACE * 6, web.close()).await.unwrap().unwrap();
        assert!(f.path("stuck.close").exists());
        f.gone("stuck.daemon");
        f.gone("stuck.browser");
        let web = f.start("leftover", CancellationToken::new()).await.unwrap();
        web.close().await.unwrap();
        f.gone("leftover.browser");
    }
}
