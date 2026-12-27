//! A harness whose answer is a value of yours.
//!
//! What a harness declares under `result:` comes back by name and type, from any
//! model, and is held against the declaration first. From there it is one step
//! into a type of the program.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example structured_output
//! ```

use kerness::error::{Error, Result};
use kerness::session::{Session, SessionConfig};
use serde::Deserialize;

/// Compiled into the program, so there is no file to ship with it.
const HARNESS: &str = "\
---
name: bid-review
team:
  buyer: Weigh the price against the risk of not getting what was paid for.
  engineer: Judge whether it can be built, and lived with afterwards.
  chair: Decide, on nothing but what the other two have shown.
loop:
  phases:
    - name: assess
      parallel: true
      agents: [buyer, engineer]
      instruction: Assess the bid from your side, with the reasons that carry it.
    - name: decide
      agents: [chair]
result:
  pass: {type: bool, description: Whether the bid enters the final round.}
  score: {type: int, description: From 0 to 100.}
  risks: {type: list, description: 'What can go wrong, the worst first.'}
---

This is about one bid. Hold on to what it says, and name what it leaves out.
";

#[derive(Debug, Deserialize)]
struct Verdict {
    pass: bool,
    score: u8,
    risks: Vec<String>,
}

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: HARNESS.to_string(),
        topic: "Northwind Systems offers to rebuild the depot for 480,000 in six months. The \
                budget is 520,000. Two of their last five projects were late."
            .to_string(),
        ..Default::default()
    })?;
    let result = session.run()?;

    let verdict: Verdict = serde_json::from_value(result.fields.into())
        .map_err(|error| Error::Value(format!("The verdict is incomplete: {error}")))?;
    println!("\n--- Verdict ---");
    println!(
        "{} with {} points",
        if verdict.pass { "In" } else { "Out" },
        verdict.score
    );
    for risk in verdict.risks {
        println!("- {risk}");
    }
    Ok(())
}
