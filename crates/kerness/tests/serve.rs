//! `kerness mcp`: harnesses as tools of somebody else's agent.
//!
//! Every test starts the real program and speaks the protocol with it, line by
//! line or through this project's own client. The model behind it is a server on
//! this machine.

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::server::{openai_call, openai_chunk, openai_reply, Answer, Server};
use common::{config, confine, kerness, tool_call_reply, TempDir, ToolProvider};
use kerness::provider::ProviderResponse;
use kerness::session::Session;
use kerness::toolschema::ToolDialect;
use kerness::{McpAddress, McpServer};

const SOLO: &str = "---\ndescription: Answers a question.\n---\nAnswer in one line.\n";

const JUDGE: &str = "---\ndescription: Judges a change.\nteam:\n  Ann: Look for mistakes.\n  Bo: \
                     Decide.\nloop: {max_rounds: 1}\nresult:\n  verdict: {type: str, \
                     description: go or stop}\n  issues: list\n---\nBe brief.\n";

const PATIENCE: Duration = Duration::from_secs(30);

/// The program that started a server, as far as it can be seen from there.
struct Peer {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    asked: u64,
    /// What came in that was no answer to the last question.
    aside: Vec<Value>,
}

impl Peer {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("it starts");
        let (send, output) = mpsc::channel();
        let lines = BufReader::new(child.stdout.take().expect("it was asked for")).lines();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                let _ = send.send(line);
            }
        });
        Peer {
            input: child.stdin.take(),
            child,
            output,
            asked: 0,
            aside: Vec::new(),
        }
    }

    fn write(&mut self, line: &str) {
        let input = self.input.as_mut().expect("it is still open");
        writeln!(input, "{line}").expect("it listens");
    }

    /// The next message. Whatever is on standard output has to be one.
    fn read(&mut self) -> Value {
        let line = self.output.recv_timeout(PATIENCE).expect("an answer");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not the protocol: {line}"))
    }

    /// Ask, and return the number of the question.
    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.asked += 1;
        let id = self.asked;
        self.write(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        id
    }

    fn answer(&mut self, id: u64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id {
                return message;
            }
            self.aside.push(message);
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.answer(id)
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let mut answer = self.ask("tools/call", json!({"name": name, "arguments": arguments}));
        answer["result"].take()
    }

    /// Close its input, and return its exit code.
    fn leave(mut self) -> Option<i32> {
        drop(self.input.take());
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("it is ours") {
                return status.code();
            }
            assert!(started.elapsed() < PATIENCE, "it goes on");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().expect("some text")
}

#[test]
fn a_harness_is_a_tool_for_an_agent_somewhere_else() {
    let temp = TempDir::new("serve-own");
    temp.write("judge.md", JUDGE);
    let server = Server::openai(&[
        "It leaks.",
        "Stop it.\n\n```json\n{\"verdict\": \"stop\", \"issues\": [\"a leak\"]}\n```",
    ]);
    let command = kerness(&temp, &server, &["mcp", "judge.md"]);
    let words = [command.get_program()]
        .into_iter()
        .chain(command.get_args());
    let words = words.map(|word| word.to_string_lossy().into_owned());
    let handed = |name: &str, value: String| (name.to_string(), value);
    let crew = McpServer {
        env: vec![
            handed("KERNESS_MODEL", "custom/mock-1".to_string()),
            handed("KERNESS_BASE_URL", server.url("/v1")),
        ],
        ..McpServer::at("crew", McpAddress::Command(words.collect()))
    };

    let provider = ToolProvider::new(
        ToolDialect::Openai,
        vec![
            tool_call_reply("crew_judge", json!({"task": "Judge the diff."}), "c"),
            ProviderResponse::text("They said stop."),
        ],
    )
    .shared();
    let harness = temp.write("alone.md", "---\nname: alone\n---\nAsk the crew.\n");
    let mut settings = config(&harness.to_string_lossy(), "Do it.", provider.clone());
    settings.model = Some("m".to_string());
    confine(&mut settings, &temp);
    let mut session = Session::new(settings).expect("it loads");
    session.add_mcp_server(crew).expect("a new name");
    let result = session.run().expect("it runs");

    assert_eq!(result.final_summary, "They said stop.");
    let told = provider.calls()[1].text();
    assert!(
        told.contains("Stop it.\n\nverdict: stop\nissues:\n  - a leak"),
        "{told}"
    );
    assert!(server.requests()[0].text().contains("Judge the diff."));
}

