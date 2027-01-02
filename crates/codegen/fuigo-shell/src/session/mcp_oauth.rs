//! The OAuth-capable HTTP client an MCP sign-in runs on, shared by a session's `/mcps` sign-in and `fuigo mcp login`.

use agent_client_protocol as acp;

use crate::session::mcp_servers::McpOauthDiscovery;

/// Admit `server_config` again, then start its HTTP client with the OAuth settings it was admitted with. A held
/// definition, and a server with neither an OAuth sign-in nor a `headers_helper`, is an error that says why.
/// `ctx` must carry the same `discovery`.
pub(crate) async fn prepare_oauth_client(
    server_config: &acp::McpServer,
    cwd: &std::path::Path,
    meta_config: Option<&fuigo_mcp::servers::McpServerMetaConfig>,
    compat: &fuigo_tools::types::compat::CompatConfig,
    discovery: McpOauthDiscovery,
    ctx: &crate::session::mcp_servers::McpSpawnCtx<'_>,
) -> Result<crate::session::mcp_servers::McpClient, String> {
    let server_name = crate::session::mcp_servers::mcp_server_name(server_config);
    // MC-03: the installed (admitted) object again through the gate; a covered server connects with the OAuth
    // settings admitted with it, so its settings are not read from disk here.
    let admitted = crate::session::mcp_admission::admit_installed(std::slice::from_ref(
        server_config,
    ))
    .pop()
    .ok_or_else(|| {
        format!("MCP server '{server_name}' was not started: its definition is held until you approve it")
    })?;
    let byo_config = if admitted.is_covered() {
        None
    } else {
        let (disk_servers, mut oauth_config_map) =
            crate::util::config::load_mcp_servers_with_oauth(cwd, compat);
        crate::session::managed_mcp::retain_oauth_for_same_destination(
            &mut oauth_config_map,
            &disk_servers,
            std::slice::from_ref(server_config),
        );
        oauth_config_map.get(server_name).cloned()
    };
    let server_url = match server_config {
        acp::McpServer::Http(http) => Some(http.url.clone()),
        acp::McpServer::Sse(sse) => Some(sse.url.clone()),
        _ => None,
    };
    let new_client = crate::session::mcp_servers::start_mcp_server(
        admitted,
        Some(cwd),
        meta_config,
        byo_config.as_ref(),
        ctx,
    )
    .await
    .map_err(|e| {
        format!(
            "Failed to prepare OAuth for '{}': {}",
            server_name,
            e.safe_detail()
        )
    })?;
    // A `headers_helper` server signs in by running its helper (L-229), not by OAuth.
    if !new_client.has_auth() && !new_client.has_headers_helper() {
        // P151: discovery that was refused (an issuer mismatch, ...) or could not be fetched is said so, instead
        // of "does not support OAuth".
        let refused = match (&discovery, &server_url) {
            (McpOauthDiscovery::Network, Some(url)) => {
                fuigo_mcp::servers::explain_missing_oauth(url).await
            }
            _ => None,
        };
        return Err(match discovery {
            McpOauthDiscovery::Network if refused.is_some() => format!(
                "MCP server '{server_name}' cannot sign in with OAuth: {}",
                refused.unwrap_or_default()
            ),
            McpOauthDiscovery::Network => {
                format!(
                    "MCP server '{}' does not support OAuth (discovery found no authorization support)",
                    server_name
                )
            }
            McpOauthDiscovery::Disk => {
                format!(
                    "MCP server '{}' has no stored OAuth credentials",
                    server_name
                )
            }
        });
    }
    Ok(new_client)
}

/// Test fixture: an MCP server URL that always answers 401, with its own authorization server whose `/authorize`
/// consents at once by redirecting to the callback, and whose `/token` gives out [`consent_fixture::TOKEN`].
#[cfg(test)]
pub(crate) mod consent_fixture {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use axum::routing::{get, post};

    pub(crate) const TOKEN: &str = "f2c-FAKE-token";

    pub(crate) async fn spawn() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/mcp");
        let issuer = url.clone();
        let app = axum::Router::new()
            .route("/mcp", post(|| async { StatusCode::UNAUTHORIZED }))
            .route(
                "/register",
                post(|Json(body): Json<serde_json::Value>| async move {
                    (
                        StatusCode::CREATED,
                        Json(serde_json::json!({
                            "client_id": "f2c-cid",
                            "client_name": body["client_name"],
                            "redirect_uris": body["redirect_uris"],
                        })),
                    )
                }),
            )
            .route(
                "/authorize",
                get(
                    |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        let mut to = url::Url::parse(&q["redirect_uri"]).unwrap();
                        to.query_pairs_mut()
                            .append_pair("code", "f2c-code")
                            .append_pair("state", &q["state"]);
                        (StatusCode::FOUND, [("location", to.to_string())])
                    },
                ),
            )
            .route(
                "/token",
                post(|| async {
                    Json(serde_json::json!({
                        "access_token": TOKEN, "token_type": "Bearer", "expires_in": 3600,
                    }))
                }),
            )
            .fallback(move |uri: axum::http::Uri| async move {
                if !uri.path().contains("oauth-authorization-server") {
                    return StatusCode::NOT_FOUND.into_response();
                }
                Json(serde_json::json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "registration_endpoint": format!("{base}/register"),
                    "token_endpoint": format!("{base}/token"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }))
                .into_response()
            });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url
    }

    /// What the user does with the shown URL: open it somewhere and follow the redirect back.
    pub(crate) fn visit(url: &str) {
        let url = url.to_owned();
        std::thread::spawn(move || {
            // Absolute: a test may empty `PATH` so that no browser is found.
            std::process::Command::new("/usr/bin/curl")
                .args(["-s", "-L", "-o", "/dev/null", "--max-time", "20", &url])
                .status()
        });
    }

    pub(crate) fn signed_in(name: &str, server_url: &str) -> bool {
        fuigo_mcp::credentials::McpCredentialStore::load_default()
            .unwrap()
            .has_credentials(name, &url::Url::parse(server_url).unwrap())
    }
}
