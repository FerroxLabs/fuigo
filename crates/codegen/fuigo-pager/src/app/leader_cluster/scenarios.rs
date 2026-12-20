//! Scenario tests driving [`PagerLeaderCluster`] (the harness lives in `mod.rs`).
//! New multi-client scenarios land here so the harness and its consumers grow independently.

use super::*;

const T1: &str = "CLUSTER_SENTINEL_T1";
const T2: &str = "CLUSTER_SENTINEL_T2";

/// Two clients share one session: the driver's turn streams into the attached viewer live, and replay renders exactly once.
/// The driver and viewer roles flip for the next turn.
/// This is an in-process port of the `leader_two_clients_shared_session` PTY case.
#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn two_clients_share_session_and_stream_both_ways() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let mut cluster = PagerLeaderCluster::start().await;
        let mut a = cluster.client("cluster-a", false).await;

        cluster.server.set_response(format!("{T1} first turn."));
        let sid = a.new_session().await;
        a.run_turn("go", T1).await;

        // The viewer attaches and replays the transcript exactly once
        let mut b = cluster.client("cluster-b", false).await;
        b.load_session(&sid).await;
        b.pump_until("replay reaches viewer", move |app| {
            app.agents
                .values()
                .any(|agent| agent_message_text(agent).contains(T1))
        })
        .await;
        assert_eq!(
            occurrences(&agent_message_text(b.agent_for_session(&sid)), T1),
            1,
            "replayed turn must render exactly once in the viewer"
        );

        // Turn 2, driven from the driver, streams into the viewer live
        cluster.server.set_response(format!("{T2} second turn."));
        a.act(Action::SendPrompt("again".to_string()));
        pump_clients_until(&mut [&mut a, &mut b], "turn 2 fans out", |clients| {
            clients.iter().all(|c| {
                c.app
                    .agents
                    .values()
                    .any(|agent| agent_message_text(agent).contains(T2))
            })
        })
        .await;
        assert_eq!(
            occurrences(&agent_message_text(b.agent_for_session(&sid)), T2),
            1,
            "live turn must render exactly once in the viewer"
        );
        assert_eq!(
            occurrences(&agent_message_text(a.agent_for_session(&sid)), T2),
            1,
            "live turn must render exactly once in the driver"
        );

        a.sever();
        b.sever();
    });
}

/// N-client fan-out: one driver, three viewers.
/// Live turns broadcast to every subscriber exactly once.
/// Each viewer's attach replay is unicast; it never duplicates into the already-attached clients.
#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn n_client_fan_out_without_replay_duplication() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let mut cluster = PagerLeaderCluster::start().await;
        let mut driver = cluster.client("cluster-driver", false).await;

        cluster.server.set_response(format!("{T1} fan-out seed."));
        let sid = driver.new_session().await;
        driver.run_turn("go", T1).await;

        let mut viewers = Vec::new();
        for i in 0..3 {
            let mut viewer = cluster.client(&format!("cluster-viewer-{i}"), false).await;
            viewer.load_session(&sid).await;
            viewer
                .pump_until("viewer replay lands", move |app| {
                    app.agents
                        .values()
                        .any(|agent| agent_message_text(agent).contains(T1))
                })
                .await;
            assert_eq!(
                occurrences(&agent_message_text(viewer.agent_for_session(&sid)), T1),
                1,
                "viewer {i} must replay the transcript exactly once"
            );
            viewers.push(viewer);
        }
        // The driver must NOT have received any copy of the unicast replays.
        driver.pump_once();
        assert_eq!(
            occurrences(&agent_message_text(driver.agent_for_session(&sid)), T1),
            1,
            "attach replays must be unicast — never duplicated into the driver"
        );

        // A live turn reaches all four clients exactly once each.
        cluster.server.set_response(format!("{T2} fan-out live."));
        driver.act(Action::SendPrompt("again".to_string()));
        let mut all: Vec<&mut ClusterClient> = Vec::new();
        all.push(&mut driver);
        for viewer in viewers.iter_mut() {
            all.push(viewer);
        }
        pump_clients_until(&mut all, "live turn fans out to all", |clients| {
            clients.iter().all(|c| {
                c.app
                    .agents
                    .values()
                    .any(|agent| agent_message_text(agent).contains(T2))
            })
        })
        .await;
        for (i, client) in all.iter().enumerate() {
            assert_eq!(
                occurrences(&agent_message_text(client.agent_for_session(&sid)), T2),
                1,
                "client {i} must see the live turn exactly once"
            );
        }
        // Release the &mut borrows before consuming the clients.
        drop(all);

        for viewer in viewers {
            viewer.sever();
        }
        driver.sever();
    });
}

