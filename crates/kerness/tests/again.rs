//! Runs that are taken up again: after they stopped short, after they were done,
//! and under a setup that is not the one they were saved with.
//!
//! What every one of these is about is work already paid for. It must not be
//! lost, and it must not be done a second time.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use common::{
    config, confine, fenced_tool_call, refusal, tool_call_reply, RecordingChannel, TempDir,
};
use kerness::agent::Agent;
use kerness::error::{Error, Result};
use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
use kerness::session::{Session, SessionConfig};
use kerness::tooling::{Arguments, ToolSpec};
use kerness::toolschema::ToolDialect;
use kerness::usage::{BudgetExceeded, RunBudget};
use kerness::{
    RunControl, RunInput, RunMode, RunOptions, RunOutcome, RunReason, SessionRun, StepOutcome,
    WaitReason,
};

const SOLO: &str = "---\nname: solo\n---\nDo what is asked.\n";

type Answer = dyn Fn(&str, usize) -> Result<ProviderResponse> + Send + Sync;

/// A service that does what its script says, failures included.
struct Service {
    base: ProviderBase,
    dialect: ToolDialect,
    answer: Box<Answer>,
    /// Who was asked, and with what.
    asked: Mutex<Vec<(String, Vec<Value>)>>,
}

impl Service {
    /// Answers the *n*th request, counted from zero, for the purpose it has.
    fn new(
        answer: impl Fn(&str, usize) -> Result<ProviderResponse> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Service {
            base: ProviderBase::new(0, 0.0, None),
            dialect: ToolDialect::Openai,
            answer: Box::new(answer),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<Vec<Value>> {
        let asked = self.asked.lock().unwrap();
        asked.iter().map(|(_, messages)| messages.clone()).collect()
    }

    fn purposes(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        asked.iter().map(|(purpose, _)| purpose.clone()).collect()
    }
}

impl Provider for Service {
    fn name(&self) -> &str {
        "service"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn tool_dialect(&self) -> ToolDialect {
        self.dialect
    }

    fn chat(
        &self,
        _: &str,
        _: &[Value],
        _: Option<&[ToolSpec]>,
        _: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        unreachable!("every request of a session has a purpose")
    }

    fn chat_with_retries(
        &self,
        _: &str,
        messages: &[Value],
        purpose: &str,
        _: Option<&[ToolSpec]>,
        _: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        let turn = {
            let mut asked = self.asked.lock().unwrap();
            asked.push((purpose.to_string(), messages.to_vec()));
            asked.len() - 1
        };
        (self.answer)(purpose, turn)
    }
}

fn says(text: &str) -> Result<ProviderResponse> {
    Ok(ProviderResponse::text(text))
}

fn down() -> Error {
    Error::http(503, "https://service.test/chat", "down for maintenance")
}

/// The words of a request that are not its system prompt.
fn words(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message["role"] != "system")
        .map(|message| message["content"].as_str().unwrap_or("(call)").to_string())
        .collect()
}

/// A session of whoever *harness* seats, saved to `run.json`.
fn settings(temp: &TempDir, harness: &str, provider: Arc<dyn Provider>) -> SessionConfig {
    let path = temp.write("harness.md", harness);
    let mut settings = SessionConfig {
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "Look at the tide.", provider)
    };
    confine(&mut settings, temp);
    settings.memory = String::new();
    settings.session_file = Some(temp.str_join("run.json"));
    settings
}

/// A `tide` tool, and how often it was used.
fn tide() -> (ToolSpec, Arc<AtomicUsize>) {
    let used = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&used);
    let spec = ToolSpec::new(
        "tide",
        "When the tide is high.",
        json!({"type": "object", "properties": {"port": {"type": "string"}}}),
        Arc::new(move |_: &Arguments, _: &str| {
            counting.fetch_add(1, Ordering::SeqCst);
            Ok("High at noon.".to_string())
        }),
    );
    (spec, used)
}

fn with_tide(settings: SessionConfig) -> (Session, Arc<AtomicUsize>) {
    let (spec, used) = tide();
    let mut session = Session::new(settings).expect("the harness loads");
    session.add_tool_spec(spec).expect("add tool");
    (session, used)
}

