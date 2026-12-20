// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

/// **A model picked with `/model` runs the next start, cold and warm, with a saved key.**
///
/// - The key is saved in `auth.json`, as `fuigo login --provider flux` leaves it; no key in the environment.
/// - Start, pick the model with `/model` (saved to config.toml), quit.
/// - Start again, with and without the cached model list, the list at once or 0.1 to 3 s late: both messages run on the pick.
///
/// `flux-fast` is hidden in the bundled catalog; `only-in-the-list` is not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn a_picked_model_runs_the_next_start() {
    const AUTO: &str = "flux-auto";
    for model in ["flux-fast", "only-in-the-list"] {
        let content = ContentController::start_with_models(
            [AUTO, "flux-fast", "only-in-the-list"]
                .map(MockModel::new)
                .to_vec(),
        )
        .await
        .expect("start content");
        content.set_response(format!("{MOCK_RESPONSE_SENTINEL} ok."));
        let home = content.sandbox().fuigo_home().to_path_buf();
        std::fs::create_dir_all(&home).expect("home");
        fuigo_shell::auth::store_api_key(&home, "fuigo-test-not-a-key").expect("save the key");
        let binary = pager_binary().expect("resolve pager binary");
        let spawn = || {
            let ops = [
                EnvOp::remove("FUIGO_API_KEY"),
                EnvOp::remove("FUIGO_CODE_API_KEY"),
                EnvOp::remove("FUIGO_MODELS_BASE_URL"),
                EnvOp::remove("FUIGO_MODELS_LIST_URL"),
            ];
            PtyHarness::spawn_with_content_env_ops(
                &binary,
                DEFAULT_ROWS,
                DEFAULT_COLS,
                &content,
                &[],
                &ops,
            )
            .expect("spawn pager")
        };
        // The models of the requests that carry `prompt`: the turn, and one side call on `flux-fast` for every session.
        let turns = |prompt: &str| -> Vec<String> {
            content
                .server()
                .request_bodies()
                .iter()
                .filter(|body| {
                    body["tools"].as_array().is_some_and(|t| !t.is_empty())
                        && body.to_string().contains(prompt)
                })
                .filter_map(|body| body["model"].as_str().map(str::to_owned))
                .collect()
        };
        let ask = |h: &mut PtyHarness, prompt: &str| -> Vec<String> {
            h.inject_keys(format!("{prompt}\r").as_bytes())
                .expect("submit");
            let deadline = Instant::now() + Duration::from_secs(30);
            while turns(prompt).is_empty() {
                h.update(Duration::from_millis(100));
                assert!(
                    Instant::now() < deadline,
                    "{model}: no turn for {prompt}\n{}",
                    h.screen_contents()
                );
            }
            h.wait_for_turn_idle(Duration::from_secs(30)).expect("idle");
            turns(prompt)
        };

        let mut h = spawn();
        h.wait_for_text(AUTO, WELCOME_TIMEOUT)
            .or_else(|_| h.wait_for_text("Flux Auto", WELCOME_TIMEOUT))
            .expect("welcome");
        ask(&mut h, "FIRST-RUN");
        h.inject_keys(format!("/model {model}\r").as_bytes())
            .expect("pick");
        let deadline = Instant::now() + Duration::from_secs(15);
        let config = home.join("config.toml");
        while !std::fs::read_to_string(&config).is_ok_and(|text| text.contains(model)) {
            h.update(Duration::from_millis(200));
            assert!(
                Instant::now() < deadline,
                "{model}: the pick is saved\n{}",
                h.screen_contents()
            );
        }
        h.quit().expect("clean quit");

        for (n, (warm, delay)) in [
            (false, 0),
            (false, 100),
            (false, 250),
            (false, 500),
            (false, 3000),
            (true, 0),
            (true, 300),
            (true, 3000),
        ]
        .into_iter()
        .enumerate()
        {
            let cache = home.join("models_cache.json");
            if warm {
                assert!(cache.exists(), "{model}: the last start cached the list");
            } else {
                let _ = std::fs::remove_file(&cache);
            }
            content
                .server()
                .set_startup_fetch_delay(Duration::from_millis(delay));
            let mut h = spawn();
            h.wait_for_text("flux", WELCOME_TIMEOUT).ok();
            for message in ["ONE", "TWO"] {
                let ran = ask(&mut h, &format!("NEXT-{n}-{message}"));
                assert!(
                    ran.iter().any(|m| m == model) && !ran.iter().any(|m| m == AUTO),
                    "{model}, warm={warm}, list after {delay} ms, message {message}: ran on {ran:?}\n{}",
                    h.screen_contents()
                );
            }
            h.quit().expect("clean quit");
        }
    }
}
