use rig::{Agent, ModelExt, providers::openrouter};

pub fn get_llm_agent(prompt: &str) -> anyhow::Result<Agent> {
    let api_key = std::env::var("OPENROUTER_API_KEY")
        .map_err(|_| anyhow::anyhow!("OPENROUTER_API_KEY not set"))?;
    let model = openrouter::new(api_key).completion("openai/gpt-4o-mini");
    Ok(model.instruct(prompt).build())
}
