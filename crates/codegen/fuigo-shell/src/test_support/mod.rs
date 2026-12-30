pub(crate) mod lsp_runtime;

pub(crate) const TEST_MODEL: &str = "test-model";

/// Permission bits (`mode & 0o777`) of `path`, for owner-only assertions.
#[cfg(unix)]
pub(crate) fn unix_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Set `path`'s permission bits, e.g. to simulate umask-default dirs.
#[cfg(unix)]
pub(crate) fn set_unix_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// tracing-core caches "never" for a log line that a parallel test without a capture hits first, while at most one
/// dispatcher is alive. A second one for the whole run keeps every log capture in this binary complete.
#[ctor::ctor]
fn hold_second_dispatcher() {
    std::mem::forget(tracing::Dispatch::new(
        tracing::subscriber::NoSubscriber::default(),
    ));
}

/// Keep this crate's unit-test binary from writing synthetic events into the real unified log.
/// Runs pre-main so the redirect beats the lazily-opened writer.
/// Integration binaries under `tests/` isolate via `TestSandbox` homes instead.
#[ctor::ctor]
fn redirect_unified_log_for_tests() {
    fuigo_telemetry::unified_log::redirect_to_temp_for_tests();
}

/// A unit test must never reach a real service: from here on a name other than `localhost`, a URL naming another IP address and a
/// proxy variable naming one fail the test and name the address (`fuigo_extra_ca::test_net_guard`). Pre-main, before any test thread
/// exists. Not covered: WebSocket and raw TCP connects, the MCP anonymous probe, `tests/*.rs`, and the tests of other crates.
#[ctor::ctor]
fn refuse_non_loopback_in_unit_tests() {
    fuigo_extra_ca::test_net_guard::arm();
}

/// Prepend the hermetic git binary (via `GIT_BIN_PATH`) to `PATH`.
/// `Command::new("git")` in test helpers then resolves to the Bazel-provided static binary instead of system-installed git.
///
/// Safe to call multiple times; only the first call mutates `PATH`.
pub(crate) fn ensure_hermetic_git_on_path() {
    use std::path::PathBuf;
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        if let Ok(git_bin) = std::env::var("GIT_BIN_PATH") {
            let p = PathBuf::from(&git_bin);
            let p = if p.is_relative() {
                std::env::current_dir().unwrap().join(&p)
            } else {
                p
            };
            if let Some(dir) = p.parent() {
                let cur = std::env::var("PATH").unwrap_or_default();
                unsafe {
                    std::env::set_var("PATH", format!("{}:{}", dir.display(), cur));
                    // git-minimal spawns subcommands (`git stash` invokes `git update-index`) through its exec path
                    // That path is baked to a build-machine prefix
                    // Helpers live next to the binary, so point the exec path there
                    // Skip the host-fallback wrapper: host git must keep its own exec path
                    if p.file_name().is_some_and(|name| name == "git") {
                        std::env::set_var("GIT_EXEC_PATH", dir);
                    }
                }
            }
        }
    });
}
pub(crate) mod session_wire;

/// An absolute scratch directory for tests that only need "some absolute cwd".
/// Unix keeps the literal "/tmp"; on Windows "/tmp" is not absolute, so use a drive path.
pub(crate) fn abs_tmp() -> std::path::PathBuf {
    if cfg!(windows) {
        std::path::PathBuf::from(r"C:\tmp")
    } else {
        std::path::PathBuf::from("/tmp")
    }
}
