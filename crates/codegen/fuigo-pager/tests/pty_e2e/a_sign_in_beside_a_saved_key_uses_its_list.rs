// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

/// **A browser sign-in beside a saved Flux key starts on the chosen model, without and then with a cached list.**
///
/// The window begins the list fetch with the sign-in (`begin_with_auth`) before the agent starts. Were the saved key to
/// become known in between, the fetched list would be filed under one identity and looked up under another, and the session
/// would start on the fallback model. Only the first list names the model, so a later fetch cannot hide that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn a_sign_in_beside_a_saved_key_uses_its_list() {
    const LISTED: &str = "only-in-the-list";
    let content =
        ContentController::start_with_models(["flux-auto", LISTED].map(MockModel::new).to_vec())
            .await
            .expect("start content");
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} ok."));
    seed_fake_oauth(&content, "both-user");
    let home = content.home().join(".fuigo");
    fuigo_shell::auth::store_api_key(&home, "fuigo-test-not-a-key").expect("save the key");
    std::fs::write(
        home.join("config.toml"),
        format!("[models]\ndefault = \"{LISTED}\"\n"),
    )
    .expect("config.toml");
    let front = content.session_front_env();
    let mut ops: Vec<EnvOp<'_>> = front.iter().map(|(k, v)| EnvOp::set(k, v)).collect();
    ops.extend(oauth_credential_ops());
    ops.extend(oauth_provider_ops());
    for name in [
        "FUIGO_CODE_API_KEY",
        "FLUX_API_KEY",
        "FUIGO_MODELS_BASE_URL",
        "FUIGO_MODELS_LIST_URL",
    ] {
        ops.push(EnvOp::remove(name));
    }
    let binary = pager_binary().expect("resolve pager binary");
    let asked = |path: &str| {
        let log = content.server().requests();
        log.iter().filter(|r| r.path.ends_with(path)).count()
    };
    content.server().hold_startup_fetch();
    for prompt in ["WITHOUT-A-CACHED-LIST", "WITH-A-CACHED-LIST"] {
        let mut h = PtyHarness::spawn_with_content_env_ops(
            &binary,
            DEFAULT_ROWS,
            DEFAULT_COLS,
            &content,
            &[],
            &ops,
        )
        .expect("spawn pager");
        if prompt == "WITHOUT-A-CACHED-LIST" {
            let deadline = Instant::now() + Duration::from_secs(10);
            let wait = |done: &dyn Fn() -> bool| {
                while !done() {
                    assert!(Instant::now() < deadline, "the start asks for the list");
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            wait(&|| asked("/models") > 0);
            let held = (asked("/models") + asked("/settings")) as u32;
            content.server().clear_startup_fetch_stall();
            wait(&|| content.server().startup_stalls_served() >= held);
            content
                .server()
                .set_models(vec![MockModel::new("flux-auto")]);
        }
        h.wait_for_text(LISTED, WELCOME_TIMEOUT)
            .unwrap_or_else(|_| panic!("{prompt}: the window names it\n{}", h.screen_contents()));
        h.inject_keys(format!("{prompt}\r").as_bytes())
            .expect("submit");
        h.wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(30))
            .expect("response");
        // Every session also makes one side call on `flux-fast`.
        let ran: Vec<String> = content
            .server()
            .request_bodies()
            .iter()
            .filter(|body| body.to_string().contains(prompt))
            .filter_map(|body| body["model"].as_str().map(str::to_owned))
            .filter(|model| model != "flux-fast")
            .collect();
        assert!(
            !ran.is_empty() && ran.iter().all(|model| model == LISTED),
            "{prompt}: {ran:?}"
        );
        h.quit().expect("clean quit");
    }
}
