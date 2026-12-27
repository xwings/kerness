//! Sending a session's output somewhere the framework has never heard of.
//!
//! Kerness ships a console, a file, a log and a fan-out. It ships no Slack, no
//! Telegram, no webhook — a chat transport is an interface choice belonging to
//! the program using the framework, not to the framework. What that costs is
//! the two methods below.
//!
//! This one writes newline-delimited JSON, which is what a log pipeline wants
//! and no built-in produces. Note that it *reports* a write failure rather than
//! returning it: inside a [`MultiChannel`] the error is logged and the fan-out
//! continues anyway, and on its own a full disk on the notification path should
//! not abort a paid-for run mid-turn. A channel whose delivery is the point —
//! one a human is waiting on — should return the error instead.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example custom_channel
//! ```

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kerness::channel::{Channel, ConsoleChannel, MultiChannel};
use kerness::error::Result;
use kerness::session::{Session, SessionConfig};
use serde_json::json;

/// Appends one JSON object per message.
///
/// The lock is not for the session's sake, which delivers one message at a time,
/// but because [`Channel`] requires `Sync`, and a channel that a caller also
/// writes to from elsewhere should not interleave half-written lines.
struct JsonLinesChannel {
    path: PathBuf,
    lock: Mutex<()>,
}

impl JsonLinesChannel {
    fn new(path: impl Into<PathBuf>) -> JsonLinesChannel {
        JsonLinesChannel {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    fn append(&self, sender: &str, message: &str) {
        let _held = self.lock.lock().expect("channel lock");
        let line = json!({"sender": sender, "text": message});
        let written = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| writeln!(file, "{line}"));
        if let Err(err) = written {
            eprintln!("[jsonl] delivery failed, continuing: {err}");
        }
    }
}

impl Channel for JsonLinesChannel {
    fn send(&self, sender: &str, message: &str) -> Result<()> {
        self.append(sender, message);
        Ok(())
    }
}

fn main() -> Result<()> {
    // Every message goes to both. One failing does not stop the other, and does
    // not stop the run.
    let channel = Arc::new(MultiChannel::new(vec![
        Arc::new(ConsoleChannel::default()),
        Arc::new(JsonLinesChannel::new("transcript.jsonl")),
    ]));

    let mut session = Session::new(SessionConfig {
        gameplan: "debate".to_string(),
        topic: "Should the cache be write-through?".to_string(),
        channel: Some(channel),
        ..Default::default()
    })?;

    let result = session.run()?;
    println!("\nIn short: {}", result.fields["summary"]);
    println!("All of it is in transcript.jsonl.");
    Ok(())
}
