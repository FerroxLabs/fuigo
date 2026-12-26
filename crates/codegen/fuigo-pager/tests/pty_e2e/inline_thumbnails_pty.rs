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

/// A terminal reached over SSH: only TERM survives, so the pager learns the terminal from its XTVERSION reply.
const SSH_ENV: &[(&str, &str)] = &[
    ("TERM", "xterm-256color"),
    ("TERM_PROGRAM", ""),
    ("GHOSTTY_RESOURCES_DIR", ""),
    ("KITTY_WINDOW_ID", ""),
    ("WEZTERM_VERSION", ""),
    ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
    ("SSH_TTY", "/dev/pts/0"),
];

/// An MCP image result over SSH: the pager connects before the terminal's XTVERSION reply, so the agent is first told
/// the terminal draws nothing. When the reply names Ghostty the pager says so again, the agent saves the preview and the
/// thumbnail is drawn; another terminal's reply keeps the text only and nothing is saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn mcp_image_over_ssh_is_saved_once_the_self_report_names_ghostty() {
    for (reply, drawn) in [("ghostty 1.2.3", true), ("XTerm(388)", false)] {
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

        let mut harness = spawn(&content, SSH_ENV);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !harness.raw_output().windows(5).any(|w| w == b"\x1b[>0q") {
            assert!(Instant::now() < deadline, "{reply}: no XTVERSION query");
            harness.update(Duration::from_millis(20));
        }
        harness
            .inject_keys(format!("\x1bP>|{reply}\x1b\\").as_bytes())
            .expect("inject XTVERSION reply");
        harness.update(Duration::from_millis(500));
        let before = harness.count_kitty_graphics();
        harness
            .inject_keys(format!("{PROMPT}\r").as_bytes())
            .expect("submit prompt");
        harness
            .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
            .unwrap_or_else(|e| {
                panic!("{reply}: turn settled: {e}\n{}", harness.screen_contents())
            });
        let saved = files_ending_with(&fuigo_home, ".mcp.png");
        if drawn {
            harness
                .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
                .unwrap_or_else(|e| {
                    panic!(
                        "{reply}: {e}; saved previews {saved:?}\n{}",
                        harness.screen_contents()
                    )
                });
            assert!(!saved.is_empty(), "{reply}: the agent saved the preview");
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{reply}: no graphics");
            assert!(saved.is_empty(), "{reply}: nothing saved: {saved:?}");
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

/// Leave with Ctrl+Q twice, so the session is saved.
fn save_and_quit(harness: &mut PtyHarness) {
    harness.update(Duration::from_millis(500));
    harness.inject_keys(b"\x11").expect("ctrl-q once");
    harness.update(Duration::from_millis(200));
    harness.inject_keys(b"\x11").expect("ctrl-q confirm");
    harness.quit().expect("reap pager");
}

/// Run one turn in `env` (optionally a Read of `read` first) whose answer is `answer`, and return the harness after
/// the turn settled plus the Kitty image count from before the prompt.
async fn local_image_turn(
    env: &[(&str, &str)],
    read: bool,
    answer: &str,
) -> (ContentController, PtyHarness, usize) {
    local_image_turn_replying(env, None, read, answer).await
}

/// [`local_image_turn`] where the terminal answers the startup XTVERSION query with `xtversion`.
async fn local_image_turn_replying(
    env: &[(&str, &str)],
    xtversion: Option<&str>,
    read: bool,
    answer: &str,
) -> (ContentController, PtyHarness, usize) {
    let content = ContentController::start().await.expect("start content");
    let png = content.home().join("shot.png");
    write_noise_png(&png);
    let _read_turn = read.then(|| {
        expect_tool_turn(
            &content,
            "call_read_png",
            "read_file",
            json!({ "target_file": png.to_string_lossy() }).to_string(),
        )
    });
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} {answer}"));
    let mut harness = spawn(&content, env);
    if let Some(reply) = xtversion {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !harness.raw_output().windows(5).any(|w| w == b"\x1b[>0q") {
            assert!(
                Instant::now() < deadline,
                "no XTVERSION query for an unknown terminal"
            );
            harness.update(Duration::from_millis(20));
        }
        harness
            .inject_keys(format!("\x1bP>|{reply}\x1b\\").as_bytes())
            .expect("inject XTVERSION reply");
        harness.update(Duration::from_millis(500));
    }
    let before = harness.count_kitty_graphics();
    harness
        .inject_keys(format!("{PROMPT}\r").as_bytes())
        .expect("submit prompt");
    harness
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("{env:?}: turn settled: {e}\n{}", harness.screen_contents()));
    (content, harness, before)
}

