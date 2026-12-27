//! The examples, each run to its end against a model API on this machine.
//!
//! That they compile says that the names are still there. It does not say that a
//! program somebody copies does what its first lines promise.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;

use common::server::{anthropic_reply, openai_reply, Server};
use common::{started, TempDir};

/// Every result any of them declares, so that one reply will do for all.
const REPLY: &str = "Said.\n\n```json\n{\"consensus\": true, \"summary\": \"It holds.\", \
     \"findings\": [\"One.\"], \"limitations\": \"The rest.\", \"open_questions\": [\"Why?\"], \
     \"pass\": true, \"score\": 71, \"risks\": [\"It rains.\"]}\n```";

/// What is typed at *example*, and what it prints when all went well.
fn expected(example: &str) -> (&'static str, &'static str) {
    match example {
        "chat" => ("What is this?\nAnd that?\n", "> Said."),
        "custom_channel" => ("", "All of it is in transcript.jsonl."),
        "discussion" => ("", "--- Still open ---\n- Why?"),
        "host_control" => ("", "Result: \"Use write-through caching.\""),
        "offline_debate" => ("", "Write through for orders, fill on reads"),
        "research" => ("", "- One.\n\n--- research-notes.md ---\n## Session Result"),
        "resume_approval" => ("", "Two approved notes, each saved once."),
        "structured_output" => ("", "In with 71 points\n- It rains."),
        "web_research" => ("", "\"The rest.\""),
        // One that is new belongs here with what it is there to show.
        _ => ("", "\"It holds.\""),
    }
}

/// Their names, and the programs they were built into.
fn examples() -> Vec<(String, PathBuf)> {
    let sources = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
    let built = PathBuf::from(env!("CARGO_BIN_EXE_kerness")).with_file_name("examples");
    let files = std::fs::read_dir(sources).expect("the examples");
    let mut found: Vec<(String, PathBuf)> = files
        .filter_map(|file| {
            let path = file.expect("an example").path();
            path.extension()?;
            let name = path.file_stem()?.to_str()?.to_string();
            let program = built.join(&name);
            // `cargo test --test examples` builds this file and none of them.
            let changed = |path| {
                std::fs::metadata(path)
                    .and_then(|file| file.modified())
                    .ok()
            };
            assert!(
                changed(&program) >= changed(&path),
                "{name} is not what was built last. Run cargo build --examples first."
            );
            Some((name, program))
        })
        .collect();
    found.sort();
    found
}

#[test]
fn every_example_runs_to_its_end() {
    let examples = examples();
    assert!(examples.len() >= 11, "{examples:?}");
    for (name, program) in examples {
        let temp = TempDir::new(&format!("example-{name}"));
        let server = Server::start(|request, _| match request.path.as_str() {
            "/v1/messages" => anthropic_reply(request, REPLY),
            _ => openai_reply(request, REPLY),
        });
        let (typed, printed) = expected(&name);
        let mut running = started(&program, &temp, &server)
            // For the one that names its models itself.
            .env("OPENAI_API_KEY", "of-openai")
            .env("OPENAI_BASE_URL", server.url("/v1"))
            .env("ANTHROPIC_API_KEY", "of-anthropic")
            .env("ANTHROPIC_BASE_URL", server.url(""))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("it starts");
        let mut input = running.stdin.take().expect("piped");
        input.write_all(typed.as_bytes()).expect("it listens");
        drop(input);
        let done = running.wait_with_output().expect("it ends");
        let (out, err) = (
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr),
        );
        assert!(done.status.success(), "{name}: {out}\n{err}");
        assert!(out.contains(printed), "{name}: {out}\n{err}");

        let requests = server.requests();
        let scripted = ["host_control", "offline_debate", "resume_approval"];
        assert_eq!(requests.is_empty(), scripted.contains(&name.as_str()));
        match name.as_str() {
            "chat" => assert!(requests[1].text().contains("What is this?")),
            "custom_tool" => {
                let tools = requests[0].body["tools"].to_string();
                assert!(tools.contains("\"name\":\"quote\""), "{tools}");
            }
            "debate" => {
                let to = |path: &str, model: &str| {
                    let mut its = requests.iter().filter(|request| request.path == path);
                    assert!(its.all(|request| request.body["model"] == model));
                    requests.iter().any(|request| request.path == path)
                };
                assert!(to("/v1/messages", "claude-opus-5-6"));
                assert!(to("/v1/chat/completions", "gpt-5.2"));
            }
            "web_research" => {
                let told = requests[0].text();
                assert!(
                    told.contains("Commands you may run: `agent-browser *`"),
                    "{told}"
                );
            }
            _ => {}
        }
    }
}
