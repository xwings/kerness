//! Watching a run while it writes.
//!
//! What a provider sends and how a call written as text is recognised are
//! tested where they happen. These cover what a caller of the session sees: whose
//! words they are, what is kept from them, and what is taken back.

mod common;

use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use common::server::{openai_chunk, Answer, Server};
use common::{config, fenced_tool_call, write_out, RecordingChannel, ScriptedProvider, TempDir};
use kerness::agent::Agent;
use kerness::error::{Error, Result};
use kerness::provider::{
    CustomConfig, CustomProvider, Provider, ProviderBase, ProviderResponse, ReasoningEffort,
};
use kerness::session::{Session, SessionConfig};
use kerness::stream;
use kerness::tooling::{Arguments, ToolSpec};
use kerness::{Delta, RunDelta, RunInput, RunOptions, RunOutcome, RunReason, StepOutcome};

type Heard = Arc<Mutex<Vec<RunDelta>>>;

const SOLO: &str = "---\nname: solo\n---\nAnswer.\n";

fn session(temp: &TempDir, harness: &str, provider: Arc<dyn Provider>) -> Session {
    let path = temp.write("harness.md", harness);
    Session::new(SessionConfig {
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "the tide", provider)
    })
    .expect("the harness loads")
}

/// Run to the end with somebody listening.
fn watched(session: Session) -> (RunOutcome, Vec<RunDelta>) {
    let heard: Heard = Arc::default();
    let kept = Arc::clone(&heard);
    let mut run = session
        .start(RunOptions {
            delta_sink: Some(Arc::new(move |delta: &RunDelta| {
                kept.lock().unwrap().push(delta.clone());
            })),
            ..RunOptions::default()
        })
        .expect("the run starts");
    let outcome = loop {
        match run.step(RunInput::Continue).expect("a step") {
            StepOutcome::Finished { outcome } => break outcome,
            StepOutcome::Waiting { reason } => panic!("nothing to wait for: {reason:?}"),
            StepOutcome::Progress => {}
        }
    };
    let heard = heard.lock().unwrap().clone();
    (outcome, heard)
}

/// What a listener who follows the rules has on screen for one purpose.
fn screen(heard: &[RunDelta], purpose: &str) -> String {
    let mut shown = String::new();
    for delta in heard.iter().filter(|delta| delta.purpose == purpose) {
        match &delta.delta {
            Delta::Text(text) | Delta::Reasoning(text) => shown.push_str(text),
            Delta::Discard => shown.clear(),
        }
    }
    shown
}

fn tide_tool() -> ToolSpec {
    ToolSpec::new(
        "tide",
        "When the tide is high.",
        json!({"type": "object", "properties": {}}),
        Arc::new(|_: &Arguments, _: &str| Ok("High at noon.".to_string())),
    )
}

#[test]
fn a_reply_is_heard_as_it_is_written_and_the_call_inside_it_is_not() {
    let temp = TempDir::new("live-text");
    let asking = format!("Let me look.\n{}", fenced_tool_call("tide", json!({})));
    let provider = ScriptedProvider::new()
        .on("tool followup", &["It turns at noon."])
        .fallback(&[&asking])
        .streaming()
        .shared();
    let mut session = session(&temp, SOLO, provider);
    session.add_tool_spec(tide_tool()).expect("add tool");

    let (outcome, heard) = watched(session);

    assert_eq!(outcome.reason, RunReason::Completed);
    // In pieces, and every piece says whose it is.
    assert!(heard.len() > 4, "{heard:?}");
    assert!(heard
        .iter()
        .all(|delta| (delta.actor.as_str(), delta.turn_id) == ("solo", 1)));
    assert_eq!(
        screen(&heard, "turn from solo"),
        "Let me look.\nIt turns at noon."
    );
}