/// A screenshot saved in the workspace and linked in the answer (relative markdown link) draws a Kitty-graphics
/// thumbnail under the answer in Ghostty, with or without TERM_PROGRAM; the link text stays; a terminal without
/// graphics gets no image escapes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn answer_link_to_a_local_png_draws_a_thumbnail_in_ghostty_only() {
    for (env, drawn) in [
        (GHOSTTY, true),
        (GHOSTTY_TERM_ONLY, true),
        (PLAIN_XTERM, false),
    ] {
        let (_content, mut harness, before) =
            local_image_turn(env, false, "saved [the screenshot](shot.png).").await;
        assert!(
            harness.contains_text("the screenshot"),
            "{env:?}: the link text stays\n{}",
            harness.screen_contents()
        );
        if drawn {
            harness
                .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
                .unwrap_or_else(|e| panic!("{env:?}: {e}\n{}", harness.screen_contents()));
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{env:?}: no graphics");
        }
    }
}

/// A png the Read tool opens draws a Kitty-graphics thumbnail under the Read row in Ghostty; a terminal without
/// graphics gets no image escapes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn read_of_a_png_draws_a_thumbnail_in_ghostty_only() {
    for (env, drawn) in [(GHOSTTY, true), (PLAIN_XTERM, false)] {
        let (_content, mut harness, before) = local_image_turn(env, true, "looked at it.").await;
        if drawn {
            harness
                .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
                .unwrap_or_else(|e| panic!("{env:?}: {e}\n{}", harness.screen_contents()));
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{env:?}: no graphics");
        }
    }
}

/// Over SSH only TERM survives (often downgraded to xterm-256color), so the pager learns the terminal from its
/// XTVERSION reply: Ghostty's reply turns thumbnails on, another terminal's reply keeps the link text only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn ghostty_over_ssh_is_known_by_its_self_report() {
    const SSH_XTERM: &[(&str, &str)] = &[
        ("TERM", "xterm-256color"),
        ("TERM_PROGRAM", ""),
        ("GHOSTTY_RESOURCES_DIR", ""),
        ("KITTY_WINDOW_ID", ""),
        ("WEZTERM_VERSION", ""),
        ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
        ("SSH_TTY", "/dev/pts/0"),
    ];
    for (reply, drawn) in [("ghostty 1.2.3", true), ("XTerm(388)", false)] {
        let (_content, mut harness, before) =
            local_image_turn_replying(SSH_XTERM, Some(reply), false, "saved [it](shot.png).").await;
        if drawn {
            harness
                .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
                .unwrap_or_else(|e| panic!("{reply}: {e}\n{}", harness.screen_contents()));
        } else {
            harness.update(Duration::from_secs(2));
            assert_eq!(harness.count_kitty_graphics(), 0, "{reply}: no graphics");
        }
    }
}