/// Reattach after the driver disconnects: a completed turn round-trips through the durable log.
/// The fresh client replays it exactly once, lands Idle, and no inference request is re-driven.
/// This is an in-process port of `leader_reattach_completion_roundtrips_durable_log`.
#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn reattach_completion_roundtrips_durable_log() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let mut cluster = PagerLeaderCluster::start().await;
        let mut a = cluster.client("cluster-a", false).await;

        cluster.server.set_response(format!("{T1} durable turn."));
        let sid = a.new_session().await;
        a.run_turn("go", T1).await;

        // A keep-alive viewer keeps the session resident across A's exit (parity with the PTY case; the in-process server also survives)
        let mut keep = cluster.client("cluster-keepalive", false).await;
        keep.load_session(&sid).await;

        // The completed turn is durable on disk before the reattach
        // The write is async relative to the PromptResponse, so poll briefly (the PTY port does the same via wait_for_turn_completed)
        let durable_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let recorded = find_session_updates_file(&sid).is_some_and(|updates| {
                std::fs::read_to_string(&updates)
                    .unwrap_or_default()
                    .contains("turn_completed")
            });
            if recorded {
                break;
            }
            assert!(
                tokio::time::Instant::now() < durable_deadline,
                "durable log never recorded the turn terminal for {sid}"
            );
            tokio::time::sleep(PUMP_TICK).await;
        }

        let inference_before = cluster.inference_request_count();
        a.sever();

        let mut c = cluster.client("cluster-reattach", false).await;
        c.load_session(&sid).await;
        c.pump_until("reattach replay lands", move |app| {
            app.agents
                .values()
                .any(|agent| agent_message_text(agent).contains(T1))
        })
        .await;

        let view = c.agent_for_session(&sid);
        assert_eq!(
            occurrences(&agent_message_text(view), T1),
            1,
            "reattach must replay the completed transcript exactly once"
        );
        assert!(
            matches!(view.session.state, AgentState::Idle),
            "a completed turn must reattach Idle, not stuck waiting"
        );
        assert_eq!(
            cluster.inference_request_count(),
            inference_before,
            "reattach must replay from the durable log, not re-drive a turn"
        );

        keep.sever();
        c.sever();
    });
}

