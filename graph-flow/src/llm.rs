//! The one seam to a language model.
//!
//! A task holds an `Arc<dyn Completion>` and knows no provider. With the
//! feature `rig` every Rig agent is one, and [`ask`] is there for whoever needs
//! more than the text: the talk so far, the tokens used, the raw answer.

use async_trait::async_trait;

use crate::error::Result;

/// Anything that turns a prompt into text. A Rig agent is the usual one;
/// tests use a deterministic double.
#[async_trait]
pub trait Completion: Send + Sync {
    /// Complete one prompt.
    async fn complete(&self, prompt: String) -> Result<String>;
}

#[cfg(feature = "rig")]
pub use with_rig::ask;

#[cfg(feature = "rig")]
mod with_rig {
    use async_trait::async_trait;
    use rig::agent::Agent;
    use rig::completion::{
        AssistantContent, Completion as _, CompletionModel, CompletionResponse, Message,
    };

    use crate::error::{GraphError, Result};

    /// Ask `agent` once, after the `talk` so far: its text, and the whole
    /// answer with the tokens used and what the provider said beside it.
    ///
    /// One call and no tools: whatever else the answer holds is in
    /// `choice` for the caller.
    ///
    /// # Errors
    /// The model did not answer.
    pub async fn ask<M: CompletionModel + 'static>(
        agent: &Agent<M>,
        said: impl Into<Message>,
        talk: Vec<Message>,
    ) -> Result<(String, CompletionResponse<M::Response>)> {
        let failed = |e: rig::completion::CompletionError| {
            GraphError::TaskExecutionFailed(format!("the model did not answer: {e}"))
        };
        let request = agent.completion(said.into(), talk).await.map_err(failed)?;
        let answer = request.send().await.map_err(failed)?;
        let text = answer.choice.iter().filter_map(|part| match part {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        });
        Ok((text.collect(), answer))
    }

    #[async_trait]
    impl<M: CompletionModel + 'static> super::Completion for Agent<M> {
        /// An answer that used up `max_tokens` was cut off and is an error, so
        /// nobody takes half a sentence for a whole one.
        async fn complete(&self, prompt: String) -> Result<String> {
            let (text, answer) = ask(self, prompt, Vec::new()).await?;
            match self.max_tokens {
                Some(most) if answer.usage.output_tokens >= most => Err(
                    GraphError::TaskExecutionFailed("the model's answer was cut off".into()),
                ),
                _ => Ok(text),
            }
        }
    }
}

/// An HTTP client for Rig's `http_client(..)`, with rustls and ring.
///
/// Rig's own TLS brings aws-lc, a C library with a CMake build; ring has some C
/// and assembly, too, but needs no more than a compiler.
///
/// # Errors
/// The certificates of this machine cannot be read.
#[cfg(feature = "rig-ring")]
pub fn connection(patience: std::time::Duration) -> std::result::Result<reqwest::Client, String> {
    // An error means that the program has chosen a provider already.
    #[allow(deprecated, reason = "the other one is aws-lc; ring lacks post-quantum keys")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder().timeout(patience).build();
    client.map_err(|e| e.to_string())
}

#[cfg(all(test, feature = "rig"))]
mod tests {
    use super::*;
    use rig::agent::AgentBuilder;
    use rig::completion::{Message, Usage};
    use rig::test_utils::{MockCompletionModel, MockTurn};
    use std::sync::Arc;

    fn says(text: &str, tokens: u64) -> MockCompletionModel {
        let mut usage = Usage::new();
        usage.output_tokens = tokens;
        MockCompletionModel::from_turns([MockTurn::text(text).with_usage(usage)])
    }

    #[tokio::test]
    async fn a_rig_agent_is_a_completion_and_keeps_its_instructions() {
        let model = says("Nine.", 2);
        let agent = AgentBuilder::new(model.clone()).preamble("Be brief.");
        let voice: Arc<dyn Completion> = Arc::new(agent.max_tokens(10).build());
        assert_eq!(voice.complete("How many?".into()).await.unwrap(), "Nine.");
        let asked = format!("{:?}", model.requests());
        assert!(asked.contains("Be brief.") && asked.contains("How many?"), "{asked}");
    }

    #[tokio::test]
    async fn half_an_answer_is_an_error() {
        let agent = AgentBuilder::new(says("Nine and", 10)).max_tokens(10).build();
        let error = agent.complete("How many?".into()).await.unwrap_err();
        assert!(error.to_string().contains("cut off"), "{error}");
    }

    #[tokio::test]
    async fn the_talk_so_far_and_the_tokens_are_there_for_who_needs_them() {
        let model = says("As I said, nine.", 5);
        let agent = AgentBuilder::new(model.clone()).build();
        let talk = vec![Message::user("How many?"), Message::assistant("Nine.")];
        let (text, answer) = ask(&agent, "Really?", talk).await.unwrap();
        assert_eq!((text.as_str(), answer.usage.output_tokens), ("As I said, nine.", 5));
        let asked = format!("{:?}", model.requests());
        let place = |words: &str| asked.find(words).unwrap();
        assert!(place("How many?") < place("Nine.") && place("Nine.") < place("Really?"));
    }

    #[cfg(feature = "rig-ring")]
    #[test]
    fn the_connection_needs_no_other_tls() {
        connection(std::time::Duration::from_secs(1)).unwrap();
    }
}
