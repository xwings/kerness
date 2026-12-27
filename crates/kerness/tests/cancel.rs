//! Stopping a run: who can, and how long it takes.
//!
//! What a stopped run keeps, and how it goes on, is tested in `again.rs`. These
//! are about what it was waiting for when somebody had enough.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use serde_json::json;

use common::server::{openai_reply, Server};
use common::{config, tool_call_reply, RecordingChannel, TempDir, ToolProvider};
use kerness::error::{Error, Result};
use kerness::provider::{CustomConfig, CustomProvider, Provider};
use kerness::session::{Session, SessionConfig};
use kerness::stream::with_stop;
use kerness::tooling::{Arguments, ToolSpec};
use kerness::toolschema::ToolDialect;
use kerness::{RunOptions, RunOutcome, RunReason};

const SOLO: &str = "---\nname: solo\n---\nAnswer.\n";
const PANEL: &str = "---\nname: panel\nteam: [Ann, Ben, Cid]\nloop:\n  phases:\n    \
                     - {name: think, parallel: true}\n---\nAnswer.\n";

/// Longer than any test here may take.
const FOR_EVER: Duration = Duration::from_secs(30);
const SOON: Duration = Duration::from_secs(10);

/// A model that has read the question and is not heard of again.
fn silent() -> Server {
    Server::start(|request, _| {
        std::thread::sleep(FOR_EVER);
        openai_reply(request, "Too late.")
    })
}

fn asking(server: &Server) -> Arc<dyn Provider> {
    Arc::new(CustomProvider::new(CustomConfig {
        url: server.url("/v1"),
        ..CustomConfig::default()
    }))
}

fn session(temp: &TempDir, harness: &str, provider: Arc<dyn Provider>) -> Session {
    let path = temp.write("harness.md", harness);
    Session::new(SessionConfig {
        model: Some("m".to_string()),
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "the tide", provider)
    })
    .expect("the harness loads")
}

/// Call *enough* once *server* has been asked *times* times.
fn once_asked(server: &Server, times: usize, enough: impl FnOnce() + Send) -> Instant {
    let from = Instant::now();
    while server.requests().len() < times {
        assert!(from.elapsed() < SOON, "it was never asked");
        std::thread::sleep(Duration::from_millis(5));
    }
    enough();
    Instant::now()
}

fn stopped_soon(outcome: &RunOutcome, asked: Instant) {
    assert_eq!(outcome.reason, RunReason::Cancelled, "{:?}", outcome.error);
    assert!(asked.elapsed() < SOON, "it waited all the same");
}

#[test]
fn a_model_that_says_nothing_is_not_waited_for() {
    for (harness, agents) in [(SOLO, 1), (PANEL, 3)] {
        for watched in [false, true] {
            let temp = TempDir::new("cancel-silent");
            let server = silent();
            let mut run = session(&temp, harness, asking(&server))
                .start(RunOptions {
                    delta_sink: watched.then(|| Arc::new(|_: &_| {}) as _),
                    ..RunOptions::default()
                })
                .expect("the run starts");
            let control = run.control();
            let (outcome, asked) = std::thread::scope(|scope| {
                let asked = scope.spawn(|| once_asked(&server, agents, || control.cancel()));
                (run.run().expect("it ends"), asked.join().unwrap())
            });
            stopped_soon(&outcome, asked);
            assert_eq!(server.requests().len(), agents, "nobody asks again");
        }
    }
}