/// Reconnect one client to the respawned leader and reload its session by hand, the way the event loop's reconnect arm does.
/// Waits for the bridge to adopt the new generation, re-initialises (and re-authenticates once per generation, as the agent is shared),
/// then `begin_session_reload`, `session/load`, `finish_session_reload`.
/// `plan_reconnect_load` is event_loop-private, so the session id, cwd and meta (including the reconnect cursor) are derived inline.
async fn reconnect_and_reload(
    cluster: &mut PagerLeaderCluster,
    client: &mut ClusterClient,
    sid: &str,
) {
    let mut status_rx = client.status_rx.clone().expect("reconnecting client");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if matches!(
            *status_rx.borrow_and_update(),
            ConnectionStatus::Connected { generation } if generation >= 1
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "bridge never reconnected to the respawned leader"
        );
        client.pump_once();
        tokio::time::sleep(PUMP_TICK).await;
    }

    let _init: acp::InitializeResponse = bounded(
        "reconnect re-initialize",
        acp_send(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
                acp::ClientCapabilities::new()
                    .fs(acp::FileSystemCapabilities::new())
                    .terminal(false),
            ),
            &client.app.acp_tx,
        ),
    )
    .await
    .expect("re-initialize after reconnect");
    if !cluster.authenticated {
        let _: acp::AuthenticateResponse = bounded(
            "reconnect re-authenticate",
            acp_send(
                acp::AuthenticateRequest::new(acp::AuthMethodId::new("fuigo.api_key"))
                    .meta(serde_json::json!({ "headless": true }).as_object().cloned()),
                &client.app.acp_tx,
            ),
        )
        .await
        .expect("re-authenticate after reconnect");
        cluster.authenticated = true;
    }

    let (agent_id, load_sid, load_cwd, load_meta) = {
        let (id, agent) = client
            .app
            .agents
            .iter()
            .find(|(_, agent)| {
                agent
                    .session
                    .session_id
                    .as_ref()
                    .is_some_and(|s| s.0.as_ref() == sid)
            })
            .expect("reconnecting tab exists");
        let cwd = if agent.session.cwd.as_os_str().is_empty() {
            client.app.cwd.clone()
        } else {
            agent.session.cwd.clone()
        };
        let mut meta = serde_json::json!({ "yoloMode": false, "autoMode": false });
        let cursor = agent
            .last_seen_event_id
            .clone()
            .expect("a client that saw a turn holds a reconnect cursor");
        meta["cursor"] = serde_json::Value::String(cursor);
        (*id, agent.session.session_id.clone().unwrap(), cwd, meta)
    };
    client
        .app
        .agents
        .get_mut(&agent_id)
        .unwrap()
        .begin_session_reload(1);
    let load = bounded(
        "reconnect session/load",
        acp_send(
            acp::LoadSessionRequest::new(load_sid, load_cwd)
                .mcp_servers(vec![])
                .meta(load_meta.as_object().cloned()),
            &client.app.acp_tx,
        ),
    )
    .await;
    let ok = load.is_ok();

    // With a cursor the leader replays only the events AFTER it, and nothing follows the last completed turn, so there is no replay to wait for.
    // (Waiting for the old text to reappear in the fresh state never completes; the transcript comes back from the stash on finalize.)
    // Whatever the leader did send precedes the load response on the wire, so pump until the client has been quiet for a few ticks before finalizing.
    let deadline = tokio::time::Instant::now() + TURN_BUDGET;
    let mut quiet_ticks = 0;
    while quiet_ticks < 5 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "client never went quiet after session/load"
        );
        quiet_ticks = if client.pump_once() {
            0
        } else {
            quiet_ticks + 1
        };
        tokio::time::sleep(PUMP_TICK).await;
    }
    client
        .app
        .agents
        .get_mut(&agent_id)
        .unwrap()
        .finish_session_reload(1, ok);
    assert!(ok, "reconnect session/load failed: {:?}", load.err());
}

/// Kill the leader and let every bridge reconnect (real `LeaderReconnector`, socket pinned) to ONE respawned leader.
/// Then reload each client by hand: history renders exactly once on every client, no turn is re-driven, and a new turn fans out to both.
/// A driver and a viewer share the session, so this covers the all-clients case, not just the client that ran the turn.
#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn leader_kill_reconnect_reloads_without_duplicating_history() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let mut cluster = PagerLeaderCluster::start().await;
        let mut a = cluster.client("cluster-reconnect-driver", true).await;

        cluster.server.set_response(format!("{T1} pre-crash turn."));
        let sid = a.new_session().await;
        a.run_turn("go", T1).await;

        let mut b = cluster.client("cluster-reconnect-viewer", true).await;
        b.load_session(&sid).await;
        b.pump_until("replay reaches viewer", move |app| {
            app.agents
                .values()
                .any(|agent| agent_message_text(agent).contains(T1))
        })
        .await;
        let inference_before_crash = cluster.inference_request_count();

        // Kill the leader generation, respawn at the same path; both bridges' reconnectors adopt the one new in-process server
        cluster.kill_leader(&[&sid]).await;
        cluster.respawn_leader().await;

        reconnect_and_reload(&mut cluster, &mut a, &sid).await;
        reconnect_and_reload(&mut cluster, &mut b, &sid).await;

        for (name, client) in [("driver", &a), ("viewer", &b)] {
            assert_eq!(
                occurrences(&agent_message_text(client.agent_for_session(&sid)), T1),
                1,
                "reconnect reload must not duplicate history on the {name}"
            );
        }
        assert_eq!(
            cluster.inference_request_count(),
            inference_before_crash,
            "reconnect must reload from the durable log, not re-drive a turn"
        );

        // The reconnected generation serves new turns, and one leader fans them out to every client.
        cluster
            .server
            .set_response(format!("{T2} post-crash turn."));
        a.act(Action::SendPrompt("after crash".to_string()));
        pump_clients_until(
            &mut [&mut a, &mut b],
            "post-crash turn fans out",
            |clients| {
                clients.iter().all(|c| {
                    c.app
                        .agents
                        .values()
                        .any(|agent| agent_message_text(agent).contains(T2))
                })
            },
        )
        .await;
        for (name, client) in [("driver", &a), ("viewer", &b)] {
            let text = agent_message_text(client.agent_for_session(&sid));
            assert_eq!(
                occurrences(&text, T1),
                1,
                "history stays single on the {name}"
            );
            assert_eq!(
                occurrences(&text, T2),
                1,
                "post-crash turn renders once on the {name}"
            );
        }

        a.sever();
        b.sever();
    });
}

