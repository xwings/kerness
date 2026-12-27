//! Research that keeps notes, and that can be interrupted.
//!
//! Two files, for two different things. The notes are what the agents thought
//! worth keeping: prose that is yours, and that the next run reads as well. The
//! run file is where this run stands, saved at every step. Stop the program with
//! Ctrl-C, start it again, and it goes on where it was, without paying twice for
//! what was said. Delete the file to start over.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example research
//! ```

use kerness::error::Result;
use kerness::session::{Session, SessionConfig};

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "research".to_string(),
        topic: "What does quantum computing mean for the cryptography in use today?".to_string(),
        memory: "research-notes.md".to_string(),
        // Off unless asked for. Without it the agents read the notes and are
        // offered no way to add to them.
        memory_write: true,
        session_file: Some("research-run.json".to_string()),
        ..Default::default()
    })?;

    let result = session.run()?;

    println!("\n--- What holds ---");
    let findings = result.fields["findings"].as_array();
    for finding in findings.into_iter().flatten() {
        println!("- {}", finding.as_str().unwrap_or_default());
    }

    // Asked of the session and not of a copy from before: the agents wrote to it
    // in the meantime, and what the session came to is in there as well.
    println!("\n--- research-notes.md ---\n{}", session.memory()?);
    Ok(())
}
