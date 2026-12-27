//! Giving agents a tool of your own.
//!
//! A tool is a name, a description, a JSON Schema and a function. The schema is
//! the contract: arguments are held against it before the function is called, so
//! it gets what it asked for or is not called at all.
//!
//! Two things worth noticing in the function below:
//!
//! - It returns `Result`, and an `Err` does not end the run. The model reads what
//!   went wrong, and can try something else.
//! - It is told who asks. A tool that keeps anything apart per agent needs it,
//!   and one that logs wants it.
//!
//! How a tool is put to a model is not your problem. One that takes tools gets
//! the provider's own kind, and one that only knows text gets the same
//! description in its prompt, and has its answer read for calls.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example custom_tool
//! ```

use std::sync::Arc;

use kerness::error::{Error, Result};
use kerness::session::{Session, SessionConfig};
use kerness::tooling::Arguments;
use serde_json::json;

/// The prices this example knows. A real one would ask a service.
const PRICES: [(&str, f64); 3] = [("KER", 41.20), ("ACME", 7.05), ("NRTH", 118.75)];

/// Look up what one share was last traded at.
fn quote(arguments: &Arguments, actor: &str) -> Result<String> {
    // There, and a string, because the schema says so.
    let ticker = arguments["ticker"].as_str().unwrap_or_default();
    println!("[quote] {actor} asks for {ticker}");
    match PRICES.iter().find(|(name, _)| *name == ticker) {
        Some((_, price)) => Ok(format!("{ticker} was last traded at {price:.2}")),
        None => Err(Error::Value(format!("There is no price for '{ticker}'."))),
    }
}

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "debate".to_string(),
        topic: "Is KER fairly priced against ACME and NRTH?".to_string(),
        ..Default::default()
    })?;
    session.add_tool(
        "quote",
        "Look up what a share was last traded at.",
        json!({
            "type": "object",
            "properties": {
                "ticker": {"type": "string", "enum": ["KER", "ACME", "NRTH"]},
            },
            "required": ["ticker"],
        }),
        Arc::new(quote),
    )?;

    let result = session.run()?;

    println!("\nIn short: {}", result.fields["summary"]);
    Ok(())
}
