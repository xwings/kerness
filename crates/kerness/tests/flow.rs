//! Sessions nobody directs: one agent alone, a pipeline, and a group that works
//! at the same time.
//!
//! What they share is that no model is paid to say whose turn it is. The
//! scheduler's own tests cover the order of the turns; these cover what reaches
//! the agents, what the caller gets back, and what survives a restart.

mod common;

use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use common::{config, RecordingChannel, ScriptedProvider, TempDir};
use kerness::access::AccessPolicy;
use kerness::agent::Agent;
use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
use kerness::session::{Session, SessionConfig};
use kerness::tooling::ToolSpec;

const ALONE: &str = "---\nname: haiku\ntools: []\n---\n\nWrite one haiku about {topic}.\n";

const PIPELINE: &str = "---
name: ship
loop:
  phases:
    - name: plan
      agents: [Planner]
      instruction: Say what has to change.
    - name: build
      agents: [Maker, Checker]
      rounds: 3
      advance_on: APPROVED
      instruction: Make it, then check it.
tools: []
result:
  ok: bool
---

# House rules

Small steps.
";

fn session(temp: &TempDir, harness: &str, provider: Arc<dyn Provider>) -> Session {
    let path = temp.write("harness.md", harness);
    let settings = SessionConfig {
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "the sea", provider)
    };
    Session::new(settings).expect("the harness loads")
}

fn seat(session: &mut Session, names: &[&str]) {
    for name in names {
        session.add_agent(Agent::new(*name)).expect("add agent");
    }
}

/// The smallest thing worth running: one file, one topic, one call. It used to
/// take two agents and four calls, because somebody had to be asked who speaks.
#[test]
fn a_harness_that_asks_for_nobody_in_particular_is_one_agent_and_one_call() {
    let temp = TempDir::new("alone");
    let provider = ScriptedProvider::new()
        .fallback(&["Grey waves, grey harbour."])
        .shared();
    let mut session = session(&temp, ALONE, provider.clone());

    let result = session.run().expect("nothing is missing");

    assert_eq!(provider.purposes(), ["turn from haiku"]);
    let call = provider.last_call_for("turn").unwrap();
    // The file is what it works from, and it knows what about.
    assert!(call.system().contains("Write one haiku about the sea."));
    assert_eq!(call.last(), json!({"role": "user", "content": "the sea"}));
    assert_eq!(result.final_summary, "Grey waves, grey harbour.");
    assert_eq!(result.end_reason, "rounds_complete");
    assert_eq!((result.turns_completed, result.rounds_run), (1, 1));
}

/// A harness that needs more than one agent, or somebody to lead them, does not
/// quietly become a different session because the caller forgot to seat them.
#[test]
fn an_empty_session_is_not_filled_where_the_harness_asks_for_a_cast() {
    let temp = TempDir::new("cast");
    let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
    for contract in [
        "agents: {participants: {min: 2}}",
        "agents: {orchestrator: true}",
    ] {
        let text = format!("---\nname: cast\n{contract}\n---\nTalk.\n");
        let error = session(&temp, &text, provider.clone())
            .run()
            .expect_err("nobody was seated");
        assert!(
            error.to_string().contains("No participant agents added"),
            "{error}"
        );
    }
    let mut leaderless = session(
        &temp,
        "---\nname: cast\nagents: {orchestrator: true}\n---\nTalk.\n",
        provider.clone(),
    );
    seat(&mut leaderless, &["Ann"]);
    let error = leaderless.run().expect_err("it says it needs one");
    assert!(error.to_string().contains("requires an orchestrator"));
    assert_eq!(provider.call_count(), 0);
}

#[test]
fn a_pipeline_pays_for_the_work_and_not_for_the_routing() {
    let temp = TempDir::new("pipeline");
    let approved = "It holds.\nAPPROVED";
    let provider = ScriptedProvider::new()
        .on("turn from Planner", &["Change the port."])
        .on("turn from Maker", &["Changed it.", "Changed it properly."])
        .on("turn from Checker", &["Wrong file.", approved])
        .on("final summary", &["```json\n{\"ok\": true}\n```"])
        .shared();
    let mut session = session(&temp, PIPELINE, provider.clone());
    seat(&mut session, &["Planner", "Maker", "Checker"]);

    let result = session.run().expect("a scripted run cannot fail");

    assert_eq!(
        provider.purposes(),
        [
            "turn from Planner",
            "turn from Maker",
            "turn from Checker",
            "turn from Maker",
            "turn from Checker",
            "final summary",
        ]
    );
    assert_eq!(result.final_summary, "It holds.");
    assert_eq!(result.fields["ok"], json!(true));
    assert_eq!(result.end_reason, "phases_complete");

    let calls = provider.calls();
    let planner = calls[0].system();
    // Everyone reads the file, and knows who comes after them.
    assert!(planner.contains("Small steps."), "{planner}");
    assert!(
        planner.contains("1. plan: Planner\n2. build: Maker, Checker (up to 3 rounds)"),
        "{planner}"
    );
    assert!(calls[1].text().contains("[Planner] Change the port."));
    // The checker reports, as itself, with everything said in front of it.
    assert_eq!(calls[5].system(), calls[4].system());
    assert!(calls[5].text().contains("The work is finished."));
}

