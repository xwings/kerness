//! The context ceiling, reached by a session that actually talks too much.
//!
//! `compaction.rs` tests the rewrite against turn lists it builds itself, with
//! a limit handed straight in. What is proved here is the part only a session
//! knows: that the ceiling is the *request*, not the conversation, so the
//! prompt is measured first; that the summarizer is the orchestrator's own
//! provider; and that a summarizer which comes back empty costs the run nothing.

mod common;

use std::sync::Arc;

use kerness::compaction::{estimate_tokens, SUMMARY_PREFIX};
use kerness::{Agent, Session, SessionConfig, SessionResult};
use serde_json::Value;

use common::{config, confine, refusal, RecordingChannel, ScriptedProvider, TempDir};

/// Four rounds of two speakers: enough turns to outgrow a small ceiling.
const LONG: &str = r#"---
name: long
agents:
  orchestrator: true
  participants: {min: 2}
loop:
  max_turns: 20
  max_rounds: 4
  terminate_on: [DONE]
---

# Long
"#;

/// A speech long enough that a handful of them breach the ceiling below.
fn speech(word: &str) -> String {
    format!("{word} ").repeat(400)
}

/// Alternating routes, because a round only closes once both have spoken.
fn routes() -> Vec<&'static str> {
    vec![
        "@Alice, go.",
        "@Bob, go.",
        "@Alice, go.",
        "@Bob, go.",
        "@Alice, go.",
        "@Bob, go.",
        "@Alice, go.",
        "@Bob, go.",
    ]
}

/// Run [`LONG`] under *ceiling* tokens, with *summary* as the summarizer's
/// answer, and hand back the result alongside what the provider saw.
fn run(
    ceiling: usize,
    summary: &str,
    channel: Option<Arc<RecordingChannel>>,
    stepped: bool,
) -> (SessionResult, Arc<ScriptedProvider>, TempDir) {
    let temp = TempDir::new("compaction");
    let path = temp.write("long.md", LONG);
    let provider = ScriptedProvider::new()
        .on("orchestrator turn", &routes())
        .on("compaction", &[summary])
        .on("final summary", &["Done."])
        .fallback(&[&speech("position")])
        .shared();

    let mut settings = config(&path.to_string_lossy(), "Ship it?", provider.clone());
    settings.max_context_tokens = ceiling;
    settings.session_file = Some(temp.str_join("run.json"));
    confine(&mut settings, &temp);
    settings.channel = channel.map(|channel| channel as Arc<dyn kerness::Channel>);

    let mut session = Session::new(settings).expect("the gameplan loads");
    session
        .add_agent(Agent::new("Alice").with_model("gpt-4o"))
        .expect("add agent");
    session
        .add_agent(Agent::new("Bob").with_model("gpt-4o"))
        .expect("add agent");
    session
        .add_agent(
            Agent::new("Mod")
                .with_model("gpt-4o")
                .with_role("orchestrator"),
        )
        .expect("the roster has no orchestrator yet");

    let result = if stepped {
        let mut run = session.start(kerness::RunOptions::default()).unwrap();
        loop {
            let before = provider.call_count();
            let step = run.step(kerness::RunInput::Continue).unwrap();
            assert!(
                provider.call_count() - before <= 1,
                "compaction and turn calls need separate steps"
            );
            if let kerness::StepOutcome::Finished { outcome } = step {
                assert_eq!(outcome.reason, kerness::RunReason::Completed);
                assert_eq!(
                    outcome.usage.totals.provider_operations as usize,
                    provider.call_count()
                );
                assert_eq!(
                    outcome
                        .usage
                        .records
                        .iter()
                        .filter(|record| record.purpose == "compaction")
                        .count(),
                    provider
                        .purposes()
                        .iter()
                        .filter(|purpose| purpose.as_str() == "compaction")
                        .count()
                );
                break outcome.result;
            }
        }
    } else {
        session.run().expect("a scripted run cannot fail")
    };
    (result, provider, temp)
}

