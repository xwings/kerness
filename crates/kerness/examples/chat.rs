//! A conversation with an agent, printed while it is being written.
//!
//! A run that is over can be given more to do: it goes round again, with all
//! that was said and done so far. And `delta_sink` hears every reply as it
//! arrives, which is what makes a provider stream in the first place.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example chat
//! ```

use std::io::{stdin, stdout, Write};
use std::sync::Arc;

use kerness::channel::MultiChannel;
use kerness::error::Result;
use kerness::session::{RunDelta, RunOptions, Session, SessionConfig};
use kerness::stream::Delta;

/// A gameplan is a name, a path, or the text itself, as here.
const HARNESS: &str = "\
---
name: guide
---

You know the project in this directory inside out, and explain it to somebody who
is new to it. Look at the files before you say anything about them, and name the
ones you mean. Keep it short, and leave room for the next question.
";

fn ask() -> Option<String> {
    print!("\n\n> ");
    stdout().flush().ok()?;
    let mut line = String::new();
    stdin().read_line(&mut line).ok()?;
    let line = line.trim().to_string();
    (!line.is_empty()).then_some(line)
}

fn show(piece: &RunDelta) {
    match &piece.delta {
        Delta::Text(text) => print!("{text}"),
        // The connection broke, and the reply starts over.
        Delta::Discard => print!("\n[again] "),
        Delta::Reasoning(_) => {}
    }
    let _ = stdout().flush();
}

fn main() -> Result<()> {
    println!("Ask about the project in this directory. An empty line ends it.");
    let Some(question) = ask() else {
        return Ok(());
    };
    let session = Session::new(SessionConfig {
        gameplan: HARNESS.to_string(),
        topic: question,
        // Nobody else needs to print what was said.
        channel: Some(Arc::new(MultiChannel::new(Vec::new()))),
        ..Default::default()
    })?;
    let mut run = session.start(RunOptions {
        delta_sink: Some(Arc::new(show)),
        ..Default::default()
    })?;
    loop {
        // An error ends the attempt and not the conversation. What comes next
        // takes it up where it broke off.
        if let Some(error) = run.run()?.error {
            println!("\n[{error}]");
        }
        let Some(question) = ask() else {
            return Ok(());
        };
        run.follow_up(question)?;
    }
}
