// Every test here is unix-only, so on other targets its helpers and imports are unused.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]
#[allow(unused_imports)]
use super::common::*;

/// Ghostty as macOS launches it, Ghostty where only TERM survives, and a terminal without graphics.
const GHOSTTY: &[(&str, &str)] = &[("TERM", "xterm-ghostty"), ("TERM_PROGRAM", "ghostty")];
const GHOSTTY_TERM_ONLY: &[(&str, &str)] = &[("TERM", "xterm-ghostty")];
const PLAIN_XTERM: &[(&str, &str)] = &[("TERM", "xterm-256color")];

/// A stdio MCP server whose every `tools/call` answers a text block and the PNG at `$1` as an image block (Playwright's
/// `browser_take_screenshot` without a filename answers the same way).
const SH_IMAGE_SERVER: &str = r#"while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"shot","inputSchema":{"type":"object"}}]}}\n' "$id";;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"Took a screenshot"},{"type":"image","data":"%s","mimeType":"image/png"}]}}\n' "$id" "$(base64 < "$1" | tr -d '\n')";;
  esac
done"#;

fn write_noise_png(path: &Path) {
    image::RgbaImage::from_fn(64, 64, |x, y| {
        let v = (x * 131 + y * 251 + x * y * 17) as u8;
        image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
    })
    .save_with_format(path, image::ImageFormat::Png)
    .expect("write png fixture");
}

/// Files under `dir` whose name ends with `suffix` (diagnostics: did the agent save the image the pager draws?).
fn files_ending_with(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found
}

fn spawn(content: &ContentController, env: &[(&str, &str)]) -> PtyHarness {
    let binary = pager_binary().expect("resolve pager binary");
    let mut harness = PtyHarness::spawn_with_content_env_in_dir(
        &binary,
        DEFAULT_ROWS,
        DEFAULT_COLS,
        content,
        &["--yolo", "--trust"],
        env,
        Some(content.home()),
    )
    .expect("spawn pager");
    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome");
    harness
}

/// An MCP tool result carrying an image (no filename) draws a Kitty-graphics thumbnail under its tool call in Ghostty,
/// with or without TERM_PROGRAM, through the real agent: capability advertised, image saved, thumbnail placed.
/// A terminal without graphics gets no image escapes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn mcp_image_result_draws_a_thumbnail_in_ghostty_only() {
    for (env, drawn) in [
        (GHOSTTY, true),
        (GHOSTTY_TERM_ONLY, true),
        (PLAIN_XTERM, false),
    ] {
        let content = ContentController::start().await.expect("start content");
        let png = content.home().join("shot.png");
        write_noise_png(&png);
        let fuigo_home = content.home().join(".fuigo");
        std::fs::create_dir_all(&fuigo_home).expect("create FUIGO_HOME");
        let args = serde_json::to_string(&[
            "-c",
            SH_IMAGE_SERVER,
            "sh",
            png.to_str().expect("utf-8 path"),
        ])
        .expect("args");
        std::fs::write(
            fuigo_home.join("config.toml"),
            format!(
                "[mcp_servers.pw]\ncommand = \"/bin/sh\"\nargs = {args}\nstartup_timeout_sec = 20\n"
            ),
        )
        .expect("write config.toml");
        let _tool_turn = expect_tool_turn(
            &content,
            "call_shot",
            "use_tool",
            json!({ "tool_name": "pw__shot", "tool_input": {} }).to_string(),
        );
        content.set_response(format!("{MOCK_RESPONSE_SENTINEL} screenshot taken."));

        let mut harness = spawn(&content, env);
        assert_eq!(
            harness.count_kitty_graphics(),
            0,
            "{env:?}: no image before the call"
        );
        harness
            .inject_keys(format!("{PROMPT}\r").as_bytes())
            .expect("submit prompt");
        harness
            .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
            .unwrap_or_else(|e| {
                panic!("{env:?}: turn settled: {e}\n{}", harness.screen_contents())
            });
        let saved = files_ending_with(&fuigo_home, ".mcp.png");
        if drawn {
            harness
                .wait_for_kitty_graphics(1, Duration::from_secs(20))
                .unwrap_or_else(|e| {
                    panic!(
                        "{env:?}: {e}; saved previews {saved:?}\n{}",
                        harness.screen_contents()
                    )
                });
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{env:?}: no graphics");
            assert!(
                saved.is_empty(),
                "nothing saved for a text-only client: {saved:?}"
            );
        }
    }
}

