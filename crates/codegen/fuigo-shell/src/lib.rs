#![allow(
    unused_imports,
    unused_variables,
    unused_mut,
    unreachable_code,
    dead_code
)]
#![warn(unreachable_pub)]
// Diagnostics go through `fuigo_tty_utils::cli_eprintln!`/`cli_eprint!`: a raw `eprintln!` (or
// `dbg!`) panics when fd 2 is a dead pipe, a closed pane or a full disk, and `panic = "abort"`
// makes that a SIGABRT (R070). Crate-wide, which covers the CLI printer modules that deny
// `print_stdout`; outside tests, where a failed harness stderr is not a shipped crash.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::dbg_macro))]
#[cfg(all(test, feature = "dhat-heap"))]
#[global_allocator]
static DHAT_ALLOC: dhat::Alloc = dhat::Alloc;
pub(crate) use fuigo_telemetry::unified_log;
pub use fuigo_tracing_macros::{teprintln, timed, tprintln};
pub mod acp_error;
pub mod agent;
pub mod auth;
pub mod builtin;
pub use fuigo_bundle as bundle;
pub mod claude_import;
pub mod claude_import_state;
pub mod cli_models;
pub mod config;
#[cfg(all(test, feature = "config-docs"))]
pub mod config_docs;
pub use fuigo_shell_base::cpu_profile;
pub use fuigo_shell_base::env;
pub mod extensions;
pub use fuigo_foreign_sessions as foreign_sessions;
pub mod heap_profile;
pub use fuigo_http as http;
pub mod inspect;
pub mod instrumentation;
pub mod leader;
mod peer_inbox;
/// Windows evidence hooks for packet 10 (doc-hidden; no host code calls them).
#[cfg(windows)]
#[doc(hidden)]
pub use peer_inbox::win_evidence as win_peer_evidence;
pub mod managed_config;
pub mod mcp_doctor;
pub use fuigo_models as models;
pub mod phone;
pub mod plugin;
pub mod relay;
pub mod remote;
pub mod sampling;
pub mod session;
pub use fuigo_shell_terminal as terminal;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod p169_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
pub(crate) mod test_support;
pub mod tier;
pub mod tools;
pub mod upload;
pub mod util;
#[doc(hidden)]
pub mod waterfall;

#[cfg(test)]
fn assert_g0(bytes: Vec<u8>, expected: &str) {
    use sha2::{Digest, Sha256};

    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), expected);
    let mut mutant = bytes;
    mutant[0] ^= 1;
    assert_ne!(format!("{:x}", Sha256::digest(&mutant)), expected);
}
