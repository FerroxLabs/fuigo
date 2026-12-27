use std::io;
use std::process::Stdio;
use std::sync::{Arc, Once};
use std::time::Duration;

use fuigo_tty_utils::{KILL_REAP_TIMEOUT, ProcessGroup, global_process_scope, reap_killed_bounded};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Semaphore, SemaphorePermit};

use super::worker::{self, Header, MAX_HEADER, Operation, VERSION};
use super::{MAX_PDF_BYTES, PDF_PROCESS_TIMEOUT};
use crate::types::output::{FileContent, PdfPageImage, PdfPageImages, ReadFileOutput};

static SLOTS: Semaphore = Semaphore::const_new(2);
/// What the font lookup reads. Without these a page loses the fonts installed for this user only.
const FONT_ENV: &[&str] = &[
    "SystemRoot",
    "HOME",
    "USERPROFILE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "FONTCONFIG_FILE",
];
const START_FAILED: &str = "Could not start the PDF helper. Restart the application and try again.";
const STOPPED: &str = "PDF helper stopped unexpectedly or exceeded its memory limit.";
const INVALID: &str = "Invalid or incomplete PDF helper reply.";

fn warn_unlimited() {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| tracing::warn!("PDF memory limit unavailable, continuing with time limit"));
}

fn command() -> io::Result<Command> {
    #[cfg(not(test))]
    if !worker::HOST.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fuigo_tty_utils::null_stdio())
        .kill_on_drop(true);
    for name in FONT_ENV {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    #[cfg(target_os = "linux")]
    fuigo_tty_utils::child_limits::single_arena(cmd.as_std_mut());
    #[cfg(not(test))]
    cmd.arg(worker::SUBCOMMAND);
    #[cfg(test)]
    cmd.env("PDF_TEST_CHILD", "1").args([
        "--exact",
        "implementations::read_file::pdf::process::child_entry",
        "--ignored",
        "--quiet",
        "--nocapture",
    ]);
    fuigo_tty_utils::detach_command(&mut cmd);
    fuigo_sandbox::child_net::restrict_child_network(&mut cmd);
    Ok(cmd)
}

#[cfg(test)]
#[test]
#[ignore = "self-exec child"]
fn child_entry() {
    if let Ok(case) = std::env::var("PDF_TEST_CHILD") {
        tests::child(&case);
        std::process::exit(i32::from(worker::run(worker::MEMORY_LIMIT).is_err()));
    }
}

pub(super) async fn read(bytes: Vec<u8>, op: Operation) -> Result<ReadFileOutput, String> {
    let cmd = command().map_err(|_| START_FAILED)?;
    run(cmd, bytes, op, PDF_PROCESS_TIMEOUT, worker::MEMORY_LIMIT).await
}

fn attach(child: &Child, memory_limit: u64) -> io::Result<Arc<ProcessGroup>> {
    #[cfg(all(test, windows))]
    if memory_limit == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    ProcessGroup::new().and_then(|mut group| {
        #[cfg(windows)]
        if group.set_job_memory_limit(memory_limit as usize).is_err() {
            warn_unlimited();
        }
        #[cfg(not(windows))]
        let _ = memory_limit;
        group.attach(child)?;
        Ok(Arc::new(group))
    })
}

async fn run(
    mut cmd: Command,
    bytes: Vec<u8>,
    op: Operation,
    timeout: Duration,
    memory_limit: u64,
) -> Result<ReadFileOutput, String> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(format!(
            "PDF file is {:.1} MB, exceeds the 50 MB limit.",
            bytes.len() as f64 / 1_048_576.0,
        ));
    }
    if let Operation::Images(Some(spec)) | Operation::Text(Some(spec)) = &op
        && spec.len() > MAX_HEADER
    {
        return Err("PDF page selection is too long.".into());
    }
    let header = serde_json::to_vec(&(&op, bytes.len())).map_err(|_| INVALID)?;
    if header.len() > MAX_HEADER {
        return Err("PDF page selection is too long.".into());
    }

    let slot = SLOTS.acquire().await.map_err(|_| START_FAILED)?;
    let deadline = tokio::time::Instant::now() + timeout;
    #[allow(
        clippy::disallowed_methods,
        reason = "enrolled before any input is sent"
    )]
    let child = cmd.spawn().map_err(|_| START_FAILED)?;
    let group = attach(&child, memory_limit);
    let group = match group {
        Ok(group) => Some(group),
        #[cfg(windows)]
        Err(_) => {
            warn_unlimited();
            None
        }
        #[cfg(unix)]
        Err(_) => return Err(START_FAILED.into()),
    };
    let mut guard = Guard {
        running: Some((child, slot)),
        group,
    };
    let scope = global_process_scope();
    if scope.is_closed() || guard.group.as_ref().is_some_and(|g| !scope.register(g)) {
        return Err(START_FAILED.into());
    }
    let (child, _) = guard.running.as_mut().ok_or(START_FAILED)?;
    let outcome = tokio::time::timeout_at(deadline, async {
        let reply = exchange(child, &header, &bytes, &op).await;
        if let Err(e) = &reply
            && e.kind() != io::ErrorKind::UnexpectedEof
        {
            return reply;
        }
        // Keep the leader's id pinned until the final group signal.
        while !fuigo_tty_utils::exited_unreaped(child) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        reply
    })
    .await;
    stop_group(&mut guard.group);
    if !matches!(outcome, Ok(Ok(_))) && !fuigo_tty_utils::exited_unreaped(child) {
        let _ = child.start_kill();
    }
    let status = reap_killed_bounded(child, KILL_REAP_TIMEOUT).await;
    if status.is_none() {
        tracing::warn!("Could not confirm PDF helper exit");
    }
    guard.running = None;
    match outcome {
        Err(_) => Err(format!(
            "PDF processing timed out after {}s. Use format='text', or ask for fewer pages.",
            timeout.as_secs()
        )),
        Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => Err(INVALID.into()),
        Ok(_) if !status.is_some_and(|s| s.success()) => Err(STOPPED.into()),
        Ok(Err(_)) => Err(INVALID.into()),
        Ok(Ok(ReadFileOutput::FileReadError(msg))) => Err(msg),
        Ok(Ok(out)) => Ok(out),
    }
}

