use chrono::Utc;
use lance_context_core::RecordFilters;
use rig::{completion::Message, vector_store::VectorStoreError};

use crate::{JSON, MESSAGE, Shared, failed, row};

/// What was said, one row per message, in the same store as the documents.
///
/// ```no_run
/// # async fn turn(
/// #     agent: rig::Agent,
/// #     talks: rig_lance_context::Conversations,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// let talk = talks.load("talk").await?;
/// let answer = agent.prompt("And then?").history(talk).await?;
/// talks.append("talk", &answer.messages).await?;
/// # Ok(())
/// # }
/// ```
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

    /// Everything that was said, the oldest first.
    pub async fn load(&self, conversation: &str) -> Result<Vec<Message>, VectorStoreError> {
        let store = self.store.read().await;
        // The store gives rows by time and then by id, and its ids rise with time.
        let rows = store
            .list_filtered(None, None, Some(&self.of(conversation)))
            .await
            .map_err(failed)?;
        rows.iter()
            .map(|row| {
                let text = row.text_payload.as_deref().unwrap_or_default();
                Ok(serde_json::from_str(text)?)
            })
            .collect()
    }

    /// Adds what was said, in one write.
    pub async fn append(
        &self,
        conversation: &str,
        messages: &[Message],
    ) -> Result<(), VectorStoreError> {
        let now = Utc::now();
        let mut rows = Vec::with_capacity(messages.len());
        for message in messages {
            let role = match message {
                Message::System { .. } => "system",
                Message::User { .. } => "user",
                Message::Assistant { .. } => "assistant",
            };
            let text = serde_json::to_string(message)?;
            let mut row = row(MESSAGE, &self.tenant, role, now, JSON, text);
            row.session_id = Some(conversation.to_owned());
            rows.push(row);
        }
        Box::pin(self.store.read().await.add(&rows))
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Hides a conversation from every read. The bytes stay in older versions of
    /// the store until those are cleaned up there.
    pub async fn clear(&self, conversation: &str) -> Result<(), VectorStoreError> {
        let mut store = self.store.write().await;
        let rows = store
            .list_filtered(None, None, Some(&self.of(conversation)))
            .await
            .map_err(failed)?;
        for row in rows {
            store.delete_by_id(&row.id).await.map_err(failed)?;
        }
        Ok(())
    }
}
