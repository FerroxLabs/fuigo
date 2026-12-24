pub mod at_rest;
mod at_rest_schema;
pub mod child_env;
pub mod in_place;
pub mod owner_only;
mod sanitizer;
pub mod sent_credentials;
#[cfg(feature = "test-support")]
pub mod test_probe;

pub use sanitizer::{
    PrivateKeyJoin, opens_private_key_block, redact_credential_shapes, redact_json_string_values,
    redact_private_key_blocks, redact_secrets, redact_url, redact_user_paths, walk_json_strings,
};

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Grows with every change of the recorded credentials (sent or at rest), before the call that made it returns: text
/// scrubbed while this stayed the same holds no credential recorded so far.
pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn next_generation() {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}
