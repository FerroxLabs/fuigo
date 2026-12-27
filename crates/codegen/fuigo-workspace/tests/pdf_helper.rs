use std::io::Write;
use std::process::{Command, Stdio};

fn server() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fuigo-workspace-server"));
    cmd.env_clear();
    #[cfg(target_os = "linux")]
    fuigo_tty_utils::child_limits::single_arena(&mut cmd);
    #[cfg(windows)]
    cmd.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    cmd
}

#[test]
fn private_reader_accepts_only_stdin_before_server_startup() {
    let pdf = fuigo_tools::implementations::read_file::make_test_pdf(&["Alpha", "Beta"]);
    let header = serde_json::to_vec(&(serde_json::json!({"Text": "2"}), pdf.len())).unwrap();
    #[allow(
        clippy::disallowed_methods,
        reason = "one bounded test child waited below"
    )]
    let mut child = server()
        .arg("__pdf-read")
        .env("PDF_TEST_CHILD", "abort")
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
    input.write_all(&pdf).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty());
    assert_eq!(&out.stdout[..4], b"PDF\x01");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--- Page 2 ---") && text.contains("Beta") && !text.contains("Alpha"));
    for arg in ["--abort", "--hang", "input.pdf"] {
        let out = server().args(["__pdf-read", arg]).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    let help = server().arg("--help").output().unwrap();
    assert!(help.status.success());
    for bytes in [help.stdout, help.stderr] {
        assert!(!String::from_utf8_lossy(&bytes).contains("__pdf-read"));
    }
}
