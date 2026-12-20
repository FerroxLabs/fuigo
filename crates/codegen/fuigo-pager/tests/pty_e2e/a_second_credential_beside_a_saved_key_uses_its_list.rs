// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

/// **A sign-in (valid or expired) or a deployment key beside a saved Flux key starts on the chosen model.** (R-254)
///
/// The window begins the list fetch with the other credential, before the agent loads the saved key at `initialize`. The
/// key is part of the cache's identity, so a list filed before that moment and looked up after it would be missed, and the
/// session would start on the fallback model. Each start: no cached list, a fresh one, and an old one with a slow new list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: writes files of the test-owned FUIGO_HOME while no product process runs"
)]
async fn a_second_credential_beside_a_saved_key_uses_its_list() {
    const LISTED: &str = "only-in-the-list";
    for beside in ["sign-in", "expired sign-in", "deployment key"] {
        let content = ContentController::start_with_models(
            ["flux-auto", LISTED].map(MockModel::new).to_vec(),
        )
        .await
        .expect("start content");
        content.set_response(format!("{MOCK_RESPONSE_SENTINEL} ok."));
        let home = content.home().join(".fuigo");
        std::fs::create_dir_all(&home).expect("home");
        if beside != "deployment key" {
            seed_fake_oauth(&content, "both-user");
        }
        if beside == "expired sign-in" {
            let path = home.join("auth.json");
            let text = std::fs::read(&path).expect("auth.json");
            let mut auth: serde_json::Value = serde_json::from_slice(&text).expect("json");
            for entry in auth.as_object_mut().expect("entries").values_mut() {
                assert!(entry["expires_at"].is_string(), "{entry}");
                entry["expires_at"] = "2020-01-01T00:00:00Z".into();
            }
            std::fs::write(&path, auth.to_string()).expect("expired");
        }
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
        if beside == "deployment key" {
            ops.push(EnvOp::set("FUIGO_DEPLOYMENT_KEY", "test-deployment-value"));
        }
        for name in [
            "FUIGO_CODE_API_KEY",
            "FLUX_API_KEY",
            "FUIGO_MODELS_BASE_URL",
            "FUIGO_MODELS_LIST_URL",
        ] {
            ops.push(EnvOp::remove(name));
        }
        let binary = pager_binary().expect("resolve pager binary");
        for start in ["WITHOUT-A-LIST", "WITH-A-FRESH-LIST", "WITH-AN-OLD-LIST"] {
            let row = format!("{beside}, {start}");
            if start == "WITH-AN-OLD-LIST" {
                let path = home.join("models_cache.json");
                let text = std::fs::read(&path).expect("the last start cached the list");
                let mut cache: serde_json::Value = serde_json::from_slice(&text).expect("json");
                cache["fetched_at"] = "2026-01-01T00:00:00Z".into();
                std::fs::write(&path, cache.to_string()).expect("aged");
                content
                    .server()
                    .set_startup_fetch_delay(Duration::from_secs(2));
            }
            let mut h = PtyHarness::spawn_with_content_env_ops(
                &binary,
                DEFAULT_ROWS,
                DEFAULT_COLS,
                &content,
                &[],
                &ops,
            )
            .expect("spawn pager");
            h.wait_for_text("flux", WELCOME_TIMEOUT).ok();
            h.inject_keys(format!("{start}\r").as_bytes())
                .expect("submit");
            h.wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(40))
                .unwrap_or_else(|_| panic!("{row}: no answer\n{}", h.screen_contents()));
            // Every session also makes one side call on `flux-fast`.
            let ran: Vec<String> = content
                .server()
                .request_bodies()
                .iter()
                .filter(|body| body.to_string().contains(start))
                .filter_map(|body| body["model"].as_str().map(str::to_owned))
                .filter(|model| model != "flux-fast")
                .collect();
            assert!(
                !ran.is_empty() && ran.iter().all(|model| model == LISTED),
                "{row}: {ran:?}\n{}",
                h.screen_contents()
            );
            h.quit().expect("clean quit");
        }
    }
}