/// An image pasted into the prompt shows a Kitty-graphics thumbnail under the sent prompt in Ghostty (its session copy),
/// keeping the `[Image #1]` text; a terminal without graphics shows the text only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn pasted_image_draws_a_thumbnail_under_the_prompt_in_ghostty_only() {
    for (env, drawn) in [(GHOSTTY, true), (PLAIN_XTERM, false)] {
        let content = ContentController::start().await.expect("start content");
        content.set_response(format!("{MOCK_RESPONSE_SENTINEL} image received."));
        let png = content.home().join("pasted.png");
        write_noise_png(&png);

        let mut harness = spawn(&content, env);
        // Pasted right at the welcome screen, before the session may exist: its copy is saved once it does
        harness
            .inject_keys(format!("\x1b[200~{}\x1b[201~", png.display()).as_bytes())
            .expect("paste png path");
        harness
            .wait_for_text("Image #1", Duration::from_secs(15))
            .expect("image chip attached");
        // Typing closes the chip preview (its own image), so only the transcript thumbnail can add escapes after this
        harness.inject_keys(b" describe").expect("type");
        harness
            .wait_for_text("describe", Duration::from_secs(5))
            .expect("typed text echoes");
        harness.update(Duration::from_millis(500));
        let before = harness.count_kitty_graphics();
        harness.inject_keys(b"\r").expect("submit");
        harness
            .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
            .unwrap_or_else(|e| {
                panic!("{env:?}: turn settled: {e}\n{}", harness.screen_contents())
            });
        assert!(
            harness.contains_text("[Image #1]"),
            "{env:?}: the placeholder text stays\n{}",
            harness.screen_contents()
        );
        if drawn {
            harness
                .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
                .unwrap_or_else(|e| {
                    let saved = files_ending_with(&content.home().join(".fuigo"), ".png");
                    panic!(
                        "{env:?}: {e}; session pngs {saved:?}\n{}",
                        harness.screen_contents()
                    )
                });
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{env:?}: no graphics");
        }
    }
}

/// A stdio MCP server whose every `tools/call` answers a text block and the PNGs at `$1` and `$2` as two image blocks.
const SH_TWO_IMAGE_SERVER: &str = r#"while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"shot","inputSchema":{"type":"object"}}]}}\n' "$id";;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"Took two screenshots"},{"type":"image","data":"%s","mimeType":"image/png"},{"type":"image","data":"%s","mimeType":"image/png"}]}}\n' "$id" "$(base64 < "$1" | tr -d '\n')" "$(base64 < "$2" | tr -d '\n')";;
  esac
done"#;

/// A noise PNG whose pixels differ by `seed`, so two fixtures are never the same image.
fn write_seeded_png(path: &Path, seed: u32) {
    image::RgbaImage::from_fn(64, 64, |x, y| {
        let v = (x * 131 + y * 251 + x * y * 17 + seed * 97) as u8;
        image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
    })
    .save_with_format(path, image::ImageFormat::Png)
    .expect("write png fixture");
}

/// Kitty images the terminal shows after `raw`, replayed through the graphics escapes: `a=t` uploads an image,
/// `a=T` uploads and places it, `a=p` places it (one placement per image: the pager reuses the image id as the
/// placement id, so a re-place moves it), `a=d,d=I,i=N` deletes image N, and `ESC[2J` drops every image (Ghostty).
/// Returns `(placed, placed_without_upload)`: a placement of an image the terminal does not hold draws nothing.
fn kitty_shown_images(raw: &[u8]) -> (std::collections::BTreeSet<u32>, Vec<u32>) {
    let (placed, blind, _) = kitty_scan(raw);
    (placed, blind)
}

