//! People of your own in a harness that somebody else wrote.
//!
//! `discussion` brings three participants and a moderator. Adding anybody leaves
//! the rest of the cast to the program, so this one seats a round of its own and
//! keeps the flow: everybody opens alone, the moderator leads through the
//! middle, and everybody says what changed their mind.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example discussion
//! ```

use kerness::agent::Agent;
use kerness::error::Result;
use kerness::session::{Session, SessionConfig};
use serde_json::Value;

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "discussion".to_string(),
        topic: "What makes a good programming language?".to_string(),
        ..Default::default()
    })?;

    for (name, persona) in [
        ("Alice", "Systems programmer who values performance"),
        ("Bob", "Web developer who values getting things done"),
        ("Carol", "Academic who studies the theory of languages"),
    ] {
        session.add_agent(Agent {
            persona: Some(persona.to_string()),
            ..Agent::new(name)
        })?;
    }
    session.add_agent(Agent::new("Facilitator").with_role("orchestrator"))?;

    // The prompt has one line for a skill, its name and what it is for. Whoever
    // needs it loads the rest.
    session.add_skill("challenge")?;

    let result = session.run()?;

    // What the harness declares under `result:` arrives by name and type.
    println!("\n--- Still open ---");
    let open = result.fields["open_questions"].as_array();
    for question in open.into_iter().flatten().filter_map(Value::as_str) {
        println!("- {question}");
    }
    Ok(())
}
