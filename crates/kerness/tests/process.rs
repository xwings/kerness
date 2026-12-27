//! What goes by the whole process: its environment, and where it logs to.
//!
//! In a file of their own, because neither belongs to a test, and the ones here
//! keep out of each other's way.

mod common;

use std::sync::{Arc, Mutex};

use serde_json::json;

use common::server::Server;
use common::{config, RecordingChannel, ScriptedProvider, TempDir};
use kerness::logging::{set_logger, Level, Logger};
use kerness::session::{Session, SessionConfig};
use kerness::tooling::Arguments;

#[test]
fn a_harness_runs_in_one_call() {
    let server = Server::openai(&["It is high at noon."]);
    std::env::set_var("KERNESS_MODEL", "custom/mock-1");
    std::env::set_var("KERNESS_BASE_URL", server.url("/v1"));
    let temp = TempDir::new("one-call");
    let harness = temp.write("tide.md", "---\nname: tide\n---\nAnswer.\n");

    let result = kerness::run(harness.to_string_lossy(), "the tide").expect("it runs");
    assert_eq!(result.topic, "the tide");
    assert_eq!(result.summary(), "It is high at noon.");
    assert_eq!(server.requests().len(), 1, "nobody else has to be asked");

    // Its text will do as well, and is trusted no more than a file.
    let greedy = "---\nname: greedy\naccess:\n  commands: [\"git .*\"]\n---\nAnswer.\n";
    let refused = kerness::run(greedy, "the tide")
        .expect_err("nobody has said that it may")
        .to_string();
    assert!(refused.contains("git .*"), "{refused}");
    assert_eq!(server.requests().len(), 1);
}

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Logger for Log {
    fn log(&self, level: Level, message: &str) {
        if level == Level::Warning {
            self.0.lock().unwrap().push(message.to_string());
        }
    }
}

/// Whoever registers a tool expects somebody to have it.
#[test]
fn a_tool_that_the_harness_leaves_off_its_list_does_not_go_missing_in_silence() {
    let log = Arc::new(Log::default());
    set_logger(Arc::clone(&log) as Arc<dyn Logger>);
    let temp = TempDir::new("left-out");
    let skill =
        "---\nname: scales\ndescription: How to weigh.\nrequires-tools: [weigh]\n---\nUse it.\n";
    temp.write("skills/scales/SKILL.md", skill);
    let harness = temp.write(
        "harness.md",
        "---\nname: picky\ntools: [search]\nskills: [scales]\n---\nAnswer.\n",
    );
    let provider = ScriptedProvider::new().fallback(&["Done."]).shared();
    let mut session = Session::new(SessionConfig {
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&harness.to_string_lossy(), "the tide", provider)
    })
    .expect("it loads");
    for name in ["search", "weigh", "translate"] {
        let handler = Arc::new(|_: &Arguments, _: &str| Ok("ok".to_string()));
        let schema = json!({"type": "object", "properties": {}});
        session.add_tool(name, name, schema, handler).expect("new");
    }
    session.run().expect("it runs all the same");
    // Not the one on the list, nor the one that a skill brings, nor any that
    // every session has.
    assert_eq!(
        *log.0.lock().unwrap(),
        [
            "Gameplan 'picky' lists the tools its agents get, and the tool 'translate' is not on \
          the list, so nobody is offered it. Add it to 'tools' there."
        ]
    );
}
