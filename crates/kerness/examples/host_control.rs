//! A run that your program leads: it says who speaks next, watches what happens,
//! and closes with a result of its own, which is held against the harness. This
//! one is scripted, and needs no key and no network.
//!
//! ```sh
//! cargo run -p kerness --example host_control
//! ```

mod support;

use std::sync::Arc;

use kerness::usage::RunBudget;
use kerness::{
    Error, RunEvent, RunInput, RunMode, RunOptions, RunReason, Session, SessionConfig, StepOutcome,
    WaitReason,
};
use serde_json::json;

use support::Scripted;

const HARNESS: &str = "\
---
name: host-control
team:
  advisor: Recommend one thing, and say why.
result:
  summary: {type: str}
---

Answer the host's request.
";

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let provider = Scripted::new(&["Write-through keeps the invalidation rules simple."]);
    let session = Session::new(SessionConfig {
        gameplan: HARNESS.into(),
        topic: "Which cache policy should we use?".into(),
        provider: Some(provider.clone()),
        model: Some("offline-model".into()),
        // No file of notes to read or to write.
        memory: String::new(),
        ..SessionConfig::default()
    })?;

    // start consumes configuration. The host owns this handle until completion.
    let mut run = session.start(RunOptions {
        mode: RunMode::HostDriven,
        budget: RunBudget {
            max_provider_operations: Some(1),
            ..RunBudget::default()
        },
        event_sink: Some(Arc::new(|event: &RunEvent| {
            println!("event {}: {:?}", event.sequence, event.event);
            Ok(())
        })),
        ..RunOptions::default()
    })?;
    let control = run.control(); // A UI may retain this and call cancel().
    let mut asked = false;
    loop {
        match run.step(RunInput::Continue)? {
            StepOutcome::Progress => {}
            StepOutcome::Waiting {
                reason: WaitReason::Input,
            } if !asked => {
                asked = true;
                run.step(RunInput::SelectAgent {
                    agent: "advisor".into(),
                    instruction: "Recommend one cache policy.".into(),
                })?;
            }
            StepOutcome::Waiting {
                reason: WaitReason::Input,
            } => {
                // The host supplies the declared shape. Finish asks no model
                // for another answer or a judging pass.
                let outcome = run.step(RunInput::Finish {
                    result: json!({"summary": "Use write-through caching."}),
                })?;
                let StepOutcome::Finished { outcome } = outcome else {
                    return Err(Error::session("Finish did not complete the run").into());
                };
                assert_eq!(outcome.reason, RunReason::Completed);
                assert!(outcome.diagnostics.valid);
                assert_eq!(provider.calls(), 1);
                assert!(!control.is_cancelled());
                println!("Result: {}", outcome.result.fields["summary"]);
                println!("Usage: {}", serde_json::to_string(&outcome.usage)?);
                break;
            }
            other => return Err(Error::session(format!("Unexpected step: {other:?}")).into()),
        }
    }
    Ok(())
}