fn to_the_end(run: &mut SessionRun) -> RunOutcome {
    for _ in 0..200 {
        match run.step(RunInput::Continue).expect("step") {
            StepOutcome::Finished { outcome } => return outcome,
            StepOutcome::Progress => {}
            StepOutcome::Waiting { reason } => panic!("nobody is there to answer {reason:?}"),
        }
    }
    panic!("the run never ended");
}

/// What the agents said, in order.
fn said(outcome: &RunOutcome) -> Vec<(String, String)> {
    let history = outcome.result.history.iter();
    history
        .filter(|message| message.msg_type != "system")
        .map(|message| (message.sender.clone(), message.content.clone()))
        .collect()
}

fn pairs(said: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = said
        .iter()
        .map(|(who, what)| (who.to_string(), what.to_string()));
    owned.collect()
}

/// A run that fails in the middle of a turn, once its first tool call is done.
fn failing_after_a_call(temp: &TempDir) -> (SessionConfig, Arc<Service>) {
    let service = Service::new(|_, turn| match turn {
        0 => Ok(tool_call_reply("tide", json!({"port": "Kiel"}), "c1")),
        1 => Err(down()),
        _ => says("It is high at noon."),
    });
    (settings(temp, SOLO, service.clone()), service)
}

#[test]
fn a_failed_run_goes_on_in_the_middle_of_the_turn_it_failed_in() {
    let temp = TempDir::new("again-failed");
    let (settings, service) = failing_after_a_call(&temp);
    let (session, used) = with_tide(settings);
    let mut run = session.start(RunOptions::default()).expect("start");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Failed);
    assert_eq!(outcome.error, Some(down()));

    run.reopen().expect("a run that failed can go on");
    let outcome = to_the_end(&mut run);

    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.result.final_summary, "It is high at noon.");
    assert_eq!(used.load(Ordering::SeqCst), 1, "the call is not made twice");
    let requests = service.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2], "asked again exactly as before");
}

/// The same across processes, which is where it matters: nothing but the file
/// is left of the first one.
#[test]
fn a_saved_run_that_stopped_stays_stopped_until_somebody_reopens_it() {
    let temp = TempDir::new("again-saved");
    let (settings, service) = failing_after_a_call(&temp);
    let (session, _) = with_tide(settings.clone());
    to_the_end(&mut session.start(RunOptions::default()).expect("start"));

    let (session, used) = with_tide(settings);
    let mut run = session
        .start(RunOptions::default())
        .expect("the same setup");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Failed);
    assert_eq!(service.requests().len(), 2, "looking costs nothing");

    run.reopen().expect("reopen");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(service.requests().len(), 3);
    assert_eq!(used.load(Ordering::SeqCst), 0, "done by the first process");
    assert_eq!(said(&outcome), pairs(&[("solo", "It is high at noon.")]));
}

#[test]
fn a_cancelled_run_goes_on_and_can_be_cancelled_again_with_the_same_handle() {
    let temp = TempDir::new("again-cancelled");
    let stop: Arc<Mutex<Option<RunControl>>> = Arc::default();
    let pressed = Arc::clone(&stop);
    let service = Service::new(move |_, turn| {
        if turn < 2 {
            pressed.lock().unwrap().as_ref().unwrap().cancel();
        }
        Ok(tool_call_reply("tide", json!({}), &format!("c{turn}")))
    });
    let (session, used) = with_tide(settings(&temp, SOLO, service.clone()));
    let mut run = session.start(RunOptions::default()).expect("start");
    *stop.lock().unwrap() = Some(run.control());

    for calls in 0..2 {
        assert_eq!(to_the_end(&mut run).reason, RunReason::Cancelled);
        assert_eq!(
            used.load(Ordering::SeqCst),
            calls,
            "none after the word to stop"
        );
        run.reopen().expect("reopen");
        assert!(!run.control().is_cancelled());
    }
}

