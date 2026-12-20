pub mod cgroup;
#[cfg(unix)]
pub mod embedded_search_tools;
pub mod file_system;
mod hook_env;
pub mod mock_fs;
#[cfg(unix)]
pub mod restore_guard;
#[cfg(unix)]
pub mod shell_state;
#[cfg(unix)]
pub mod static_shell;
pub mod terminal;
// Unix only, because the tests build their logs with shell tools.
// See `computer::task_log` for the tests that run everywhere.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(all(test, target_os = "linux"))]
mod placement_cgroup_tests;
#[cfg(all(test, unix))]
mod placement_guard_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(all(test, unix))]
mod terminal_snapshot_tests;

pub use cgroup::{CgroupMemoryConfig, PROCESS_OOM_EXIT_CODE};
pub use file_system::LocalFs;
pub use mock_fs::MockFs;
pub use terminal::{ExitStatus, LocalTerminalBackend};

/// Per-backend enable state for the bash-harness `find`→`bfs` / `grep`→`ugrep`
/// shadows.
///
/// Resolved once by the host (config.toml `[toolset.bash]` / env / requirements)
/// and baked into a [`LocalTerminalBackend`] at creation. Keeping it on the
/// backend instead of a process-global means a subagent that reuses the parent's
/// `LocalTerminalBackend` inherits the parent's shadows — it can't overwrite the
/// enable state for bash that later runs on the shared backend. Defaults to
/// both-on for standalone backends with no host wiring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchShadowConfig {
    pub find_bfs: bool,
    pub grep_ugrep: bool,
}

impl Default for SearchShadowConfig {
    fn default() -> Self {
        Self {
            find_bfs: true,
            grep_ugrep: true,
        }
    }
}
