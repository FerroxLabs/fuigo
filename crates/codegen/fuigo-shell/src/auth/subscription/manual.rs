//! Optional xAI paste-code input. Owns a nonblocking /dev/tty handle; no stdin
//! worker survives cancellation, and terminal echo is restored on every exit.
use super::*;

/// The optional xAI paste prompt. Showing it silences the terminal first and the prompt
/// text second, so nothing pasted can ever be echoed; dropping it (every exit path of the
/// login, including errors and Ctrl+C) discards the input it invited and restores termios.
pub(super) struct Prompt {
    #[cfg(unix)]
    terminal: Option<(std::fs::File, SilentTty)>,
}

impl Prompt {
    pub(super) fn show(provider: SubscriptionProvider) -> Self {
        #[cfg(unix)]
        {
            if provider == SubscriptionProvider::Xai
                && let Ok(file) = open_terminal()
            {
                return Self::on(file);
            }
            Self { terminal: None }
        }
        #[cfg(not(unix))]
        {
            let _ = provider;
            Self {}
        }
    }

    #[cfg(unix)]
    pub(super) fn on(file: std::fs::File) -> Self {
        let Ok(tty) = SilentTty::new(&file) else {
            // Cannot hide input: do not invite a paste at all.
            return Self { terminal: None };
        };
        fuigo_tty_utils::cli_eprintln!(
            "If xAI shows a code instead of redirecting, paste it here and press Enter (input hidden)."
        );
        Self {
            terminal: Some((file, tty)),
        }
    }

    pub(super) async fn code(&self) -> Result<String> {
        // The terminal has been silent (and its earlier input discarded) since `on`: a paste made after the prompt
        // appeared is the answer, so reading must not silence and flush a second time.
        #[cfg(unix)]
        if let Some((file, _)) = &self.terminal
            && let Ok(file) = file.try_clone()
        {
            return read_line(register(file)?).await;
        }
        // Without a local terminal, retain the bounded browser callback path.
        std::future::pending().await
    }
}

/// Echo off for the lifetime of the value. On drop, unread input is discarded before the
/// original settings return, so a pasted line can never reach the shell.
#[cfg(unix)]
pub(super) struct SilentTty {
    file: std::fs::File,
    original: libc::termios,
}

#[cfg(unix)]
impl SilentTty {
    pub(super) fn new(file: &std::fs::File) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = file.try_clone().map_err(|_| SubscriptionError::Terminal)?;
        let fd = file.as_raw_fd();
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr initializes the struct on success; fd is owned and live.
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(SubscriptionError::Terminal);
        }
        // SAFETY: initialized by the successful tcgetattr above.
        let original = unsafe { original.assume_init() };
        let mut hidden = original;
        hidden.c_lflag &= !(libc::ECHO | libc::ECHONL);
        // TCSAFLUSH: input queued before the prompt appears is discarded, never accepted as the answer.
        // SAFETY: valid terminal fd and initialized termios.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &hidden) } != 0 {
            return Err(SubscriptionError::Terminal);
        }
        Ok(Self { file, original })
    }
}

#[cfg(unix)]
impl Drop for SilentTty {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let fd = self.file.as_raw_fd();
        // SAFETY: the owned descriptor stays open; original came from tcgetattr.
        unsafe {
            libc::tcflush(fd, libc::TCIFLUSH);
            libc::tcsetattr(fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub(super) fn open_terminal() -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "macos")]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        // Darwin's /dev/tty alias rejects kqueue registration (EINVAL). Resolve
        // the interactive stdin terminal to its concrete device instead.
        let mut name = [0u8; libc::PATH_MAX as usize];
        // SAFETY: writable PATH_MAX buffer; ttyname_r reports failure for non-TTY stdin.
        let result =
            unsafe { libc::ttyname_r(libc::STDIN_FILENO, name.as_mut_ptr().cast(), name.len()) };
        if result != 0 {
            return Err(std::io::Error::from_raw_os_error(result));
        }
        let name = std::ffi::CStr::from_bytes_until_nul(&name).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid terminal device name",
            )
        })?;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
    };
    #[cfg(not(target_os = "macos"))]
    let path = std::path::PathBuf::from("/dev/tty");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

#[cfg(unix)]
pub(super) async fn read_from(file: std::fs::File) -> Result<String> {
    read_after_hiding(file, || {}).await
}

#[cfg(unix)]
pub(super) async fn read_after_hiding(
    file: std::fs::File,
    show_prompt: impl FnOnce(),
) -> Result<String> {
    let silent = SilentTty::new(&file)?;
    let file = register(file)?;
    show_prompt();
    let code = read_line(file).await;
    drop(silent);
    code
}

