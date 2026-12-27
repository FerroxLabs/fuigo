#![allow(
    clippy::disallowed_methods,
    reason = "self-exec fixtures use isolated temporary files and inherit the tested process group"
)]

use std::io::{Read, Write};
use std::path::Path;

use super::*;
use crate::implementations::read_file::pdf::{handle_pdf, make_test_pdf, pdf_cursor_text};

const TEST_LIMIT: u64 = 128 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(10);

fn fixture(case: &str) -> Command {
    let mut cmd = command().unwrap();
    cmd.env("PDF_TEST_CHILD", case);
    cmd
}

fn frame(header: Header, data: &[u8]) {
    let header = serde_json::to_vec(&header).unwrap();
    let mut out = io::stdout().lock();
    out.write_all(&(header.len() as u32).to_be_bytes()).unwrap();
    out.write_all(&header).unwrap();
    out.write_all(data).unwrap();
    out.flush().unwrap();
}

pub(super) fn child(case: &str) {
    match case {
        "1" => return,
        "environment" => {
            for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "FUIGO_API_KEY"] {
                assert!(std::env::var_os(name).is_none());
            }
            #[cfg(windows)]
            assert!(std::env::var_os("SystemRoot").is_some());
            assert_eq!(std::env::var("XDG_DATA_HOME").unwrap(), "user-fonts");
            return;
        }
        "descendant" => {
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(1);
        }
        "memory" => {
            io::stdin().read_exact(&mut [0]).unwrap();
            assert!(worker::install_limits(TEST_LIMIT));
            let mut chunks = Vec::with_capacity(48);
            for _ in 0..48 {
                let mut chunk = Vec::<u8>::new();
                if chunk.try_reserve_exact(4 << 20).is_err() {
                    std::process::exit(4);
                }
                chunk.resize(4 << 20, 1);
                chunks.push(chunk);
                std::hint::black_box(&chunks);
            }
            std::thread::sleep(Duration::from_millis(500));
            std::process::exit(0);
        }
        _ => {}
    }
    let mut out = io::stdout();
    out.write_all(VERSION).unwrap();
    out.write_all(&[u8::from(case != "unlimited")]).unwrap();
    out.flush().unwrap();

    if case == "stdin" {
        io::stdin().read_exact(&mut [0]).unwrap();
    } else {
        io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
    }
    match case {
        "stdin" | "stdout" | "hang" => {
            if case == "stdout" {
                frame(Header::All(10), b"part");
            }
            let mut descendant = std::process::Command::new(std::env::current_exe().unwrap())
                .args(std::env::args_os().skip(1))
                .env("PDF_TEST_CHILD", "descendant")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let marker = std::env::var_os("PDF_TEST_MARKER").unwrap();
            let ids = format!("{} {}", std::process::id(), descendant.id());
            std::fs::write(marker, ids).unwrap();
            if case == "hang" {
                loop {
                    std::thread::park();
                }
            }
            let _ = descendant.wait();
        }
        "abort" => std::process::abort(),
        "nonzero" => {
            frame(Header::All(2), b"ok");
            std::process::exit(1);
        }
        "empty" => {}
        "truncated" => frame(Header::All(42), b"part"),
        "trailing" => frame(Header::All(2), b"abc"),
        "utf8" => frame(Header::All(1), &[255]),
        "unexpected" => frame(Header::Text(1, 2), b"abc"),
        "too much text" => frame(Header::All(32 * 1024 * 1024 + 1), &[]),
        "too much error" => frame(Header::Error(8193), &[]),
        "malformed" => out.write_all(b"\0\0\0\x01{").unwrap(),
        "oversized" => out.write_all(&u32::MAX.to_be_bytes()).unwrap(),
        "unlimited" => frame(Header::All(2), b"ok"),
        "partial" => {
            let data = b"/9j/2Q==";
            frame(
                Header::Images {
                    total: 3,
                    pages: vec![(1, 8), (3, 8)],
                    missing: vec![2],
                },
                &[data.as_slice(), data.as_slice()].concat(),
            );
        }
        _ => panic!("unknown fixture"),
    }
    out.flush().unwrap();
    std::process::exit(0);
}

async fn simulate(case: &str) -> Result<ReadFileOutput, String> {
    run(fixture(case), vec![], Operation::All, WAIT, TEST_LIMIT).await
}

