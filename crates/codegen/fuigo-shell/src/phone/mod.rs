//! Local foundations for phone remote control.

pub mod auth;
pub mod cli;
mod config;
pub mod devices;
pub mod frame;
pub mod keys;
pub mod link;
pub mod noise;
pub mod offer;
pub mod peer;
pub mod peer_pairing;
pub mod push;
#[cfg(any(test, feature = "test-support"))]
#[path = "tests/relay_server.rs"]
pub mod relay_server;
mod store;
pub mod tunnel;
pub mod wire;

pub use config::{PushMode, RemoteConfig, enabled, machines_enabled};

/// Filled when the independently deployed Murage Remote relay is ready.
pub const RELAY_URL: Option<&str> = None;

/// Shared build-time page origin for the CLI, phone app, and relay configuration.
pub fn page_origin() -> Option<&'static str> {
    let origin = option_env!("FUIGO_REMOTE_PAGE_ORIGIN")?;
    let url = url::Url::parse(origin).ok()?;
    (url.scheme() == "https"
        && url.port().is_none()
        && url.origin().ascii_serialization() == origin)
        .then_some(origin)
}