#[test]
fn a_run_that_spent_its_budget_goes_on_with_a_larger_one() {
    let temp = TempDir::new("again-budget");
    let allow = |calls| RunBudget {
        max_provider_operations: Some(calls),
        ..RunBudget::default()
    };
    let options = |calls| RunOptions {
        budget: allow(calls),
        ..RunOptions::default()
    };
    let service = Service::new(|_, turn| match turn {
        0..=2 => Ok(tool_call_reply("tide", json!({}), &format!("c{turn}"))),
        _ => says("It is high at noon."),
    });
    // Counted by the framework only when a request goes through its dispatch,
    // which an override like this one does as one operation.
    let settings = settings(&temp, SOLO, service);
    let out_of_calls = RunReason::BudgetExceeded {
        budget: BudgetExceeded::ProviderOperations,
    };
    let (session, _) = with_tide(settings.clone());
    let mut run = session.start(options(1)).expect("start");
    assert_eq!(to_the_end(&mut run).reason, out_of_calls);
    run.reopen().expect("reopen");
    assert_eq!(to_the_end(&mut run).reason, out_of_calls, "still spent");
    run.set_budget(allow(2)).expect("a larger one");
    run.reopen().expect("reopen");
    assert_eq!(to_the_end(&mut run).reason, out_of_calls);
    assert_eq!(run.usage().totals.provider_operations, 2);
    drop(run);

    // What a run may spend is no part of what it is.
    let (session, _) = with_tide(settings);
    let mut run = session.start(options(10)).expect("another budget");
    run.reopen().expect("reopen");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(outcome.usage.totals.provider_operations, 4);
}

#[test]
fn a_complete_run_has_nothing_to_go_on_with() {
    let temp = TempDir::new("again-complete");
    let service = Service::new(|_, _| says("High at noon."));
    let session = Session::new(settings(&temp, SOLO, service.clone())).expect("session");
    let mut run = session.start(RunOptions::default()).expect("start");
    run.reopen().expect("a run that is going is left alone");
    let outcome = to_the_end(&mut run);
    let refused = refusal(run.reopen());
    assert!(refused.contains("follow_up"), "{refused}");
    assert!(refusal(run.follow_up("  ")).contains("has to say something"));
    assert_eq!(run.outcome(), Some(&outcome), "as it was");
    assert_eq!(service.requests().len(), 1);
}

#[test]
fn a_follow_up_is_answered_with_everything_said_before_in_view() {
    let temp = TempDir::new("again-follow-up");
    let harness = "---\nname: solo\nloop: {max_rounds: 2}\nresult: {high: str}\n---\n\
                   Do what is asked.\n";
    let service = Service::new(|_, turn| {
        says(
            [
                "At noon.\n```json\n{\"high\": \"noon\"}\n```",
                "At six.\n```json\n{\"high\": \"six\"}\n```",
            ][turn],
        )
    });
    // A limit of the session's own, which holds for every go.
    let settings = SessionConfig {
        max_turns: Some(1),
        ..settings(&temp, harness, service.clone())
    };
    let session = Session::new(settings.clone()).expect("session");
    let mut run = session.start(RunOptions::default()).expect("start");
    let first = to_the_end(&mut run);
    assert_eq!(first.result.fields["high"], "noon");
    drop(run);

    // Asked of the saved run, as the next command somebody types would.
    let session = Session::new(settings).expect("session");
    let mut run = session.start(RunOptions::default()).expect("start");
    run.follow_up("And tomorrow?").expect("follow up");
    let second = to_the_end(&mut run);

    assert_eq!(second.reason, RunReason::Completed);
    assert_eq!(second.result.fields["high"], "six");
    assert_eq!(second.result.final_summary, "At six.");
    assert_eq!(second.result.turns_completed, 1, "counted afresh");
    assert_eq!(
        said(&second),
        pairs(&[
            ("solo", "At noon."),
            ("user", "And tomorrow?"),
            ("solo", "At six.")
        ]),
    );
    let heard = words(&service.requests()[1]);
    assert_eq!(
        heard[..3],
        ["Look at the tide.", "At noon.", "And tomorrow?"]
    );
    assert_eq!(second.usage.totals.provider_operations, 2, "one run");
}