#[test]
fn both_generations_of_clients_are_answered() {
    let temp = TempDir::new("serve-versions");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["Noon."]);
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "solo.md"]));
    let versions = json!([
        "2026-07-28",
        "2025-11-25",
        "2025-06-18",
        "2025-03-26",
        "2024-11-05"
    ]);
    let meta = |version: &str| {
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientCapabilities": {},
        }})
    };

    let about = peer.ask("server/discover", meta("2026-07-28"))["result"].take();
    assert_eq!(about["supportedVersions"], versions);
    assert_eq!(about["capabilities"], json!({"tools": {}}));
    assert_eq!(about["resultType"], "complete");
    assert!(about["ttlMs"].is_u64() && about["cacheScope"] == "private");
    let who = &about["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(who["name"], "kerness");
    let refused = peer.ask("tools/list", meta("1900-01-01"));
    assert_eq!(refused["error"]["code"], -32022);
    assert_eq!(
        refused["error"]["data"],
        json!({"supported": versions, "requested": "1900-01-01"})
    );

    for (asked, answered) in [
        ("2025-06-18", "2025-06-18"),
        ("2024-11-05", "2024-11-05"),
        ("2031-01-01", "2025-11-25"),
        // Known, and not one that begins like this.
        ("2026-07-28", "2025-11-25"),
    ] {
        let hello = json!({"protocolVersion": asked, "capabilities": {}, "clientInfo": {}});
        let about = peer.ask("initialize", hello)["result"].take();
        assert_eq!(about["protocolVersion"], answered);
        assert_eq!(about["serverInfo"]["name"], "kerness");
        assert_eq!(about["capabilities"], json!({"tools": {}}));
    }
    peer.write(r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#);
    let result = peer.call("solo", json!({"task": "When?"}));
    assert_eq!((text(&result), &result["isError"]), ("Noon.", &Value::Null));
    assert_eq!(peer.leave(), Some(0));
}

#[test]
fn what_is_not_in_order_is_refused_and_does_no_harm() {
    let temp = TempDir::new("serve-order");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["Noon."]);
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "solo.md"]));
    for (line, id, code) in [
        ("{nonsense", json!(null), -32700),
        (r#"{"jsonrpc": "2.0", "id": "a"}"#, json!("a"), -32600),
        ("7", json!(null), -32600),
        (
            r#"{"jsonrpc": "2.0", "id": 0, "method": "prompts/list"}"#,
            json!(0),
            -32601,
        ),
        (
            r#"{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "duo"}}"#,
            json!(1),
            -32602,
        ),
    ] {
        peer.write(line);
        let refused = peer.read();
        assert_eq!(
            (&refused["id"], &refused["error"]["code"]),
            (&id, &json!(code))
        );
    }
    // Neither of these wants an answer, and the next one does.
    peer.write("");
    peer.write(r#"{"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}}"#);
    peer.write(r#"{"jsonrpc": "2.0", "id": 9, "result": {}}"#);
    // Several at once, the way one of the older versions has it.
    peer.write(
        r#"[{"jsonrpc": "2.0", "id": 2, "method": "ping"}, {"jsonrpc": "2.0", "id": 3, "method": "ping"}]"#,
    );
    for id in [2, 3] {
        let pong = peer.read();
        assert_eq!(pong["id"], id);
        assert!(pong["result"].is_object());
    }
    // A model can put this right, so it is told as one.
    for arguments in [
        json!({}),
        json!({"task": " "}),
        json!({"task": 7}),
        json!(null),
    ] {
        let result = peer.call("solo", arguments);
        assert_eq!(result["isError"], true);
        assert!(text(&result).contains("'task'"));
    }
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn a_tool_says_what_a_call_of_it_means() {
    let temp = TempDir::new("serve-tools");
    temp.write("judge.md", JUDGE);
    temp.write(
        "my notes.md",
        "---\ntopic: Sort the notes.\naccess: {write: [out], commands: [ls]}\n---\nSort.\n",
    );
    let server = Server::openai(&["Sorted."]);
    let mut peer = Peer::start(kerness(
        &temp,
        &server,
        &[
            "mcp",
            "judge.md",
            "my notes.md",
            "--trust",
            "--read",
            "docs",
        ],
    ));
    let mut tools = peer.ask("tools/list", json!({}))["result"]["tools"].take();
    let (judge, notes) = (tools[0].take(), tools[1].take());
    assert_eq!(judge["name"], "judge");
    let place = temp.path().display();
    assert_eq!(
        judge["description"],
        format!(
            "Judges a change.\n\nThis puts 2 agents (Ann, Bo) to work on a task and returns what \
             they come to, which can take minutes. They see nothing of this conversation. They \
             can read files under {place}, {place}/docs. They change nothing."
        )
    );
    assert_eq!(judge["annotations"], json!({"readOnlyHint": true}));
    assert_eq!(judge["inputSchema"]["required"], json!(["task"]));
    assert_eq!(
        judge["outputSchema"],
        json!({
            "type": "object",
            "properties": {
                "answer": {"type": "string", "description": "What they say in closing."},
                "verdict": {"type": "string", "description": "go or stop"},
                "issues": {"type": "array"},
            },
            "required": ["answer", "verdict", "issues"],
        })
    );

    assert_eq!(notes["name"], "my_notes");
    let description = notes["description"].as_str().expect("some text");
    let expected = "They may also change files under out, run ls.";
    assert!(description.ends_with(expected), "{description}");
    assert!(
        description.contains("This puts an agent to work"),
        "{description}"
    );
    assert_eq!(notes["annotations"], json!({"readOnlyHint": false}));
    assert_eq!(notes.get("outputSchema"), None);
    // It knows what to do without being told.
    assert_eq!(notes["inputSchema"]["required"], json!([]));
    let task = notes["inputSchema"]["properties"]["task"].to_string();
    assert!(
        task.contains("Without it they work on this: Sort the notes."),
        "{task}"
    );
    assert_eq!(text(&peer.call("my_notes", json!({}))), "Sorted.");
    assert!(server.requests()[0].text().contains("Sort the notes."));
}

#[test]
fn an_answer_has_the_fields_the_harness_declares() {
    let temp = TempDir::new("serve-fields");
    temp.write("judge.md", JUDGE);
    let verdict = "It is fine.\n\n```json\n{\"verdict\": \"go\", \"issues\": []}\n```";
    let server = Server::openai(&["Nothing.", verdict, "Nothing.", "No block.", "None again."]);
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "judge.md"]));
    let result = peer.call("judge", json!({"task": "x"}));
    assert_eq!(text(&result), "It is fine.\n\nverdict: go\nissues: []");
    assert_eq!(
        result["structuredContent"],
        json!({"answer": "It is fine.", "verdict": "go", "issues": []})
    );

    let result = peer.call("judge", json!({"task": "x"}));
    assert_eq!(result["isError"], true);
    assert_eq!(result.get("structuredContent"), None);
    let told = text(&result);
    assert!(
        told.starts_with("The answer is not what the harness declares: "),
        "{told}"
    );
    assert!(told.contains("The last that was said:\n\n"), "{told}");
}