/// A conversation that outgrows the ceiling is summarized rather than sent, and
/// the summary is asked for from the orchestrator's own provider.
#[test]
fn a_conversation_over_the_ceiling_is_compacted() {
    for stepped in [false, true] {
        let channel = RecordingChannel::new();
        let (_result, provider, _temp) = run(
            2_000,
            "Alice and Bob disagreed.",
            Some(channel.clone()),
            stepped,
        );

        assert!(
            provider
                .purposes()
                .iter()
                .any(|purpose| purpose == "compaction"),
            "no summary was ever requested: {:?}",
            provider.purposes()
        );
        assert!(
            channel.noted("Compacted conversation:"),
            "the compaction was not announced: {:?}",
            channel.system()
        );
    }
}

/// What replaces the dropped turns is labelled, so neither a model nor a reader
/// mistakes a framework-written recap for something an agent said.
#[test]
fn the_summary_replaces_the_dropped_turns_under_its_own_label() {
    let (_result, provider, _temp) = run(2_000, "Alice and Bob disagreed.", None, false);

    let later = provider
        .last_call_for("final summary")
        .expect("the session closed");
    let text = later.text();
    assert!(
        text.contains(SUMMARY_PREFIX),
        "the summary is not labelled: {text}"
    );
    assert!(text.contains("Alice and Bob disagreed."), "{text}");
}

/// The first turn is the topic, and every later turn replies to it. It survives
/// compaction, or the summary and the recent turns discuss something the model
/// can no longer see.
#[test]
fn the_topic_survives_compaction() {
    let (_result, provider, _temp) = run(2_000, "Alice and Bob disagreed.", None, false);

    let later = provider
        .last_call_for("final summary")
        .expect("the session closed");
    assert!(
        later.text().contains("Ship it?"),
        "the anchor turn was dropped"
    );
}

/// A failed summary must leave the conversation intact: trading real turns for
/// an empty directive loses history and buys nothing.
#[test]
fn an_empty_summary_leaves_the_history_alone() {
    let channel = RecordingChannel::new();
    let (result, provider, _temp) = run(2_000, "   ", Some(channel.clone()), false);

    assert!(
        provider
            .purposes()
            .iter()
            .any(|purpose| purpose == "compaction"),
        "the summarizer was never asked"
    );
    assert!(
        !channel.noted("Compacted conversation:"),
        "an empty summary was treated as a compaction"
    );
    assert!(
        result
            .history
            .iter()
            .any(|message| message.sender == "Alice"),
        "history was dropped anyway"
    );
}

