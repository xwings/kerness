//! One debate between the models of two vendors.
//!
//! The harness brings the cast and says what each of them is there for. Which
//! model plays whom is for the program to say, in one string: who serves it, and
//! what it is called there. The keys come from the environment.
//!
//! ```sh
//! export OPENAI_API_KEY=sk-... ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example debate
//! ```
//!
//! For a run that needs no key at all, see `offline_debate`.

use kerness::error::Result;
use kerness::session::{Session, SessionConfig};

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "debate".to_string(),
        topic: "Should the cache be write-through?".to_string(),
        ..Default::default()
    })?;

    for agent in session.team() {
        let model = match agent.name.as_str() {
            "opponent" => "openai/gpt-5.2",
            _ => "anthropic/claude-opus-5-6",
        };
        session.add_agent(agent.with_model(model))?;
    }

    let result = session.run()?;

    println!("\n--- Result ---");
    println!("Turns:     {}", result.turns_completed);
    println!("Consensus: {}", result.fields["consensus"]);
    println!("In short:  {}", result.fields["summary"]);
    Ok(())
}