/// The agent Reads its screenshot and then links the same file: the Read row shows it and the answer keeps the link
/// text, so the one terminal image (ids are keyed by file) is never pulled between two rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn a_file_read_and_linked_shows_once() {
    let (content, mut harness, before) =
        local_image_turn(GHOSTTY, true, "here it is: [shot](shot.png).").await;
    harness
        .wait_for_kitty_graphics(before + 1, Duration::from_secs(20))
        .unwrap_or_else(|e| panic!("{e}\n{}", harness.screen_contents()));
    harness.update(Duration::from_secs(2));
    let (placed, blind) = kitty_shown_images(harness.raw_output());
    assert_eq!(placed.len(), 1, "one image on screen: {placed:?}");
    assert!(
        blind.is_empty(),
        "no placement of an image the terminal lacks: {blind:?}"
    );
    assert!(
        harness.contains_text("shot"),
        "{}",
        harness.screen_contents()
    );
    save_and_quit(&mut harness);

    // `--continue` replays the Read and then the answer: still one picture, and nothing claims the file changed
    let mut resumed = spawn_sized(&content, GHOSTTY, 90, 120, &["--continue"], "here it is");
    wait_for_shown_images(&mut resumed, 1, Duration::from_secs(30), "--continue");
    resumed.update(Duration::from_secs(2));
    assert!(
        resumed.contains_text(PROMPT) && !resumed.contains_text("Image changed"),
        "{}",
        resumed.screen_contents()
    );
    resumed.quit().expect("quit pager");
}

/// The agent takes a screenshot and Reads it, rewrites it and Reads it again: each Read row shows its own image (the
/// rewritten file is uploaded under another id), so the first row keeps the pixels it showed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn a_screenshot_read_again_after_a_rewrite_shows_in_both_rows() {
    let content = ContentController::start().await.expect("start content");
    let png = content.home().join("shot.png");
    write_noise_png(&png);
    let read = |call_id: &str| {
        expect_tool_turn(
            &content,
            call_id,
            "read_file",
            json!({ "target_file": png.to_string_lossy() }).to_string(),
        )
    };
    let _first_read = read("call_read_v1");
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} looked at it."));
    let mut harness = spawn_sized(&content, GHOSTTY, 90, 120, &[], WELCOME_SCREEN_SENTINEL);
    harness
        .inject_keys(format!("{PROMPT}\r").as_bytes())
        .expect("submit prompt");
    harness
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("first turn settled: {e}\n{}", harness.screen_contents()));
    wait_for_shown_images(
        &mut harness,
        1,
        Duration::from_secs(20),
        "after the first Read",
    );

    // Another size, so the rewrite is a new version however coarse the file clock is
    image::RgbaImage::from_fn(48, 40, |x, y| {
        image::Rgba([(x * 5) as u8, (y * 6) as u8, 7, 255])
    })
    .save_with_format(&png, image::ImageFormat::Png)
    .expect("rewrite png fixture");
    let _second_read = read("call_read_v2");
    content.set_response("Second look done.".to_owned());
    harness.inject_keys(b"go again\r").expect("submit again");
    harness
        .wait_for_text("Second look done", Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("second turn settled: {e}\n{}", harness.screen_contents()));
    // The new prompt pins to the top of the screen, so the first row is scrolled off and its image released
    wait_for_shown_images(
        &mut harness,
        1,
        Duration::from_secs(20),
        "after the second Read",
    );
    harness
        .inject_keys("\x1b[<64;40;12M".repeat(40).as_bytes())
        .expect("wheel up");
    wait_for_shown_images(
        &mut harness,
        2,
        Duration::from_secs(20),
        "scrolled back to the first Read",
    );
    save_and_quit(&mut harness);

    // `--continue` replays both rows against the rewritten file: the later row has the picture, the first is text
    let mut resumed = spawn_sized(
        &content,
        GHOSTTY,
        90,
        120,
        &["--continue"],
        "Second look done",
    );
    wait_for_shown_images(&mut resumed, 1, Duration::from_secs(30), "--continue");
    resumed
        .inject_keys("\x1b[<64;40;12M".repeat(40).as_bytes())
        .expect("wheel up");
    resumed
        .wait_for_text(PROMPT, Duration::from_secs(20))
        .unwrap_or_else(|e| panic!("the top: {e}\n{}", resumed.screen_contents()));
    resumed.update(Duration::from_secs(2));
    assert!(
        !resumed.contains_text("Image changed"),
        "{}",
        resumed.screen_contents()
    );
    wait_for_shown_images(
        &mut resumed,
        1,
        Duration::from_secs(20),
        "--continue, scrolled to the first Read",
    );
    resumed.quit().expect("quit pager");
}

