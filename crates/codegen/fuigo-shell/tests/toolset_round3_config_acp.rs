//! `[toolset] disabled` through the real ACP path; see `toolset_acp`.
#[allow(dead_code)]
mod acp_harness;
#[allow(dead_code)]
mod p148_support;
mod toolset_acp;

#[test]
fn round3_config_read_file_stays_removed_everywhere() {
    toolset_acp::round3_config_read_file_stays_removed_everywhere();
}
