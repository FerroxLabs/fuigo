//! Tracing layer for `target: "sampling_log"` → `~/.fuigo/logs/sampling.jsonl`.
//! Enable with `--log-sampling` or `FUIGO_LOG_SAMPLING=1`.

use std::sync::Mutex;

use tracing::Subscriber;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::registry::LookupSpan;

use crate::instrumentation::{NoOpLayer, TargetFilterLayer};

const ENV_VAR: &str = "FUIGO_LOG_SAMPLING";
const LOG_FILE: &str = "sampling.jsonl";
const TARGET: &str = "sampling_log";

static GUARD: std::sync::OnceLock<Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>> =
    std::sync::OnceLock::new();

/// The log for append, owner-only (0600), in a folder created owner-only (0700): it records model requests.
fn open_log_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        crate::appender::create_private_dir_all(parent)?;
    }
    if crate::unified_log::file_size(path) >= crate::unified_log::MAX_SIZE {
        crate::unified_log::trim_file(path);
    }
    // at-rest: handed to appender::scrubbed_non_blocking (AtRestFile::records)
    crate::appender::open_private_append(path)
}

pub fn layer<S>() -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'span> LookupSpan<'span> + Send + Sync + 'static,
{
    if !std::env::var(ENV_VAR).is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "on")) {
        return Box::new(NoOpLayer::new());
    }

    let path = fuigo_config::logs_dir().join(LOG_FILE);

    // at-rest: handed to appender::scrubbed_non_blocking (AtRestFile::records)
    let file = match open_log_file(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("failed to open sampling log: {e}");
            return Box::new(NoOpLayer::new());
        }
    };

    let (non_blocking, guard) = crate::appender::scrubbed_non_blocking(file);
    let guard_slot = GUARD.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = guard_slot.lock() {
        *slot = Some(guard);
    }

    let fmt_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(false) // `spans` array already carries the full ancestor list
        .with_ansi(false)
        .with_timer(tracing_subscriber::fmt::time::UtcTime::rfc_3339())
        .with_target(false)
        .with_writer(BoxMakeWriter::new(non_blocking));

    Box::new(TargetFilterLayer::new(fmt_layer, TARGET))
}

#[cfg(all(test, unix))]
mod private_file_tests {
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn the_log_and_its_new_folder_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join(super::LOG_FILE);
        drop(super::open_log_file(&path).unwrap());
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
}
