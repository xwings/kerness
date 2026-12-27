//! The `kerness` command as a shell and a person at a terminal meet it: what it
//! prints and where, what it asks, and what it returns.
//!
//! Every test starts the real program, in a directory and an environment of its
//! own, against a model API on this machine.

mod common;

use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use common::mcp::{command_line, heard, server as mcp_server};
use common::server::{openai_call, openai_reply, Answer, Request, Server};
use common::{kerness, TempDir};
use kerness::McpAddress;

const SOLO: &str = "---\ndescription: Answers a question.\n---\nAnswer in one line.\n";

const VERDICT: &str = "---\nresult:\n  verdict: {type: str, description: go or stop}\n  \
                       issues: list\n---\nJudge it.\n";

struct Done {
    code: Option<i32>,
    out: String,
    err: String,
}

fn done(mut command: Command) -> Done {
    let output = command.output().expect("it starts");
    Done {
        code: output.status.code(),
        out: String::from_utf8(output.stdout).expect("it is text"),
        err: String::from_utf8(output.stderr).expect("it is text"),
    }
}

/// Run to the end, with *input* piped in.
fn fed(mut command: Command, input: &str) -> Done {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("it starts");
    let mut stdin = child.stdin.take().expect("it was asked for");
    stdin.write_all(input.as_bytes()).expect("it listens");
    drop(stdin);
    let output = child.wait_with_output().expect("it ends");
    Done {
        code: output.status.code(),
        out: String::from_utf8(output.stdout).expect("it is text"),
        err: String::from_utf8(output.stderr).expect("it is text"),
    }
}

/// Answers the first request with a call of *name* and every other one with
/// *text*.
fn calling(name: &'static str, arguments: Value, text: &'static str) -> Server {
    Server::start(move |request, before| match before {
        0 => openai_call(request, name, arguments.clone()),
        _ => openai_reply(request, text),
    })
}

/// Not a test. It is what this binary does when it is started as a server.
#[test]
fn a_server() {
    common::mcp::serve_when_asked();
}

/// A harness file that brings the server `kit` along.
fn with_a_server(temp: &TempDir, more: &str) -> String {
    let kit = mcp_server(temp, "kit", "modern");
    let McpAddress::Command(words) = &kit.address else {
        unreachable!("it is a program");
    };
    let vars: Vec<String> = kit
        .env
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    format!(
        "---\n{more}mcp:\n  kit:\n    command: {}\n    args: {:?}\n    env: {{{}}}\n---\nWork.\n",
        words[0],
        &words[1..],
        vars.join(", ")
    )
}

#[test]
fn the_answer_is_all_there_is_on_standard_output() {
    let temp = TempDir::new("cli-answer");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["It is high at noon."]);
    let done = done(kerness(
        &temp,
        &server,
        &["run", "solo.md", "When", "is high tide?"],
    ));
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert_eq!(done.out, "It is high at noon.\n");
    assert!(done.err.contains("● solo · custom/mock-1"), "{}", done.err);
    assert!(
        done.err.contains("✓ 1 turn · 1 request · 120 tokens"),
        "{}",
        done.err
    );
    assert!(
        !done.err.contains('\x1b'),
        "nobody watches it: {:?}",
        done.err
    );
    let requests = server.requests();
    assert!(requests[0].text().contains("When is high tide?"));
    assert_eq!(requests[0].body["model"], json!("mock-1"));
    // Nothing is left behind that was not asked for.
    assert_eq!(temp.entries(), ["solo.md"]);
}

#[test]
fn what_is_piped_in_belongs_to_the_task() {
    let temp = TempDir::new("cli-pipe");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["Fine."]);
    let quiet = ["run", "./solo.md", "-q", "Look for races."];
    let done = fed(kerness(&temp, &server, &quiet), "diff --git a b\n");
    assert_eq!(
        (done.code, done.out.as_str(), done.err.as_str()),
        (Some(0), "Fine.\n", "")
    );
    let asked = server.requests()[0].text();
    assert!(
        asked.contains("Look for races.\\n\\ndiff --git a b"),
        "{asked}"
    );

    // Alone it is the whole of it, and an empty pipe is no task.
    let alone = fed(kerness(&temp, &server, &["run", "solo.md"]), "Only this.\n");
    assert_eq!(alone.code, Some(0));
    assert!(server.requests()[1].text().contains("Only this."));
    let nothing = fed(kerness(&temp, &server, &["run", "solo.md"]), "\n");
    assert_eq!(nothing.code, Some(2));
    assert!(
        nothing.err.contains("Say what solo is to work on"),
        "{}",
        nothing.err
    );
}

/// What starts this may leave a line open that nothing will ever come through,
/// as Node does and `sshd`, and waiting for it would be waiting for ever.
#[cfg(unix)]
#[test]
fn a_line_nothing_comes_through_is_not_waited_for() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let temp = TempDir::new("cli-silent");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["Fine."]);
    let (_open, theirs) = UnixStream::pair().expect("two ends of a line");
    let mut command = kerness(&temp, &server, &["run", "solo.md", "Look for races."]);
    command.stdin(Stdio::from(OwnedFd::from(theirs)));
    let done = done(command);
    assert_eq!((done.code, done.out.as_str()), (Some(0), "Fine.\n"));
    assert!(
        done.err.contains("Nothing came in on standard input"),
        "{}",
        done.err
    );
}

/// The other side of it: answering without what somebody piped in would be
/// answering another question.
#[test]
fn a_pipe_is_waited_for_however_slow_it_is() {
    let temp = TempDir::new("cli-slow");
    temp.write("solo.md", SOLO);
    let server = Server::openai(&["Fine."]);
    let mut child = kerness(&temp, &server, &["run", "solo.md", "Look for races."])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("it starts");
    let mut stdin = child.stdin.take().expect("it was asked for");
    std::thread::sleep(std::time::Duration::from_millis(2_500));
    stdin.write_all(b"diff --git a b\n").expect("it listens");
    drop(stdin);
    let output = child.wait_with_output().expect("it ends");
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains("Reading the task from standard input"),
        "{err}"
    );
    let asked = server.requests()[0].text();
    assert!(asked.contains("diff --git a b"), "{asked}");
}