/// An interpreter tells of a signal on its main thread only, and a run that works
/// in parallel waits on others.
#[test]
fn a_run_stops_for_what_is_asked_where_it_was_started() {
    for (harness, agents) in [(SOLO, 1), (PANEL, 3)] {
        let temp = TempDir::new("cancel-asked");
        let server = silent();
        let enough = Arc::new(AtomicBool::new(false));
        let main: ThreadId = std::thread::current().id();
        let signal = Arc::clone(&enough);
        let heard = Arc::new(move || {
            std::thread::current().id() == main && signal.swap(false, Ordering::SeqCst)
        });
        let session = session(&temp, harness, asking(&server));
        let mut run =
            with_stop(heard, || session.start(RunOptions::default())).expect("the run starts");
        assert!(!run.control().is_cancelled());
        let (outcome, asked) = std::thread::scope(|scope| {
            let asked = scope
                .spawn(|| once_asked(&server, agents, || enough.store(true, Ordering::SeqCst)));
            (run.run().expect("it ends"), asked.join().unwrap())
        });
        stopped_soon(&outcome, asked);

        // It was said once and is over with it. Whoever wants to can go on.
        run.reopen().expect("it stopped short");
        assert!(!run.control().is_cancelled());
    }
}

/// What *work* came to when the run around it was cancelled as soon as *server*
/// had been asked.
fn inside_a_tool(
    server: &Server,
    work: impl Fn() -> Result<String> + Send + Sync + 'static,
) -> (RunOutcome, Instant, String) {
    let temp = TempDir::new("cancel-inside");
    let provider = ToolProvider::new(
        ToolDialect::Openai,
        vec![tool_call_reply("work", json!({}), "c1")],
    );
    let mut session = session(&temp, SOLO, Arc::new(provider));
    let came: Arc<Mutex<Option<String>>> = Arc::default();
    let to = Arc::clone(&came);
    session
        .add_tool_spec(ToolSpec::new(
            "work",
            "Works.",
            json!({"type": "object"}),
            Arc::new(move |_: &Arguments, _: &str| {
                let result = work();
                let told = match &result {
                    Ok(said) => said.clone(),
                    Err(error) => error.to_string(),
                };
                *to.lock().unwrap() = Some(told);
                result
            }),
        ))
        .expect("accepted");
    let mut run = session.start(RunOptions::default()).expect("it starts");
    let control = run.control();
    let (outcome, asked) = std::thread::scope(|scope| {
        let asked = scope.spawn(|| once_asked(server, 1, || control.cancel()));
        (run.run().expect("it ends"), asked.join().unwrap())
    });
    let came = came.lock().unwrap().take().expect("it was at work");
    (outcome, asked, came)
}

#[test]
fn a_session_in_a_tool_ends_with_the_run_around_it() {
    let server = Arc::new(silent());
    let asked = Arc::clone(&server);
    let (outcome, since, came) = inside_a_tool(&server, move || {
        let temp = TempDir::new("cancel-nested");
        let mut inner = session(&temp, SOLO, asking(&asked));
        inner.run().map(|result| result.final_summary)
    });
    stopped_soon(&outcome, since);
    assert!(came.contains("Cancelled"), "{came}");
}

#[test]
fn a_handler_that_waits_by_itself_can_ask_whether_to() {
    let server = Arc::new(Server::openai(&["Go on."]));
    let provider = asking(&server);
    let (outcome, since, came) = inside_a_tool(&server, move || {
        provider.chat("m", &[], None, Default::default())?;
        let from = Instant::now();
        while !kerness::stream::stopped() {
            assert!(from.elapsed() < FOR_EVER, "nobody told it");
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(Error::session("Left early."))
    });
    stopped_soon(&outcome, since);
    assert_eq!(came, "Left early.");
}

/// A command that a handler runs by hand, rather than through its context.
#[cfg(unix)]
#[test]
fn a_command_of_a_plain_handler_is_stopped_with_the_run() {
    use kerness::access::{AccessManager, AccessPolicy};
    let server = Arc::new(Server::openai(&["Go on."]));
    let provider = asking(&server);
    let policy = AccessPolicy {
        allowed_commands: vec!["sleep 30".to_string()],
        ..AccessPolicy::default()
    };
    let access = AccessManager::new(policy);
    let (outcome, since, came) = inside_a_tool(&server, move || {
        provider.chat("m", &[], None, Default::default())?;
        kerness::exec::run_command(&access, "sleep 30", None, None, "")
    });
    stopped_soon(&outcome, since);
    assert!(came.contains("Command cancelled"), "{came}");
}