/// Locate `<fuigo_home>/sessions/<enc-cwd>/<sid>/updates.jsonl` without the (internal) cwd encoder.
/// Scan one level of cwd dirs, the same approach as session_load_perf's `locate_session_dir`.
fn find_session_updates_file(sid: &str) -> Option<PathBuf> {
    // at-rest: outside-roots read-only test scenario listing (the effective home of a harness run)
    let sessions = effective_fuigo_home().join("sessions");
    for entry in std::fs::read_dir(&sessions).ok()?.flatten() {
        let candidate = entry.path().join(sid).join("updates.jsonl");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Press `t` ("approve, clear context") on the review in view, run what it asks for, and count the take-backs it sent.
fn press_clear_context(client: &mut ClusterClient) -> usize {
    use super::super::app_view::{ActiveView, InputOutcome};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let ActiveView::Agent(id) = client.app.active_view else {
        panic!("an agent is in view")
    };
    let agent = client.app.agents.get_mut(&id).expect("agent");
    agent
        .plan_approval_view
        .as_mut()
        .expect("the review is open")
        .shortcuts_armed = true;
    let outcome = agent.handle_input(
        &Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
        &crate::actions::ActionRegistry::defaults(),
    );
    let InputOutcome::Action(action) = outcome else {
        panic!("t is a shortcut of the review")
    };
    let effects = dispatch::dispatch(action, &mut client.app);
    let sent = effects
        .iter()
        .filter(|e| matches!(e, super::super::actions::Effect::QueueRemove { .. }))
        .count();
    client.process_effects(effects);
    sent
}

/// R-203, against the real session actor with follow-up "steer": a prompt the shell holds is queued while the old turn
/// waits on the review. `t` takes it back and keeps the review open, a second press before the shell's own update sends
/// nothing more, and only a press after the update starts the plan, in one new tab. With `edited_elsewhere` the row
/// changes first, so the first removal is stale: the row stays queued and is not in the prompt box, and `t` asks again.
/// The old session never gives the queued prompt to the model.
async fn clear_context_waits_for_the_session_actor(edited_elsewhere: bool) {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher, ScriptedResponse, sse};
    const QUEUED: &str = "QUEUED_IMPLEMENT_THIS_PLAN";
    let mut cluster = PagerLeaderCluster::start().await;
    std::fs::write(
        effective_fuigo_home().join("config.toml"),
        "[ui]\nfollow_up_behavior = \"steer\"\n",
    )
    .expect("config");
    assert!(
        fuigo_shell::util::config::follow_up_steer_enabled().await,
        "the shell steers"
    );
    let mut a = cluster.client("cluster-a", false).await;
    cluster.server.set_response("All done.");
    let sid = a.new_session().await;
    let plan = a
        .agent_for_session(&sid)
        .plan_file_path()
        .expect("plan path");
    std::fs::create_dir_all(plan.parent().expect("session dir")).expect("session dir");
    std::fs::write(&plan, "# Plan\n\n1. Do the thing\n").expect("plan");
    let _tool_turn = [
        cluster.server.expect_response(
            "present the plan (responses)",
            InferenceRequestMatcher::foreground(InferenceEndpoint::Responses),
            ScriptedResponse::sse(sse::responses_api_reasoning_then_tool_call_events(
                "ready",
                "call_plan",
                "exit_plan_mode",
                "{}",
                "test-model",
            )),
        ),
        cluster.server.expect_response(
            "present the plan (chat completions)",
            InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(sse::chat_completions_reasoning_then_tool_call_events(
                "ready",
                "call_plan",
                "exit_plan_mode",
                "{}",
                "test-model",
            )),
        ),
    ];
    a.act(Action::SendPrompt("present the plan".into()));
    a.pump_until("the review opens", |app| {
        app.agents
            .values()
            .any(|agent| agent.plan_approval_view.is_some())
    })
    .await;
    a.act(Action::SendPrompt(QUEUED.into()));
    a.pump_until("the shell holds the queued prompt", |app| {
        app.agents.values().any(|agent| {
            agent.optimistic_queue_ids.is_empty()
                && agent.shared_queue.iter().any(|row| row.text == QUEUED)
        })
    })
    .await;

    let in_stash = |client: &ClusterClient| {
        let agent = client.agent_for_session(&sid);
        let review = agent
            .plan_approval_view
            .as_ref()
            .expect("the review stays open");
        occurrences(&review.stashed_prompt.text, QUEUED)
    };
    if edited_elsewhere {
        let row = a.agent_for_session(&sid).shared_queue[0].clone();
        let params = serde_json::json!({
            "sessionId": sid,
            "id": row.id,
            "newText": format!("{QUEUED} edited"),
        });
        let edit = acp::ExtNotification::new(
            "fuigo/queue/edit",
            serde_json::value::to_raw_value(&params)
                .expect("params")
                .into(),
        );
        acp_send(edit, &a.app.acp_tx).await.expect("edit sent");
        // The edit is not shown here yet, so this removal names the old version.
        let sent = press_clear_context(&mut a);
        assert_eq!(a.app.agents.len(), 1, "no new tab yet");
        assert_eq!(sent, 1, "one take-back");
        a.pump_until("the edited row comes back", move |app| {
            app.agents.values().any(|agent| {
                agent
                    .shared_queue
                    .iter()
                    .any(|now| now.id == row.id && now.version > row.version)
            })
        })
        .await;
        for _ in 0..50 {
            a.pump_once();
            tokio::time::sleep(PUMP_TICK).await;
        }
        assert_eq!(a.agent_for_session(&sid).shared_queue.len(), 1, "kept");
        assert_eq!(
            in_stash(&a),
            0,
            "the row is queued, so it is not in the box"
        );
        assert_eq!(a.app.agents.len(), 1, "no new tab");
    }

    let sent = press_clear_context(&mut a);
    assert_eq!(a.app.agents.len(), 1, "no new tab yet");
    assert_eq!(sent, 1, "one take-back");
    assert_eq!(in_stash(&a), 0, "still queued, so not in the box too");
    assert_eq!(press_clear_context(&mut a), 0, "already asked for");
    assert_eq!(a.app.agents.len(), 1, "no new tab yet");
    a.pump_until("the shell took the row out", |app| {
        app.agents.values().any(|agent| {
            let review = agent.plan_approval_view.as_ref();
            agent.shared_queue.is_empty()
                && review.is_some_and(|review| review.stashed_prompt.text.contains(QUEUED))
        })
    })
    .await;
    assert_eq!(in_stash(&a), 1, "back once");
    assert_eq!(a.app.agents.len(), 1, "only a key press starts the plan");

    assert_eq!(press_clear_context(&mut a), 0);
    assert_eq!(a.app.agents.len(), 2);
    let old = a.agent_for_session(&sid);
    assert!(old.plan_approval_view.is_none());
    assert_eq!(occurrences(old.prompt.text(), QUEUED), 1);
    a.pump_until("both sessions come to rest", |app| {
        app.agents.values().all(|agent| {
            agent.session.session_id.is_some()
                && matches!(agent.session.state, AgentState::Idle)
                && agent.session.pending_prompts.is_empty()
        })
    })
    .await;
    for _ in 0..50 {
        a.pump_once();
        tokio::time::sleep(PUMP_TICK).await;
    }
    let bodies: Vec<String> = cluster
        .server
        .request_bodies()
        .iter()
        .map(|body| body.to_string())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("Implement this plan. The user reviewed and approved it.")),
        "the new tab implements the plan"
    );
    assert!(
        !bodies.iter().any(|body| body.contains(QUEUED)),
        "the queued prompt never reached the model"
    );
    a.sever();
}

#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn clear_context_takes_a_steered_prompt_back_before_the_old_turn_resumes() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, clear_context_waits_for_the_session_actor(false));
}

#[test]
#[ignore = "leader-cluster: needs single-process isolation (process-global env + fuigo_home OnceLock in the shared lib test binary); run: cargo test -p fuigo-pager --lib -- app::leader_cluster --ignored --test-threads=1"]
#[serial_test::serial(FUIGO_HOME)]
fn clear_context_keeps_the_review_open_when_a_take_back_is_stale() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, clear_context_waits_for_the_session_actor(true));
}