#[tokio::test]
async fn broken_replies_never_return_partial_results() {
    for case in [
        "empty",
        "truncated",
        "trailing",
        "utf8",
        "unexpected",
        "too much text",
        "too much error",
        "malformed",
        "oversized",
    ] {
        let error = simulate(case).await.unwrap_err();
        assert_eq!(error, INVALID, "{case}");
    }
    assert!(!Header::All((32 << 20) + 1).valid(&Operation::All));
    assert!(!Header::Error(8193).valid(&Operation::All));
    for (a, b) in [(128 << 20, 4), (usize::MAX - 3, 8)] {
        let header = Header::Images {
            total: 2,
            pages: vec![(1, a), (2, b)],
            missing: vec![],
        };
        assert!(!header.valid(&Operation::Images(None)));
    }
    assert!(!Header::Text(16 << 20, (16 << 20) + 1).valid(&Operation::Text(None)));
}

#[tokio::test]
async fn an_abort_is_followed_by_a_successful_read() {
    assert_eq!(simulate("nonzero").await.unwrap_err(), STOPPED);
    assert_eq!(simulate("abort").await.unwrap_err(), STOPPED);
    let text = pdf_cursor_text(make_test_pdf(&["Next"])).await.unwrap();
    assert!(text.contains("Next"));
}

#[tokio::test]
async fn a_missing_executable_returns_one_error() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = Command::new(dir.path().join("absent"));
    let error = run(
        cmd,
        make_test_pdf(&["Read"]),
        Operation::All,
        WAIT,
        TEST_LIMIT,
    )
    .await
    .unwrap_err();
    assert_eq!(error, START_FAILED);
}

#[tokio::test]
async fn a_missing_memory_limit_still_allows_the_read() {
    let ReadFileOutput::FileContent(text) = simulate("unlimited").await.unwrap() else {
        panic!("expected text");
    };
    assert_eq!(text.raw_output, "ok");
}

#[cfg(windows)]
#[tokio::test]
async fn refused_job_assignment_still_permits_a_read() {
    let result = run(
        command().unwrap(),
        make_test_pdf(&["Time only"]),
        Operation::All,
        WAIT,
        0,
    )
    .await
    .unwrap();
    assert!(
        matches!(result, ReadFileOutput::FileContent(fc) if fc.raw_output.contains("Time only"))
    );
}

#[tokio::test]
async fn provider_variables_stay_in_the_parent() {
    use fuigo_test_support::env::{EnvGuard, rerun_in_own_process};
    if rerun_in_own_process() {
        return;
    }
    let _a = EnvGuard::set("OPENAI_API_KEY", "dummy");
    let _b = EnvGuard::set("ANTHROPIC_API_KEY", "dummy");
    let _c = EnvGuard::set("FUIGO_API_KEY", "dummy");
    let _d = EnvGuard::set("XDG_DATA_HOME", "user-fonts");
    let result = run(
        fixture("environment"),
        make_test_pdf(&["Clean"]),
        Operation::All,
        WAIT,
        worker::MEMORY_LIMIT,
    )
    .await
    .unwrap();
    assert!(matches!(result, ReadFileOutput::FileContent(fc) if fc.raw_output.contains("Clean")));
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[tokio::test]
async fn allocation_stops_at_the_test_ceiling() {
    let mut child = fixture("memory").spawn().unwrap();
    let group = attach(&child, TEST_LIMIT).unwrap();
    assert!(global_process_scope().register(&group));
    child.stdin.take().unwrap().write_all(&[1]).await.unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .unwrap()
        .unwrap();
    #[cfg(target_os = "macos")]
    assert_eq!(status.code(), Some(3));
    #[cfg(any(target_os = "linux", windows))]
    assert_eq!(status.code(), Some(4));
}

#[cfg(unix)]
fn gone(pid: u32, leader: bool) -> bool {
    if leader {
        !fuigo_test_support::leader::pid_alive(pid)
    } else {
        fuigo_tty_utils::process_not_running(pid)
    }
}

#[cfg(windows)]
fn gone(pid: u32, _leader: bool) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the handle is used for one nonblocking wait and closed here.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(handle) => {
                let done = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(handle);
                done
            }
            Err(error) => error.code() == windows::core::HRESULT::from_win32(87),
        }
    }
}

