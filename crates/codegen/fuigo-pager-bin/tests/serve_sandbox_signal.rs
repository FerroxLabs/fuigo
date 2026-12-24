//! A signal sent to a sandboxed Fuigo reaches the sandbox wrapper, the process the user started. The Fuigo inside ends
//! with it. Skipped where there is no sandbox, unless it is required.
#![cfg(target_os = "linux")]

use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::time::{Duration, Instant};

use fuigo_test_support::TestSandbox;
use fuigo_tty_utils::ProcessScope;

/// Every process below `pid`.
fn below(pid: u32) -> Vec<u32> {
    let list = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"));
    let children = list.unwrap_or_default();
    children
        .split_whitespace()
        .map(|child| child.parse().expect("a pid"))
        .flat_map(|child| [vec![child], below(child)].concat())
        .collect()
}

fn runs(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    done()
}

fn send(signal: &str, pid: u32) {
    let kill = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .status();
    assert!(kill.expect("kill").success());
}

/// Starts Fuigo under strict, signals the wrapper once `up`, and checks that nothing is left. False: no sandbox here.
#[allow(clippy::print_stderr, reason = "test code: says why it skipped")]
async fn ends_with_its_wrapper(
    sandbox: &TestSandbox,
    args: &[&str],
    signal: &str,
    up: impl FnMut() -> bool,
) -> bool {
    let scope = ProcessScope::new();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_fuigo-pager"));
    sandbox.apply_to_tokio_command(&mut command);
    command
        .args(["--trust", "--sandbox", "strict"])
        .args(args)
        .current_dir(sandbox.workspace())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A test run started in the background ignores SIGINT, and one under nohup SIGHUP; a child would inherit that
    // SAFETY: signal is async-signal-safe
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            Ok(())
        })
    };
    let (mut wrapper, _group) = scope.spawn(command).expect("start Fuigo");
    let pid = wrapper.id().expect("its pid");
    let up = within(Duration::from_secs(60), up);
    let inside = below(pid);
    if up && inside.is_empty() && std::env::var("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_err() {
        eprintln!("SKIP: no sandbox wrapper here");
        wrapper.kill().await.expect("stop Fuigo");
        return false;
    }
    send(signal, pid);
    let ended = within(Duration::from_secs(20), || {
        wrapper.try_wait().expect("its state").is_some() && !inside.iter().any(|pid| runs(*pid))
    });
    for pid in inside.iter().filter(|pid| runs(**pid)) {
        send("-KILL", *pid);
    }
    let _ = wrapper.kill().await;
    assert!(up && !inside.is_empty(), "{args:?} did not start");
    assert!(
        ended,
        "{args:?} {signal}: Fuigo went on without its wrapper"
    );
    true
}

#[tokio::test]
async fn a_signal_to_the_sandbox_wrapper_ends_the_server() {
    let sandbox = TestSandbox::new();
    for signal in ["-TERM", "-INT", "-HUP"] {
        let bind = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = bind.local_addr().expect("its address");
        drop(bind);
        let bind = addr.to_string();
        let args = ["agent", "serve", "--secret", "s", "--bind", &bind];
        let up = || TcpStream::connect(addr).is_ok();
        if !ends_with_its_wrapper(&sandbox, &args, signal, up).await {
            return;
        }
        TcpListener::bind(addr).expect("the port is free again");
    }
}

/// The model never answers, so only the signal can end the run.
#[tokio::test]
async fn a_signal_to_the_sandbox_wrapper_ends_a_headless_run() {
    let model = TcpListener::bind("127.0.0.1:0").expect("a free port");
    model.set_nonblocking(true).expect("nonblocking");
    let mut sandbox = TestSandbox::new();
    sandbox.set_mock_url(format!(
        "http://{}/v1",
        model.local_addr().expect("address")
    ));
    for signal in ["-TERM", "-INT", "-HUP"] {
        let mut open = Vec::new();
        let up = || {
            open.extend(model.accept());
            !open.is_empty()
        };
        if !ends_with_its_wrapper(&sandbox, &["-p", "hi"], signal, up).await {
            return;
        }
        while model.accept().is_ok() {}
    }
}
