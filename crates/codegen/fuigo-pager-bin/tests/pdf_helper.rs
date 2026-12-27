use std::io::Write;
use std::process::{Command, Stdio};

#[path = "../../fuigo-tools/src/implementations/read_file/pdf/fixture.rs"]
mod fixture;

fn pager() -> Command {
    let path = std::env::var_os("PAGER_BINARY")
        .map(|path| std::path::absolute(path).unwrap())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fuigo-pager").into());
    let mut cmd = Command::new(path);
    cmd.env_clear();
    #[cfg(target_os = "linux")]
    fuigo_tty_utils::child_limits::single_arena(&mut cmd);
    #[cfg(windows)]
    cmd.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    cmd
}

#[test]
fn the_private_reader_runs_before_startup_and_ignores_test_variables() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let bytes = fixture::make_test_pdf(&["Alpha", "Beta"]);
    let header = serde_json::to_vec(&("All", bytes.len())).unwrap();
    #[allow(
        clippy::disallowed_methods,
        reason = "one bounded test child waited below"
    )]
    let mut child = pager()
        .current_dir(dir.path())
        .env("FUIGO_HOME", &home)
        .env("PDF_TEST_CHILD", "abort")
        .arg("__pdf-read")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(&(header.len() as u32).to_be_bytes())
        .unwrap();
    input.write_all(&header).unwrap();
    input.write_all(&bytes).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(!home.exists());
    let result = output.stdout;
    assert_eq!(&result[..4], b"PDF\x01");
    assert!(result[4] <= 1);
    let n = u32::from_be_bytes(result[5..9].try_into().unwrap()) as usize;
    let header: serde_json::Value = serde_json::from_slice(&result[9..9 + n]).unwrap();
    let text = std::str::from_utf8(&result[9 + n..]).unwrap();
    assert_eq!(header, serde_json::json!({"All": text.len()}));
    assert!(text.contains("Alpha") && text.contains("-- 2 of 2 --"));
}

#[test]
fn private_reader_is_absent_from_help_and_completions() {
    let root = tempfile::tempdir().unwrap();
    for args in [
        &["--help"][..],
        &["completions", "bash"],
        &["completions", "fish"],
        &["completions", "zsh"],
    ] {
        let out = pager()
            .args(args)
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("FUIGO_HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(out.status.success() && !out.stdout.is_empty(), "{args:?}");
        for bytes in [out.stdout, out.stderr] {
            assert!(!String::from_utf8_lossy(&bytes).contains("__pdf-read"));
        }
    }
    for arg in ["--abort", "--hang", "input.pdf"] {
        let out = pager().args(["__pdf-read", arg]).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
}
