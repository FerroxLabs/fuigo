//! `headers_helper` (L-107) in config: the `.mcp.json` spelling, the redacting `Debug`, the `_meta` carrier and the
//! conflict with `bearer_token_file`.

use super::*;

fn http(value: serde_json::Value) -> McpServerConfig {
    serde_json::from_value(value).expect("parses")
}

fn helper_of(server: &acp::McpServer) -> Option<String> {
    let meta = match server {
        acp::McpServer::Http(h) => h.meta.as_ref(),
        acp::McpServer::Sse(s) => s.meta.as_ref(),
        _ => None,
    };
    fuigo_mcp::headers_helper::configured_from_meta(meta).expect("a string")
}

#[test]
fn the_mcp_json_spelling_parses_and_is_a_known_key() {
    let cfg = http(serde_json::json!({
        "type": "http", "url": "https://mcp.example/mcp", "headersHelper": "get-token --json",
    }));
    let McpServerTransportConfig::StreamableHttp { headers_helper, .. } = &cfg.transport else {
        panic!("http")
    };
    assert_eq!(headers_helper.as_deref(), Some("get-token --json"));
    assert!(KNOWN_MCP_SERVER_FIELDS.contains(&"headersHelper"));
    assert!(KNOWN_MCP_SERVER_FIELDS.contains(&"headers_helper"));
    let snake = http(serde_json::json!({
        "url": "https://mcp.example/mcp", "headers_helper": "get-token --json",
    }));
    let McpServerTransportConfig::StreamableHttp { headers_helper, .. } = &snake.transport else {
        panic!("http")
    };
    assert_eq!(headers_helper.as_deref(), Some("get-token --json"));
}

#[test]
fn debug_does_not_print_the_command() {
    let cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp",
        "headers_helper": "vault-read --token fake-hh-ARG-secret-77aa",
    }));
    let shown = format!("{:?}", cfg.transport);
    assert!(shown.contains("<set>"), "{shown}");
    assert!(!shown.contains("fake-hh-ARG-secret-77aa"), "{shown}");
    assert!(!shown.contains("--token"), "{shown}");
}

#[test]
fn debug_never_prints_a_leading_assignment_word() {
    let cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp",
        "headers_helper": "VAULT_TOKEN=fake-hh-LEAD-secret-31cd vault read",
    }));
    let shown = format!("{:?}", cfg.transport);
    assert!(!shown.contains("fake-hh-LEAD-secret-31cd"), "{shown}");
    assert!(!shown.contains("VAULT_TOKEN"), "{shown}");
}

#[test]
fn the_command_rides_the_launch_meta_for_http_and_sse() {
    let cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp", "headers_helper": "get-token",
    }));
    let server = cfg.to_acp_mcp_server("h").expect("built");
    assert!(matches!(server, acp::McpServer::Http(_)));
    assert_eq!(helper_of(&server).as_deref(), Some("get-token"));

    let sse = http(serde_json::json!({
        "type": "sse", "url": "https://mcp.example/sse", "headers_helper": "get-token",
    }));
    let server = sse.to_acp_mcp_server("s").expect("built");
    assert!(matches!(server, acp::McpServer::Sse(_)));
    assert_eq!(helper_of(&server).as_deref(), Some("get-token"));
}

#[test]
fn a_project_definition_keeps_its_helper() {
    // Folder trust and the held-definition digest gate a project helper, like a project stdio command.
    let mut cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp", "headers_helper": "get-token",
    }));
    cfg.untrusted_source = true;
    let server = cfg.to_acp_mcp_server("p").expect("built");
    assert_eq!(helper_of(&server).as_deref(), Some("get-token"));
}

#[test]
fn a_helper_together_with_a_bearer_token_file_refuses_the_server() {
    let cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp",
        "headers_helper": "get-token",
        "bearer_token_file": "/home/u/.config/tok",
    }));
    assert!(cfg.to_acp_mcp_server("both").is_none());
}

#[test]
fn a_helper_beside_a_configured_authorization_still_starts() {
    let cfg = http(serde_json::json!({
        "url": "https://mcp.example/mcp",
        "headers_helper": "get-token",
        "headers": {"Authorization": "Bearer fake-static-0001"},
    }));
    let server = cfg.to_acp_mcp_server("hw").expect("built");
    assert_eq!(helper_of(&server).as_deref(), Some("get-token"));
}
