//! Tools of Model Context Protocol servers, through whole sessions.
//!
//! The servers on this machine are this very binary. See [`common::mcp`].

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::mcp::{heard, methods, server, LOG, MANNER, MODERN};
use common::server::{Answer, Request, Server};
use common::{config, confine, refusal, tool_call_reply, RecordingChannel, TempDir, ToolProvider};
use kerness::provider::ProviderResponse;
use kerness::session::{RunControl, RunEvent, RunEventKind, RunInput, RunOptions, RunReason};
use kerness::session::{Session, SessionConfig, StepOutcome};
use kerness::toolschema::ToolDialect;
use kerness::{McpAddress, McpServer};

/// Not a test. It is what this binary does when it is started as a server.
#[test]
fn a_server() {
    common::mcp::serve_when_asked();
}

/// A model that asks for *calls*, one after the other, and then is done.
fn calling(calls: &[(&str, Value)]) -> Arc<ToolProvider> {
    let mut replies: Vec<ProviderResponse> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            tool_call_reply(name, arguments.clone(), &format!("call_{index}"))
        })
        .collect();
    replies.push(ProviderResponse::text("Done."));
    ToolProvider::new(ToolDialect::Openai, replies).shared()
}

/// What *provider* was told each of its calls came to.
fn results(provider: &ToolProvider) -> Vec<String> {
    let last = provider
        .calls()
        .last()
        .expect("it was asked")
        .messages
        .clone();
    last.iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().expect("text").to_string())
        .collect()
}

/// A session on *harness*, confined to *temp*.
fn session(
    temp: &TempDir,
    harness: &str,
    provider: Arc<ToolProvider>,
    adjust: impl FnOnce(&mut SessionConfig),
) -> kerness::Result<Session> {
    let path = temp.write("harness/one.md", harness);
    let mut settings = config(&path.to_string_lossy(), "Do it.", provider);
    settings.model = Some("m".to_string());
    settings.channel = Some(RecordingChannel::new());
    confine(&mut settings, temp);
    adjust(&mut settings);
    Session::new(settings)
}

const ALONE: &str = "---\nname: alone\n---\nWork.\n";

/// One agent with the tools of *servers* that asks for *calls*. Returns what it
/// was told.
fn told(temp: &TempDir, servers: Vec<McpServer>, calls: &[(&str, Value)]) -> Vec<String> {
    let provider = calling(calls);
    let mut session = session(temp, ALONE, provider.clone(), |_| {}).expect("it loads");
    for server in servers {
        session.add_mcp_server(server).expect("a new name");
    }
    session.run().expect("it runs");
    results(&provider)
}

#[test]
fn a_server_of_either_generation_lends_its_tools() {
    for (manner, opening) in [
        ("modern", &["server/discover"][..]),
        (
            "older",
            &["server/discover", "initialize", "notifications/initialized"],
        ),
    ] {
        let temp = TempDir::new("mcp-either");
        let provider = calling(&[("kit_echo", json!({"text": "Hallo, Welt"}))]);
        let mut session = session(&temp, ALONE, provider.clone(), |_| {}).expect("it loads");
        session
            .add_mcp_server(server(&temp, "kit", manner))
            .expect("a new name");
        session.run().expect("it runs");

        assert_eq!(results(&provider), ["Hallo, Welt"]);
        let offered = provider.calls()[0].tools.clone();
        for name in ["read_file", "kit_echo", "kit_vars", "kit_hang"] {
            assert!(offered.contains(&name.to_string()), "{name}: {offered:?}");
        }

        // The end of its input is what tells it that nobody needs it any more.
        drop(session);
        let heard = heard(&temp, "kit");
        assert_eq!(heard.last(), Some(&json!("end")));
        let rest = ["tools/list", "tools/list", "tools/call"];
        assert_eq!(methods(&heard), [opening, &rest].concat(), "{manner}");
        for message in heard.iter().filter(|one| one["method"] == "tools/call") {
            let version = &message["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"];
            let expected = if manner == "modern" {
                json!(MODERN)
            } else {
                Value::Null
            };
            assert_eq!(*version, expected);
        }
        if manner == "older" {
            let answered = |id: &str| heard.iter().find(|one| one["id"] == id).expect("a reply");
            assert_eq!(answered("p")["result"], json!({}));
            assert_eq!(answered("s")["error"]["code"], json!(-32601));
        }
    }
}

