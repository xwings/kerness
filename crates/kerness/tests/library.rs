//! The harnesses that come built in, and those under `examples/`, each run the
//! way somebody first meets it: with a task, and with nobody added.
//!
//! What the scheduler does with phases is covered where the scheduler is. These
//! hold the files to what they are for: that every one of them starts, that a
//! first opinion is one's own, and that who may not change a file cannot.

mod common;

use std::sync::Arc;

use common::{config, refusal, RecordingChannel, ScriptedProvider, TempDir};
use kerness::access::AccessPolicy;
use kerness::gameplan::{list_builtin_gameplans, load_gameplan};
use kerness::provider::Provider;
use kerness::session::{Session, SessionConfig, SessionResult};
use kerness::toolschema::ToolDialect;
use kerness::{McpAddress, McpServer};

/// The harness *name* as `kerness run` would start it in *temp*.
fn settings(temp: &TempDir, name: &str, provider: Arc<dyn Provider>) -> SessionConfig {
    let mut policy = AccessPolicy::new();
    policy.workspace = Some(temp.path().display().to_string());
    policy.allowed_commands = vec!["true".to_string()];
    SessionConfig {
        model: Some("m".to_string()),
        access_policy: Some(policy),
        trust_harness: true,
        channel: Some(RecordingChannel::new()),
        ..config(name, "Should we?", provider)
    }
}

/// What it came to, and the session it came to that in.
fn run(temp: &TempDir, name: &str, provider: Arc<dyn Provider>) -> (SessionResult, Session) {
    let mut session = Session::new(settings(temp, name, provider)).expect(name);
    (session.run().expect(name), session)
}

/// Enumerated, so that a harness added later is held to it as well. The first
/// three needed a cast that only code could bring, and that is no harness
/// anybody can run.
#[test]
fn every_harness_runs_with_nothing_but_a_task() {
    let temp = TempDir::new("library");
    let mut asking = Vec::new();
    for name in list_builtin_gameplans() {
        let provider = ScriptedProvider::new()
            .on("orchestrator", &["END_SESSION"])
            .fallback(&["Said."])
            .shared();
        let (result, session) = run(&temp, &name, provider.clone());
        assert_eq!(result.final_summary, "Said.", "{name}");

        let purposes = provider.purposes();
        for agent in session.agents() {
            let its = if agent.is_orchestrator() {
                "final summary".to_string()
            } else {
                format!("turn from {}", agent.name)
            };
            let took_part = purposes.contains(&its);
            assert!(took_part, "{name} has no use for {}", agent.name);
        }
        let gameplan = load_gameplan(&name).expect(&name);
        if !gameplan.harness.requests().is_empty() {
            asking.push(name);
        }
    }
    // Whatever else begins to ask for more than reading the workspace is a
    // change to decide on, not one to notice later.
    assert_eq!(asking, ["build"]);
    assert_eq!(temp.entries(), [""; 0], "and nothing is left behind");
}

/// The examples are what people copy. Each of them starts, has a use for
/// everybody in it, and says what comes out.
#[test]
fn every_example_harness_runs_with_nothing_but_a_task() {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");
    let files = std::fs::read_dir(directory).expect("the examples");
    let mut harnesses: Vec<String> = files
        .map(|file| file.expect("a file").path().display().to_string())
        .filter(|path| path.ends_with(".md") && !path.ends_with("README.md"))
        .collect();
    harnesses.sort();
    assert!(harnesses.len() >= 5, "{harnesses:?}");
    for path in harnesses {
        let temp = TempDir::new("library-example");
        let provider = ScriptedProvider::new().fallback(&["Said."]).shared();
        let mut session = Session::new(settings(&temp, &path, provider.clone())).expect(&path);
        let gameplan = load_gameplan(&path).expect(&path);
        for server in &gameplan.harness.mcp {
            // What they start is not on this machine. This is a server too.
            let ours = [
                env!("CARGO_BIN_EXE_kerness"),
                "mcp",
                "solo",
                "-m",
                "ollama/m",
            ];
            let ours = McpAddress::Command(ours.map(str::to_string).to_vec());
            session
                .add_mcp_server(McpServer::at(&server.name, ours))
                .expect(&path);
        }
        let result = session.run().expect(&path);
        assert_eq!(result.final_summary, "Said.", "{path}");
        for agent in session.agents() {
            let its = format!("turn from {}", agent.name);
            assert!(provider.purposes().contains(&its), "{path}: {}", agent.name);
        }
        assert!(!gameplan.harness.description.is_empty(), "{path}");
        assert!(!gameplan.harness.result.is_empty(), "{path}");
    }
}

/// Replies that say whose they are and how many came before.
fn numbered(names: &[&str]) -> ScriptedProvider {
    names.iter().fold(ScriptedProvider::new(), |all, name| {
        let said: Vec<String> = (1..=8).map(|n| format!("<{name} {n}>")).collect();
        let said: Vec<&str> = said.iter().map(String::as_str).collect();
        all.on(&format!("turn from {name}"), &said)
    })
}

