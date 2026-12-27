//! Deduplicate advisory startup warnings, including across our bwrap re-exec.
//!
//! The process-global set maps each key to the scrubbed text of the warning it stands for (empty for keys that only
//! deduplicate), and the whole map crosses the bwrap re-exec, so the re-exec'd process that paints the welcome screen
//! still has the sandbox-config warnings the first process printed (W-SEC-13).
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const HANDOFF: &str = "__FUIGO_SANDBOX_STARTUP_WARNINGS";

fn emitted() -> &'static Mutex<BTreeMap<String, String>> {
    static EMITTED: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    EMITTED.get_or_init(|| {
        let inherited = std::env::var(HANDOFF)
            .ok()
            .and_then(|value| decode(&value))
            .unwrap_or_default();
        Mutex::new(inherited)
    })
}

/// The handoff value: a JSON object of key to message.
fn decode(value: &str) -> Option<BTreeMap<String, String>> {
    serde_json::from_str(value).ok()
}

/// Consume private warning state inherited across a sandbox re-exec, once at startup.
///
/// # Safety
/// Call from the executable entry point before spawning any threads. Removing an
/// environment variable is unsafe when other threads may access the environment.
pub unsafe fn consume_startup_warnings() {
    static CONSUMED: std::sync::Once = std::sync::Once::new();
    CONSUMED.call_once(|| {
        // Initialize deduplication before removing the inherited diagnostic state.
        // Library callers may still initialize it lazily, without mutating the env.
        let _ = emitted();
        crate::consume_bwrap_handoff();
        // SAFETY: the caller guarantees single-threaded process startup.
        unsafe { std::env::remove_var(HANDOFF) };
    });
}

/// This controls diagnostics only; it never changes policy or enforcement.
pub(crate) fn first(key: String) -> bool {
    record(key, String::new())
}

fn record(key: String, message: String) -> bool {
    let mut map = emitted().lock().unwrap_or_else(|error| error.into_inner());
    if map.contains_key(&key) {
        return false;
    }
    map.insert(key, message);
    true
}

/// Print `message` on stderr the first time `key` is seen in this process (or the process it was re-exec'd from), and
/// keep its scrubbed text for [`sandbox_config_warnings`]. Returns whether it was printed. Warn, never refuse.
pub fn warn_once(key: String, message: String) -> bool {
    let clean = fuigo_tty_utils::scrub_unsafe_display_keep_text(&message).into_owned();
    let first = record(key, clean.clone());
    if first {
        fuigo_tty_utils::cli_eprintln!("{clean}");
    }
    first
}

/// The sandbox warnings given at startup (config parse errors, unknown keys, an unreadable `sandbox.toml`, a profile
/// that could not be applied), already scrubbed, for the welcome screen and `fuigo doctor`.
pub fn sandbox_config_warnings() -> Vec<String> {
    emitted()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|message| !message.is_empty())
        .cloned()
        .collect()
}

#[cfg(target_os = "linux")]
pub(crate) fn handoff(command: &mut std::process::Command) {
    let map = emitted().lock().unwrap_or_else(|error| error.into_inner());
    if !map.is_empty()
        && let Ok(value) = serde_json::to_string(&*map)
    {
        command.env(HANDOFF, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_warning_emission_never_mutates_environment() {
        const CHILD: &str = "FUIGO_WARNING_EMISSION_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(first("late-warning".to_owned()));
            assert_eq!(std::env::var(HANDOFF).unwrap(), "{}");
            println!("WARNING_EMISSION_CHECKED");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "startup_warnings::tests::later_warning_emission_never_mutates_environment",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(HANDOFF, "{}")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("WARNING_EMISSION_CHECKED"));
    }

    const HARDEN_FIRST: [&str; 4] = [
        "#[cfg(any(target_os = \"linux\", target_os = \"macos\"))]",
        "unsafe {",
        "start_env::harden()",
        "};",
    ];

    #[test]
    fn executable_mains_consume_handoff_before_starting_threads() {
        for source in [
            include_str!("../../fuigo-pager-bin/src/main.rs"),
            include_str!("../../fuigo-workspace/src/bin/workspace_server.rs"),
        ] {
            let main = source.split("\nfn main()").nth(1).unwrap();
            let body = main.split_once('{').unwrap().1;
            let first_statement = body
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with("//"))
                // The process environment is hardened first: it touches only the environment and starts no thread.
                // A PDF reader child runs and exits here; any other start only looks at its arguments.
                .filter(|line| *line != "fuigo_workspace::dispatch_pdf_read();")
                .find(|line| !HARDEN_FIRST.contains(line))
                .unwrap();
            assert_eq!(
                first_statement,
                "unsafe { fuigo_sandbox::consume_startup_warnings() };"
            );
        }
    }

    #[test]
    fn w_sec_13_warning_text_is_recorded_once() {
        assert!(warn_once(
            "w13-recorded".into(),
            "WARNING: unknown sandbox profile key \"rw\"".into()
        ));
        assert!(!warn_once("w13-recorded".into(), "second text".into()));
        let warnings = sandbox_config_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("unknown sandbox profile key"))
        );
        assert!(!warnings.iter().any(|w| w == "second text"));
    }

    #[test]
    fn w_sec_13_dedup_only_keys_are_not_listed() {
        assert!(first("w13-dedup-only".into()));
        assert!(!sandbox_config_warnings().iter().any(String::is_empty));
    }

    #[test]
    fn w_sec_13_hostile_text_is_scrubbed() {
        warn_once(
            "w13-hostile".into(),
            "WARNING: key \u{1b}]0;pwn\u{7}x".into(),
        );
        let warnings = sandbox_config_warnings();
        let hit = warnings.iter().find(|w| w.contains("pwn")).unwrap();
        assert!(!hit.contains('\u{1b}') && !hit.contains('\u{7}'), "{hit:?}");
    }

    #[test]
    fn w_sec_13_map_round_trips_through_the_handoff_encoding() {
        let mut map = BTreeMap::new();
        map.insert("k".to_owned(), "WARNING: text".to_owned());
        map.insert("dedup".to_owned(), String::new());
        let encoded = serde_json::to_string(&map).unwrap();
        assert_eq!(decode(&encoded), Some(map));
    }
}