/// Someone who stops an agent to tell it something wants it to go on with that,
/// not to begin again.
#[test]
fn what_is_said_to_a_stopped_run_is_read_by_whoever_was_speaking() {
    let temp = TempDir::new("again-steer");
    let stop: Arc<Mutex<Option<RunControl>>> = Arc::default();
    let pressed = Arc::clone(&stop);
    let service = Service::new(move |_, turn| {
        if turn > 0 {
            return says("Kiel at noon, Bremen at two.");
        }
        pressed.lock().unwrap().as_ref().unwrap().cancel();
        let mut reply = tool_call_reply("tide", json!({"port": "Kiel"}), "c1");
        let second = tool_call_reply("tide", json!({"port": "Bremen"}), "c2");
        reply.tool_calls.extend(second.tool_calls);
        Ok(reply)
    });
    let (session, used) = with_tide(settings(&temp, SOLO, service.clone()));
    let mut run = session.start(RunOptions::default()).expect("start");
    *stop.lock().unwrap() = Some(run.control());
    assert_eq!(to_the_end(&mut run).reason, RunReason::Cancelled);

    run.follow_up("Local time, please.").expect("follow up");
    let outcome = to_the_end(&mut run);

    assert_eq!(used.load(Ordering::SeqCst), 2);
    let requests = service.requests();
    assert_eq!(requests.len(), 2);
    let roles: Vec<&str> = requests[1]
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    // Behind the results. Between a call and its result it would be refused.
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    assert_eq!(words(&requests[1]).last().unwrap(), "Local time, please.");
    assert_eq!(
        said(&outcome),
        pairs(&[
            ("user", "Local time, please."),
            ("solo", "Kiel at noon, Bremen at two.")
        ]),
    );
}

/// The process of the first one was killed, so the run was never closed.
#[test]
fn a_run_nobody_ended_takes_a_word_in_the_middle_of_a_turn_too() {
    let temp = TempDir::new("again-killed");
    let service = Service::new(|_, turn| match turn {
        0 => Ok(tool_call_reply("tide", json!({}), "c1")),
        _ => says("Noon."),
    });
    let settings = settings(&temp, SOLO, service.clone());
    let (session, used) = with_tide(settings.clone());
    let mut run = session.start(RunOptions::default()).expect("start");
    while used.load(Ordering::SeqCst) == 0 {
        run.step(RunInput::Continue).expect("step");
    }
    drop(run);

    let (session, _) = with_tide(settings);
    let mut run = session.start(RunOptions::default()).expect("start");
    run.follow_up("Local time, please.").expect("follow up");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(
        words(&service.requests()[1]),
        [
            "Look at the tide.",
            "(call)",
            "High at noon.",
            "Local time, please."
        ],
    );
}

#[test]
fn a_directed_session_is_directed_again_for_a_follow_up() {
    let temp = TempDir::new("again-directed");
    let harness = "---\nname: chaired\nagents: {orchestrator: true, participants: {min: 1}}\n\
                   loop:\n  terminate_on: [CLOSED]\n  phases:\n    - {name: opening}\n    - {name: closing}\n---\nChair it.\n";
    let service = Service::new(|purpose, _| match purpose {
        "orchestrator turn" => says("@Ann, your view."),
        "final summary" => says("Settled."),
        _ => says("Noon."),
    });
    let mut session = Session::new(settings(&temp, harness, service.clone())).expect("session");
    session
        .add_agent(Agent {
            role: Some("orchestrator".to_string()),
            ..Agent::new("Chair")
        })
        .expect("add");
    session.add_agent(Agent::new("Ann")).expect("add");
    let day = Arc::new(AtomicUsize::new(1));
    let today = Arc::clone(&day);
    let calendar = move |_: &str| Ok(format!("It is day {}.", today.load(Ordering::SeqCst)));
    session
        .add_context("calendar", Arc::new(calendar))
        .expect("add");
    let mut run = session.start(RunOptions::default()).expect("start");
    let first = to_the_end(&mut run);
    let asked = service.purposes();
    assert_eq!(first.result.phase_reached, "closing");

    day.store(2, Ordering::SeqCst);
    run.follow_up("And in winter?").expect("follow up");
    let second = to_the_end(&mut run);

    assert_eq!(second.reason, RunReason::Completed);
    assert_eq!(second.result.rounds_run, first.result.rounds_run);
    assert_eq!(
        service.purposes()[asked.len()..],
        asked,
        "the whole flow again"
    );
    let opening = &service.requests()[asked.len()];
    assert!(words(opening).contains(&"And in winter?".to_string()));
    assert!(words(opening).last().unwrap().contains("opening"));
    let prompt = opening[0]["content"].as_str().unwrap();
    assert!(prompt.contains("It is day 2."), "{prompt}");
}

