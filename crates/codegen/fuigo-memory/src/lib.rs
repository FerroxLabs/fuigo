//! Cross-session memory for Fuigo.
//!
//! Memory files are markdown under `~/.fuigo/memory/`, one global file plus a subdirectory per workspace.
//!
//! ## Data Layout
//!
//! ```text
//! ~/.fuigo/memory/
//!   ├── MEMORY.md                         # Global curated knowledge
//!   └── {workspace_hash}/                 # Per-workspace (blake3(cwd)[..16])
//!       ├── MEMORY.md                     # Project-level curated knowledge
//!       ├── .insights/                    # Dream report and suggestion queue (never indexed)
//!       └── sessions/
//!           ├── YYYY-MM-DD-{slug}-{sid8}.md  # Session logs
//!           └── {sid8}.signals.json          # Per-session friction counts
//! ```
//!
//! ## Feature Flag
//!
//! Memory is enabled through `FUIGO_MEMORY`, `[memory] enabled`, or remote settings.
//! When disabled, this crate is not initialized by the host.

pub mod archive;
pub mod backend;
pub mod chunker;
mod cjk;
mod decode;
pub mod dream;
pub mod dream_insights;
pub mod dream_lock;
pub mod embedding;
pub mod flush;
pub mod index;
pub mod mmr;
pub mod observation;
pub mod query_expansion;
pub mod safety;
pub mod schema;
pub mod search;
pub mod storage;
pub mod text_utils;
pub mod watcher;

pub use backend::{EndpointScopedCredentials, MemoryBackendImpl, MemoryBackendParams};
pub use index::{MemoryIndex, init_sqlite_vec};
pub use observation::*;
pub use storage::{LegacyMemoryNotice, LegacyMemoryOutcome, MemoryScope, MemoryStorage};

pub(crate) const MEMORY_LOG_TARGET: &str = "fuigo_memory";

/// Embed all chunks that don't have embeddings yet.
///
/// Queries the index for unembedded chunks, batches them through the embedding provider, and upserts the results.
/// Logs progress.
///
/// This is the async glue between the sync `MemoryIndex` and the async `EmbeddingProvider`.
/// Call after reindex, flush writes, or session-end writes.
pub async fn embed_missing_chunks(
    index: &mut MemoryIndex,
    provider: &dyn embedding::EmbeddingProvider,
) -> usize {
    if index.bind_embedding_provider(provider).is_err() {
        return 0;
    }
    let chunks = match index.chunks_without_embeddings() {
        Ok(c) if c.is_empty() => return 0,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                target: MEMORY_LOG_TARGET,
                error = %e,
                "failed to query chunks without embeddings"
            );
            return 0;
        }
    };

    let total = chunks.len();
    let mut embedded = 0;

    // 32 is the provider's typical max batch size
    for batch in chunks.chunks(32) {
        let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
        match provider.embed_batch(&texts).await {
            Ok(embeddings) => {
                for ((chunk_id, source_text), embedding) in batch.iter().zip(embeddings.iter()) {
                    if let Err(e) =
                        index.upsert_embedding_if_current(chunk_id, source_text, embedding)
                    {
                        tracing::warn!(
                            target: MEMORY_LOG_TARGET,
                            chunk_id,
                            error = %e,
                            "failed to upsert embedding"
                        );
                    } else {
                        embedded += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: MEMORY_LOG_TARGET,
                    error = %e,
                    batch_size = texts.len(),
                    "embedding batch failed, skipping"
                );
            }
        }
    }

    if embedded > 0 {
        tracing::info!(
            target: MEMORY_LOG_TARGET,
            embedded,
            total,
            "embedded missing chunks"
        );
    }
    embedded
}

#[cfg(test)]
mod quality_tests;

#[cfg(test)]
mod dream_insights_tests;
#[cfg(test)]
mod filter_tests;
#[cfg(test)]
mod p91_identity_tests;

#[cfg(test)]
mod rowsa2_tests;

#[cfg(test)]
mod redteam_tests;

#[cfg(test)]
mod mem2_tests;