/// Answers only once everybody it waits for is asking, which nobody would be if
/// the calls were made one after another.
struct Meeting {
    base: ProviderBase,
    door: Barrier,
    asked: Mutex<Vec<String>>,
}

impl Provider for Meeting {
    fn name(&self) -> &str {
        "meeting"
    }
    fn base(&self) -> &ProviderBase {
        &self.base
    }
    fn chat(
        &self,
        model: &str,
        messages: &[Value],
        _tools: Option<&[ToolSpec]>,
        _effort: ReasoningEffort,
    ) -> kerness::Result<ProviderResponse> {
        self.asked
            .lock()
            .unwrap()
            .push(Value::from(messages.to_vec()).to_string());
        self.door.wait();
        Ok(ProviderResponse::text(format!("SECRET of {model}")))
    }
}

/// "Give your own opinion, do not look at the others'" was only ever a request:
/// each participant had the ones before it in its context. An opinion is
/// independent when there is nothing there to see.
#[test]
fn a_parallel_phase_is_blind_and_runs_all_its_agents_at_once() {
    let temp = TempDir::new("blind");
    let meeting = Arc::new(Meeting {
        base: ProviderBase::new(0, 0.0, None),
        door: Barrier::new(3),
        asked: Mutex::new(Vec::new()),
    });
    let harness = "---\nname: panel\nloop:\n  phases:\n    - {name: think, parallel: true, \
                   rounds: 2}\ntools: []\n---\nJudge.\n";
    let mut session = session(&temp, harness, meeting.clone());
    for name in ["Ann", "Ben", "Cid"] {
        session
            .add_agent(Agent::new(name).with_model(name))
            .unwrap();
    }

    // The barrier would hold a sequential run for ever, so it gets a deadline.
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(session.run()).ok());
    let result = finished
        .recv_timeout(Duration::from_secs(20))
        .expect("all three have to be asked before any of them answers")
        .expect("a scripted run cannot fail");

    let asked = meeting.asked.lock().unwrap();
    assert_eq!(asked.len(), 6);
    for request in &asked[..3] {
        assert!(!request.contains("SECRET"), "{request}");
    }
    // Once the round is over they have heard each other.
    for request in &asked[3..] {
        assert_eq!(request.matches("SECRET of").count(), 3, "{request}");
    }
    assert!(result.final_summary.contains("## Ben\n\nSECRET of Ben"));
}

/// The caller asks for a wider run than the harness allows a provider.
#[test]
fn a_phase_says_how_many_may_work_at_the_same_time() {
    let temp = TempDir::new("width");
    let meeting = Arc::new(Meeting {
        base: ProviderBase::new(0, 0.0, None),
        door: Barrier::new(1),
        asked: Mutex::new(Vec::new()),
    });
    let harness = "---\nname: panel\nloop:\n  phases: [{name: think, parallel: 1}]\ntools: \
                   []\n---\nJudge.\n";
    let mut session = session(&temp, harness, meeting.clone());
    seat(&mut session, &["Ann", "Ben"]);
    session.run().expect("a scripted run cannot fail");
    // One at a time is still no reason to show the second what the first said.
    let asked = meeting.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert!(!asked[1].contains("SECRET"), "{}", asked[1]);
}

#[test]
fn a_phase_that_calls_on_nobody_present_is_refused_before_anything_is_paid() {
    let temp = TempDir::new("absent");
    let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
    let mut session = session(&temp, PIPELINE, provider.clone());
    seat(&mut session, &["Planner", "Maker"]);
    let error = session.run().expect_err("nobody checks").to_string();
    assert!(
        error.contains("phase 'build' calls on Checker, and no participant has that name"),
        "{error}"
    );
    assert!(error.contains("seated: Planner, Maker"), "{error}");
    assert_eq!(provider.call_count(), 0);
}

/// Running the same script again must not do the work again, nor lose what it
/// came to: there is no orchestrator to ask for another summary.
#[test]
fn a_finished_run_answers_from_its_session_file() {
    let temp = TempDir::new("again");
    let provider = ScriptedProvider::new()
        .fallback(&["Grey waves, grey harbour."])
        .shared();
    let path = temp.write("harness.md", ALONE);
    let run = || {
        let settings = SessionConfig {
            model: Some("m".to_string()),
            channel: Some(RecordingChannel::new()),
            session_file: Some("run.json".to_string()),
            access_policy: Some(AccessPolicy {
                workspace: Some(temp.path().display().to_string()),
                ..AccessPolicy::new()
            }),
            ..config(&path.to_string_lossy(), "the sea", provider.clone())
        };
        Session::new(settings).unwrap().run().unwrap()
    };
    let first = run();
    let second = run();
    assert_eq!(second.final_summary, first.final_summary);
    assert_eq!(second.end_reason, first.end_reason);
    assert_eq!(provider.call_count(), 1);
}