#[test]
fn a_program_can_read_what_came_out_and_what_happened() {
    let temp = TempDir::new("cli-json");
    temp.write("judge.md", VERDICT);
    let server =
        Server::openai(&["It holds.\n\n```json\n{\"verdict\": \"go\", \"issues\": []}\n```"]);
    let plain = done(kerness(&temp, &server, &["run", "judge.md", "x"]));
    assert_eq!(plain.out, "It holds.\n\nverdict: go\nissues: []\n");
    assert!(!plain.err.contains("```"), "{}", plain.err);

    let whole = done(kerness(&temp, &server, &["run", "judge.md", "x", "--json"]));
    let outcome: Value = serde_json::from_str(&whole.out).expect("it is JSON");
    assert_eq!(outcome["reason"]["kind"], json!("completed"));
    assert_eq!(outcome["result"]["fields"]["verdict"], json!("go"));
    assert_eq!(outcome["result"]["final_summary"], json!("It holds."));

    let events = done(kerness(
        &temp,
        &server,
        &["run", "judge.md", "x", "--events"],
    ));
    assert_eq!(events.err, "");
    let lines: Vec<Value> = events
        .out
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();
    let written: String = lines
        .iter()
        .filter_map(|line| line["delta"]["text"].as_str())
        .collect();
    assert!(written.starts_with("It holds."), "{written}");
    let committed = |line: &&Value| line["event"]["event"]["kind"] == json!("turn_committed");
    assert_eq!(lines.iter().filter(committed).count(), 1);
    let last = lines.last().expect("there are lines");
    assert_eq!(last["outcome"], outcome_without_time(&outcome, last));
}

/// *outcome* with the one figure of *line* that no two runs share.
fn outcome_without_time(outcome: &Value, line: &Value) -> Value {
    let mut outcome = outcome.clone();
    outcome["usage"]["elapsed_ms"] = line["outcome"]["usage"]["elapsed_ms"].clone();
    outcome
}

#[test]
fn an_answer_that_is_not_what_was_declared_is_no_success() {
    let temp = TempDir::new("cli-invalid");
    temp.write("judge.md", VERDICT);
    let server = Server::openai(&["It holds, I think."]);
    let done = done(kerness(&temp, &server, &["run", "judge.md", "x"]));
    assert_eq!(done.code, Some(1));
    assert!(done.out.starts_with("It holds, I think.\n"), "{}", done.out);
    assert!(
        done.err
            .contains("The answer is not what the harness declares: there is no JSON block."),
        "{}",
        done.err
    );
}

#[test]
fn a_harness_gets_what_it_asks_for_only_from_somebody() {
    let temp = TempDir::new("cli-access");
    temp.write(
        "notes.md",
        "---\naccess: {write: [out], commands: ['rm *']}\n---\nTake notes.\n",
    );
    let arguments = json!({"path": "out/a.md", "content": "Noted."});
    let server = calling("write_file", arguments, "Written.");

    let refused = done(kerness(&temp, &server, &["run", "notes.md", "x"]));
    assert_eq!(refused.code, Some(2));
    assert_eq!(refused.out, "");
    for expected in [
        "write under out",
        "run rm *",
        "--trust",
        "--read, --write, --allow and --mcp",
    ] {
        assert!(refused.err.contains(expected), "{}", refused.err);
    }
    assert_eq!(server.requests().len(), 0, "nothing was spent on it");

    let trusted = done(kerness(
        &temp,
        &server,
        &["run", "notes.md", "x", "--trust"],
    ));
    assert_eq!(trusted.code, Some(0), "{}", trusted.err);
    assert_eq!(temp.read("out/a.md"), "Noted.");
    assert!(
        trusted.err.contains("  notes → write_file out/a.md\n"),
        "{}",
        trusted.err
    );

    // Saying what is allowed instead leaves the rest of it out.
    std::fs::remove_dir_all(temp.join("out")).expect("it was written");
    let arguments = json!({"path": "out/a.md", "content": "Noted."});
    let server = calling("write_file", arguments, "I could not.");
    let narrowed = done(kerness(
        &temp,
        &server,
        &["run", "notes.md", "x", "--write", "elsewhere"],
    ));
    assert_eq!(narrowed.code, Some(0));
    assert!(narrowed.err.contains("gets what the options allow"));
    assert!(narrowed.err.contains("✗ write_file: "), "{}", narrowed.err);
    assert!(!temp.exists("out"));
    // With no command allowed and nobody to ask, there is none to offer.
    let offered = server.requests()[0].body["tools"].to_string();
    assert!(offered.contains("write_file") && !offered.contains("\"cmd\""));
}

#[test]
fn the_options_say_what_agents_may_do() {
    let temp = TempDir::new("cli-options");
    temp.write("solo.md", SOLO);
    temp.write("elsewhere/secret.txt", "swordfish");
    std::fs::create_dir(temp.join("work")).expect("a directory");
    let read = |extra: &[&str]| {
        // Named relative to here, not to where the agents work.
        let path = temp.str_join("elsewhere/secret.txt");
        let server = calling("read_file", json!({ "path": path }), "Done.");
        let mut args = vec!["run", "solo.md", "x", "-C", "work"];
        args.extend(extra);
        let done = done(kerness(&temp, &server, &args));
        assert_eq!(done.code, Some(0), "{}", done.err);
        let told = server.requests()[1].text();
        told.contains("swordfish")
    };
    assert!(!read(&[]));
    assert!(read(&["--read", "elsewhere"]));

    let server = calling("cmd", json!({"command": "echo $HOME sweet"}), "Done.");
    let allowed = done(kerness(
        &temp,
        &server,
        &["run", "solo.md", "x", "--allow", "echo *"],
    ));
    assert_eq!(allowed.code, Some(0));
    assert!(server.requests()[1].text().contains("$HOME sweet"));
}