/// Started together, so that the slowest is all there is to wait for.
#[test]
fn a_server_is_understood_however_it_takes_a_question_it_does_not_know() {
    let temp = TempDir::new("mcp-manners");
    let manners = ["silent", "fragile", "late"];
    let calls: Vec<(String, Value)> = manners
        .iter()
        .map(|manner| (format!("{manner}_echo"), json!({"text": manner})))
        .collect();
    let calls: Vec<(&str, Value)> = calls
        .iter()
        .map(|(name, text)| (name.as_str(), text.clone()))
        .collect();
    let servers = manners.map(|manner| server(&temp, manner, manner));
    let started = Instant::now();
    assert_eq!(told(&temp, servers.to_vec(), &calls), manners);
    assert!(started.elapsed() < Duration::from_secs(6));

    let starts = |name: &str| {
        let heard = heard(&temp, name);
        heard.iter().filter(|one| one["pid"].is_u64()).count()
    };
    assert_eq!(starts("fragile"), 2, "the first one did not survive");
    assert_eq!((starts("silent"), starts("late")), (1, 1));
}

#[test]
fn whatever_goes_wrong_with_a_call_the_model_is_told_what() {
    let temp = TempDir::new("mcp-wrong");
    let calls = [
        ("kit_fail", json!({})),
        ("kit_refuse", json!({})),
        ("kit_wants", json!({})),
        ("kit_echo", json!({})),
        ("kit_crash", json!({})),
        ("kit_echo", json!({"text": "Back again."})),
    ];
    let told = told(&temp, vec![server(&temp, "kit", "modern")], &calls);
    let expected = [
        "[ToolError] kit_fail: The disk is full.",
        "[ToolError] kit_refuse: The MCP server 'kit' answered: Not with these arguments.",
        "[ToolError] kit_wants: The MCP server 'kit' answered: it wants something in return",
        "[ToolError] kit_echo: missing required argument 'text'",
        "[ToolError] kit_crash: The MCP server 'kit' ended (exit 7). Whether the call had an effect is not \
         known. The next call finds the server started afresh.\nThe last it wrote was:\n\
         \\u{1b}[31mout of cheese\\u{1b}[0m",
        "Back again.",
    ];
    for (told, expected) in told.iter().zip(expected) {
        assert!(told.starts_with(expected), "{told}");
    }
    assert_eq!(told.len(), expected.len());
}

#[test]
fn a_call_is_given_up_when_its_time_is_over() {
    let temp = TempDir::new("mcp-slow");
    let slow = McpServer {
        timeout_sec: Some(1),
        ..server(&temp, "kit", "modern")
    };
    let calls = [
        ("kit_hang", json!({})),
        ("kit_echo", json!({"text": "Still here."})),
    ];
    let told = told(&temp, vec![slow], &calls);
    assert_eq!(
        told,
        [
            "[ToolError] kit_hang: The MCP server 'kit' did not answer within 1 seconds. Whether the call \
             had an effect is not known.",
            "Still here.",
        ]
    );
    let heard = heard(&temp, "kit");
    let hung = heard.iter().find(|one| one["params"]["name"] == "hang");
    let given_up = heard
        .iter()
        .find(|one| one["method"] == "notifications/cancelled")
        .expect("the server is told as well");
    assert_eq!(given_up["params"]["requestId"], hung.unwrap()["id"]);
}

/// Run *session* and cancel it as soon as a tool is at work.
fn cancelled_at_work(session: Session) -> RunReason {
    let control = RunControl::default();
    let stop = control.clone();
    let mut run = session
        .start(RunOptions {
            control: Some(control),
            event_sink: Some(Arc::new(move |event: &RunEvent| {
                if matches!(event.event, RunEventKind::ToolStarted { .. }) {
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(200));
                        stop.cancel();
                    });
                }
                Ok(())
            })),
            ..RunOptions::default()
        })
        .expect("it starts");
    loop {
        if let StepOutcome::Finished { outcome } = run.step(RunInput::Continue).expect("a step") {
            return outcome.reason;
        }
    }
}