/// What was said before it went wrong was paid for, and may be enough.
#[test]
fn a_run_that_fails_is_a_call_that_failed() {
    let temp = TempDir::new("serve-failure");
    temp.write("judge.md", JUDGE);
    let server = Server::start(|request, before| match before {
        0 => openai_reply(request, "It leaks."),
        _ => Answer::Json(400, json!({"error": {"message": "no such model"}})),
    });
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "judge.md"]));
    let result = peer.call("judge", json!({"task": "x"}));
    assert_eq!(result["isError"], true);
    let told = text(&result);
    assert!(told.starts_with("The run failed: "), "{told}");
    assert!(told.contains("no such model"), "{told}");
    assert!(
        told.ends_with("The last that was said:\n\nAnn: It leaks."),
        "{told}"
    );
}

#[test]
fn whoever_waits_can_follow_along() {
    let temp = TempDir::new("serve-progress");
    temp.write("solo.md", SOLO);
    temp.write("tide.txt", "High at noon.");
    let server = Server::start(|request, before| match before {
        0 => openai_call(request, "read_file", json!({"path": "tide.txt"})),
        _ => openai_reply(request, "Noon.\nThat is all."),
    });
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "solo.md"]));
    let call = json!({
        "name": "solo", "arguments": {"task": "When?"}, "_meta": {"progressToken": "t-1"},
    });
    let result = peer.ask("tools/call", call)["result"].take();
    assert_eq!(text(&result), "Noon.\nThat is all.");
    let steps: Vec<(u64, &str)> = peer
        .aside
        .iter()
        .map(|message| {
            assert_eq!(message["method"], "notifications/progress");
            let params = &message["params"];
            assert_eq!(params["progressToken"], "t-1");
            let step = params["progress"].as_u64().expect("a number");
            (step, params["message"].as_str().expect("some text"))
        })
        .collect();
    assert_eq!(
        steps,
        [
            (1, "solo is thinking"),
            (2, "solo → read_file tide.txt"),
            (3, "solo is thinking"),
            (4, "solo: Noon."),
        ]
    );
    // Whoever did not ask is not told.
    peer.aside.clear();
    peer.call("solo", json!({"task": "When?"}));
    assert_eq!(peer.aside, [] as [Value; 0]);
}