#[test]
fn a_batch_overflow_compacts_private_history_without_replaying_tools_or_siblings() {
    use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
    use kerness::tooling::{Arguments, ToolSpec};
    use kerness::{
        AgentAssignment, Error, RunInput, RunMode, RunOptions, StepOutcome, ToolDialect, WaitReason,
    };
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    struct Overflow {
        inner: common::ToolProvider,
        requests: Mutex<Vec<Vec<Value>>>,
    }
    impl Provider for Overflow {
        fn name(&self) -> &str {
            "overflow"
        }
        fn base(&self) -> &ProviderBase {
            self.inner.base()
        }
        fn tool_dialect(&self) -> ToolDialect {
            ToolDialect::Openai
        }
        fn chat(
            &self,
            model: &str,
            messages: &[Value],
            tools: Option<&[ToolSpec]>,
            effort: ReasoningEffort,
        ) -> kerness::Result<ProviderResponse> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(messages.to_vec());
            if requests.len() == 2 {
                return Err(Error::http(
                    413,
                    "https://offline.invalid",
                    "context length exceeded",
                ));
            }
            self.inner.chat(model, messages, tools, effort)
        }
    }
    let temp = TempDir::new("batch-overflow");
    // One tool, so that the arithmetic below is about the conversation rather
    // than about how many tools a session happens to come with.
    let path = temp.write("batch.md", "---\nname: batch\nagents:\n  orchestrator: false\n  participants: {min: 2}\nloop:\n  max_concurrent_agents: 2\n  max_rounds: 2\ntools: [record]\n---\nIndependent tasks.\n");
    let summary = ScriptedProvider::new()
        .on("compaction", &["Earlier background summarized."])
        .fallback(&["Bob completed"])
        .shared();
    let mut settings = config(&path.to_string_lossy(), "Keep the topic", summary.clone());
    settings.max_context_tokens = 1800;
    settings.channel = Some(RecordingChannel::new());
    let alice = Arc::new(Overflow {
        inner: common::ToolProvider::new(
            ToolDialect::Openai,
            vec![
                common::tool_call_reply("record", json!({}), "once"),
                ProviderResponse::text("Alice completed"),
            ],
        ),
        requests: Mutex::new(Vec::new()),
    });
    let mut session = Session::new(settings).unwrap();
    session
        .add_agent(Agent {
            provider: Some(alice.clone()),
            ..Agent::new("Alice").with_model("m")
        })
        .unwrap();
    session
        .add_agent(Agent::new("Bob").with_model("m"))
        .unwrap();
    session
        .add_agent(Agent::new("Mod").with_model("m").with_role("orchestrator"))
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let called = effects.clone();
    session
        .add_tool(
            "record",
            "Record once",
            json!({"type":"object"}),
            Arc::new(move |_: &Arguments, _: &str| {
                called.fetch_add(1, Ordering::SeqCst);
                Ok("private tool evidence".into())
            }),
        )
        .unwrap();
    let mut run = session
        .start(RunOptions {
            mode: RunMode::HostDriven,
            ..Default::default()
        })
        .unwrap();
    for index in 0..6 {
        run.step(RunInput::UserMessage {
            text: format!("history-{index} {}", "x".repeat(850)),
        })
        .unwrap();
    }
    run.step(RunInput::SelectAgents {
        assignments: ["Alice", "Bob"]
            .into_iter()
            .map(|agent| AgentAssignment {
                agent: agent.into(),
                instruction: "Keep this independent instruction".into(),
            })
            .collect(),
    })
    .unwrap();
    let mut done = false;
    for _ in 0..100 {
        match run.step(RunInput::Continue).unwrap() {
            StepOutcome::Progress => {}
            StepOutcome::Waiting {
                reason: WaitReason::Input,
            } => {
                done = true;
                break;
            }
            other => panic!("Unexpected batch result: {other:?}"),
        }
    }
    assert!(done);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let requests = alice.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let before = serde_json::to_string(&requests[1]).unwrap();
    let after = serde_json::to_string(&requests[2]).unwrap();
    assert!(before.contains("history-0"));
    assert!(!after.contains("history-0"));
    assert!(after.contains(SUMMARY_PREFIX));
    assert!(after.contains("Keep this independent instruction"));
    assert_eq!(after.matches("private tool evidence").count(), 1);
    assert!(!after.contains("Bob completed"));
    assert_eq!(
        summary
            .purposes()
            .iter()
            .filter(|purpose| purpose.as_str() == "compaction")
            .count(),
        1
    );
    assert_eq!(
        summary
            .purposes()
            .iter()
            .filter(|purpose| purpose.starts_with("turn from Bob"))
            .count(),
        1
    );
}

/// The count that ends up in the session file is the run's own, so an
/// interrupted session does not forget what it has already summarized.
#[test]
fn the_session_file_records_how_often_it_compacted() {
    let (_result, _provider, temp) = run(2_000, "Alice and Bob disagreed.", None, false);

    let payload: Value = serde_json::from_str(&temp.read("run.json")).expect("the file is JSON");
    assert!(
        payload["compactions"].as_i64().unwrap_or(0) > 0,
        "compactions were not recorded: {payload}"
    );
}

