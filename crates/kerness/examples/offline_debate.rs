//! A whole session, start to finish, with no API key and no network.
//!
//! Every other example needs a model before it does anything, which makes them
//! a poor first thing to run from a clean clone. This one implements
//! [`Provider`] over a script, so the phases, the turns, the verdict and the
//! declared result fields are all real, and only the model is not.
//!
//! It is also the smoke test CI runs: a change that breaks the run breaks this
//! before it reaches anyone's key.
//!
//! ```sh
//! cargo run -p kerness --example offline_debate
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kerness::error::{Error, Result};
use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
use kerness::session::{Session, SessionConfig};
use kerness::tooling::ToolSpec;
use serde_json::Value;

/// What everybody says. The two sides have one reply for each round of the
/// `debate` harness. The moderator has a draft and what became of it, because a
/// verdict is looked at once more before it counts.
const SCRIPT: [(&str, &[&str]); 3] = [
    (
        "turn from proponent",
        &[
            "Yes. Whoever reads after a write sees what was written, and a crash loses \
             nothing. Mostly writes and hardly any reads would change my mind.",
            "\"The cache fills up with things nobody asks for.\" An hour to live takes care \
             of most of that. Writing back trades it for a window in which a crash loses \
             orders that were confirmed.",
            "\"Every write waits for the slowest node.\" It waits for the database today, \
             and that is the slower of the two.",
            "Opponent, what becomes of an order that was confirmed and not yet flushed when \
             its cache node dies?",
            "How many keys are written and never read again? I do not know. Nobody has \
             counted, and it should be done before anybody picks a time to live.",
            "I hold on to write-through for orders. For session data I have nothing left to \
             put up against filling the cache on reads.",
        ],
    ),
    (
        "turn from opponent",
        &[
            "No. Most of what is written here is never read again, so the cache fills up \
             with things nobody asks for. A write that must not be lost would change my mind.",
            "\"A crash loses nothing\" is the best argument there is, and it holds for \
             orders. Nine writes out of ten are session data, and there it buys little.",
            "\"An hour to live takes care of most of that.\" Only when an hour of session \
             data fits, and nobody has shown that it does.",
            "Proponent, how many of the keys that are written are ever read again?",
            "It is gone. That is the price of writing back, and for orders it is too high.",
            "I give up writing back. Orders go through, and session data is cached when \
             somebody reads it.",
        ],
    ),
    (
        "final summary",
        &[
            "Write through, everywhere: the side for it held its ground.",
            "Write through for orders, and fill the cache on reads for session data.\n\n\
             The case for it: a confirmed order survives a crash, and nobody reads a stale \
             one. The case against it: most keys are never read again and only take up \
             room. Writing back was given up under questioning, by the side that proposed \
             it.\n\n\
             Open: how many keys are read again. Nobody has counted.\n\n\
             ```json\n\
             {\"consensus\": true, \"summary\": \"Write through for orders, fill on reads \
             for session data.\"}\n\
             ```",
        ],
    ),
];

/// A provider that reads from a script instead of a socket.
struct Scripted {
    base: ProviderBase,
    /// How far everybody is.
    spoken: Mutex<HashMap<String, usize>>,
}

impl Provider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    /// Never reached: `chat_with_retries` below answers every call. A real
    /// provider writes this one and leaves the other alone.
    fn chat(
        &self,
        _model: &str,
        _messages: &[Value],
        _tools: Option<&[ToolSpec]>,
        _effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        Err(Error::provider("There is no model here."))
    }

    /// *purpose* says what a request is for, such as `turn from proponent`. A
    /// provider that sends them somewhere puts it into its log.
    fn chat_with_retries(
        &self,
        _model: &str,
        _messages: &[Value],
        purpose: &str,
        _tools: Option<&[ToolSpec]>,
        _effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        // Both sides are asked at the same time, each on a thread of its own.
        let mut spoken = self.spoken.lock().expect("nobody panics with it");
        let next = spoken.entry(purpose.to_string()).or_default();
        let reply = SCRIPT
            .iter()
            .find(|(whose, _)| *whose == purpose)
            .and_then(|(_, replies)| replies.get(*next))
            .ok_or_else(|| Error::provider(format!("Nothing is written for the {purpose}.")))?;
        *next += 1;
        Ok(ProviderResponse::text(*reply))
    }
}

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "debate".to_string(),
        topic: "Should the cache be write-through?".to_string(),
        provider: Some(Arc::new(Scripted {
            // No retries: there is nothing to retry against.
            base: ProviderBase::new(0, 0.0, None),
            spoken: Mutex::default(),
        })),
        model: Some("scripted".to_string()),
        ..Default::default()
    })?;

    let result = session.run()?;

    println!("\n--- Result ---");
    println!("Turns:     {}", result.turns_completed);
    println!("Consensus: {}", result.fields["consensus"]);
    println!("In short:  {}", result.fields["summary"]);
    Ok(())
}