async fn pids(path: &Path) -> (u32, u32) {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(ids) = std::fs::read_to_string(path)
                && let Some((parent, child)) = ids.split_once(' ')
            {
                return (parent.parse().unwrap(), child.parse().unwrap());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not reach the blocked pipe")
}

async fn assert_gone((parent, child): (u32, u32)) {
    tokio::time::timeout(WAIT, async {
        while !gone(parent, true) || !gone(child, false) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the process tree was not reclaimed");
}

#[tokio::test]
async fn a_timed_out_pdf_says_what_to_try_instead() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ids");
    let mut cmd = fixture("hang");
    cmd.env("PDF_TEST_MARKER", &path);
    let msg = run(
        cmd,
        vec![],
        Operation::All,
        Duration::from_secs(2),
        TEST_LIMIT,
    )
    .await
    .unwrap_err();
    assert!(
        msg.contains("timed out") && msg.contains("format='text'"),
        "{msg}"
    );
    assert_gone(pids(&path).await).await;
}

#[tokio::test]
async fn cancelling_either_pipe_reclaims_the_tree() {
    for case in ["stdin", "stdout"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ids");
        let mut cmd = fixture(case);
        cmd.env("PDF_TEST_MARKER", &path);
        let mut read = Box::pin(run(cmd, vec![0; 8 << 20], Operation::All, WAIT, TEST_LIMIT));
        let ids = tokio::select! {
            result = &mut read => panic!("read finished early: {result:?}"),
            ids = pids(&path) => ids,
        };
        assert!(!gone(ids.0, true) && !gone(ids.1, false));
        drop(read);
        assert_gone(ids).await;
    }
}

#[tokio::test]
async fn waiting_for_a_slot_does_not_spend_the_deadline() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    assert_eq!(SLOTS.available_permits(), 2);
    let slots = SLOTS.acquire_many(2).await.unwrap();
    let mut read = Box::pin(run(
        fixture("unlimited"),
        vec![],
        Operation::All,
        Duration::from_secs(1),
        TEST_LIMIT,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(1100), &mut read)
            .await
            .is_err()
    );
    drop(slots);
    read.await.unwrap();
}

#[tokio::test]
async fn complete_results_match_direct_extraction() {
    let path = Path::new("source.pdf");
    let bytes = make_test_pdf(&["First", "Second", "Third"]);
    assert_eq!(
        pdf_cursor_text(bytes.clone()).await.unwrap(),
        worker::extract_pdf_plain_text_cursor(bytes.clone()).unwrap()
    );
    let pages = "3,1,1";
    for format in ["text", "image"] {
        let mut expected = if format == "text" {
            worker::extract_pdf_text(bytes.clone(), Some(pages)).unwrap()
        } else {
            worker::render_pdf_pages(bytes.clone(), Some(pages), bytes.len()).unwrap()
        };
        if let ReadFileOutput::FileContent(fc) = &mut expected {
            fc.absolute_path = path.to_owned();
        }
        let actual = handle_pdf(bytes.clone(), path, Some(pages.into()), Some(format))
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    let many = make_test_pdf(&["Page"; 21]);
    for pages in [None, Some("1-21"), Some("22"), Some("1-20")] {
        let expected = worker::extract_pdf_text(many.clone(), pages);
        let actual = read(many.clone(), Operation::Text(pages.map(str::to_owned))).await;
        assert_eq!(
            actual.map(|v| serde_json::to_value(v).unwrap()),
            expected.map(|v| serde_json::to_value(v).unwrap())
        );
    }
    assert_eq!(
        pdf_cursor_text(many.clone()).await.unwrap(),
        worker::extract_pdf_plain_text_cursor(many).unwrap()
    );
}

#[tokio::test]
async fn missing_pages_keep_their_positions_and_marker() {
    let output = run(
        fixture("partial"),
        vec![0; 7],
        Operation::Images(None),
        WAIT,
        TEST_LIMIT,
    )
    .await
    .unwrap();
    let ReadFileOutput::PdfPageImages(images) = output else {
        panic!("expected images");
    };
    let (pages, missing_pages) = worker::draw_pages(&[0, 1, 2], |i| match i {
        1 => Err("missing".into()),
        _ => Ok(vec![255, 216, 255, 217]),
    })
    .unwrap();
    let expected = PdfPageImages {
        pages,
        total_pages: 3,
        file_size: 7,
        missing_pages,
    };
    assert_eq!(images.missing_note(), expected.missing_note());
    assert_eq!(
        serde_json::to_value(images).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[tokio::test]
async fn the_helper_outlives_the_thread_that_started_it() {
    let runtime = tokio::runtime::Handle::current();
    let mut child = tokio::task::spawn_blocking(move || {
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            let mut child = command().unwrap().spawn().unwrap();
            runtime.block_on(async {
                let stdout = child.stdout.as_mut().unwrap();
                // The version follows the limits, so by now everything is installed.
                while stdout.read_u8().await.unwrap() != worker::VERSION[0] {}
            });
            child
        })
        .join()
        .unwrap()
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
}
