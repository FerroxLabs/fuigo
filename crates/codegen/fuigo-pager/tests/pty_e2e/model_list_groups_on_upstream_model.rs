// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

/// Flux Router names the maker's model behind a row (`upstream_model`). `/model` joins that row with the same model
/// reached another way, whatever the row's own id says: one row per model, its routes on the row. A catalog that
/// names no upstream model (and an id that says nothing) leaves the two rows apart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
async fn model_list_joins_a_flux_row_to_its_upstream_model() {
    let content = ContentController::start_with_models(vec![
        MockModel::new("test-model"),
        MockModel::new("flux-routed-7").with_upstream_model("gpt-5"),
    ])
    .await
    .expect("start content");
    let binary = pager_binary().expect("resolve pager binary");
    let fuigo_home = content.home().join(".fuigo");
    std::fs::create_dir_all(fuigo_home.join("provider-keys")).expect("provider-keys dir");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        fuigo_home.join("provider-keys").join("models-openai.json"),
        format!(r#"{{"fetched_at":{now},"ids":["gpt-5"]}}"#),
    )
    .expect("seed the cached OpenAI model list");
    let ops = [EnvOp::set(
        "OPENAI_API_KEY",
        "sk\x2dpty-fake-openai-key-0123456789",
    )];
    let mut harness = PtyHarness::spawn_with_content_env_ops_in_dir(
        &binary,
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &[],
        &ops,
        Some(content.home()),
    )
    .expect("spawn pager with a Flux key and an OpenAI key");
    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome");

    harness.inject_keys(b"/model\r").expect("open /model");
    harness
        .wait_for_text("\u{2192} more", WELCOME_TIMEOUT)
        .expect("one model reached two ways lists both routes on its row");
    let list = harness.screen_contents();
    eprintln!("--- /model list (pty) ---\n{list}\n-------------------------");
    assert!(
        list.contains("gpt-5") && list.contains("FluxRouter") && list.contains("OpenAI key"),
        "{list}"
    );
    assert!(
        !list.contains("flux-routed-7"),
        "the Flux row joined gpt-5 and is not listed under its own id: {list}"
    );
    harness.inject_keys(b"\x1b").expect("Esc closes the list");
    harness.quit().expect("clean quit");
}
