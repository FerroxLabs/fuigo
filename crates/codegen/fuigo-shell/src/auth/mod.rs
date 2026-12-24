pub(crate) mod api_key_probe;
pub(crate) mod api_key_route_memory;
pub(crate) mod attribution;
mod auth_provider;
pub(crate) mod backend;
mod config;
pub mod credential_provider;
#[cfg(all(test, unix))]
mod cross_process_race_tests;
#[path = "devbox_login_stub.rs"]
pub(crate) mod devbox_login;
pub(crate) mod device_code;
pub mod error;
mod external_auth;
mod flow;
pub mod flux_signin;
mod jwt;
pub mod key_models;
pub(crate) mod launch;
#[cfg(all(test, target_os = "linux"))]
mod strict_rotation_e2e_tests;
pub use launch::{
    LAUNCH_TOKEN_HEADER_MAX, LaunchCredential, is_launch_run, launch_auth_refusal,
    launch_credential, redacted_argv, set_launch_credential,
};
pub(crate) mod manager;
mod model;
pub mod oidc;
#[cfg(test)]
pub(crate) mod p47_service_wire_tests;
mod pre_tui;
pub mod provider_status;
pub(crate) mod recovery;
pub(crate) mod refresh;
pub(crate) mod session_delivery;
pub(crate) mod single_flight;
mod storage;
mod token_output;
pub(crate) mod token_type;
pub(crate) use api_key_probe::{
    DEFAULT_PROBE_TIMEOUT, first_party_env_key_allows_advertise, should_probe_first_party_env_key,
};
pub use auth_provider::{AuthProviderConfig, AuthProviderRef};
pub(crate) use auth_provider::{
    PROVIDER_TIMEOUT_CEILING_SECS, PROVIDER_TOKEN_EXPIRY_SKEW_SECS, ProviderRefreshOutcome,
};
#[cfg(test)]
pub(crate) use auth_provider::{test_backdate_provider_mint, test_counting_provider};
pub(crate) use config::LEGACY_AUTH_SCOPE;
pub use config::{
    ForceLoginTeam, FuigoComConfig, GROK_OAUTH2_ISSUER, OAuth2ProviderConfig, OidcAuthConfig,
    PreferredAuthMethod, UNCONFIGURED_AUTH_SCOPE, fuigo_oauth2_issuer, is_fuigo_oauth2_issuer,
};
pub(crate) use config::{
    force_login_team_from_env, force_login_team_from_requirements, resolve_force_login_team,
};
#[cfg(test)]
pub(crate) use config::{set_test_oauth2_issuer, test_config_with_oauth2};
pub(crate) use external_auth::{parse_output, refresh_with_command};
pub(crate) use flow::{
    AuthChannels, mint_session_noninteractive, run_auth_flow, run_auth_flow_with_stderr_bridge,
    try_noninteractive_auth_no_mint,
};
pub use flow::{
    AuthUrlInfo, AuthUrlMode, LoginTransportOverride, LogoutResult, ensure_authenticated,
    ensure_authenticated_or_noninteractive, ensure_authenticated_with_override, perform_logout,
    perform_logout_async, run_cli_login, run_cli_logout, try_ensure_fresh_auth,
};
pub use jwt::{is_jwt_expired_or_near, parse_jwt_expiration};
pub use pre_tui::{PreTuiLoginOutcome, maybe_run_pre_tui_external_login};
mod meta;
pub use error::{AuthError, RefreshTokenError, RefreshTokenFailedReason};
pub use manager::{AuthManager, shared_api_key_provider};
pub(crate) use manager::{AuthRemedy, SilentRefresh};
pub use meta::{AuthMeta, GateInfo};
pub(crate) use model::{
    API_KEY_SCOPE, TOKEN_TTL, UserInfo, default_coding_data_retention_opt_out, is_expired,
};
pub use model::{AuthMode, FuigoAuth, LoginSnapshot, lookup_auth};
pub(crate) use refresh::DiagnosticUploader;
pub(crate) use storage::read_auth_json_strict;
pub use storage::{
    auth_json_path, clear_api_key, read_api_key, read_auth_json, store_api_key,
    store_browser_api_key,
};
pub(crate) use storage::{clear_api_key_async, store_api_key_async};

/// Provider-scoped subscription auth, separate from first-party authority.
pub mod subscription;

/// Opens `url` in the user's browser, unless no browser can show here (Linux or BSD with no display,
/// such as an SSH session): then it fails at once and the caller's printed URL or code is the way in.
pub fn open_browser(url: &str) -> std::io::Result<()> {
    if !browser_can_open(|name| std::env::var_os(name), fuigo_tty_utils::is_wsl()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no display to open a browser on",
        ));
    }
    webbrowser::open(url)
}

/// macOS and Windows always have a desktop, and WSL opens the Windows browser with no display; elsewhere a
/// browser needs `DISPLAY` or `WAYLAND_DISPLAY`, or an explicit `BROWSER`.
pub(crate) fn browser_can_open(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    wsl: bool,
) -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
        || wsl
        || ["BROWSER", "WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|name| var(name).is_some_and(|v| !v.is_empty()))
}
