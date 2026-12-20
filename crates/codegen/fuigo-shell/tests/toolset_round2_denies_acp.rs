//! `[toolset] disabled` through the real ACP path; see `toolset_acp`.
#[allow(dead_code)]
mod acp_harness;
#[allow(dead_code)]
mod p148_support;
mod toolset_acp;

#[test]
fn round2_profile_and_cli_denies_survive_start_and_model_switch() {
    toolset_acp::round2_profile_and_cli_denies_survive_start_and_model_switch();
}