/// A wide picture, so growing it is limited by the width and its button row stays on screen.
fn write_wide_png(path: &Path) {
    image::RgbaImage::from_fn(256, 32, |x, y| {
        let v = (x * 7 + y * 31 + x * y) as u8;
        image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
    })
    .save_with_format(path, image::ImageFormat::Png)
    .expect("write png fixture");
}

/// The last Kitty placement in `raw`: `(row, col, cols, rows)`, the cursor cell (1-based) it was placed at and its size.
fn last_placement(raw: &[u8]) -> Option<(u16, u16, u16, u16)> {
    let text = String::from_utf8_lossy(raw);
    let mut last = None;
    for (at, _) in text.match_indices("\x1b_Ga=p,") {
        let cursor = text[..at].rfind("\x1b[")?;
        let Some((row, col)) = text[cursor + 2..at]
            .strip_suffix('H')
            .and_then(|rc| rc.split_once(';'))
        else {
            continue;
        };
        let params = &text[at + 3..];
        let params = &params[..params.find(['\x1b', ';'])?];
        let num = |k: &str| {
            params
                .split(',')
                .find_map(|kv| kv.strip_prefix(k)?.strip_prefix('='))?
                .parse::<u16>()
                .ok()
        };
        if let (Ok(row), Ok(col), Some(cols), Some(rows)) =
            (row.parse(), col.parse(), num("c"), num("r"))
        {
            last = Some((row, col, cols, rows));
        }
    }
    last
}

/// Click the cell `(row, col)` (1-based) with the left mouse button.
fn click(harness: &mut PtyHarness, row: u16, col: u16) {
    harness
        .inject_keys(format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").as_bytes())
        .expect("click");
}

/// Pump the PTY until the last placement's size differs from `from`, and return that placement.
fn wait_for_resized_placement(
    harness: &mut PtyHarness,
    from: (u16, u16, u16, u16),
    what: &str,
) -> (u16, u16, u16, u16) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(now) = last_placement(harness.raw_output())
            && (now.2, now.3) != (from.2, from.3)
        {
            harness.update(Duration::from_millis(500));
            return last_placement(harness.raw_output()).expect("placed");
        }
        if Instant::now() >= deadline {
            panic!(
                "{what}: placement stayed {from:?}\n{}",
                harness.screen_contents()
            );
        }
        harness.update(Duration::from_millis(100));
    }
}

/// A picture starts small and framed; a click on it grows it in place (same uploaded image, new size, its top edge
/// where it was), a click on the grown picture shrinks it back. Exactly one image stays shown and its pixels went out once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn a_click_grows_a_picture_in_place_and_a_second_click_shrinks_it() {
    let content = ContentController::start().await.expect("start content");
    let png = content.home().join("shot.png");
    write_wide_png(&png);
    seed_image_server(&content, SH_IMAGE_SERVER, &[&png]);
    let _tool_turn = expect_tool_turn(
        &content,
        "call_shot",
        "use_tool",
        json!({ "tool_name": "pw__shot", "tool_input": {} }).to_string(),
    );
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} screenshot taken."));
    let mut harness = spawn_sized(&content, GHOSTTY, 40, 120, &[], WELCOME_SCREEN_SENTINEL);
    harness
        .inject_keys(format!("{PROMPT}\r").as_bytes())
        .expect("submit prompt");
    harness
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("turn settled: {e}\n{}", harness.screen_contents()));
    wait_for_shown_images(&mut harness, 1, Duration::from_secs(20), "small picture");
    harness.update(Duration::from_millis(500));

    let small = last_placement(harness.raw_output()).expect("placed");
    assert!(small.2 <= 28 && small.3 <= 8, "small: {small:?}");
    assert!(
        harness.contains_text("\u{256d}"),
        "framed:\n{}",
        harness.screen_contents()
    );
    assert!(
        !harness.contains_text("[Copy]"),
        "no button row while small"
    );

    click(&mut harness, small.0 + 1, small.1 + 1);
    let big = wait_for_resized_placement(&mut harness, small, "click grows it");
    assert!(
        big.2 > small.2 && big.3 > small.3,
        "grown: {big:?} from {small:?}"
    );
    assert_eq!((big.0, big.1), (small.0, small.1), "the top edge stays");
    assert!(
        harness.contains_text("[Copy]"),
        "expanded shows its buttons"
    );
    wait_for_shown_images(&mut harness, 1, Duration::from_secs(10), "grown picture");

    click(&mut harness, big.0 + 1, big.1 + 1);
    let back = wait_for_resized_placement(&mut harness, big, "click shrinks it");
    assert_eq!((back.2, back.3), (small.2, small.3), "shrunk back");
    wait_for_shown_images(&mut harness, 1, Duration::from_secs(10), "shrunk picture");
    let raw = String::from_utf8_lossy(harness.raw_output());
    assert_eq!(raw.matches("\x1b_Ga=t,").count(), 1, "pixels sent once");
}