/// Compaction shrinks the conversation only. A ceiling the system prompt alone
/// cannot fit under is refused with what to change, rather than paying for a
/// summary per turn and failing at the API anyway.
#[test]
fn a_ceiling_the_prompt_alone_exceeds_is_refused_with_the_numbers() {
    let temp = TempDir::new("compaction");
    let path = temp.write("long.md", LONG);
    let provider = ScriptedProvider::new().fallback(&["DONE"]).shared();

    let mut settings = config(&path.to_string_lossy(), "Ship it?", provider);
    settings.max_context_tokens = 1;
    let mut session = Session::new(settings).expect("the gameplan loads");
    session
        .add_agent(Agent::new("Alice").with_model("gpt-4o"))
        .expect("add agent");
    session
        .add_agent(Agent::new("Bob").with_model("gpt-4o"))
        .expect("add agent");
    session
        .add_agent(
            Agent::new("Mod")
                .with_model("gpt-4o")
                .with_role("orchestrator"),
        )
        .expect("the roster has no orchestrator yet");

    let message = refusal(session.run());
    assert!(message.contains("context ceiling of 1"), "{message}");
    assert!(
        message.contains("Compaction shrinks the conversation"),
        "{message}"
    );
}

/// The default ceiling is generous enough that an ordinary run never reaches
/// it, so nothing is summarized and nothing is paid for.
#[test]
fn an_ordinary_run_under_the_default_ceiling_never_compacts() {
    assert_eq!(
        SessionConfig::default().max_context_tokens,
        kerness::session::DEFAULT_MAX_CONTEXT_TOKENS
    );

    let channel = RecordingChannel::new();
    let (_result, provider, _temp) = run(
        kerness::session::DEFAULT_MAX_CONTEXT_TOKENS,
        "unused",
        Some(channel.clone()),
        false,
    );

    assert!(
        !provider
            .purposes()
            .iter()
            .any(|purpose| purpose == "compaction"),
        "a short run paid for a summary"
    );
    assert!(!channel.noted("Compacted conversation:"));
}

/// The heuristic is characters, not bytes: a non-ASCII transcript is not
/// charged twice for the same prose.
#[test]
fn the_estimate_counts_characters_rather_than_bytes() {
    assert_eq!(estimate_tokens("abcd"), 1);
    assert_eq!(estimate_tokens("é".repeat(4).as_str()), 1);
}