/// A summary written to make room is not part of anybody's answer.
#[test]
fn what_is_written_for_the_run_itself_is_not_heard() {
    let temp = TempDir::new("live-compaction");
    let long = "The tide turns. ".repeat(200);
    let provider = ScriptedProvider::new()
        .on("compaction", &["They talked about the tide."])
        .fallback(&[&long])
        .streaming()
        .shared();
    let path = temp.write(
        "harness.md",
        "---\nname: pair\nloop: {max_rounds: 4}\n---\nTalk.\n",
    );
    let mut session = Session::new(SessionConfig {
        max_context_tokens: 3_000,
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "the tide", provider.clone())
    })
    .expect("the harness loads");
    session.add_agent(Agent::new("Ann")).expect("add");
    session.add_agent(Agent::new("Bo")).expect("add");

    let (_, heard) = watched(session);

    assert!(
        provider.purposes().iter().any(|p| p == "compaction"),
        "the run was meant to outgrow its context: {:?}",
        provider.purposes()
    );
    assert!(heard.iter().all(|delta| delta.purpose != "compaction"));
    assert!(!screen(&heard, "turn from Ann").contains("They talked"));
}

/// Two agents who only finish once both have started, so neither can be heard
/// after the other.
struct Together {
    base: ProviderBase,
    both: Barrier,
}

impl Provider for Together {
    fn name(&self) -> &str {
        "together"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn chat(
        &self,
        _: &str,
        messages: &[Value],
        _: Option<&[ToolSpec]>,
        _: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        let system = messages[0]["content"].as_str().unwrap_or_default();
        let name = if system.contains("Ann") && !system.contains("You are Bo") {
            "Ann"
        } else {
            "Bo"
        };
        let reply = format!("{name} says the tide is late.");
        let (first, rest) = reply.split_at(6);
        stream::emit(Delta::Text(first.to_string()));
        self.both.wait();
        write_out(rest);
        Ok(ProviderResponse::text(reply))
    }
}

#[test]
fn agents_who_write_at_the_same_time_are_told_apart() {
    let temp = TempDir::new("live-parallel");
    let provider = Arc::new(Together {
        base: ProviderBase::new(0, 0.0, None),
        both: Barrier::new(2),
    });
    let mut session = session(
        &temp,
        "---\nname: panel\nloop:\n  phases:\n    - {name: all, parallel: true}\n---\nSpeak.\n",
        provider,
    );
    session.add_agent(Agent::new("Ann")).expect("add");
    session.add_agent(Agent::new("Bo")).expect("add");

    let (outcome, heard) = watched(session);

    assert_eq!(outcome.reason, RunReason::Completed);
    for (turn, name) in [(1, "Ann"), (2, "Bo")] {
        assert_eq!(
            screen(&heard, &format!("turn from {name}")),
            format!("{name} says the tide is late.")
        );
        assert!(heard
            .iter()
            .filter(|delta| delta.actor == name)
            .all(|delta| delta.turn_id == turn));
    }
    // Neither waited for the other to be done before it could be heard.
    let first_of = |name: &str| heard.iter().position(|delta| delta.actor == name);
    let last_of = |name: &str| heard.iter().rposition(|delta| delta.actor == name);
    assert!(first_of("Ann") < last_of("Bo") && first_of("Bo") < last_of("Ann"));
}

/// Dies after the first half, for good.
struct Dying(ProviderBase);

impl Provider for Dying {
    fn name(&self) -> &str {
        "dying"
    }

    fn base(&self) -> &ProviderBase {
        &self.0
    }