/// Sent as it was when the run gave up on it, it would only be refused again.
#[test]
fn a_turn_that_was_given_up_as_too_long_is_shorter_when_it_goes_on() {
    let temp = TempDir::new("again-too-long");
    let service = Service::new(|_, turn| match turn {
        0..=7 => Ok(tool_call_reply(
            "chart",
            json!({"port": turn}),
            &format!("c{turn}"),
        )),
        8..=11 => Err(Error::http(
            400,
            "https://service.test/chat",
            "This model's maximum context length was exceeded.",
        )),
        _ => says("At noon."),
    });
    let mut session = Session::new(settings(&temp, SOLO, service.clone())).expect("session");
    session
        .add_tool(
            "chart",
            "The tides of a port.",
            json!({"type": "object", "properties": {"port": {"type": "integer"}}}),
            Arc::new(|_: &Arguments, _: &str| Ok("high, low, ".repeat(4_000))),
        )
        .expect("add tool");
    let mut run = session.start(RunOptions::default()).expect("start");
    let stopped = to_the_end(&mut run);
    assert_eq!(stopped.reason, RunReason::Failed);
    run.reopen().expect("reopen");
    assert_eq!(to_the_end(&mut run).result.final_summary, "At noon.");

    let sizes: Vec<usize> = service
        .requests()
        .iter()
        .map(|messages| json!(messages).to_string().len())
        .collect();
    assert_eq!(sizes.len(), 13);
    let halved = |two: &[usize]| two[1] < two[0] * 6 / 10;
    assert!(sizes[8..].windows(2).all(halved), "{sizes:?}");
}

#[test]
fn a_host_can_go_on_with_a_run_it_has_finished() {
    let temp = TempDir::new("again-host");
    let service = Service::new(|_, turn| says(&format!("Answer {turn}.")));
    let mut session = Session::new(settings(&temp, SOLO, service.clone())).expect("session");
    session.add_agent(Agent::new("Ann")).expect("add");
    let mut run = session
        .start(RunOptions {
            mode: RunMode::HostDriven,
            ..RunOptions::default()
        })
        .expect("start");
    let turn = |run: &mut SessionRun| {
        run.step(RunInput::SelectAgent {
            agent: "Ann".to_string(),
            instruction: String::new(),
        })
        .expect("select");
        while run.step(RunInput::Continue).expect("step") == StepOutcome::Progress {}
    };
    turn(&mut run);
    run.step(RunInput::Finish { result: json!({}) })
        .expect("finish");

    run.follow_up("Once more.").expect("follow up");
    turn(&mut run);
    let StepOutcome::Finished { outcome } = run
        .step(RunInput::Finish { result: json!({}) })
        .expect("finish")
    else {
        panic!("the host finished it")
    };
    assert_eq!(
        said(&outcome),
        pairs(&[
            ("Ann", "Answer 0."),
            ("user", "Once more."),
            ("Ann", "Answer 1.")
        ]),
    );
}

/// Three answers given at the same time are what a panel came to, also when one
/// of the three had to be asked for twice.
#[test]
fn a_panel_cut_short_asks_only_who_is_missing_and_reports_everybody() {
    let temp = TempDir::new("again-panel");
    let harness = "---\nname: panel\nteam: [Ann, Bo, Cy]\nloop:\n  phases:\n    - {name: look, parallel: true}\n---\nLook at it.\n";
    let failed = Arc::new(AtomicUsize::new(0));
    let once = Arc::clone(&failed);
    let service = Service::new(move |purpose, _| {
        let who = purpose.rsplit(' ').next().unwrap();
        if who == "Bo" && once.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(down());
        }
        says(&format!("{who} saw it."))
    });
    let session = Session::new(settings(&temp, harness, service.clone())).expect("session");
    let mut run = session.start(RunOptions::default()).expect("start");
    let outcome = to_the_end(&mut run);
    assert_eq!(outcome.reason, RunReason::Failed);
    assert_eq!(said(&outcome).len(), 2, "what was paid for is kept");

    run.reopen().expect("reopen");
    let outcome = to_the_end(&mut run);

    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(service.purposes()[3..], ["turn from Bo"]);
    assert_eq!(
        outcome.result.final_summary,
        "## Ann\n\nAnn saw it.\n\n## Bo\n\nBo saw it.\n\n## Cy\n\nCy saw it."
    );
    assert_eq!(outcome.result.turns_completed, 3);
    assert_eq!(outcome.result.rounds_run, 1);
}