/// Work, rather than talk: one turn, many tool calls. The shared conversation
/// stays short while the turn itself outgrows the model, so there is nothing to
/// summarize and the turn has to make room for itself.
#[test]
fn a_long_tool_turn_stays_within_a_small_window() {
    use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
    use kerness::tooling::{Arguments, ToolSpec};
    use kerness::{Error, ToolDialect};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Asks for one page after another, and refuses what it cannot hold.
    struct Small {
        base: ProviderBase,
        window: usize,
        asked: AtomicUsize,
        refused: AtomicUsize,
        last: std::sync::Mutex<String>,
    }
    const PAGES: usize = 14;
    impl Provider for Small {
        fn name(&self) -> &str {
            "small"
        }
        fn base(&self) -> &ProviderBase {
            &self.base
        }
        fn tool_dialect(&self) -> ToolDialect {
            ToolDialect::Openai
        }
        fn chat(
            &self,
            _model: &str,
            messages: &[Value],
            _tools: Option<&[ToolSpec]>,
            _effort: ReasoningEffort,
        ) -> kerness::Result<ProviderResponse> {
            let request = serde_json::to_string(messages).unwrap();
            if request.len() > self.window {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(Error::http(
                    400,
                    "https://offline.invalid",
                    "context length exceeded",
                ));
            }
            *self.last.lock().unwrap() = request;
            let page = self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(if page < PAGES {
                common::tool_call_reply("page", json!({"number": page}), &format!("call-{page}"))
            } else {
                ProviderResponse::text("Read them all.")
            })
        }
    }

    // First where the framework's estimate is right about the window, then
    // where the model turns out to hold much less than anybody said: less than
    // the pages together, and less than one of them.
    let windows = [
        (30_000, 6_000, 2_000, 0..=0),
        (12_000, 6_000, 2_000, 2..=9),
        (16_000, 256_000, 40_000, 2..=5),
    ];
    // By the word of an orchestrator, and as one of several at the same time.
    let flows = [
        ("{max_rounds: 1, max_turns: 2}", &["Reader"][..]),
        (
            "{phases: [{name: read, parallel: true}]}",
            &["Reader", "Ann"],
        ),
    ];
    let cases = flows
        .iter()
        .flat_map(|flow| windows.iter().map(move |case| (flow, case)));
    for ((flow, readers), (window, told, length, refusals)) in cases {
        let (window, length) = (*window, *length);
        let temp = TempDir::new("long-turn");
        let path = temp.write(
            "work.md",
            &format!("---\nname: work\nloop: {flow}\ntools: [page]\n---\nRead.\n"),
        );
        let orchestrator = ScriptedProvider::new()
            .on("orchestrator turn", &["@Reader, read every page."])
            .fallback(&["END_SESSION"])
            .shared();
        let channel = RecordingChannel::new();
        let mut settings = config(&path.to_string_lossy(), "Read it", orchestrator);
        settings.channel = Some(channel.clone());
        settings.max_context_tokens = *told;
        let mut session = Session::new(settings).unwrap();
        let mut models = Vec::new();
        for name in *readers {
            let model = Arc::new(Small {
                base: ProviderBase::new(0, 0.0, None),
                window,
                asked: AtomicUsize::new(0),
                refused: AtomicUsize::new(0),
                last: std::sync::Mutex::new(String::new()),
            });
            models.push(model.clone());
            session
                .add_agent(Agent {
                    provider: Some(model),
                    ..Agent::new(*name).with_model("m")
                })
                .unwrap();
        }
        if readers.len() == 1 {
            session
                .add_agent(Agent::new("Mod").with_model("m").with_role("orchestrator"))
                .unwrap();
        }
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = ran.clone();
        session
            .add_tool(
                "page",
                "Read one page",
                json!({"type": "object", "properties": {"number": {"type": "integer"}}}),
                Arc::new(move |arguments: &Arguments, _: &str| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(format!(
                        "page {} {}",
                        arguments["number"],
                        "x".repeat(length)
                    ))
                }),
            )
            .unwrap();

        let case = format!("{flow} with {window}");
        let result = session.run().expect("the turn fits");
        let done = result
            .history
            .iter()
            .filter(|m| m.content == "Read them all.");
        assert_eq!(
            done.count(),
            readers.len(),
            "{case}: not everybody finished"
        );
        assert_eq!(ran.load(Ordering::SeqCst), PAGES * readers.len(), "{case}");
        for model in models {
            let refused = model.refused.load(Ordering::SeqCst);
            assert!(refusals.contains(&refused), "{case}: {refused} refused");
            let last = model.last.lock().unwrap();
            assert!(!last.contains("page 0 x"), "the oldest result was kept");
            assert!(last.contains("page 13 x"), "the latest result was lost");
            assert_eq!(last.matches("\"tool_call_id\"").count(), PAGES);
        }
        // It is said once what the model does not take, and what to do about it.
        let system = channel.system();
        let said = system.iter().filter(|line| line.contains("--context"));
        assert_eq!(said.count(), usize::from(*refusals.end() > 0), "{case}");
    }
}

