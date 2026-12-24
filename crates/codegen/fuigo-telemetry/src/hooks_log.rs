//! A dedicated tracing target for hooks and plugins subsystems with an optional
//! file logger that writes to `~/.fuigo/logs/hooks.log`.
//!
//! ## When to use
//!
//! Use regular `tracing::info!` / `tracing::debug!` / `tracing::warn!` with targets `fuigo_hooks` or `fuigo_agent::plugins`.
//! Log at discovery, dispatch, execution, and error points.
//!
//! ## Enabling
//!
//! ```bash
//! FUIGO_HOOKS_LOG=1 fuigo              # enable, write to ~/.fuigo/logs/hooks.log
//! FUIGO_HOOKS_LOG=/tmp/h.log fuigo     # write to custom path
//! FUIGO_HOOKS_LOG=0 fuigo              # explicitly disable
//! tail -f ~/.fuigo/logs/hooks.log     # watch in another terminal
//! ```

use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use tracing::Subscriber;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::registry::LookupSpan;

const ENV_HOOKS_LOG: &str = "FUIGO_HOOKS_LOG";

static LOG_GUARD: std::sync::OnceLock<Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>> =
    std::sync::OnceLock::new();

#[derive(Clone)]
struct UptimeTimer {
    epoch: Instant,
}

impl UptimeTimer {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl FormatTime for UptimeTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        let elapsed = self.epoch.elapsed();
        write!(w, "+{}.{:03}s", elapsed.as_secs(), elapsed.subsec_millis())
    }
}

/// Writes to `~/.fuigo/logs/hooks.log` (or custom path via `FUIGO_HOOKS_LOG`).
/// Filters to hooks (`fuigo_hooks`) and plugins (`fuigo_agent::plugins`) targets.
/// Set `FUIGO_HOOKS_LOG=0` to disable, `FUIGO_HOOKS_LOG=/path` to redirect.
pub fn layer<S>() -> Option<impl Layer<S>>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    let path = resolve_log_path()?;

    let file = match open_log_file(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("[hooks-log] Failed to open {:?}: {}", path, e);
            return None;
        }
    };

    let (non_blocking, guard) = crate::appender::scrubbed_non_blocking(file);
    let guard_slot = LOG_GUARD.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = guard_slot.lock() {
        *slot = Some(guard);
    }

    let filter =
        tracing_subscriber::filter::EnvFilter::new("fuigo_hooks=debug,fuigo_agent::plugins=debug");
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_ansi(false)
        .with_thread_ids(true)
        .with_timer(UptimeTimer::new())
        .with_writer(BoxMakeWriter::new(non_blocking))
        .with_filter(filter);

    tracing::info!(
        "[hooks-log] Hooks/plugins logging enabled: {}",
        path.display()
    );
    Some(fmt_layer)
}

/// The log for append, owner-only (0600), in a folder created owner-only (0700): it records hook commands and output.
fn open_log_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = crate::appender::create_private_dir_all(parent);
    }
    crate::appender::open_private_append(path)
}

fn resolve_log_path() -> Option<PathBuf> {
    let default_path = || fuigo_config::logs_dir().join("hooks.log");
    let raw = match std::env::var(ENV_HOOKS_LOG) {
        Ok(val) => val,
        Err(_) => return None, // opt-in only
    };
    let raw = raw.trim();
    match raw {
        "" | "0" | "false" | "off" | "no" => None,
        "1" | "true" | "on" | "yes" => Some(default_path()),
        other => Some(PathBuf::from(other)),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn the_log_and_its_new_folder_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("hooks.log");
        drop(super::open_log_file(&path).unwrap());
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
}