#[test]
fn a_cancelled_run_does_not_wait_for_a_server() {
    let temp = TempDir::new("mcp-cancel");
    let provider = calling(&[("kit_hang", json!({}))]);
    let mut session = session(&temp, ALONE, provider, |_| {}).expect("it loads");
    session
        .add_mcp_server(server(&temp, "kit", "modern"))
        .expect("a new name");
    let started = Instant::now();
    assert_eq!(cancelled_at_work(session), RunReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(methods(&heard(&temp, "kit")).contains(&"notifications/cancelled"));
}

/// Nor for one that is only being started, which can take longer than anything
/// it is asked later.
#[test]
fn a_run_can_be_cancelled_before_there_is_one() {
    let temp = TempDir::new("mcp-early");
    let provider = calling(&[]);
    let mut session = session(&temp, ALONE, provider.clone(), |_| {}).expect("it loads");
    session
        .add_mcp_server(server(&temp, "kit", "late"))
        .expect("a new name");
    let control = RunControl::default();
    control.cancel();
    let started = Instant::now();
    let refused = refusal(session.start(RunOptions {
        control: Some(control),
        ..RunOptions::default()
    }));
    assert!(refused.contains("the run was cancelled"), "{refused}");
    assert!(started.elapsed() < Duration::from_millis(2_400));
    assert_eq!(provider.call_count(), 0);
}

/// Keys for models are in the environment of whoever runs a session, and a
/// server is somebody else's program.
#[test]
fn a_program_gets_what_it_is_handed_and_not_the_environment() {
    let temp = TempDir::new("mcp-vars");
    let mut handed = server(&temp, "kit", "modern");
    // Cargo sets these for a test, which makes them as good as any secret.
    let secret = std::env::var("CARGO_PKG_NAME").expect("cargo sets it");
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
    handed
        .env
        .push(("HANDED".to_string(), "<${CARGO_PKG_NAME}>".to_string()));
    let told = told(&temp, vec![handed], &[("kit_vars", json!({}))]);
    let vars: Vec<&str> = told[0].lines().collect();
    assert!(vars.contains(&format!("HANDED=<{secret}>").as_str()));
    assert!(vars.iter().any(|var| var.starts_with("PATH=")));
    let leaked = vars
        .iter()
        .find(|var| var.starts_with("CARGO_") || var.starts_with("ANTHROPIC_"));
    assert_eq!(leaked, None);
}

/// A program that ignores the end of its input, and perhaps the polite signal
/// after it, would otherwise stay behind for ever. Many a one is started by a
/// script, which then stands between it and here.
#[cfg(unix)]
#[test]
fn a_server_that_does_not_end_is_made_to() {
    let heeded = r#"echo '"asked"' >>"$KERNESS_TEST_SERVER_LOG"; exit"#;
    for (on_signal, last) in [(heeded, "asked"), ("", "end")] {
        let temp = TempDir::new("mcp-stubborn");
        let mut kit = server(&temp, "kit", "stubborn");
        let McpAddress::Command(words) = &mut kit.address else {
            unreachable!("it is a program");
        };
        let script = r#"trap "$0" TERM; exec 3<&0; "$@" <&3 & wait"#;
        words.splice(..0, ["sh", "-c", script, on_signal].map(str::to_string));
        let provider = calling(&[("kit_echo", json!({"text": "x"}))]);
        let mut session = session(&temp, ALONE, provider, |_| {}).expect("it loads");
        session.add_mcp_server(kit).expect("a new name");
        session.run().expect("it runs");

        let pid = heard(&temp, "kit")[0]["pid"].as_i64().expect("its number") as libc::pid_t;
        // SAFETY: neither touches memory, and signal 0 is none.
        let there = || unsafe { libc::kill(pid, 0) } == 0;
        assert!(there());
        // Ctrl-C in a terminal goes to a group, and this is none of its business.
        let groups = unsafe { (libc::getpgid(pid), libc::getpgrp()) };
        assert_ne!(groups.0, groups.1);
        let started = Instant::now();
        drop(session);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(heard(&temp, "kit").last(), Some(&json!(last)));
        // One whose script is gone is there until the system has noticed.
        let noticed = Instant::now() + Duration::from_secs(5);
        while there() {
            assert!(Instant::now() < noticed, "it stayed behind");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_file_starts_nothing_that_nobody_agreed_to() {
    let temp = TempDir::new("mcp-trust");
    let kit = server(&temp, "kit", "modern");
    let McpAddress::Command(words) = &kit.address else {
        unreachable!("it is a program");
    };
    let env: serde_json::Map<String, Value> = kit
        .env
        .iter()
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect();
    // JSON is YAML, and `args` is how other programs write it down.
    let entry = json!({"command": words[0], "args": words[1..], "env": env});
    let harness = format!("---\nname: alone\nmcp: {{kit: {entry}}}\n---\nWork.\n");
    let provider = calling(&[("kit_echo", json!({"text": "Agreed."}))]);

    // Neither without a policy nor with one that says nothing of servers.
    let refused = refusal(session(&temp, &harness, provider.clone(), |settings| {
        settings.access_policy = None;
        settings.memory = String::new();
    }));
    assert!(refused.contains("asks for access"), "{refused}");
    assert!(
        refused.contains("start the MCP server kit: "),
        "it says what would be started: {refused}"
    );
    let untrusted = session(&temp, &harness, provider.clone(), |_| {}).expect("it loads");
    let refused = refusal(untrusted.start(RunOptions::default()));
    assert!(refused.contains("nobody has agreed to"), "{refused}");
    assert!(refused.contains("start the MCP server kit: "), "{refused}");
    assert_eq!(provider.call_count(), 0);
    assert!(!temp.exists("kit.log"), "nothing was started");

    // A caller can put a server of its own in its place ...
    let mut own = session(&temp, &harness, provider.clone(), |_| {}).expect("it loads");
    let own_kit = McpServer {
        env: vec![
            (MANNER.to_string(), "modern".to_string()),
            (LOG.to_string(), temp.str_join("own.log")),
        ],
        ..kit.clone()
    };
    own.add_mcp_server(own_kit).expect("a new name");
    own.run().expect("the caller agreed to its own");
    assert!(temp.exists("own.log") && !temp.exists("kit.log"));

    // ... or say that the file can be trusted.
    let provider = calling(&[("kit_echo", json!({"text": "Agreed."}))]);
    let mut trusted = session(&temp, &harness, provider.clone(), |settings| {
        settings.trust_harness = true;
    })
    .expect("it loads");
    trusted.run().expect("somebody agreed");
    assert_eq!(results(&provider), ["Agreed."]);
}

#[test]
fn a_list_of_tools_can_name_a_server_or_its_tools() {
    let offered = |harness: &str, adjust: &dyn Fn(&mut McpServer)| {
        let temp = TempDir::new("mcp-lists");
        let provider = calling(&[]);
        let mut session = session(&temp, harness, provider.clone(), |_| {}).expect("it loads");
        let mut kit = server(&temp, "kit", "modern");
        adjust(&mut kit);
        session.add_mcp_server(kit).expect("a new name");
        session.start(RunOptions::default()).map(|mut run| {
            while !matches!(
                run.step(RunInput::Continue).expect("a step"),
                StepOutcome::Finished { .. }
            ) {}
            let calls = provider.calls();
            calls
                .iter()
                .map(|call| call.tools.clone())
                .collect::<Vec<_>>()
        })
    };
    let nothing = |_: &mut McpServer| {};
    let everything: Vec<String> = [
        "echo", "vars", "fail", "refuse", "wants", "crash", "hang", "pid",
    ]
    .iter()
    .map(|own| format!("kit_{own}"))
    .collect();

    let file = "---\nname: alone\ntools: [list_dir, kit]\n---\nWork.\n";
    let mut expected = vec!["list_dir".to_string()];
    expected.extend(everything.clone());
    assert_eq!(offered(file, &nothing).unwrap(), [expected]);

    // An agent narrows further, and a server can lend less than it has.
    let file = "---\nname: two\nteam:\n  A: {role: One., tools: [kit]}\n  B: {role: Two., \
                tools: [kit_echo]}\nloop: {max_rounds: 1}\n---\nWork.\n";
    assert_eq!(
        offered(file, &|kit| kit.tools =
            Some(vec!["echo".into(), "fail".into()]))
        .unwrap(),
        [vec!["kit_echo", "kit_fail"], vec!["kit_echo"]]
    );

    // A skill that is about a server brings its tools along.
    let skilled = |requires: &str| {
        let temp = TempDir::new("mcp-skill");
        let skill = format!(
            "---\nname: kit-skill\ndescription: How to use the kit.\nrequires-tools: \
             [{requires}]\n---\nUse it.\n"
        );
        // Where a skill of the harness is looked for by its bare name.
        temp.write("harness/skills/kit-skill/SKILL.md", &skill);
        let provider = calling(&[("Skill", json!({"name": "kit-skill"}))]);
        let harness = "---\nname: alone\ntools: [list_dir]\nskills: [kit-skill]\n---\nWork.\n";
        let mut session = session(&temp, harness, provider.clone(), |_| {}).expect("it loads");
        session
            .add_mcp_server(server(&temp, "kit", "modern"))
            .expect("a new name");
        let run = session.run().map(drop);
        run.map(|()| provider.calls().last().unwrap().tools.len())
    };
    assert_eq!(skilled("kit").unwrap(), 2 + everything.len());
    assert_eq!(skilled("kit_echo").unwrap(), 3);

    for (file, adjust, expected) in [
        (
            "---\nname: alone\ntools: [kit_eco]\n---\nWork.\n",
            &nothing as &dyn Fn(&mut McpServer),
            "requires tool(s) kit_eco which are not registered",
        ),
        (
            ALONE,
            &|kit: &mut McpServer| kit.tools = Some(vec!["eco".into()]),
            "The MCP server 'kit' has no tool 'eco'. Did you mean 'echo'? It has: echo, vars",
        ),
    ] {
        let error = offered(file, adjust).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn a_server_that_is_of_no_use_stops_the_run_before_it_costs_anything() {
    let temp = TempDir::new("mcp-useless");
    let missing = McpServer::new("kit", "kerness-has-no-such-program --x").unwrap();
    let secret = McpServer {
        headers: vec![(
            "Authorization".into(),
            "Bearer ${KERNESS_NO_SUCH_TOKEN}".into(),
        )],
        ..McpServer::new("kit", "https://x.invalid/mcp").unwrap()
    };
    for (broken, expected) in [
        (
            missing,
            "'kit' cannot be started: there is no program kerness-has-no-such-program here",
        ),
        (secret, "'kit' needs $KERNESS_NO_SUCH_TOKEN to be set"),
        (
            server(&temp, "kit", "broken"),
            "'kit' ended (exit 7).\nThe last it wrote was:\n\\u{1b}[31mout of cheese",
        ),
        (
            server(&temp, "kit", "foreign"),
            "'kit' speaks version [\"2031-01-01\"] of the protocol, and Kerness speaks 2026-07-28",
        ),
        (server(&temp, "kit", "empty"), "'kit' has no tools to offer"),
        // It wrote a great deal more than this, and that is the end of it.
        (
            server(&temp, "kit", "wordy"),
            "'kit' ended (exit 7).\nThe last it wrote was:\nxxxxx",
        ),
        (
            server(&temp, "kit", "boundless"),
            "'kit' wrote a line of more than 16 MB",
        ),
        (
            McpServer::at("kit", McpAddress::Url("${CARGO_PKG_NAME}/mcp".into())),
            "'kit' needs a URL that begins with http:// or https://",
        ),
        (
            McpServer {
                name: "read_file".into(),
                ..server(&temp, "kit", "modern")
            },
            "'read_file' is the name of a tool and of an MCP server",
        ),
    ] {
        let provider = calling(&[]);
        let mut session = session(&temp, ALONE, provider.clone(), |_| {}).expect("it loads");
        session.add_mcp_server(broken).expect("a new name");
        let error = refusal(session.run().map(drop));
        assert!(error.contains(expected), "{error}");
        assert!(error.len() < 2_500, "{} bytes", error.len());
        assert_eq!(provider.call_count(), 0);
    }

    // Everything that is wrong is said at once, and a name is taken only once.
    let mut session = session(&temp, ALONE, calling(&[]), |_| {}).expect("it loads");
    for name in ["one", "two"] {
        let missing = McpServer::new(name, "kerness-has-no-such-program").unwrap();
        session.add_mcp_server(missing).expect("a new name");
    }
    let twice = McpServer::new("one", "x").unwrap();
    assert!(refusal(session.add_mcp_server(twice).map(drop)).contains("already added"));
    let error = refusal(session.run().map(drop));
    assert!(
        error.contains("'one' cannot") && error.contains("'two' cannot"),
        "{error}"
    );
}

/// Answer *request* the way a service of the newer generation does.
fn modern_service(request: &Request) -> Answer {
    let id = &request.body["id"];
    let result = match request.body["method"].as_str().unwrap_or_default() {
        "server/discover" => json!({"supportedVersions": [MODERN]}),
        "tools/list" => json!({"tools": [
            {"name": "find", "inputSchema": {"type": "object", "properties": {
                "in": {"type": "string", "x-mcp-header": "Region"},
            }}},
            {"name": "odd", "inputSchema": {"type": "object", "properties": {
                "in": {"type": "number", "x-mcp-header": "Region"},
            }}},
        ]}),
        _ => {
            // A stream may hold other things in front of the answer.
            return Answer::Events(vec![
                json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
                json!({"jsonrpc": "2.0", "id": u32::MAX, "result": "For somebody else."}),
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete",
                    "content": [{"type": "text", "text": "Found it."}],
                }}),
                json!("this is never read"),
            ]);
        }
    };
    Answer::Json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[test]
fn a_service_is_spoken_to_over_http() {
    let temp = TempDir::new("mcp-http");
    let service = Server::start(|request, _| modern_service(request));
    let shop = McpServer {
        headers: vec![("Authorization".into(), "Bearer ${CARGO_PKG_NAME}".into())],
        ..McpServer::new("shop", &service.url("/mcp")).unwrap()
    };
    let provider = calling(&[("shop_find", json!({"in": "Köln"}))]);
    let channel = RecordingChannel::new();
    let mut session = session(&temp, ALONE, provider.clone(), |settings| {
        settings.channel = Some(channel.clone());
    })
    .expect("it loads");
    session.add_mcp_server(shop).expect("a new name");
    session.run().expect("it runs");
    assert_eq!(results(&provider), ["Found it."]);
    assert!(channel.noted("Connecting to the MCP server shop."));
    // One that nobody could call as it wants to be is not offered.
    let offered = &provider.calls()[0].tools;
    assert!(offered.contains(&"shop_find".to_string()));
    assert!(!offered.contains(&"shop_odd".to_string()));

    drop(session);
    let requests = service.requests();
    assert_eq!(requests.len(), 3, "nothing has to be ended");
    for request in requests.iter() {
        let header = |name: &str| request.headers.get(name).map(String::as_str);
        assert_eq!((&*request.method, &*request.path), ("POST", "/mcp"));
        assert_eq!(
            header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(header("mcp-protocol-version"), Some(MODERN));
        assert_eq!(header("mcp-method"), request.body["method"].as_str());
        assert_eq!(header("authorization"), Some("Bearer kerness"));
    }
    let headers = &requests[2].headers;
    assert_eq!(headers["mcp-name"], "find");
    assert_eq!(headers["mcp-param-region"], "=?base64?S8O2bG4=?=");
}

/// The older generation keeps something for each client, and may lose it.
#[test]
fn a_service_with_sessions_gets_a_new_one_when_it_forgot_the_last() {
    let temp = TempDir::new("mcp-session");
    let opened = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::clone(&opened);
    let service = Server::start(move |request, _| {
        let id = &request.body["id"];
        let session = request.headers.get("mcp-session-id").map(String::as_str);
        let answer = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        match (request.body["method"].as_str().unwrap_or_default(), session) {
            ("initialize", None) => {
                let number = sessions.fetch_add(1, Ordering::SeqCst) + 1;
                let body = answer(json!({"protocolVersion": "2025-11-25"})).to_string();
                Answer::Raw(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: \
                     s{number}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ))
            }
            (_, None) => Answer::Json(400, json!({"error": "Which session?"})),
            ("tools/list", _) => Answer::Json(
                200,
                answer(json!({"tools": [{"name": "find", "inputSchema": {"type": "object"}}]})),
            ),
            // The first session does not live to see a call.
            ("tools/call", Some("s1")) => Answer::Json(404, json!({"error": "Gone."})),
            // One that wants to know something first.
            ("tools/call", _) => Answer::Events(vec![
                json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}),
                answer(json!({"content": [{"type": "text", "text": "Found it."}]})),
            ]),
            _ => Answer::Raw(
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            ),
        }
    });
    let shop = McpServer::new("shop", &service.url("/mcp")).unwrap();
    assert_eq!(
        told(&temp, vec![shop], &[("shop_find", json!({}))]),
        ["Found it."]
    );
    assert_eq!(opened.load(Ordering::SeqCst), 2);

    let requests = service.requests();
    let seen: Vec<(&str, Option<&str>, Option<&str>)> = requests
        .iter()
        .map(|request| {
            let header = |name: &str| request.headers.get(name).map(String::as_str);
            let what = request.body["method"].as_str().unwrap_or(&request.method);
            (
                what,
                header("mcp-session-id"),
                header("mcp-protocol-version"),
            )
        })
        .collect();
    let old = Some("2025-11-25");
    assert_eq!(
        seen,
        [
            ("server/discover", None, Some(MODERN)),
            ("initialize", None, None),
            ("notifications/initialized", Some("s1"), old),
            ("tools/list", Some("s1"), old),
            ("tools/call", Some("s1"), old),
            ("server/discover", None, Some(MODERN)),
            ("initialize", None, None),
            ("notifications/initialized", Some("s2"), old),
            ("tools/call", Some("s2"), old),
            ("POST", Some("s2"), old),
            ("DELETE", Some("s2"), None),
        ]
    );
    let reply = &requests[requests.len() - 2].body;
    assert_eq!(*reply, json!({"jsonrpc": "2.0", "id": "p", "result": {}}));
}

/// And says it without the address, which can have a key in it.
#[test]
fn a_service_that_is_of_no_use_says_why() {
    let raw = |text: &str| Answer::Raw(format!("HTTP/1.1 {text}"));
    let nothing = json!({"jsonrpc": "2.0", "method": "notifications/progress"});
    for (answer, header, expected) in [
        (
            Answer::Json(401, json!({"error": "no"})),
            ("X-Team", "7"),
            "'shop' wants to know who is asking (HTTP 401). Give it a token under 'headers'",
        ),
        (
            Answer::Json(403, json!({"error": "no"})),
            ("Authorization", "Bearer s3cret"),
            "'shop' did not accept the credentials it was given (HTTP 403)",
        ),
        (
            Answer::Json(404, json!("There is a bakery here.")),
            ("X-Team", "7"),
            "'shop' answered: HTTP 404: \"There is a bakery here.\". Is that the address",
        ),
        (
            raw("404 No\r\nConnection: close\r\n\r\n<!DOCTYPE html>\n<html>"),
            ("X-Team", "7"),
            "'shop' answered: HTTP 404. Is that the address",
        ),
        (
            raw("200 OK\r\nConnection: close\r\n\r\n<html>"),
            ("X-Team", "7"),
            "'shop' answered: something that is not JSON. Is that the address",
        ),
        (
            Answer::Events(vec![nothing]),
            ("X-Team", "7"),
            "'shop' broke off its answer: the connection was closed",
        ),
        (
            Answer::Raw(String::new()),
            ("X-Team", "7"),
            "'shop' cannot be reached: Network Error",
        ),
        (
            Answer::Raw(String::new()),
            ("Authorization", "Bearer s3cret\r"),
            "'shop' was not asked: the header Authorization holds a character that no header can",
        ),
    ] {
        let temp = TempDir::new("mcp-no-use");
        let service = Server::start(move |_, _| answer.clone());
        let mut session = session(&temp, ALONE, calling(&[]), |_| {}).expect("it loads");
        let shop = McpServer {
            headers: vec![(header.0.to_string(), header.1.to_string())],
            ..McpServer::new("shop", &service.url("/s3cret")).unwrap()
        };
        session.add_mcp_server(shop).expect("a new name");
        let error = refusal(session.run().map(drop));
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }
}

/// What is in the headers was meant for the address somebody wrote down, and not
/// for whatever that one names.
#[test]
fn a_service_that_has_moved_is_not_followed() {
    for status in ["302 Found", "307 Temporary Redirect"] {
        let temp = TempDir::new("mcp-moved");
        let elsewhere = Server::start(|request, _| modern_service(request));
        let place = elsewhere.url("/mcp");
        let answer = Answer::Raw(format!(
            "HTTP/1.1 {status}\r\nLocation: {place}\r\nContent-Length: 0\r\n\r\n"
        ));
        let service = Server::start(move |_, _| answer.clone());
        let shop = McpServer {
            headers: vec![("X-Api-Key".into(), "s3cret".into())],
            ..McpServer::new("shop", &service.url("/mcp")).unwrap()
        };
        let mut session = session(&temp, ALONE, calling(&[]), |_| {}).expect("it loads");
        session.add_mcp_server(shop).expect("a new name");
        let error = refusal(session.run().map(drop));
        let expected = format!("'shop' has moved to {place}. Use that address");
        assert!(error.contains(&expected), "{error}");
        assert_eq!(service.requests().len(), 1);
        assert_eq!(elsewhere.requests().len(), 0);
    }
}

#[test]
fn a_list_of_tools_that_never_ends_is_given_up() {
    let temp = TempDir::new("mcp-list");
    let service = Server::start(|request, _| {
        let mut answer = modern_service(request);
        if let Answer::Json(_, body) = &mut answer {
            if request.body["method"] == "tools/list" {
                body["result"]["nextCursor"] = json!("and so on");
            }
            if request.body["params"]["cursor"].is_string() {
                body["result"]["tools"] = json!([]);
            }
        }
        answer
    });
    let shop = McpServer::new("shop", &service.url("/mcp")).unwrap();
    assert_eq!(
        told(&temp, vec![shop], &[("shop_find", json!({}))]),
        ["Found it."]
    );
    let lists = service.requests();
    let lists = lists
        .iter()
        .filter(|one| one.body["method"] == "tools/list");
    assert_eq!(lists.count(), 100);
}

/// Hanging up is how a service learns that nobody waits any more.
#[test]
fn a_cancelled_run_hangs_up_on_a_service() {
    let temp = TempDir::new("mcp-hang-up");
    let service = Server::start(|request, _| match request.body["method"].as_str() {
        Some("tools/call") => {
            Answer::Endless(json!({"jsonrpc": "2.0", "method": "notifications/progress"}))
        }
        _ => modern_service(request),
    });
    let provider = calling(&[("shop_find", json!({}))]);
    let mut session = session(&temp, ALONE, provider, |_| {}).expect("it loads");
    let shop = McpServer::new("shop", &service.url("/mcp")).unwrap();
    session.add_mcp_server(shop).expect("a new name");
    let started = Instant::now();
    assert_eq!(cancelled_at_work(session), RunReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(service.was_hung_up_on());
}
