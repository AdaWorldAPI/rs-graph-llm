//! lance-context as Rig's store.
//!
//! Rig brings an in-memory index, a file store for sessions and a table layout of
//! its own per database. Here one lance-context store takes all of their places:
//!
//! * [`Documents`] is what an agent retrieves from (`VectorStoreIndex`), and
//!   what documents are put into (`InsertDocuments`).
//! * [`Conversations`] is what was said. Rig's agents remember nothing by
//!   themselves: whoever asks gives them the talk so far and keeps what came of it.
//!
//! Both only use what lance-context offers publicly, the way a search index is
//! used: rows go in once, a query gives ids, and the text is read last, for the
//! rows that are shown.
//!
//! This is the edge, where text and JSON belong. Nothing in lance-graph reads
//! through here.

mod conversations;
mod documents;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use lance_context_core::{ContextRecord, ContextStore, LIFECYCLE_ACTIVE, generate_id};
use rig::vector_store::VectorStoreError;
use tokio::sync::RwLock;

pub use conversations::Conversations;
pub use documents::Documents;
/// The store itself, so that a caller needs no second dependency to open one.
pub use lance_context_core as store;

/// One open store, shared by everything that reads and writes it.
///
/// Forgetting a conversation is the one thing that takes the store alone.
pub type Shared = Arc<RwLock<ContextStore>>;

/// Shares an open store.
pub fn share(store: ContextStore) -> Shared {
    Arc::new(RwLock::new(store))
}

/// The `source` of a document's rows, and of a conversation's.
const DOCUMENT: &str = "rig:document";
const MESSAGE: &str = "rig:message";

const JSON: &str = "application/json";
const TEXT: &str = "text/plain";

fn row(
    source: &str,
    tenant: &Option<String>,
    role: &str,
    at: DateTime<Utc>,
    kind: &str,
    text: String,
) -> ContextRecord {
    let id = generate_id();
    ContextRecord {
        run_id: id.clone(),
        id,
        external_id: None,
        bot_id: None,
        session_id: None,
        tenant: tenant.clone(),
        source: Some(source.to_owned()),
        created_at: at,
        role: role.to_owned(),
        state_metadata: None,
        metadata: None,
        relationships: Vec::new(),
        expires_at: None,
        retention_policy: None,
        lifecycle_status: LIFECYCLE_ACTIVE.to_owned(),
        retired_at: None,
        retired_reason: None,
        supersedes_id: None,
        superseded_by_id: None,
        content_type: kind.to_owned(),
        text_payload: Some(text),
        binary_payload: None,
        payload_uri: None,
        payload_size: None,
        payload_checksum: None,
        embedding: None,
    }
}

fn failed(error: lance_context_core::LanceError) -> VectorStoreError {
    VectorStoreError::datastore(error)
}
