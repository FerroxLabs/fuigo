pub use crate::peer_inbox::directory::repo_of;
pub use crate::peer_inbox::driver::{arm_peer_host_leader, arm_peer_host_pager};
pub use crate::peer_inbox::host::{arm_peer_host, shutdown_peer_host};
pub use crate::peer_inbox::tool_host::{HostRoster, registry_rosters, registry_stop};
pub mod activity;
pub mod app;
pub mod auth_method;
pub mod chat_modes;
pub mod config;
pub(crate) mod config_model_override_parse;
pub mod credential_scrub;
mod ext_parsers;
pub mod feedback_client;
pub mod folder_trust;
pub(crate) mod handlers;
pub(crate) mod helper_epoch;
#[cfg(test)]
mod helper_epoch_tests;
pub mod init;
pub mod init_flags;
/// Provider credentials already present in the environment, for first run.
pub mod key_discovery;
pub mod model_providers;
pub mod models;
pub mod mvp_agent;
pub(crate) mod otel_gate;
pub(crate) mod park_hold;
pub mod programmatic_tools;
pub(crate) mod proxy;
pub mod relay;
pub(crate) mod relay_credentials;
/// P93: the opt-in that a relay not operated by FluxRouter needs before the agent is bridged to it.
pub mod relay_opt_in;
pub(crate) mod restore_code;
pub mod roster;
pub mod server;
pub mod session_config;
pub(crate) mod session_metrics;
pub mod session_registry_client;
pub mod share_host;
pub(crate) mod subagent;
pub(crate) mod subscription_check;
pub(crate) mod update_chunk_merge;

pub use mvp_agent::{MvpAgent, MvpAgentHandle};
pub use relay::{RelayConfig, RelayHandle, spawn_relay_connection};
pub use server::{ServerConfig, run_agent_server};
pub use share_host::HostShare;

#[cfg(test)]
mod storage_client_tests;