#[test]
fn a_server_can_be_named_when_a_run_starts() {
    let temp = TempDir::new("cli-mcp");
    temp.write("solo.md", SOLO);
    let server = calling("kit_echo", json!({"text": "Hallo, Welt"}), "Said.");
    let kit = format!("kit={}", command_line(&temp, "kit", "modern"));
    let run = done(kerness(
        &temp,
        &server,
        &["run", "solo.md", "x", "--mcp", &kit],
    ));
    assert_eq!((run.code, run.out.as_str()), (Some(0), "Said.\n"));
    for expected in [
        "Connecting to the MCP server kit.",
        "→ kit_echo Hallo, Welt",
    ] {
        assert!(run.err.contains(expected), "{}", run.err);
    }
    assert!(server.requests()[1].text().contains("Hallo, Welt"));
    assert_eq!(heard(&temp, "kit").last(), Some(&json!("end")));

    for (written, expected) in [
        ("kit", "such as docs='npx -y docs-server' or docs=https://"),
        ("a kit=x", "letters, digits, '-' and '_'"),
        ("kit=", "names no program to start"),
        (
            "kit=no-such-program",
            "there is no program no-such-program here",
        ),
    ] {
        let refused = done(kerness(
            &temp,
            &server,
            &["run", "solo.md", "x", "--mcp", written],
        ));
        assert_eq!(refused.code, Some(2), "{}", refused.err);
        assert!(refused.err.contains(expected), "{}", refused.err);
    }
    assert_eq!(server.requests().len(), 2, "nothing more was spent");
}

/// A program that comes with a file is started by somebody who has read which
/// one it is, whatever else the options allow.
#[test]
fn a_server_of_a_harness_is_started_only_for_somebody_who_agreed() {
    let temp = TempDir::new("cli-mcp-file");
    temp.write("own.md", &with_a_server(&temp, "access: {write: [out]}\n"));
    let server = calling("kit_echo", json!({"text": "Hallo"}), "Said.");

    let check = done(kerness(&temp, &server, &["check", "own.md"]));
    assert_eq!(check.code, Some(0), "{}", check.err);
    assert!(
        check.out.contains("  start the MCP server kit: "),
        "{}",
        check.out
    );
    for options in [&[][..], &["--read", "docs"], &["--write", "out"]] {
        let refused = done(kerness(
            &temp,
            &server,
            &[&["run", "own.md", "x"], options].concat(),
        ));
        assert_eq!((refused.code, refused.out.as_str()), (Some(2), ""));
        for asked in [
            "asks to\n  - write under out",
            "  - start the MCP server kit: ",
        ] {
            assert!(refused.err.contains(asked), "{}", refused.err);
        }
    }
    assert!(!temp.exists("kit.log"), "nothing was started");
    assert_eq!(server.requests().len(), 0);

    // One of the caller's own stands in for it.
    let own = format!("kit={}", command_line(&temp, "own", "older"));
    let run = done(kerness(
        &temp,
        &server,
        &["run", "own.md", "x", "--write", "out", "--mcp", &own],
    ));
    assert_eq!(run.code, Some(0), "{}", run.err);
    assert!(temp.exists("own.log") && !temp.exists("kit.log"));

    let server = calling("kit_echo", json!({"text": "Hallo"}), "Said.");
    let run = done(kerness(&temp, &server, &["run", "own.md", "x", "--trust"]));
    assert_eq!((run.code, run.out.as_str()), (Some(0), "Said.\n"));
    assert!(temp.exists("kit.log"));
}

#[test]
fn a_variable_that_is_not_set_is_missed_before_anything_starts() {
    let temp = TempDir::new("cli-mcp-unset");
    let harness = "---\nmcp:\n  shop:\n    url: https://shop.invalid/${SHOP_ID}\n    headers: \
                   {Authorization: 'Bearer ${SHOP_TOKEN}'}\n---\nShop.\n";
    temp.write("shop.md", harness);
    let server = Server::openai(&["Never asked."]);
    let needs = "The MCP server 'shop' needs $SHOP_TOKEN and $SHOP_ID to be set.";
    let check = done(kerness(&temp, &server, &["check", "shop.md"]));
    assert_eq!(check.code, Some(0));
    assert!(
        check.out.contains(&format!("Still needs\n  {needs}")),
        "{}",
        check.out
    );
    assert!(check.out.contains(
        "  use the MCP server shop: https://shop.invalid/${SHOP_ID} (with Authorization: Bearer \
         ${SHOP_TOKEN})"
    ));
    let run = done(kerness(&temp, &server, &["run", "shop.md", "x", "--trust"]));
    assert_eq!(run.code, Some(2));
    assert!(run.err.contains(needs), "{}", run.err);
}