/// [`kitty_shown_images`], plus every image id placed anywhere in `raw` (shown at the end or not).
fn kitty_scan(
    raw: &[u8],
) -> (
    std::collections::BTreeSet<u32>,
    Vec<u32>,
    std::collections::BTreeSet<u32>,
) {
    let mut uploaded = std::collections::BTreeSet::new();
    let mut placed = std::collections::BTreeSet::new();
    let mut ever_placed = std::collections::BTreeSet::new();
    let mut blind = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        if raw[i..].starts_with(b"\x1b[2J") {
            uploaded.clear();
            placed.clear();
            i += 4;
            continue;
        }
        if !raw[i..].starts_with(b"\x1b_G") {
            i += 1;
            continue;
        }
        let start = i + 3;
        let end = raw[start..]
            .iter()
            .position(|&b| b == b';' || b == 0x1b)
            .map_or(raw.len(), |p| start + p);
        let params = String::from_utf8_lossy(&raw[start..end]);
        let key = |k: &str| {
            params
                .split(',')
                .find_map(|kv| kv.strip_prefix(k)?.strip_prefix('='))
                .map(str::to_owned)
        };
        let id = key("i").and_then(|v| v.parse::<u32>().ok());
        match (key("a").as_deref(), id) {
            (Some("t"), Some(id)) => {
                uploaded.insert(id);
            }
            (Some("T"), Some(id)) => {
                uploaded.insert(id);
                placed.insert(id);
                ever_placed.insert(id);
            }
            (Some("p"), Some(id)) => {
                if !uploaded.contains(&id) {
                    blind.push(id);
                }
                placed.insert(id);
                ever_placed.insert(id);
            }
            (Some("d"), _) => match (key("d").as_deref(), id) {
                (Some("I" | "i"), Some(id)) => {
                    uploaded.remove(&id);
                    placed.remove(&id);
                }
                (Some("A" | "a"), _) => {
                    uploaded.clear();
                    placed.clear();
                }
                (other, _) => panic!("unmodelled kitty delete {other:?}: {params}"),
            },
            _ => {}
        }
        i = end;
    }
    (placed, blind, ever_placed)
}

/// Pump the PTY until exactly `n` Kitty images are shown, or panic with what is shown.
fn wait_for_shown_images(harness: &mut PtyHarness, n: usize, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        let (placed, blind) = kitty_shown_images(harness.raw_output());
        if placed.len() == n && blind.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{what}: expected {n} images shown, found {placed:?} (placed without upload: {blind:?})\n{}",
                harness.screen_contents()
            );
        }
        harness.update(Duration::from_millis(100));
    }
}

/// Write an MCP server config whose `pw__shot` tool answers `server` run with `pngs` as its arguments.
fn seed_image_server(content: &ContentController, server: &str, pngs: &[&Path]) {
    let fuigo_home = content.home().join(".fuigo");
    std::fs::create_dir_all(&fuigo_home).expect("create FUIGO_HOME");
    let mut argv = vec!["-c".to_owned(), server.to_owned(), "sh".to_owned()];
    argv.extend(
        pngs.iter()
            .map(|p| p.to_str().expect("utf-8 path").to_owned()),
    );
    let args = serde_json::to_string(&argv).expect("args");
    std::fs::write(
        fuigo_home.join("config.toml"),
        format!(
            "[mcp_servers.pw]\ncommand = \"/bin/sh\"\nargs = {args}\nstartup_timeout_sec = 20\n"
        ),
    )
    .expect("write config.toml");
}

fn spawn_sized(
    content: &ContentController,
    env: &[(&str, &str)],
    rows: u16,
    cols: u16,
    extra: &[&str],
    wait_for: &str,
) -> PtyHarness {
    let binary = pager_binary().expect("resolve pager binary");
    let mut args = vec!["--yolo", "--trust"];
    args.extend_from_slice(extra);
    let mut harness = PtyHarness::spawn_with_content_env_in_dir(
        &binary,
        rows,
        cols,
        content,
        &args,
        env,
        Some(content.home()),
    )
    .expect("spawn pager");
    harness
        .wait_for_text(wait_for, RESUME_TIMEOUT)
        .unwrap_or_else(|e| panic!("start ({extra:?}): {e}\n{}", harness.screen_contents()));
    harness
}

/// Paste each image path as its own bracketed paste, then type a word so the chip preview closes.
fn paste_images(harness: &mut PtyHarness, pngs: &[&Path]) {
    for (n, png) in pngs.iter().enumerate() {
        harness
            .inject_keys(format!("\x1b[200~{}\x1b[201~", png.display()).as_bytes())
            .expect("paste png path");
        harness
            .wait_for_text(&format!("Image #{}", n + 1), Duration::from_secs(15))
            .expect("image chip attached");
        harness.inject_keys(b" ").expect("type");
    }
    harness.inject_keys(b"describe").expect("type");
    harness
        .wait_for_text("describe", Duration::from_secs(5))
        .expect("typed text echoes");
    harness.update(Duration::from_millis(500));
}