#[test]
fn a_call_that_goes_on_holds_up_no_other_and_can_be_cancelled() {
    let temp = TempDir::new("serve-cancel");
    temp.write("solo.md", SOLO);
    let server = Server::start(|request, _| {
        if request.text().contains("for ever") {
            Answer::Endless(openai_chunk("la "))
        } else {
            openai_reply(request, "Noon.")
        }
    });
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "solo.md"]));
    let sing = json!({"name": "solo", "arguments": {"task": "Sing for ever."}});
    let first = peer.send("tools/call", sing.clone());
    let when = json!({"task": "When?"});
    assert_eq!(text(&peer.call("solo", when.clone())), "Noon.");

    // As many as may go on at once, and one more.
    for _ in 1..8 {
        peer.send("tools/call", sing.clone());
    }
    let turned_away = peer.call("solo", when.clone());
    assert_eq!(turned_away["isError"], true);
    assert!(text(&turned_away).contains("8 calls are going on already"));

    let cancelled = json!({"requestId": first, "reason": "Too loud."});
    peer.write(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancelled})
            .to_string(),
    );
    let started = Instant::now();
    while peer.call("solo", when.clone())["isError"] == true {
        assert!(started.elapsed() < Duration::from_secs(5), "it goes on");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(peer.aside, [] as [Value; 0], "nobody waits for an answer");

    let started = Instant::now();
    assert_eq!(peer.leave(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// Whoever starts it wants to be rid of it with the end of its input, however
/// long a model takes to say anything.
#[test]
fn it_ends_with_its_input_even_when_a_model_is_silent() {
    let temp = TempDir::new("serve-silent");
    temp.write("solo.md", SOLO);
    let server = Server::start(|request, _| {
        std::thread::sleep(2 * PATIENCE);
        openai_reply(request, "Too late.")
    });
    let mut peer = Peer::start(kerness(&temp, &server, &["mcp", "solo.md"]));
    peer.send(
        "tools/call",
        json!({"name": "solo", "arguments": {"task": "x"}}),
    );
    while server.requests().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    assert_eq!(peer.leave(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Nobody can be asked once it runs.
#[test]
fn everything_is_settled_before_it_serves() {
    let temp = TempDir::new("serve-settled");
    temp.write("solo.md", SOLO);
    temp.write("other/solo.md", SOLO);
    temp.write(
        "notes.md",
        "---\naccess: {write: [out]}\n---\nTake notes.\n",
    );
    temp.write(
        "keyed.md",
        "---\nmodel: anthropic/claude-opus-5-6\n---\nTalk.\n",
    );
    let server = Server::openai(&["Never asked."]);
    for (args, expected) in [
        (&["mcp"][..], "Name the harnesses to offer"),
        (
            &["mcp", "solo.md", "other/solo.md"],
            "Two harnesses are called solo",
        ),
        (
            &["mcp", "notes.md"],
            "nobody is here to say yes. Say what it gets, with --read",
        ),
        (&["mcp", "keyed.md"], "ANTHROPIC_API_KEY"),
        (&["mcp", "solo.md", "--json"], "There is no option --json"),
    ] {
        let output = kerness(&temp, &server, args).output().expect("it starts");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(output.stdout, b"");
        let told = String::from_utf8_lossy(&output.stderr);
        assert!(told.contains(expected), "{told}");
    }
    let granted = &["mcp", "notes.md", "--write", "elsewhere"];
    assert_eq!(
        Peer::start(kerness(&temp, &server, granted)).leave(),
        Some(0)
    );
}