#[cfg(unix)]
fn register(file: std::fs::File) -> Result<tokio::io::unix::AsyncFd<std::fs::File>> {
    // SAFETY: `File` owns the open terminal descriptor and keeps returning it from `as_raw_fd` until dropped.
    unsafe { tokio::io::unix::AsyncFd::register(file) }.map_err(|_| SubscriptionError::Terminal)
}

/// Read one line from a terminal the caller has already silenced.
#[cfg(unix)]
async fn read_line(file: tokio::io::unix::AsyncFd<std::fs::File>) -> Result<String> {
    use std::io::Read;
    let mut input = Vec::new();
    loop {
        let mut ready = file
            .readable()
            .await
            .map_err(|_| SubscriptionError::Terminal)?;
        let mut buffer = [0u8; 256];
        match ready.try_io(|fd| fd.get_ref().read(&mut buffer)) {
            Ok(Ok(0)) => return Err(SubscriptionError::Cancelled),
            Ok(Ok(n)) => {
                input.extend_from_slice(&buffer[..n]);
                if input.len() > 4096 {
                    return Err(SubscriptionError::Callback);
                }
                if input.contains(&b'\n') || input.contains(&b'\r') {
                    return checked_code(
                        std::str::from_utf8(&input).map_err(|_| SubscriptionError::Callback)?,
                    );
                }
            }
            Ok(Err(_)) => return Err(SubscriptionError::Terminal),
            Err(_) => continue,
        }
    }
}

/// One entered line as a single token: trimmed, not empty, no inner whitespace, not a URL.
#[cfg(any(unix, windows))]
fn checked_code(input: &str) -> Result<String> {
    let code = input.trim();
    if code.is_empty()
        || code.len() > 4096
        || code.chars().any(char::is_whitespace)
        || code.contains("://")
    {
        return Err(SubscriptionError::Callback);
    }
    Ok(code.to_owned())
}

/// Echo off on the console input handle for the lifetime of the value. Input queued before it is discarded, and again on
/// the way out, so nothing typed ahead can answer the prompt or reach the shell. The mode is restored on every exit.
#[cfg(windows)]
struct SilentConsole {
    handle: usize,
    original: windows::Win32::System::Console::CONSOLE_MODE,
}

#[cfg(windows)]
fn console_handle(raw: usize) -> windows::Win32::Foundation::HANDLE {
    windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void)
}

#[cfg(windows)]
impl SilentConsole {
    fn new() -> Result<Self> {
        use windows::Win32::System::Console::{
            CONSOLE_MODE, ENABLE_ECHO_INPUT, FlushConsoleInputBuffer, GetConsoleMode, GetStdHandle,
            STD_INPUT_HANDLE, SetConsoleMode,
        };
        // SAFETY: console calls on this process's own standard input handle; each result is checked.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE).map_err(|_| SubscriptionError::Terminal)?;
            let mut original = CONSOLE_MODE(0);
            GetConsoleMode(handle, &mut original).map_err(|_| SubscriptionError::Terminal)?;
            SetConsoleMode(handle, CONSOLE_MODE(original.0 & !ENABLE_ECHO_INPUT.0))
                .map_err(|_| SubscriptionError::Terminal)?;
            let silent = Self {
                handle: handle.0 as usize,
                original,
            };
            FlushConsoleInputBuffer(handle).map_err(|_| SubscriptionError::Terminal)?;
            Ok(silent)
        }
    }
}

#[cfg(windows)]
impl Drop for SilentConsole {
    fn drop(&mut self) {
        let handle = console_handle(self.handle);
        // SAFETY: the standard input handle stays valid for the process; `original` came from GetConsoleMode.
        unsafe {
            let _ = windows::Win32::System::Console::FlushConsoleInputBuffer(handle);
            let _ = windows::Win32::System::Console::SetConsoleMode(handle, self.original);
        }
    }
}

/// Read one line from the console with echo off. Line input stays on, so the console itself handles Enter, Backspace,
/// paste and Ctrl+C (which the caller's signal handling sees).
#[cfg(windows)]
pub(super) async fn read_hidden_line(show_prompt: impl FnOnce()) -> Result<String> {
    let _silent = SilentConsole::new()?;
    show_prompt();
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|n| (n, line))
    })
    .await
    .map_err(|_| SubscriptionError::Terminal)?;
    match line {
        Ok((0, _)) | Err(_) => Err(SubscriptionError::Cancelled),
        Ok((_, line)) => checked_code(&line),
    }
}
