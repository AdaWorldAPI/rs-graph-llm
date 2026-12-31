use chrono::Utc;
use lance_context_core::{ContextRecord, RecordFilters, StateMetadata};
use rig::{
    completion::Message,
    memory::{ConversationMemory, MemoryError},
    wasm_compat::WasmBoxedFuture,
};

use crate::{JSON, MESSAGE, Shared, row};

/// What was said, one row per message, in the same store as the documents.
///
/// Clearing a conversation hides its rows from every read. The bytes stay in
/// older versions of the store until those are cleaned up there.
#[derive(Clone)]
pub struct Conversations {
    store: Shared,
    tenant: Option<String>,
}

impl Conversations {
    pub fn new(store: Shared) -> Self {
        Self {
            store,
            tenant: None,
        }
    }

    /// Only this tenant's conversations.
    pub fn tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    fn of(&self, conversation: &str) -> RecordFilters {
        RecordFilters {
            source: Some(MESSAGE.to_owned()),
            tenant: self.tenant.clone(),
            session_id: Some(conversation.to_owned()),
            ..Default::default()
        }
    }
}

impl ConversationMemory for Conversations {
    fn load<'a>(
        &'a self,
        conversation: &'a str,
    ) -> WasmBoxedFuture<'a, Result<Vec<Message>, MemoryError>> {
        Box::pin(async move {
            let mut rows = self
                .store
                .read()
                .await
                .list_filtered(None, None, Some(&self.of(conversation)))
                .await
                .map_err(MemoryError::backend)?;
            rows.sort_by_key(|row| (row.created_at, step(row)));
            rows.iter()
                .map(|row| {
                    let text = row.text_payload.as_deref().unwrap_or_default();
                    serde_json::from_str(text).map_err(MemoryError::backend)
                })
                .collect()
        })
    }

    fn append<'a>(
        &'a self,
        conversation: &'a str,
        messages: Vec<Message>,
    ) -> WasmBoxedFuture<'a, Result<(), MemoryError>> {
        Box::pin(async move {
            // One turn is one moment; the step keeps its messages in order.
            let now = Utc::now();
            let rows = messages
                .iter()
                .zip(0..)
                .map(|(message, step)| {
                    let role = match message {
                        Message::System { .. } => "system",
                        Message::User { .. } => "user",
                        Message::Assistant { .. } => "assistant",
                    };
                    let text = serde_json::to_string(message)?;
                    let mut row = row(MESSAGE, &self.tenant, role, now, JSON, text);
                    row.session_id = Some(conversation.to_owned());
                    row.state_metadata = Some(StateMetadata {
                        step: Some(step),
                        ..Default::default()
                    });
                    Ok(row)
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()
                .map_err(MemoryError::backend)?;
            let store = self.store.read().await;
            store.add(&rows).await.map_err(MemoryError::backend)?;
            Ok(())
        })
    }

    fn clear<'a>(&'a self, conversation: &'a str) -> WasmBoxedFuture<'a, Result<(), MemoryError>> {
        Box::pin(async move {
            let mut store = self.store.write().await;
            let rows = store
                .list_filtered(None, None, Some(&self.of(conversation)))
                .await
                .map_err(MemoryError::backend)?;
            for row in rows {
                store
                    .delete_by_id(&row.id)
                    .await
                    .map_err(MemoryError::backend)?;
            }
            Ok(())
        })
    }
}

fn step(row: &ContextRecord) -> i32 {
    row.state_metadata
        .as_ref()
        .and_then(|s| s.step)
        .unwrap_or(0)
}