#[test]
fn another_setup_is_refused_by_name_and_taken_on_when_asked() {
    let temp = TempDir::new("again-adapt");
    let (mut settings, service) = failing_after_a_call(&temp);
    let (session, _) = with_tide(settings.clone());
    to_the_end(&mut session.start(RunOptions::default()).expect("start"));
    let before = temp.read("run.json");

    settings.model = Some("another".to_string());
    let (session, _) = with_tide(settings.clone());
    let refused = refusal(session.start(RunOptions::default()));
    assert!(
        refused.contains("What differs: the model of solo."),
        "{refused}"
    );
    assert_eq!(temp.read("run.json"), before, "a refusal changes nothing");

    let channel = RecordingChannel::new();
    settings.channel = Some(channel.clone());
    let (session, used) = with_tide(settings);
    let mut run = session
        .start(RunOptions {
            adapt: true,
            ..RunOptions::default()
        })
        .expect("adapt");
    run.reopen().expect("reopen");
    let outcome = to_the_end(&mut run);

    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(used.load(Ordering::SeqCst), 0);
    assert!(channel.noted("starts over"), "{:?}", channel.system());
    // The new turn has none of the old one's messages, and knows what it did.
    let heard = &service.requests()[2];
    assert!(
        heard.iter().all(|message| message["role"] != "tool"),
        "{heard:?}"
    );
    let told = words(heard).join("\n");
    assert!(told.contains(r#"- tide {"port": "Kiel"}"#), "{told}");
}

/// The setup in the file is what is held against the current one, so a changed
/// harness is found out as well as a changed option.
#[test]
fn a_harness_edited_between_two_runs_is_noticed() {
    let temp = TempDir::new("again-edited");
    let (settings, _) = failing_after_a_call(&temp);
    let (session, _) = with_tide(settings.clone());
    to_the_end(&mut session.start(RunOptions::default()).expect("start"));

    temp.write("harness.md", &SOLO.replace("asked", "asked, twice"));
    let (session, _) = with_tide(settings.clone());
    let refused = refusal(session.start(RunOptions::default()));
    assert!(refused.contains("What differs: gameplan."), "{refused}");

    let (session, _) = with_tide(settings);
    let mut run = session
        .start(RunOptions {
            adapt: true,
            ..RunOptions::default()
        })
        .expect("adapt");
    run.reopen().expect("reopen");
    assert_eq!(to_the_end(&mut run).reason, RunReason::Completed);
}

/// Nobody can say whether an interrupted action happened, so it has to be
/// settled where its turn still is.
#[test]
fn an_action_nobody_knows_the_end_of_is_not_adapted_away() {
    let temp = TempDir::new("again-intent");
    let saved: Arc<Mutex<String>> = Arc::default();
    let (file, copy) = (temp.join("run.json"), Arc::clone(&saved));
    let spec = ToolSpec::new(
        "tide",
        "When the tide is high.",
        json!({"type": "object"}),
        Arc::new(move |_: &Arguments, _: &str| {
            *copy.lock().unwrap() = std::fs::read_to_string(&file).unwrap();
            Ok("High at noon.".to_string())
        }),
    );
    let service = Service::new(|_, turn| match turn {
        0 => Ok(tool_call_reply("tide", json!({}), "c1")),
        _ => says("Noon."),
    });
    let mut settings = settings(&temp, SOLO, service);
    let build = |settings: &SessionConfig| {
        let mut session = Session::new(settings.clone()).expect("session");
        session.add_tool_spec(spec.clone()).expect("add tool");
        session
    };
    to_the_end(
        &mut build(&settings)
            .start(RunOptions::default())
            .expect("start"),
    );

    // As a process that was killed in the middle of the call would leave it.
    std::fs::write(temp.join("run.json"), saved.lock().unwrap().as_str()).unwrap();
    let adapt = || RunOptions {
        adapt: true,
        ..RunOptions::default()
    };
    settings.model = Some("another".to_string());
    let refused = refusal(build(&settings).start(adapt()));
    assert!(refused.contains("interrupted while tide ran"), "{refused}");
    assert!(refused.contains("the model of solo"), "{refused}");

    settings.model = Some("m".to_string());
    let mut run = build(&settings).start(adapt()).expect("the setup it had");
    let waiting = loop {
        match run.step(RunInput::Continue).expect("step") {
            StepOutcome::Progress => {}
            other => break other,
        }
    };
    assert!(
        matches!(
            waiting,
            StepOutcome::Waiting {
                reason: WaitReason::Indeterminate { .. }
            }
        ),
        "{waiting:?}"
    );
}

/// Permissions are the host's to change between two runs, and a yes that was
/// given under the old ones is not carried over.
#[test]
fn a_yes_given_under_other_permissions_is_asked_for_again() {
    let temp = TempDir::new("again-approval");
    let command = json!({"command": "touch made"});
    let asking = move |_: &str, turn: usize| match turn {
        0 => Ok(tool_call_reply("cmd", command.clone(), "c1")),
        _ => says("Done."),
    };
    let settings = settings(&temp, SOLO, Service::new(asking));
    let request = |run: &mut SessionRun| loop {
        match run.step(RunInput::Continue).expect("step") {
            StepOutcome::Progress => {}
            StepOutcome::Waiting {
                reason: WaitReason::Approval { request },
            } => break request.request_id,
            other => panic!("expected a question, got {other:?}"),
        }
    };
    let mut run = Session::new(settings.clone())
        .expect("session")
        .start(RunOptions::default())
        .expect("start");
    let id = request(&mut run);
    // Answered, and the process ends before the command runs. The step that
    // takes the answer also acts on it, so the file is put back.
    let mut saved: Value = serde_json::from_str(&temp.read("run.json")).unwrap();
    saved["loop"]["runtime"]["approved"] = json!(true);
    drop(run);
    let put_back = || std::fs::write(temp.join("run.json"), saved.to_string()).unwrap();

    let mut wider = settings.clone();
    let policy = wider.access_policy.as_mut().unwrap();
    policy.allowed_hosts = vec!["example.com".to_string()];
    put_back();
    let mut run = Session::new(wider)
        .expect("session")
        .start(RunOptions::default())
        .expect("other permissions are no other run");
    assert_eq!(request(&mut run), id);
    assert!(!temp.exists("made"));
    drop(run);

    put_back();
    let mut run = Session::new(settings)
        .expect("session")
        .start(RunOptions::default())
        .expect("start");
    to_the_end(&mut run);
    assert!(temp.exists("made"), "the yes stands where nothing changed");
}

/// Tidying the notes is the last thing a run does. One that was stopped there
/// has its answer, and is not asked for it again.
#[test]
fn a_run_stopped_while_tidying_its_notes_only_finishes_that() {
    use kerness::memory::MemoryStore;

    #[derive(Default)]
    struct Notes {
        appended: Mutex<Vec<String>>,
        tidied: Mutex<Vec<String>>,
        stop: Mutex<Option<RunControl>>,
    }
    impl MemoryStore for Notes {
        fn read(&self, _: &str) -> Result<String> {
            Ok(String::new())
        }
        fn append(&self, _: &str, note: &str) -> Result<()> {
            self.appended.lock().unwrap().push(note.to_string());
            Ok(())
        }
        fn maintenance_scopes(&self) -> Vec<String> {
            vec!["one".to_string(), "two".to_string()]
        }
        fn maintain_scope(&self, scope: &str) -> Result<()> {
            self.tidied.lock().unwrap().push(scope.to_string());
            if let Some(control) = self.stop.lock().unwrap().take() {
                control.cancel();
            }
            Ok(())
        }
    }

    let temp = TempDir::new("again-notes");
    let service = Service::new(|_, _| says("Noon."));
    let notes = Arc::new(Notes::default());
    let settings = SessionConfig {
        memory: "notes".to_string(),
        memory_store: Some(notes.clone()),
        memory_write: true,
        ..settings(&temp, SOLO, service.clone())
    };
    let mut run = Session::new(settings.clone())
        .expect("session")
        .start(RunOptions::default())
        .expect("start");
    *notes.stop.lock().unwrap() = Some(run.control());
    assert_eq!(to_the_end(&mut run).reason, RunReason::Cancelled);
    drop(run);

    let mut run = Session::new(settings)
        .expect("session")
        .start(RunOptions::default())
        .expect("start");
    run.reopen().expect("reopen");
    let outcome = to_the_end(&mut run);

    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(outcome.result.final_summary, "Noon.");
    assert_eq!(*notes.tidied.lock().unwrap(), ["one", "two"]);
    assert_eq!(notes.appended.lock().unwrap().len(), 1, "noted once");
    assert_eq!(service.requests().len(), 1);
}

/// A panel whose setup changed keeps the answers it has and takes the rest anew.
#[test]
fn adapting_a_panel_keeps_the_answers_that_were_complete() {
    let temp = TempDir::new("again-adapt-panel");
    let harness = "---\nname: panel\nteam: [Ann, Bo]\nloop:\n  phases:\n    - {name: look, parallel: true}\n---\nLook at it.\n";
    let saved: Arc<Mutex<String>> = Arc::default();
    let (file, copy) = (temp.join("run.json"), Arc::clone(&saved));
    let spec = ToolSpec::new(
        "tide",
        "When the tide is high.",
        json!({"type": "object"}),
        Arc::new(move |_: &Arguments, _: &str| Ok("High at noon.".to_string())),
    );
    let service = Service::new(move |purpose, turn| {
        if purpose.contains("Bo") && turn < 2 {
            return Ok(tool_call_reply("tide", json!({}), "c1"));
        }
        if turn >= 2 && copy.lock().unwrap().is_empty() {
            // Ann has answered by now, and Bo's call has its result.
            *copy.lock().unwrap() = std::fs::read_to_string(&file).unwrap();
        }
        says(&format!("{} saw it.", purpose.split(' ').nth(2).unwrap()))
    });
    let mut settings = settings(&temp, harness, service.clone());
    let build = |settings: &SessionConfig| {
        let mut session = Session::new(settings.clone()).expect("session");
        session.add_tool_spec(spec.clone()).expect("add tool");
        session
    };
    to_the_end(
        &mut build(&settings)
            .start(RunOptions::default())
            .expect("start"),
    );
    assert_eq!(service.requests().len(), 3);

    std::fs::write(temp.join("run.json"), saved.lock().unwrap().as_str()).unwrap();
    settings.model = Some("another".to_string());
    let mut run = build(&settings)
        .start(RunOptions {
            adapt: true,
            ..RunOptions::default()
        })
        .expect("adapt");
    let outcome = to_the_end(&mut run);

    assert_eq!(outcome.reason, RunReason::Completed);
    assert_eq!(
        service.purposes()[3..],
        ["turn from Bo"],
        "Ann is not asked again"
    );
    assert_eq!(
        said(&outcome),
        pairs(&[("Ann", "Ann saw it."), ("Bo", "Bo saw it.")]),
    );
    let told = words(&service.requests()[3]).join("\n");
    assert!(told.contains("- tide {}"), "{told}");
}

/// The fenced dialect has its calls in the text, and they are recounted the same.
#[test]
fn calls_written_as_text_are_recounted_too() {
    let temp = TempDir::new("again-text");
    let mut service = Service::new(|_, turn| match turn {
        0 => says(&fenced_tool_call("tide", json!({"port": "Kiel"}))),
        1 => Err(down()),
        _ => says("Noon."),
    });
    Arc::get_mut(&mut service).unwrap().dialect = ToolDialect::Text;
    let mut settings = settings(&temp, SOLO, service.clone());
    let (session, _) = with_tide(settings.clone());
    to_the_end(&mut session.start(RunOptions::default()).expect("start"));

    settings.model = Some("another".to_string());
    let (session, _) = with_tide(settings);
    let mut run = session
        .start(RunOptions {
            adapt: true,
            ..RunOptions::default()
        })
        .expect("adapt");
    run.reopen().expect("reopen");
    to_the_end(&mut run);
    let told = words(&service.requests()[2]).join("\n");
    assert!(told.contains(r#"- tide {"port": "Kiel"}"#), "{told}");
}
