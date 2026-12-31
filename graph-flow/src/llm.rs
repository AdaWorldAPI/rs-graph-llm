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
    use rig::Agent;
    use rig::agent::PromptResponse;
    use rig::completion::Message;

    use crate::error::{GraphError, Result};

    /// Ask `agent` once, after the `talk` so far: its text, and the whole
    /// answer with the tokens used and what the provider said beside it.
    ///
    /// # Errors
    /// The model did not answer, or was cut off: half an answer is none.
    pub async fn ask(
        agent: &Agent,
        said: impl Into<Message>,
        talk: Vec<Message>,
    ) -> Result<(String, PromptResponse)> {
        let answer = agent.prompt(said).history(talk).await.map_err(|e| {
            GraphError::TaskExecutionFailed(format!("the model did not answer: {e}"))
        })?;
        let ended = answer.completion_calls.last().and_then(|call| call.finish_reason.as_ref());
        if let Some(why) = ended.filter(|why| why.truncated_output()) {
            let error = format!("the answer was cut off: {why:?}");
            return Err(GraphError::TaskExecutionFailed(error));
        }
        Ok((answer.output(), answer))
    }

    #[async_trait]
    impl super::Completion for Agent {
        async fn complete(&self, prompt: String) -> Result<String> {
            Ok(ask(self, prompt, Vec::new()).await?.0)
        }
    }
}

/// An HTTP client to connect one of Rig's providers through, with rustls and ring:
/// `AnthropicConfig::from_env()?.connect(ReqwestClient::from(connection(patience)?))`.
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
    use rig::completion::{FinishReason, Message, Usage};
    use rig::test_utils::{MockRuntime, MockScript, MockTurn};
    use rig::{Agent, AgentBuilder, Model};
    use std::sync::Arc;

    type Mock = Model<MockScript, MockRuntime>;

    fn says(turn: MockTurn) -> Mock {
        Mock::from_turns([turn])
    }

    fn agent(model: &Mock) -> AgentBuilder {
        AgentBuilder::new(model.clone())
    }

    #[tokio::test]
    async fn a_rig_agent_is_a_completion_and_keeps_its_instructions() {
        let model = says(MockTurn::text("Nine."));
        let voice: Arc<dyn Completion> = Arc::new(agent(&model).preamble("Be brief.").build());
        assert_eq!(voice.complete("How many?".into()).await.unwrap(), "Nine.");
        let asked = format!("{:?}", model.requests());
        assert!(asked.contains("Be brief.") && asked.contains("How many?"), "{asked}");
    }

    #[tokio::test]
    async fn half_an_answer_is_an_error() {
        let half = MockTurn::text("Nine and").with_finish_reason(FinishReason::Length);
        let agent: Agent = agent(&says(half)).build();
        let error = agent.complete("How many?".into()).await.unwrap_err();
        assert!(error.to_string().contains("cut off: Length"), "{error}");
    }

    #[tokio::test]
    async fn the_talk_so_far_and_the_tokens_are_there_for_who_needs_them() {
        let usage = Usage::new().output_tokens(5);
        let model = says(MockTurn::text("As I said, nine.").with_usage(usage));
        let agent = agent(&model).build();
        let talk = vec![Message::user("How many?"), Message::assistant("Nine.")];
        let (text, answer) = ask(&agent, "Really?", talk).await.unwrap();
        assert_eq!((text.as_str(), answer.usage.output_tokens), ("As I said, nine.", Some(5)));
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