/// What is too long is what was asked, so there is nothing to take out, and
/// nothing to be gained by asking for the same again and again.
#[test]
fn a_request_that_cannot_be_shortened_is_sent_once_more_and_no_oftener() {
    use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
    use kerness::tooling::ToolSpec;
    use kerness::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Full(ProviderBase, AtomicUsize);
    impl Provider for Full {
        fn name(&self) -> &str {
            "full"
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
        ) -> kerness::Result<ProviderResponse> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Err(Error::http(
                400,
                "https://offline.invalid",
                "maximum context length is 1000 tokens",
            ))
        }
    }

    for (flow, agents) in [
        ("{max_rounds: 1}", &["Ann"][..]),
        ("{phases: [{name: say, parallel: true}]}", &["Ann", "Bob"]),
    ] {
        // Whoever has said how little there is needs no advice to say so.
        for (told, advised) in [(256_000, true), (1_500, false)] {
            let temp = TempDir::new("full");
            let text = format!("---\nname: say\nloop: {flow}\ntools: []\n---\nSay it.\n");
            let path = temp.write("say.md", &text);
            let provider = Arc::new(Full(ProviderBase::new(0, 0.0, None), AtomicUsize::new(0)));
            let channel = RecordingChannel::new();
            let topic = "word ".repeat(2_000);
            let mut settings = config(&path.to_string_lossy(), &topic, provider.clone());
            settings.channel = Some(channel.clone());
            settings.max_context_tokens = told;
            let mut session = Session::new(settings).unwrap();
            for name in agents {
                let agent = Agent::new(*name).with_model("m");
                session.add_agent(agent).unwrap();
            }
            let error = common::refusal(session.run());
            assert!(error.contains("maximum context length is 1000"), "{error}");
            let asked = provider.1.load(Ordering::SeqCst);
            assert_eq!(asked, 2 * agents.len(), "{flow} with {told}");
            assert_eq!(channel.noted("--context"), advised, "{flow} with {told}");
        }
    }
}

/// Nobody told the session what the model holds, which is the usual state of a
/// local one, and the default figure is far above it. The provider's refusal is
/// then the only information there is, and it has to be enough.
#[test]
fn a_model_far_smaller_than_the_session_was_told_still_finishes() {
    use kerness::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort};
    use kerness::tooling::ToolSpec;
    use kerness::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Cramped {
        inner: Arc<ScriptedProvider>,
        refused: AtomicUsize,
    }
    impl Provider for Cramped {
        fn name(&self) -> &str {
            "cramped"
        }
        fn base(&self) -> &ProviderBase {
            self.inner.base()
        }
        fn chat(
            &self,
            model: &str,
            messages: &[Value],
            tools: Option<&[ToolSpec]>,
            effort: ReasoningEffort,
        ) -> kerness::Result<ProviderResponse> {
            self.chat_with_retries(model, messages, "", tools, effort)
        }
        fn chat_with_retries(
            &self,
            model: &str,
            messages: &[Value],
            purpose: &str,
            tools: Option<&[ToolSpec]>,
            effort: ReasoningEffort,
        ) -> kerness::Result<ProviderResponse> {
            // The summary of what is dropped has to fit somewhere, and it is a
            // request like any other; only turns are limited here.
            let size: usize = messages
                .iter()
                .map(|m| m["content"].as_str().unwrap_or_default().len())
                .sum();
            if purpose != "compaction" && size > 16_000 {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(Error::http(
                    400,
                    "https://offline.invalid",
                    "context length exceeded",
                ));
            }
            self.inner
                .chat_with_retries(model, messages, purpose, tools, effort)
        }
    }

    let temp = TempDir::new("cramped");
    let path = temp.write(
        "talk.md",
        "---\nname: talk\nloop: {max_rounds: 8, max_turns: 40}\ntools: []\n---\nTalk.\n",
    );
    let long = "word ".repeat(700);
    let inner = ScriptedProvider::new()
        .on("orchestrator turn", &["@Alice, go on."])
        .on("turn from Alice", &[&long])
        .on("compaction", &["Alice has said a great deal."])
        .on("final summary", &["Closed."])
        .shared();
    let provider = Arc::new(Cramped {
        inner: inner.clone(),
        refused: AtomicUsize::new(0),
    });
    let settings = config(&path.to_string_lossy(), "Talk", provider.clone());
    assert_eq!(settings.max_context_tokens, 256_000);
    let mut session = Session::new(settings).unwrap();
    session
        .add_agent(Agent::new("Alice").with_model("m"))
        .unwrap();
    session
        .add_agent(Agent::new("Mod").with_model("m").with_role("orchestrator"))
        .unwrap();

    let result = session.run().expect("each refusal is recovered from");
    assert_eq!(result.rounds_run, 8);
    assert_eq!(result.final_summary, "Closed.");
    let refused = provider.refused.load(Ordering::SeqCst);
    assert!((1..=4).contains(&refused), "refused {refused} time(s)");
}