#[test]
fn every_agent_can_be_given_a_model() {
    let temp = TempDir::new("cli-models");
    temp.write(
        "pair.md",
        "---\nmodel: custom/from-the-file\nteam:\n  Ann: {model: custom/her-own}\n  Bo: Checks.\n\
         loop: {max_rounds: 1}\n---\nTalk.\n",
    );
    let server = Server::openai(&["Yes."]);
    let models = |args: &[&str]| {
        let before = server.requests().len();
        let mut all = vec!["run", "pair.md", "x"];
        all.extend(args);
        let done = done(kerness(&temp, &server, &all));
        assert_eq!(done.code, Some(0), "{}", done.err);
        server.requests()[before..]
            .iter()
            .map(|request| request.body["model"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(models(&[]), ["her-own", "from-the-file"]);
    assert_eq!(models(&["-m", "custom/all"]), ["all", "all"]);
    assert_eq!(
        models(&["-m", "custom/all", "-m", "Bo=custom/x=1"]),
        ["all", "x=1"]
    );
    let wrong = done(kerness(
        &temp,
        &server,
        &["run", "pair.md", "x", "-m", "Bob=custom/x"],
    ));
    assert_eq!(wrong.code, Some(2));
    assert!(
        wrong
            .err
            .contains("pair has no agent Bob. Did you mean Bo? There are Ann, Bo."),
        "{}",
        wrong.err
    );
}

#[test]
fn a_mistake_costs_nothing_and_says_what_to_do() {
    let temp = TempDir::new("cli-mistakes");
    temp.write("solo.md", SOLO);
    temp.write("odd.md", "---\nmodle: custom/x\n---\nHm.\n");
    temp.write(
        "keyed.md",
        "---\nmodel: anthropic/claude-opus-5-6\n---\nHm.\n",
    );
    let server = Server::openai(&["Never asked."]);
    for (args, expected) in [
        (&["run"][..], "Name a harness: kerness run debate"),
        (&["run", "solo.md"], "Say what solo is to work on"),
        (&["run", "debat", "x"], "Did you mean 'debate'?"),
        (&["run", "gone.md", "x"], "gone.md"),
        (&["run", "odd.md", "x"], "model"),
        (
            &["run", "solo.md", "x", "--modle", "y"],
            "Did you mean --model?",
        ),
        (
            &["run", "solo.md", "x", "--budget", "lots"],
            "--budget takes a number",
        ),
        (
            &["run", "solo.md", "x", "-C", "gone"],
            "There is no directory",
        ),
        (
            &["run", "solo.md", "x", "-m", "nobody/x"],
            "names a provider nobody here knows",
        ),
        (&["run", "solo.md", "x", "--json", "--events"], "not both"),
        (
            &["run", "keyed.md", "x"],
            "ANTHROPIC_API_KEY, which is not set",
        ),
        (&["chat", "solo.md"], "A chat needs a terminal"),
        (&["rnu"], "Did you mean run?"),
        (&["debate"], "kerness run debate"),
        (&["new", "solo.md"], "there already and was left as it is"),
    ] {
        let done = done(kerness(&temp, &server, args));
        assert_eq!(done.code, Some(2), "{args:?}: {}", done.err);
        assert_eq!(done.out, "", "{args:?}");
        assert!(done.err.starts_with("kerness: "), "{args:?}: {}", done.err);
        assert!(done.err.contains(expected), "{args:?}: {}", done.err);
    }
    let mut nameless = kerness(&temp, &server, &["run", "solo.md", "x"]);
    nameless
        .env_remove("KERNESS_MODEL")
        .env("GROQ_API_KEY", "k");
    let nameless = done(nameless);
    assert_eq!(nameless.code, Some(2));
    for expected in [
        "--model anthropic/claude",
        "has a key for groq.",
        "KERNESS_MODEL",
    ] {
        assert!(nameless.err.contains(expected), "{}", nameless.err);
    }
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn a_run_that_failed_goes_on_with_the_same_command() {
    let temp = TempDir::new("cli-session");
    temp.write(
        "pair.md",
        "---\nteam: [Ann, Bo]\nloop: {max_rounds: 1}\n---\nTalk.\n",
    );
    let server = Server::start(|request, before| match before {
        0 => openai_reply(request, "Ann's part."),
        1 => Answer::Json(401, json!({"error": {"message": "bad key"}})),
        2 => openai_reply(request, "Bo's part."),
        _ => openai_reply(request, "And Friday?"),
    });
    // The file need not be where the agents work.
    let elsewhere = TempDir::new("cli-session-file");
    let file = elsewhere.str_join("run.json");
    let command = ["run", "pair.md", "The tide", "--session", &file];
    let failed = done(kerness(&temp, &server, &command));
    assert_eq!(failed.code, Some(1));
    assert_eq!(failed.out, "");
    assert!(failed.err.contains("bad key"), "{}", failed.err);
    assert!(
        failed.err.contains("The same command goes on from here"),
        "{}",
        failed.err
    );

    let again = done(kerness(&temp, &server, &command));
    assert_eq!(again.code, Some(0), "{}", again.err);
    assert!(again.out.contains("Bo's part."), "{}", again.out);
    assert_eq!(
        server.requests().len(),
        3,
        "Ann was not asked a second time"
    );

    // It is over, so the same command only repeats what came out of it.
    let mut repeated = kerness(&temp, &server, &command);
    repeated.env_remove("KERNESS_MODEL");
    let repeated = done(repeated);
    assert_eq!((repeated.code, &repeated.out), (Some(0), &again.out));
    assert_eq!(server.requests().len(), 3);

    let more = done(kerness(
        &temp,
        &server,
        &["run", "pair.md", "What about Friday?", "-s", &file],
    ));
    assert_eq!(more.code, Some(0), "{}", more.err);
    assert!(more.out.contains("And Friday?"));
    let asked = server.requests()[3].text();
    for expected in ["The tide", "Bo's part.", "What about Friday?"] {
        assert!(asked.contains(expected), "{asked}");
    }
}

#[test]
fn a_run_stops_where_its_limit_is() {
    let temp = TempDir::new("cli-limits");
    temp.write("pair.md", "---\nteam: [Ann, Bo]\n---\nTalk.\n");
    let server = Server::openai(&["Well."]);
    let round = done(kerness(
        &temp,
        &server,
        &["run", "pair.md", "x", "--rounds", "1"],
    ));
    assert_eq!((round.code, server.requests().len()), (Some(0), 2));
    let spent = done(kerness(
        &temp,
        &server,
        &["run", "pair.md", "x", "--budget", "0.2k"],
    ));
    assert_eq!((spent.code, server.requests().len()), (Some(1), 4));
    assert!(
        spent.err.contains("Stopped: token budget exhausted"),
        "{}",
        spent.err
    );
    assert!(spent.err.contains("With --session FILE"), "{}", spent.err);
}

#[test]
fn a_long_conversation_is_kept_within_the_room_that_a_model_has() {
    let temp = TempDir::new("cli-context");
    temp.write("pair.md", "---\nteam: [Ann, Bo]\n---\nTalk.\n");
    let asked_for_a_summary = |more: &[&str]| {
        let long = "It is so. ".repeat(400);
        let server = Server::openai(&[long.as_str()]);
        let words = [&["run", "pair.md", "x"][..], more].concat();
        let run = done(kerness(&temp, &server, &words));
        assert_eq!(run.code, Some(0), "{}", run.err);
        let requests = server.requests();
        requests
            .iter()
            .any(|r| r.text().contains("compact summary"))
    };
    assert!(!asked_for_a_summary(&[]));
    assert!(asked_for_a_summary(&["--context", "3k"]));

    let server = Server::openai(&["Never asked."]);
    let none = done(kerness(
        &temp,
        &server,
        &["run", "pair.md", "x", "--context", "10"],
    ));
    assert_eq!((none.code, server.requests().len()), (Some(1), 0));
    assert!(none.err.contains("ceiling of 10"), "{}", none.err);
}

#[test]
fn notes_are_kept_where_the_command_line_says_and_nowhere_else() {
    let temp = TempDir::new("cli-memory");
    temp.write("solo.md", SOLO);
    let server = calling("write_memory", json!({"note": "The port is 80."}), "Noted.");
    let command = ["run", "solo.md", "x", "--memory", "notes.md"];
    let first = done(kerness(&temp, &server, &command));
    assert_eq!(first.code, Some(0), "{}", first.err);
    let notes = temp.read("notes.md");
    assert!(notes.contains("The port is 80."), "{notes}");
    // What it came to is noted as well, and nothing about an agreement that
    // nobody was asked to reach.
    assert!(
        notes.contains("## Session Result\n- Summary: Noted."),
        "{notes}"
    );
    done(kerness(&temp, &server, &command));
    let requests = server.requests();
    let last = requests.last().expect("it was asked");
    assert!(last.text().contains("The port is 80."), "{}", last.text());
}

#[test]
fn a_harness_can_be_looked_over_without_a_model() {
    let temp = TempDir::new("cli-check");
    let server = Server::openai(&["Never asked."]);
    temp.write(
        "team.md",
        "---\ndescription: Two and a judge.\ntopic: The tide.\nmodel: anthropic/claude-opus-5-6\n\
         team: {Ann: Argues., Bo: {role: Judges., model: custom/x}}\naccess: {write: [out]}\n\
         loop:\n  phases:\n    - {name: think, parallel: true}\n    - {name: judge, agents: [Bo], \
         rounds: 2, advance_on: OK}\nresult: {verdict: str}\n---\nTalk.\n",
    );
    let check = done(kerness(&temp, &server, &["check", "team.md"]));
    assert_eq!(check.code, Some(0), "{}", check.err);
    assert_eq!(
        check.out,
        "team\nTwo and a judge.\n\nAgents\n  Ann  anthropic/claude-opus-5-6\n  Bo   \
         custom/x\n\nOrder\n  1. think: Ann, Bo (at the same time)\n  2. judge: Bo (up to 2 \
         rounds, or until OK)\n\nWorks on\n  The tide.\n\nAsks to\n  write under out\n\nAnswers \
         with\n  verdict (str)\n\nStill needs\n  anthropic/claude-opus-5-6 needs \
         ANTHROPIC_API_KEY, which is not set.\n\nThe file is fine.\n"
    );
    let ready = done(kerness(
        &temp,
        &server,
        &["check", "team.md", "-m", "ollama/x"],
    ));
    assert!(
        ready.out.ends_with("\nIt is ready to run.\n"),
        "{}",
        ready.out
    );

    temp.write(
        "broken.md",
        "---\nteam: {Ann: {persona: gone.md}}\n---\nTalk.\n",
    );
    let broken = done(kerness(&temp, &server, &["check", "broken.md"]));
    assert_eq!(broken.code, Some(2));
    assert!(broken.err.contains("gone.md"), "{}", broken.err);

    // A server that is brought along for nobody.
    for (listed, missed) in [("kit", false), ("kit_echo", false), ("list_dir", true)] {
        let harness = with_a_server(&temp, &format!("tools: [{listed}]\n"));
        temp.write("served.md", &harness);
        let check = done(kerness(&temp, &server, &["check", "served.md"]));
        assert_eq!(check.code, Some(0), "{}", check.err);
        let said = check.out.contains("the server 'kit' is not on the list");
        assert_eq!(said, missed, "{listed}: {}", check.out);
    }
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn a_new_harness_file_can_be_run_as_it_is() {
    let temp = TempDir::new("cli-new");
    let server = Server::openai(&["APPROVED\n\n```json\n{\"open_points\": []}\n```"]);
    let new = done(kerness(&temp, &server, &["new", "mine"]));
    assert_eq!((new.code, new.err.as_str()), (Some(0), ""));
    assert!(new.out.contains("kerness run ./mine.md"), "{}", new.out);
    // Its path alone is enough, which is what a first line of
    // `#!/usr/bin/env kerness` comes down to.
    let text = format!("#!/usr/bin/env kerness\n{}", temp.read("mine.md"));
    temp.write("mine.md", &text);
    let run = done(kerness(&temp, &server, &["./mine.md", "The tide"]));
    assert_eq!(run.code, Some(0), "{}", run.err);
    assert!(run.out.contains("open_points: []"), "{}", run.out);
    let requests = server.requests().len();
    assert_eq!(requests, 3, "two who agree at once, and the final version");

    let copy = done(kerness(
        &temp,
        &server,
        &["new", "own.md", "--from", "debate"],
    ));
    assert_eq!(copy.code, Some(0));
    let shown = done(kerness(&temp, &server, &["show", "debate"]));
    assert_eq!(temp.read("own.md"), shown.out);
}

#[test]
fn a_harness_can_be_run_from_its_address() {
    let temp = TempDir::new("cli-address");
    const TIDE: &str = "---\nname: tide\n---\nSay when the tide is in.\n";
    let server = Server::start(|request, _| {
        let file = |kind: &str, text: &str| {
            Answer::Raw(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{text}",
                text.len()
            ))
        };
        match request.path.as_str() {
            "/tide.md" => file("text/plain; charset=utf-8", TIDE),
            "/one-line.md" => file("text/plain", "Say when the tide is in."),
            "/keen.md" => file(
                "text/plain",
                "---\naccess: {write: [out]}\n---\nTake notes.\n",
            ),
            "/page.md" => file(
                "text/html; charset=utf-8",
                "<p>Say when the tide is in.</p>",
            ),
            "/film.md" => Answer::Endless(json!("x".repeat(1 << 17))),
            "/gone.md" => Answer::Json(404, json!({})),
            _ => openai_reply(request, "At noon."),
        }
    });
    let asked = || {
        let requests = server.requests();
        let mut of_a_model = requests.iter().filter(|request| request.method == "POST");
        of_a_model.next_back().map(Request::text)
    };
    for path in ["/tide.md", "/one-line.md"] {
        let run = done(kerness(
            &temp,
            &server,
            &["run", &server.url(path), "Cuxhaven"],
        ));
        assert_eq!(
            (run.code, run.out.as_str()),
            (Some(0), "At noon.\n"),
            "{}",
            run.err
        );
        let prompt = asked().expect("a model was asked");
        assert!(prompt.contains("Say when the tide is in.") && prompt.contains("Cuxhaven"));
    }
    let address = server.url("/tide.md");
    let shown = done(kerness(&temp, &server, &["show", &address]));
    assert_eq!(shown.out, TIDE);
    let kept = done(kerness(
        &temp,
        &server,
        &["new", "own.md", "--from", &address],
    ));
    assert_eq!((kept.code, temp.read("own.md").as_str()), (Some(0), TIDE));

    let spent = server
        .requests()
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    // Whoever trusts an address trusts whatever will be there.
    for (path, options, expected) in [
        ("/keen.md", &["--trust"][..], "write under out"),
        ("/keen.md", &["--trust"], "kerness new FILE --from ADDRESS"),
        (
            "/keen.md",
            &["--trust", "--read", "."],
            "--trust does not count",
        ),
        ("/keen.md", &[], "or keep a copy"),
        ("/page.md", &[], "/page.md is a web page"),
        ("/film.md", &[], "/film.md is not a harness file"),
        ("/gone.md", &[], "the answer was 404"),
    ] {
        let address = server.url(path);
        let words = [&["run", &address, "Cuxhaven"][..], options].concat();
        let refused = done(kerness(&temp, &server, &words));
        assert_eq!(
            (refused.code, refused.out.as_str()),
            (Some(2), ""),
            "{path}"
        );
        assert!(refused.err.contains(expected), "{path}: {}", refused.err);
    }
    let words = ["run", &server.url("/keen.md"), "x", "--write", "out"];
    let narrowed = done(kerness(&temp, &server, &words));
    assert_eq!(narrowed.code, Some(0), "{}", narrowed.err);
    let after = server
        .requests()
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(after, spent + 1, "the ones that were refused cost nothing");
}

#[test]
fn a_request_goes_through_the_proxy_the_environment_names() {
    let temp = TempDir::new("cli-proxy");
    let server = Server::start(|_, _| Answer::Json(403, json!({})));
    let mut run = kerness(
        &temp,
        &server,
        &["run", "https://harness.invalid/x.md", "x"],
    );
    run.env("HTTPS_PROXY", server.url(""));
    let run = done(run);
    assert_eq!(run.code, Some(2), "{}", run.err);
    let requests = server.requests();
    let asked = requests.iter().map(|r| format!("{} {}", r.method, r.path));
    assert_eq!(asked.collect::<Vec<_>>(), ["CONNECT harness.invalid:443"]);
}

#[test]
fn everything_there_is_can_be_looked_up() {
    let temp = TempDir::new("cli-help");
    let server = Server::openai(&["Never asked."]);
    let said = |args: &[&str]| {
        let done = done(kerness(&temp, &server, args));
        assert_eq!((done.code, done.err.as_str()), (Some(0), ""), "{args:?}");
        done.out
    };
    let overview = said(&[]);
    assert_eq!(overview, said(&["help"]));
    assert_eq!(overview, said(&["--help"]));
    let commands = ["run", "chat", "mcp", "check", "new", "list", "show"];
    for command in commands {
        assert!(overview.contains(&format!("\n  {command} ")), "{overview}");
        let manual = said(&["help", command]);
        assert!(manual.contains(&format!("Usage: kerness {command}")));
        assert_eq!(manual, said(&[command, "--help"]));
        for page in [&overview, &manual] {
            let widest = page.lines().map(|line| line.chars().count()).max();
            assert!(widest <= Some(80), "{page}");
        }
    }
    assert_eq!(
        said(&["--version"]),
        format!("kerness {}\n", kerness::VERSION)
    );
    let list = said(&["list"]);
    for known in ["debate", "participant", "pragmatic_engineer", "fact-check"] {
        assert!(list.contains(known), "{list}");
    }
}

/// What only happens where a person sits.
#[cfg(unix)]
mod at_a_terminal {
    use super::*;
    use common::server::openai_chunk;
    use std::fs::File;
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;
    use std::process::Child;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(30);

    /// The program on a terminal of its own.
    struct Terminal {
        child: Child,
        keys: File,
        screen: Arc<Mutex<Vec<u8>>>,
        /// How much of it has been looked at.
        read: usize,
    }

    impl Terminal {
        fn start(command: Command) -> Self {
            Terminal::fed(command, None)
        }

        /// Like [`Terminal::start`], with something other than the terminal to
        /// read from.
        fn fed(mut command: Command, input: Option<Stdio>) -> Self {
            let (mut here, mut there) = (-1, -1);
            let mut size = libc::winsize {
                ws_row: 40,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: two integers to fill in, no name and no settings, and a
            // size that lives through the call.
            let opened = unsafe {
                libc::openpty(
                    &mut here,
                    &mut there,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            };
            assert_eq!(opened, 0, "a terminal can be opened");
            // SAFETY: both were just opened and belong to nobody else.
            let (keys, there) = unsafe { (File::from_raw_fd(here), OwnedFd::from_raw_fd(there)) };
            for end in [keys.as_raw_fd(), there.as_raw_fd()] {
                // SAFETY: both are open. Other tests start programs too, and
                // those have no business holding on to this terminal.
                unsafe { libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            let end = || there.try_clone().expect("it can be shared");
            command.stdin(input.unwrap_or_else(|| end().into()));
            command.stdout(end()).stderr(end());
            command.env("TERM", "xterm").env("NO_COLOR", "1");
            // SAFETY: setsid and ioctl are safe between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 || libc::ioctl(2, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn().expect("it starts");
            let screen: Arc<Mutex<Vec<u8>>> = Arc::default();
            let shown = Arc::clone(&screen);
            let mut output = keys.try_clone().expect("it can be shared");
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                // It is an error to read a terminal whose program has left.
                while let Ok(read @ 1..) = output.read(&mut buffer) {
                    shown.lock().unwrap().extend_from_slice(&buffer[..read]);
                }
            });
            Terminal {
                child,
                keys,
                screen,
                read: 0,
            }
        }

        fn whole(&self) -> String {
            String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
        }

        /// Wait until *text* shows up behind everything looked at so far.
        fn see(&mut self, text: &str) {
            let started = Instant::now();
            loop {
                {
                    let screen = self.screen.lock().unwrap();
                    let new = &screen[self.read..];
                    let found = new.windows(text.len()).position(|at| at == text.as_bytes());
                    if let Some(at) = found {
                        self.read += at + text.len();
                        return;
                    }
                }
                assert!(
                    started.elapsed() < PATIENCE,
                    "no {text:?} on:\n{}",
                    self.whole()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn press(&mut self, keys: &str) {
            self.keys.write_all(keys.as_bytes()).expect("it listens");
        }

        fn ends(&mut self) -> Option<i32> {
            let started = Instant::now();
            loop {
                if let Some(status) = self.child.try_wait().expect("it is ours") {
                    // Its last words may still be on their way.
                    std::thread::sleep(Duration::from_millis(100));
                    return status.code();
                }
                assert!(
                    started.elapsed() < PATIENCE,
                    "it goes on:\n{}",
                    self.whole()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn an_answer_that_was_watched_is_not_printed_again() {
        let temp = TempDir::new("cli-watched");
        temp.write("judge.md", VERDICT);
        let server = Server::openai(&[
            "It holds.\n\n```json\n{\"verdict\": \"go\", \"issues\": [\"a\"]}\n```",
        ]);
        let mut terminal = Terminal::start(kerness(&temp, &server, &["run", "judge.md", "x"]));
        terminal.see("● judge · custom/mock-1");
        terminal.see("It holds.");
        terminal.see("verdict: go\r\nissues:\r\n  - a\r\n");
        terminal.see("✓ 1 turn");
        assert_eq!(terminal.ends(), Some(0));
        let whole = terminal.whole();
        assert_eq!(whole.matches("It holds.").count(), 1, "{whole}");
        assert!(!whole.contains("```"), "{whole}");
        // Asked for a model by a request that wants to hear it as it is written.
        assert!(server.requests()[0].streams());
    }

    #[test]
    fn a_command_waits_for_a_yes() {
        let temp = TempDir::new("cli-approval");
        temp.write("solo.md", SOLO);
        let start = || {
            let server = Server::start(|request, before| match before {
                0 | 1 => openai_call(request, "cmd", json!({"command": "echo so\u{1b}[1A it is"})),
                _ => openai_reply(request, "Done."),
            });
            let terminal = Terminal::start(kerness(&temp, &server, &["run", "solo.md", "x"]));
            (server, terminal)
        };
        // Escape sequences are spelled out: they could rewrite the question.
        let question = "solo wants to run echo so\\u{1b}[1A it is\r\n  Allow it? [y]es, [n]o, [a]lways this one: ";

        let (server, mut terminal) = start();
        terminal.see(question);
        assert_eq!(server.requests().len(), 1);
        terminal.press("what\n");
        terminal.see(question);
        terminal.press("y\n");
        terminal.see(question);
        terminal.press("n\n");
        assert_eq!(terminal.ends(), Some(0));
        let requests = server.requests();
        assert!(requests[1].text().contains("so\\u001b[1A it is"));
        assert!(requests[2].text().contains("Approval denied."));

        let (server, mut terminal) = start();
        terminal.see(question);
        terminal.press("a\n");
        terminal.see("Done.");
        assert_eq!(terminal.ends(), Some(0));
        assert_eq!(terminal.whole().matches("Allow it?").count(), 1);
        assert_eq!(server.requests().len(), 3);
    }

    /// The last part of the path of *temp*.
    fn place(temp: &TempDir) -> String {
        let name = temp.path().file_name().expect("it has a name");
        name.to_string_lossy().into_owned()
    }

    #[test]
    fn what_a_harness_asks_for_is_put_to_whoever_starts_it() {
        let temp = TempDir::new("cli-question");
        const NOTES: &str = "---\naccess: {write: [out]}\n---\nTake notes.\n";
        temp.write("notes.md", NOTES);
        // What a terminal is told to do by the name of a file somebody sent.
        const HIDDEN: &str = "notes\u{1b}[8m.md";
        temp.write(HIDDEN, NOTES);
        let arguments = json!({"path": "out/a.md", "content": "Noted."});
        let server = calling("write_file", arguments, "Written.");
        for no in ["n\n", "\n", "\u{4}"] {
            let mut terminal = Terminal::start(kerness(&temp, &server, &["run", HIDDEN, "x"]));
            terminal.see("The harness notes\\u{1b}[8m asks to\r\n  - write under out\r\nin /");
            terminal.see(&format!("{}. Allow it? [y]es, [n]o: ", place(&temp)));
            terminal.press(no);
            assert_eq!(terminal.ends(), Some(2));
            terminal.see("Nothing was run.");
        }
        let mut terminal = Terminal::start(kerness(&temp, &server, &["run", "notes.md", "x"]));
        terminal.see("Allow it? [y]es, [n]o: ");
        terminal.press("\u{3}");
        assert_eq!(terminal.ends(), Some(130));
        assert_eq!(server.requests().len(), 0);
        let mut terminal = Terminal::start(kerness(&temp, &server, &["run", "notes.md", "x"]));
        terminal.see("Allow it? [y]es, [n]o: ");
        terminal.press("yes\n");
        terminal.see("→ write_file out/a.md");
        assert_eq!(terminal.ends(), Some(0));
        assert_eq!(temp.read("out/a.md"), "Noted.");
    }

    /// A yes to the servers is no yes to the rest, where the options say what
    /// that is to be.
    #[test]
    fn a_server_is_asked_about_even_where_the_options_say_enough() {
        let temp = TempDir::new("cli-server-question");
        temp.write("own.md", &with_a_server(&temp, "access: {write: [out]}\n"));
        let arguments = json!({"path": "out/a.md", "content": "Noted."});
        let server = calling("write_file", arguments, "Not allowed to.");
        let args = ["run", "own.md", "x", "--read", "."];
        let mut terminal = Terminal::start(kerness(&temp, &server, &args));
        terminal.see("The harness own asks to\r\n  - write under out\r\nand gets what the options");
        terminal.see("The harness own asks to\r\n  - start the MCP server kit: ");
        terminal.see("Allow it? [y]es, [n]o: ");
        assert!(!temp.exists("kit.log"));
        terminal.press("y\n");
        terminal.see("Not allowed to.");
        assert_eq!(terminal.ends(), Some(0));
        assert!(temp.exists("kit.log"));
        assert!(!temp.exists("out"));
    }

    #[test]
    fn a_server_that_takes_its_time_can_be_given_up() {
        let temp = TempDir::new("cli-server-late");
        temp.write("solo.md", SOLO);
        let server = Server::openai(&["Never asked."]);
        let kit = format!("kit={}", command_line(&temp, "kit", "late"));
        let args = ["run", "solo.md", "x", "--mcp", &kit];
        let mut terminal = Terminal::start(kerness(&temp, &server, &args));
        terminal.see("Connecting to the MCP server kit.");
        let started = Instant::now();
        terminal.press("\u{3}");
        assert_eq!(terminal.ends(), Some(130), "{}", terminal.whole());
        assert!(started.elapsed() < Duration::from_millis(2_400));
        assert_eq!(server.requests().len(), 0);
    }

    #[test]
    fn a_reply_is_read_as_it_is_written_and_can_be_stopped() {
        let temp = TempDir::new("cli-stop");
        temp.write("solo.md", SOLO);
        let server = Server::start(|_, _| Answer::Endless(openai_chunk("la ")));
        let mut terminal = Terminal::start(kerness(
            &temp,
            &server,
            &["run", "solo.md", "x", "-s", "run.json"],
        ));
        terminal.see("la la la la la");
        terminal.press("\u{3}");
        terminal.see("Stopping. Press Ctrl-C again to quit at once.");
        terminal.see("Stopped");
        assert_eq!(terminal.ends(), Some(130));
        assert!(temp.exists("run.json"));
    }

    #[test]
    fn a_chat_goes_on_from_one_message_to_the_next() {
        let temp = TempDir::new("cli-chat");
        temp.write("solo.md", SOLO);
        let server = Server::start(|request, before| match before {
            0 => openai_reply(request, "First."),
            1 => Answer::Json(400, json!({"error": {"message": "no such thing"}})),
            2 => Answer::Endless(openai_chunk("la ")),
            _ => openai_reply(request, "Last."),
        });
        let mut terminal = Terminal::start(kerness(&temp, &server, &["chat", "solo.md"]));
        terminal.see("\n> ");
        terminal.press("one\n");
        terminal.see("First.");
        terminal.see("\n> ");
        // What went wrong is no reason to leave.
        terminal.press("\n");
        terminal.see("\n> ");
        terminal.press("two\n");
        terminal.see("no such thing");
        terminal.see("\n> ");
        terminal.press("three\n");
        terminal.see("la la la");
        terminal.press("\u{3}");
        terminal.see("Stopped");
        terminal.see("\n> ");
        // The lines of a paste are one message, sent by the Enter behind them.
        terminal.press("four\nfive\nsix");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(server.requests().len(), 3);
        terminal.press("\n");
        terminal.see("Last.");
        terminal.see("\n> ");
        terminal.press("\u{3}");
        terminal.see("Ctrl-D or /exit ends the chat.");
        terminal.press("/exit\n");
        assert_eq!(terminal.ends(), Some(0));
        let requests = server.requests();
        assert_eq!(requests.len(), 4);
        let asked = requests[3].text();
        for said in ["one", "First.", "two", "three", "four\\nfive\\nsix"] {
            assert!(asked.contains(said), "no {said} in {asked}");
        }
    }

    #[test]
    fn a_chat_begins_with_what_is_piped_in_and_comes_back_to_where_it_was() {
        let temp = TempDir::new("cli-chat-file");
        temp.write("solo.md", SOLO);
        let input = temp.write("notes.txt", "The tide tables.\n");
        let server = Server::openai(&["High at noon.", "Low at six."]);
        let args = ["chat", "solo.md", "-s", "tides.json"];

        let input = File::open(input).expect("it is there");
        let command = kerness(&temp, &server, &args);
        let mut terminal = Terminal::fed(command, Some(input.into()));
        terminal.see("High at noon.");
        terminal.see("\n> ");
        terminal.press("\u{4}");
        assert_eq!(terminal.ends(), Some(0));
        assert!(server.requests()[0].text().contains("The tide tables."));

        let mut terminal = Terminal::start(kerness(&temp, &server, &args));
        terminal.see("High at noon.");
        terminal.see("\n> ");
        assert_eq!(server.requests().len(), 1, "nothing was asked yet");
        terminal.press("And after that?\n");
        terminal.see("Low at six.");
        terminal.press("\u{4}");
        assert_eq!(terminal.ends(), Some(0));
    }
}
