//! `[toolset] disabled` through the real ACP path; see `toolset_acp`.
#[allow(dead_code)]
mod acp_harness;
#[allow(dead_code)]
mod p148_support;
mod toolset_acp;

#[test]
fn disabled_tools_leave_every_request_and_nothing_else_changes() {
    toolset_acp::disabled_tools_leave_every_request_and_nothing_else_changes();
}