/// An opening that has heard the one before it is a reaction. The three that
/// begin with `think` called it blind for as long as somebody had to be called
/// on after somebody else.
#[test]
fn a_first_opinion_and_a_last_one_are_formed_alone() {
    for name in ["debate", "discussion", "research"] {
        let temp = TempDir::new("library-blind");
        let team = load_gameplan(name).expect(name).harness.team;
        let names: Vec<&str> = team
            .iter()
            .filter(|member| member.role.as_deref() != Some("orchestrator"))
            .map(|member| member.name.as_str())
            .collect();
        let provider = numbered(&names)
            .on("orchestrator", &["NEXT_PHASE"])
            .on("final summary", &["Done."])
            .shared();
        run(&temp, name, provider.clone());

        let calls = provider.calls();
        let of = |agent: &str| -> Vec<String> {
            let purpose = format!("turn from {agent}");
            let its = calls.iter().filter(|call| call.purpose == purpose);
            its.map(|call| call.text()).collect()
        };
        let last = of(names[0]).len();
        assert!(last > 1, "{name}");
        for agent in &names {
            let asked = of(agent);
            assert_eq!(
                asked.len(),
                last,
                "{name}: everybody has a say in every round"
            );
            for other in names.iter().filter(|other| *other != agent) {
                assert!(!asked[0].contains(&format!("<{other} 1>")), "{name}");
                // By then all of the others' earlier words have been heard.
                assert!(asked[last - 1].contains(&format!("<{other} {}>", last - 1)));
                assert!(!asked[last - 1].contains(&format!("<{other} {last}>")));
            }
        }
    }
}

/// Everybody argues in the same round, so there is nobody to route and nothing
/// to pay for it: twelve turns, a verdict and the look back at it.
#[test]
fn a_debate_costs_what_is_said_in_it() {
    let temp = TempDir::new("library-debate");
    let provider = numbered(&["proponent", "opponent"])
        .on(
            "final summary",
            &["Yes.\n\n```json\n{\"consensus\": true, \"summary\": \"Do it.\"}\n```"],
        )
        .shared();
    let (result, _) = run(&temp, "debate", provider.clone());
    assert_eq!(result.turns_completed, 12);
    assert_eq!(provider.call_count(), 14);
    assert_eq!(result.final_summary, "Yes.");
    assert_eq!(result.fields["consensus"], true);

    // The moderator knows who argued for what, and is not told to call on them.
    let closing = provider.last_call_for("final summary").expect("it closes");
    let system = closing.system();
    assert!(system.contains("- proponent: Make the strongest honest case for"));
    assert!(system.contains("There is nobody to call on"), "{system}");
    for routing in ["mention them with @", "NEXT_PHASE", "END_SESSION"] {
        assert!(!system.contains(routing), "{routing} in {system}");
    }
}

#[test]
fn a_review_ends_on_what_its_lead_made_of_the_findings() {
    let temp = TempDir::new("library-review");
    let verdict =
        "One holds.\n\n```json\n{\"verdict\": \"changes\", \"findings\": [\"a.rs:3\"]}\n```";
    let provider = numbered(&["correctness", "safety", "simplicity"])
        .on("turn from lead", &[verdict])
        .shared();
    let (result, _) = run(&temp, "review", provider.clone());

    let lead = provider
        .last_call_for("turn from lead")
        .expect("it decides");
    for finding in ["<correctness 1>", "<safety 1>", "<simplicity 1>"] {
        assert!(lead.text().contains(finding));
        // A finding that three have seen independently is worth three times one
        // that two of them have read.
        let reviewers = provider.calls();
        let mut reviewers = reviewers.iter().take(3);
        assert!(reviewers.all(|call| !call.text().contains(finding)));
    }
    assert_eq!(provider.call_count(), 4);
    assert_eq!(result.final_summary, "One holds.");
    assert_eq!(result.fields["verdict"], "changes");
    assert_eq!(result.fields["findings"][0], "a.rs:3");
}

/// Who plans and who checks is asked to change nothing, and could not if it
/// wanted to.
#[test]
fn only_the_builder_can_change_a_file() {
    let temp = TempDir::new("library-build");
    let provider = ScriptedProvider::new()
        .speaking(ToolDialect::Openai)
        .on("turn from checker", &["It breaks.", "It holds.\nAPPROVED"])
        .fallback(&["Said."])
        .shared();
    run(&temp, "build", provider.clone());

    assert_eq!(
        provider.purposes(),
        [
            "turn from planner",
            "turn from builder",
            "turn from checker",
            "turn from builder",
            "turn from checker",
            // It reports, and is then asked for the result it left out.
            "turn from builder",
            "final summary",
            "final summary",
        ]
    );
    for call in provider.calls().iter() {
        let writes = call.tools.iter().any(|tool| tool == "write_file");
        let edits = call.tools.iter().any(|tool| tool == "edit_file");
        let runs = call.tools.iter().any(|tool| tool == "cmd");
        match call.purpose.as_str() {
            "turn from planner" => assert_eq!((writes, edits, runs), (false, false, false)),
            "turn from checker" => assert_eq!((writes, edits, runs), (false, false, true)),
            "turn from builder" => assert_eq!((writes, edits, runs), (true, true, true)),
            _ => {}
        }
    }

    // It asks for the directory it works in, and gets it from nobody but the
    // caller.
    let mut untrusted = settings(&temp, "build", provider);
    untrusted.trust_harness = false;
    untrusted.access_policy = None;
    let message = refusal(Session::new(untrusted));
    assert!(message.contains("write under ."), "{message}");
}