/// A tall picture, so its grown size is limited by the height of the window.
fn write_tall_png(path: &Path) {
    image::RgbaImage::from_fn(64, 256, |x, y| {
        let v = (x * 5 + y * 3 + x * y) as u8;
        image::Rgba([v, v.wrapping_mul(7), v ^ 0x33, 255])
    })
    .save_with_format(path, image::ImageFormat::Png)
    .expect("write png fixture");
}

/// A picture pasted into a prompt, grown with a click, stays on screen while the transcript is scrolled a row at a time
/// past the prompt's top: the pinned header does not swallow the grown picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
#[cfg(unix)]
async fn a_grown_picture_under_a_sent_prompt_stays_drawn_when_scrolled() {
    let content = ContentController::start().await.expect("start content");
    let png = content.home().join("pasted-tall.png");
    write_tall_png(&png);
    content.set_response(format!("{MOCK_RESPONSE_SENTINEL} looked."));
    let mut harness = spawn_sized(&content, GHOSTTY, 40, 120, &[], WELCOME_SCREEN_SENTINEL);
    paste_images(&mut harness, &[&png]);
    harness.inject_keys(b"\r").expect("submit");
    harness
        .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("turn settled: {e}\n{}", harness.screen_contents()));
    wait_for_shown_images(&mut harness, 1, Duration::from_secs(20), "small picture");
    harness.update(Duration::from_millis(500));

    let small = last_placement(harness.raw_output()).expect("placed");
    click(&mut harness, small.0 + 1, small.1 + 1);
    let big = wait_for_resized_placement(&mut harness, small, "click grows it");
    assert!(big.3 > small.3, "grown: {big:?} from {small:?}");

    // One wheel notch at a time in both directions: the grown picture's frame stays on screen
    let side_rows = format!("\u{2502}{}\u{2502}", " ".repeat(usize::from(big.2)));
    let shown = |harness: &PtyHarness| {
        harness
            .screen_contents()
            .lines()
            .filter(|l| l.contains(&side_rows))
            .count()
    };
    assert!(
        shown(&harness) >= 5,
        "grown picture rows:\n{}",
        harness.screen_contents()
    );
    for (notch, label) in [
        (b"\x1b[<64;40;12M".as_slice(), "up"),
        (b"\x1b[<65;40;12M".as_slice(), "down"),
    ] {
        for n in 0..4 {
            harness.inject_keys(notch).expect("wheel");
            harness.update(Duration::from_millis(400));
            assert!(
                shown(&harness) >= 5,
                "the picture is gone after wheel {label} {n}\n{}",
                harness.screen_contents()
            );
        }
    }
    harness.quit().expect("quit pager");
}