    fn chat(
        &self,
        _: &str,
        _: &[Value],
        _: Option<&[ToolSpec]>,
        _: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        write_out("The tide is ");
        Err(Error::provider("the line went dead"))
    }
}

#[test]
fn half_a_reply_is_taken_back_when_the_rest_never_comes() {
    let temp = TempDir::new("live-dying");
    let provider = Arc::new(Dying(ProviderBase::new(0, 0.0, None)));

    let (outcome, heard) = watched(session(&temp, SOLO, provider));

    assert_eq!(outcome.reason, RunReason::Failed);
    assert!(heard.len() > 1, "something was shown first: {heard:?}");
    assert_eq!(heard.last().map(|last| &last.delta), Some(&Delta::Discard));
    assert_eq!(screen(&heard, "turn from solo"), "");
}

/// Notes whether anybody was listening when it was asked.
struct Curious {
    base: ProviderBase,
    listened: Mutex<Vec<bool>>,
}

impl Provider for Curious {
    fn name(&self) -> &str {
        "curious"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn chat(
        &self,
        _: &str,
        _: &[Value],
        _: Option<&[ToolSpec]>,
        _: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        self.listened.lock().unwrap().push(stream::listening());
        std::thread::sleep(Duration::from_millis(1));
        Ok(ProviderResponse::text("Yes."))
    }
}

/// Streaming holds a connection open to say what nobody hears.
#[test]
fn a_run_nobody_watches_asks_no_provider_to_stream() {
    let temp = TempDir::new("live-nobody");
    let provider = Arc::new(Curious {
        base: ProviderBase::new(0, 0.0, None),
        listened: Mutex::default(),
    });
    session(&temp, SOLO, provider.clone())
        .run()
        .expect("the run");
    let (_, heard) = watched(session(&temp, SOLO, provider.clone()));

    assert_eq!(*provider.listened.lock().unwrap(), [false, true]);
    // A provider that cannot stream says nothing, and the turn is still there
    // in the events and the outcome.
    assert!(heard.is_empty());
}

/// Somebody who has read enough should not have to pay for the rest, or wait
/// for it. The service in this test would go on for ever.
#[test]
fn cancelling_gives_up_a_reply_in_the_middle_and_does_not_ask_again() {
    let temp = TempDir::new("live-cancel");
    let server = Server::start(|_, _| Answer::Endless(openai_chunk("and so on, ")));
    let provider = Arc::new(CustomProvider::new(CustomConfig {
        url: server.url("/v1"),
        ..CustomConfig::default()
    }));
    let heard: Heard = Arc::default();
    let kept = Arc::clone(&heard);
    let control: Arc<Mutex<Option<kerness::RunControl>>> = Arc::default();
    let handle = Arc::clone(&control);
    let mut run = session(&temp, SOLO, provider)
        .start(RunOptions {
            delta_sink: Some(Arc::new(move |delta: &RunDelta| {
                kept.lock().unwrap().push(delta.clone());
                handle.lock().unwrap().as_ref().expect("a run").cancel();
            })),
            ..RunOptions::default()
        })
        .expect("the run starts");
    *control.lock().unwrap() = Some(run.control());

    let outcome = loop {
        if let StepOutcome::Finished { outcome } = run.step(RunInput::Continue).expect("a step") {
            break outcome;
        }
    };

    assert_eq!(outcome.reason, RunReason::Cancelled);
    assert_eq!(server.requests().len(), 1);
    assert!(
        server.was_hung_up_on(),
        "or the model goes on, and so does the bill"
    );
    let heard = heard.lock().unwrap();
    assert_eq!(heard.last().map(|last| &last.delta), Some(&Delta::Discard));
    // What was paid for is not made up: nobody said how much it was.
    assert_eq!(outcome.usage.totals.failed_operations, 1);
    assert_eq!(outcome.usage.totals.usage.total_tokens, None);
}

#[test]
fn a_delta_reads_as_one_flat_object() {
    let delta = RunDelta {
        turn_id: 3,
        actor: "Ann".into(),
        purpose: "turn from Ann".into(),
        delta: Delta::Text("Hi".into()),
    };
    let value = serde_json::to_value(&delta).expect("serializes");
    assert_eq!(
        value,
        json!({"turn_id": 3, "actor": "Ann", "purpose": "turn from Ann", "kind": "text", "text": "Hi"})
    );
    assert_eq!(serde_json::from_value::<RunDelta>(value).unwrap(), delta);
    let taken_back = RunDelta {
        delta: Delta::Discard,
        ..delta
    };
    let value = serde_json::to_value(&taken_back).expect("serializes");
    assert_eq!(value["kind"], json!("discard"));
    assert_eq!(
        serde_json::from_value::<RunDelta>(value).unwrap(),
        taken_back
    );
}