struct Guard {
    running: Option<(Child, SemaphorePermit<'static>)>,
    group: Option<Arc<ProcessGroup>>,
}

fn stop_group(group: &mut Option<Arc<ProcessGroup>>) {
    if let Some(group) = group.take()
        && let Err(e) = group.kill_before_reap()
    {
        tracing::warn!("Could not stop PDF process group: {e}");
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        stop_group(&mut self.group);
        if let Some((mut child, slot)) = self.running.take() {
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _slot = slot;
                    let _ = reap_killed_bounded(&mut child, KILL_REAP_TIMEOUT).await;
                });
            }
        }
    }
}

async fn exchange(
    child: &mut Child,
    header: &[u8],
    bytes: &[u8],
    op: &Operation,
) -> io::Result<ReadFileOutput> {
    let mut stdin = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut version = [0; 4];
    version[0] = stdout.read_u8().await?;
    // Only the test harness writes a banner before the version.
    #[cfg(test)]
    for _ in 0..128 {
        if version[0] == VERSION[0] {
            break;
        }
        version[0] = stdout.read_u8().await?;
    }
    stdout.read_exact(&mut version[1..]).await?;
    if version != *VERSION {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match stdout.read_u8().await? {
        0 => warn_unlimited(),
        1 => {}
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    let send = async move {
        stdin.write_u32(header.len() as u32).await?;
        stdin.write_all(header).await?;
        stdin.write_all(bytes).await?;
        stdin.shutdown().await
    };
    let (_, reply) = tokio::try_join!(send, receive(&mut stdout, op, bytes.len()))?;
    Ok(reply)
}

async fn string(stdout: &mut ChildStdout, len: usize) -> io::Result<String> {
    let mut data = vec![0; len];
    stdout.read_exact(&mut data).await?;
    String::from_utf8(data).map_err(|_| io::ErrorKind::InvalidData.into())
}

async fn receive(
    stdout: &mut ChildStdout,
    op: &Operation,
    file_size: usize,
) -> io::Result<ReadFileOutput> {
    let len = stdout.read_u32().await? as usize;
    if len > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buf = vec![0; len];
    stdout.read_exact(&mut buf).await?;
    let header: Header = serde_json::from_slice(&buf).map_err(|_| io::ErrorKind::InvalidData)?;
    if !header.valid(op) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let out = match header {
        Header::Error(n) => ReadFileOutput::FileReadError(string(stdout, n).await?),
        Header::All(n) | Header::Text(n, _) => {
            let raw_output = string(stdout, n).await?;
            let content = if let Header::Text(_, numbered) = header {
                string(stdout, numbered).await?
            } else {
                String::new()
            };
            ReadFileOutput::FileContent(FileContent {
                content,
                content_concise: None,
                absolute_path: Default::default(),
                offset: None,
                limit: None,
                total_lines: raw_output.matches('\n').count() + 1,
                raw_output,
                extracted_images: Vec::new(),
            })
        }
        Header::Images {
            total,
            pages,
            missing,
        } => {
            let mut images = Vec::with_capacity(pages.len());
            for (page_number, len) in pages {
                let data = string(stdout, len).await?;
                let mut jpeg = base64::read::DecoderReader::new(
                    data.as_bytes(),
                    &base64::engine::general_purpose::STANDARD,
                );
                if !data.starts_with("/9j/") || io::copy(&mut jpeg, &mut io::sink()).is_err() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                images.push(PdfPageImage {
                    page_number,
                    data,
                    mime_type: "image/jpeg".into(),
                });
            }
            ReadFileOutput::PdfPageImages(PdfPageImages {
                total_pages: total,
                pages: images,
                missing_pages: missing,
                file_size,
            })
        }
    };
    if stdout.read(&mut [0]).await? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(out)
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