/// Every image is shown: two pasted images under the prompt and both images of one MCP result under the tool call,
/// each its own Kitty image. A window resize (wider, and narrow enough to stack them) redraws them: still exactly those
/// four, each placed again after the resize and uploaded, none left behind at its old place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn every_pasted_and_mcp_image_shows_and_a_resize_keeps_exactly_those() {
    let content = ContentController::start().await.expect("start content");
    let home = content.home().to_path_buf();
    let pngs: Vec<PathBuf> = (0..4).map(|n| home.join(format!("img{n}.png"))).collect();
    for (n, png) in pngs.iter().enumerate() {
        write_seeded_png(png, n as u32);
    }
    seed_image_server(&content, SH_TWO_IMAGE_SERVER, &[&pngs[2], &pngs[3]]);
    let _tool_turn = expect_tool_turn(
        &content,
        "call_shots",
        "use_tool",
        json!({ "tool_name": "pw__shot", "tool_input": {} }).to_string(),
    );
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} screenshots taken."));

    let mut harness = spawn_sized(&content, GHOSTTY, 140, 120, &[], WELCOME_SCREEN_SENTINEL);
    paste_images(&mut harness, &[&pngs[0], &pngs[1]]);
    harness.inject_keys(b"\r").expect("submit");
    harness
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("turn settled: {e}\n{}", harness.screen_contents()));
    assert!(harness.contains_text("[Image #1]") && harness.contains_text("[Image #2]"));
    wait_for_shown_images(&mut harness, 4, Duration::from_secs(20), "after the turn");

    for (rows, cols) in [(140, 90), (140, 130), (140, 44)] {
        let mark = harness.raw_output().len();
        harness.resize(rows, cols).expect("resize");
        harness.update(Duration::from_millis(1500));
        let what = format!("after a resize to {rows}x{cols}");
        wait_for_shown_images(&mut harness, 4, Duration::from_secs(10), &what);
        // Redrawn for the new size: every shown image was placed again after the resize, none kept from before it
        let (shown, _) = kitty_shown_images(harness.raw_output());
        let (_, _, placed_after) = kitty_scan(&harness.raw_output()[mark..]);
        assert!(
            shown.is_subset(&placed_after),
            "{what}: shown {shown:?}, placed after the resize {placed_after:?}"
        );
    }
}

/// Opening an existing session (`--continue`, and `--resume <id>`, the load the session picker
/// runs for a session of this folder) shows its pasted
/// image under the prompt and its MCP image under the tool call, as the live session did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn a_resumed_session_shows_its_pasted_and_mcp_thumbnails() {
    let content = ContentController::start().await.expect("start content");
    let home = content.home().to_path_buf();
    let pasted = home.join("pasted.png");
    let shot = home.join("shot.png");
    write_seeded_png(&pasted, 1);
    write_seeded_png(&shot, 2);
    seed_image_server(&content, SH_IMAGE_SERVER, &[&shot]);
    let _tool_turn = expect_tool_turn(
        &content,
        "call_shot",
        "use_tool",
        json!({ "tool_name": "pw__shot", "tool_input": {} }).to_string(),
    );
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} screenshot taken."));

    let mut first = spawn_sized(&content, GHOSTTY, 90, 120, &[], WELCOME_SCREEN_SENTINEL);
    paste_images(&mut first, &[&pasted]);
    first.inject_keys(b"\r").expect("submit");
    first
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("turn settled: {e}\n{}", first.screen_contents()));
    wait_for_shown_images(&mut first, 2, Duration::from_secs(20), "live session");
    first.update(Duration::from_millis(500));
    first.inject_keys(b"\x11").expect("ctrl-q once");
    first.update(Duration::from_millis(200));
    first.inject_keys(b"\x11").expect("ctrl-q confirm");
    first.quit().expect("reap first pager");

    let mut resumed = spawn_sized(
        &content,
        GHOSTTY,
        90,
        120,
        &["--continue"],
        MOCK_RESPONSE_SENTINEL,
    );
    assert!(
        resumed.contains_text("[Image #1]"),
        "the placeholder text stays\n{}",
        resumed.screen_contents()
    );
    wait_for_shown_images(&mut resumed, 2, Duration::from_secs(30), "--continue");
    resumed.update(Duration::from_millis(500));
    resumed.inject_keys(b"\x11").expect("ctrl-q once");
    resumed.update(Duration::from_millis(200));
    resumed.inject_keys(b"\x11").expect("ctrl-q confirm");
    resumed.quit().expect("reap resumed pager");

    // The same session opened by id (the load the session picker runs)
    let preview = files_ending_with(&home.join(".fuigo"), ".mcp.png");
    let session_id = preview
        .first()
        .and_then(|p| p.parent()?.parent()?.file_name()?.to_str())
        .expect("the session folder holds the MCP preview")
        .to_owned();
    let mut by_id = spawn_sized(
        &content,
        GHOSTTY,
        90,
        120,
        &["--resume", &session_id],
        MOCK_RESPONSE_SENTINEL,
    );
    wait_for_shown_images(&mut by_id, 2, Duration::from_secs(30), "--resume <id>");
    by_id.quit().expect("quit pager");
}
