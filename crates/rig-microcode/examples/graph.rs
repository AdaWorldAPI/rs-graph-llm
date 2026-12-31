//! A model builds episodes and a graph of causes from what was said.
//!
//! `ANTHROPIC_API_KEY=… MODEL=… cargo run -p rig-microcode --example graph -- thoughts.txt`
//!
//! The file has one thought per line. What comes out are claims of a model, not
//! evidence, whatever they call themselves: nothing here checks them.

use std::{error::Error, sync::Arc, time::Duration};

use graph_flow::llm::connection;
use rig::{AgentBuilder, providers::anthropic::AnthropicConfig};
use rig_microcode::{Codebook, Talk};
use rig_reqwest::ReqwestClient;

const TASK: &str = "Below are numbered thoughts from a conversation. First note a short name for each \
    episode they fall into, and say for every thought which episode it belongs to. Then say what causes, \
    enables, prevents, supports or contradicts what, but only where the thoughts give a reason for it; \
    leave out the rest. Causality is observed if one only came with the other, causal if it produced it, \
    intervention if somebody did it to see what follows, counterfactual if it is about what did not happen. \
    Level says what the statement is: an observation, an insight, a structure that recurs, a generalization, \
    or an axiom. A statement can be about another statement. Finish with one sentence.\n\n";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let file = std::env::args().nth(1).ok_or("which file?")?;
    let talk = Talk::default();
    talk.note(
        std::fs::read_to_string(file)?
            .lines()
            .filter(|line| !line.trim().is_empty()),
    )?;
    let graph: Arc<Codebook> = Arc::new(serde_json::from_str(include_str!(
        "../codebooks/graph.json"
    ))?);

    let client = AnthropicConfig::from_env()?
        .connect(ReqwestClient::from(connection(Duration::from_secs(120))?));
    let agent = AgentBuilder::new(client.completion(std::env::var("MODEL")?))
        .tools([
            talk.note_tool(),
            talk.look_up_tool(),
            talk.say_tool("relate", "Say how thoughts relate: a to b.", graph.clone()),
        ])
        .max_tokens(8000)
        .max_turns(12)
        .build();
    let answer = agent.prompt(format!("{TASK}{}", talk.show())).await?;
    println!("{}\n\n{}\n", talk.show(), answer.output());
    let said: Vec<_> = talk
        .said(&graph)
        .into_iter()
        .map(|(_, statement)| statement)
        .collect();
    println!(
        "{} statements in {} bytes; {:?}",
        said.len(),
        graph.pack(&said).len(),
        answer.usage
    );
    Ok(())
}
