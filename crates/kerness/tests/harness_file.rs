//! One file is the whole harness: its cast, its models, what it may touch.
//!
//! A harness that needed a program written around it before it did anything was
//! a configuration format. These tests run files and nothing else, and hold the
//! line that comes with it: a file can say who works and ask for what they need,
//! and it cannot give them anything.

mod common;

use std::sync::Arc;

use serde_json::json;

use common::{
    config, refusal, tool_call_reply, RecordingChannel, ScriptedProvider, TempDir, ToolProvider,
};
use kerness::access::AccessPolicy;
use kerness::agent::Agent;
use kerness::provider::{Provider, ProviderResponse, ReasoningEffort};
use kerness::session::{Session, SessionConfig};
use kerness::toolschema::ToolDialect;

const REVIEW: &str = "---
name: review
model: fast
reasoning_effort: low
language: Dutch
persona: You are blunt.
team:
  Security: You look for ways to break it.
  Reader:
    role: You look for what the next maintainer trips over.
    model: slow
    reasoning_effort: max
    language: English
  Lead: You settle which findings stand.
loop:
  phases:
    - {name: look, agents: [Security, Reader], parallel: true}
    - {name: settle, agents: [Lead]}
tools: []
---

# Review

Only findings that can be shown.
";

/// A session on *harness*, with the workspace somewhere else than the file.
fn session(
    temp: &TempDir,
    harness: &str,
    provider: Arc<dyn Provider>,
    adjust: impl FnOnce(&mut SessionConfig),
) -> kerness::Result<Session> {
    let path = temp.write("harness/harness.md", harness);
    let mut settings = SessionConfig {
        channel: Some(RecordingChannel::new()),
        ..config(&path.to_string_lossy(), "the login form", provider)
    };
    adjust(&mut settings);
    Session::new(settings)
}

#[test]
fn a_file_brings_its_own_cast_with_their_jobs_models_and_manners() {
    let temp = TempDir::new("cast");
    let provider = ScriptedProvider::new().fallback(&["Noted."]).shared();
    let mut session = session(&temp, REVIEW, provider.clone(), |_| {}).expect("it loads");
    assert_eq!(
        session
            .team()
            .iter()
            .map(|agent| agent.name.as_str())
            .collect::<Vec<_>>(),
        ["Security", "Reader", "Lead"]
    );

    session.run().expect("the file says everything it needs");

    let security = provider.last_call_for("turn from Security").unwrap();
    let reader = provider.last_call_for("turn from Reader").unwrap();
    let lead = provider.last_call_for("turn from Lead").unwrap();
    // The file's defaults, and the options one of them sets for itself.
    assert_eq!(
        (security.model.as_str(), security.effort),
        ("fast", ReasoningEffort::Low)
    );
    assert_eq!(
        (reader.model.as_str(), reader.effort),
        ("slow", ReasoningEffort::Max)
    );
    assert!(security.system().contains("Respond in Dutch."));
    assert!(reader.system().contains("Respond in English."));
    assert!(lead.system().contains("Persona: You are blunt."));
    // Each has its own job, and knows which of the names it goes by.
    let begins = |call: &common::Call, text: &str| {
        assert!(call.system().starts_with(text), "{}", call.system());
    };
    begins(
        &security,
        "You are Security. You look for ways to break it.",
    );
    begins(&lead, "You are Lead. You settle which findings stand.");
    assert!(security
        .system()
        .contains("Only findings that can be shown."));
}

/// What a harness always does it can say itself, and then it needs no argument.
#[test]
fn a_file_can_bring_its_own_task() {
    let temp = TempDir::new("topic");
    let harness = "---\nname: solo\ntopic: Water the plants.\n---\nWork on {topic}\n";
    for (given, expected) in [
        ("", "Water the plants."),
        ("Feed the cat.", "Feed the cat."),
    ] {
        let provider = ScriptedProvider::new().fallback(&["Done."]).shared();
        let mut session = session(&temp, harness, provider.clone(), |settings| {
            settings.model = Some("m".to_string());
            settings.topic = given.to_string();
        })
        .expect("it loads");
        let result = session.run().expect("it has something to do");
        assert_eq!(result.topic, expected);
        let call = &provider.calls()[0];
        assert_eq!(call.last()["content"], expected);
        assert!(call.system().contains(&format!("Work on {expected}")));
    }
}

#[test]
fn what_the_caller_says_wins_over_the_file() {
    let temp = TempDir::new("override");
    let provider = ScriptedProvider::new().fallback(&["Noted."]).shared();
    let mut session = session(&temp, REVIEW, provider.clone(), |settings| {
        settings.model = Some("mine".to_string());
        settings.reasoning_effort = Some(ReasoningEffort::Medium);
        settings.language = Some("Frisian".to_string());
        settings.persona = Some("You are kind.".to_string());
    })
    .expect("it loads");
    session.run().expect("a scripted run cannot fail");

    let lead = provider.last_call_for("turn from Lead").unwrap();
    assert_eq!(
        (lead.model.as_str(), lead.effort),
        ("mine", ReasoningEffort::Medium)
    );
    assert!(lead.system().contains("Persona: You are kind."));
    assert!(lead.system().contains("Respond in Frisian."));
    // One agent's own option is closer to it than the session's default.
    let reader = provider.last_call_for("turn from Reader").unwrap();
    assert_eq!(reader.model, "slow");
}

#[test]
fn seating_anybody_leaves_the_cast_to_the_caller() {
    let temp = TempDir::new("mine");
    let provider = ScriptedProvider::new().fallback(&["Noted."]).shared();
    let mut taken = session(&temp, REVIEW, provider.clone(), |_| {}).expect("it loads");
    // The file's own, one of them on another model.
    for mut agent in taken.team() {
        if agent.name == "Lead" {
            agent.model = Some("careful".to_string());
        }
        taken.add_agent(agent).expect("add agent");
    }
    taken.run().expect("a scripted run cannot fail");
    assert_eq!(provider.call_count(), 3);
    assert_eq!(
        provider.last_call_for("turn from Lead").unwrap().model,
        "careful"
    );

    // Somebody else entirely, whom the file's phases do not know.
    let mut other = session(&temp, REVIEW, provider.clone(), |_| {}).expect("it loads");
    other.add_agent(Agent::new("Dana")).expect("add agent");
    let error = other.run().expect_err("nobody looks").to_string();
    assert!(error.contains("seated: Dana"), "{error}");

    let leader = Agent::new("Boss").with_role("orchestrator");
    let mut nobody = session(&temp, REVIEW, provider.clone(), |_| {}).expect("it loads");
    nobody.add_agent(leader).expect("add agent");
    let error = nobody.run().expect_err("nobody to lead").to_string();
    assert!(error.contains("session.team() returns it"), "{error}");
}

const BUILD: &str = "---
name: build
model: m
access:
  read: [../notes]
  write: [src]
  commands: [\"touch *\"]
---

Do it.
";

/// Asks for one of each, and then reports what it was told.
fn reaching(temp: &TempDir) -> Arc<ToolProvider> {
    let notes = temp.str_join("notes/plan.txt");
    let call = |name: &str, arguments| tool_call_reply(name, arguments, "c");
    ToolProvider::new(
        ToolDialect::Openai,
        vec![
            call("read_file", json!({"path": notes})),
            call(
                "write_file",
                json!({"path": "src/new.txt", "content": "made"}),
            ),
            call("cmd", json!({"command": "touch src/ran.txt"})),
            call(
                "write_file",
                json!({"path": "other.txt", "content": "outside"}),
            ),
            call("cmd", json!({"command": "rm src/new.txt"})),
            ProviderResponse::text("Finished."),
        ],
    )
    .shared()
}

/// Everything the tools answered, in one text.
fn answers(provider: &ToolProvider) -> String {
    provider.calls().last().expect("it was asked").text()
}

/// The caller's own decision, which here is a place to work and nothing more.
fn confined(temp: &TempDir) -> AccessPolicy {
    temp.write("work/src/.keep", "");
    temp.write("notes/plan.txt", "THE PLAN");
    AccessPolicy {
        workspace: Some(temp.str_join("work")),
        ..AccessPolicy::new()
    }
}

#[test]
fn a_file_that_asks_for_access_does_not_run_until_somebody_has_decided() {
    let temp = TempDir::new("undecided");
    let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
    let error = refusal(session(&temp, BUILD, provider.clone(), |_| {}));
    for expected in [
        "'build' asks for access that nobody has granted",
        "- read ../notes",
        "- write under src",
        "- run touch *",
        "trust_harness",
        "access_policy",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(provider.call_count(), 0);
}

#[test]
fn a_trusted_file_gets_what_it_asked_for_and_nothing_else() {
    let temp = TempDir::new("trusted");
    let provider = reaching(&temp);
    let policy = confined(&temp);
    let mut session = session(&temp, BUILD, provider.clone(), |settings| {
        settings.trust_harness = true;
        settings.access_policy = Some(policy);
    })
    .expect("it was granted");
    session.run().expect("a scripted run cannot fail");

    let said = answers(&provider);
    assert!(said.contains("THE PLAN"), "{said}");
    // Its paths were the workspace's, not the file's own directory's.
    assert_eq!(temp.read("work/src/new.txt"), "made");
    assert!(temp.exists("work/src/ran.txt"));
    assert!(!temp.exists("work/other.txt"), "it asked for src alone");
    assert!(said.contains("Approval required for rm src/new.txt"));
}

/// The line that makes it safe to run a file somebody else wrote.
#[test]
fn a_file_nobody_trusts_grants_itself_nothing_under_the_callers_policy() {
    let temp = TempDir::new("untrusted");
    let provider = reaching(&temp);
    let policy = confined(&temp);
    let mut session = session(&temp, BUILD, provider.clone(), |settings| {
        settings.access_policy = Some(policy);
    })
    .expect("the caller's policy is a decision");
    session.run().expect("a scripted run cannot fail");

    let said = answers(&provider);
    assert!(!said.contains("THE PLAN"), "{said}");
    for made in ["work/src/new.txt", "work/src/ran.txt", "work/other.txt"] {
        assert!(!temp.exists(made), "{made}: {said}");
    }
    let offered = &provider.calls()[0].tools;
    for closed in ["write_file", "edit_file", "cmd"] {
        assert!(!offered.contains(&closed.to_string()), "{offered:?}");
    }
}

/// A memory is a file that is written to, so where it lies is not for a file
/// from elsewhere to say either.
#[test]
fn a_file_nobody_trusts_does_not_pick_what_is_written_as_memory() {
    let temp = TempDir::new("memory-request");
    let harness = "---\nname: noted\nmodel: m\nteam: {Ben: {memory: src/ben.md}}\n---\nNote it.\n";
    let run = |trusted: bool| {
        let provider = ToolProvider::new(
            ToolDialect::Openai,
            vec![
                tool_call_reply("write_memory", json!({"note": "by tool"}), "c"),
                ProviderResponse::text("Done.\n@MEMORY: by marker"),
            ],
        )
        .shared();
        let policy = confined(&temp);
        temp.write("work/src/ben.md", "HERE BEFORE\n");
        let mut session = session(&temp, harness, provider.clone(), |settings| {
            settings.trust_harness = trusted;
            settings.access_policy = Some(policy);
            settings.memory = String::new();
            settings.memory_write = true;
        })
        .expect("the caller's policy is a decision");
        session.run().expect("a scripted run cannot fail");
        let first = provider.calls()[0].clone();
        // What is there may be read: it is in the workspace like any other file.
        assert!(first.system().contains("HERE BEFORE"), "{}", first.system());
        assert!(first.tools.contains(&"read_memory".to_string()));
        (first, temp.read("work/src/ben.md"))
    };

    let (offered, kept) = run(false);
    assert_eq!(kept, "HERE BEFORE\n");
    assert!(!offered.tools.contains(&"write_memory".to_string()));
    assert!(
        !offered.system().contains("@MEMORY"),
        "{}",
        offered.system()
    );

    let (offered, kept) = run(true);
    assert!(
        kept.contains("by tool") && kept.contains("by marker"),
        "{kept}"
    );
    assert!(offered.tools.contains(&"write_memory".to_string()));

    let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
    let error = refusal(session(&temp, harness, provider, |settings| {
        settings.memory_write = true;
    }));
    assert!(
        error.contains("- keep the notes of Ben in src/ben.md"),
        "{error}"
    );
}

/// Being held to less needs nobody's permission, and never undoes the caller's
/// own list.
#[test]
fn the_hosts_a_file_names_hold_even_when_it_is_not_trusted() {
    let temp = TempDir::new("hosts");
    let harness = "---\nname: web\nmodel: m\naccess: {hosts: [good.example]}\n---\nGo.\n";
    let run = |hosts: &[&str], trusted: bool| {
        let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
        let policy = confined(&temp);
        let session = session(&temp, harness, provider, |settings| {
            settings.trust_harness = trusted;
            settings.access_policy = Some(AccessPolicy {
                allowed_commands: vec!["echo *".to_string()],
                allowed_hosts: hosts.iter().map(|host| host.to_string()).collect(),
                ..policy
            });
        })
        .expect("a narrower request is no request");
        ["good.example", "mine.example", "bad.example"].map(|host| {
            session
                .run_command(&format!("echo https://{host}/"), None, None, "")
                .is_ok()
        })
    };
    assert_eq!(run(&[], false), [true, false, false]);
    assert_eq!(run(&["mine.example"], false), [false, true, false]);
    assert_eq!(run(&["mine.example"], true), [true, true, false]);
}

#[test]
fn a_tool_the_policy_leaves_nothing_to_do_says_what_to_open() {
    let temp = TempDir::new("closed");
    let provider = ScriptedProvider::new().fallback(&["unused"]).shared();
    for (harness, who) in [
        (
            "---\nname: edit\nmodel: m\ntools: [read_file, write_file]\n---\nGo.\n",
            "Gameplan 'edit' lists tools and write_file cannot be offered",
        ),
        (
            "---\nname: edit\nmodel: m\nteam: {Ann: {tools: [edit_file]}}\n---\nGo.\n",
            "Agent 'Ann' lists tools and edit_file cannot be offered",
        ),
    ] {
        let error = session(&temp, harness, provider.clone(), |_| {})
            .expect("it loads")
            .run()
            .expect_err("nothing is writable")
            .to_string();
        assert!(error.contains(who), "{error}");
        assert!(
            error.contains("access.write in the harness file"),
            "{error}"
        );
    }
    assert_eq!(provider.call_count(), 0);
}

const SKILLED: &str = "---
name: skilled
model: m
skills: [./skills/house-style]
team:
  Ann: {role: ./roles/writer.md, persona: ./personas/dry.md}
---

Write it.
";

/// A harness and the files it is made of are one directory, and it works from
/// any other.
#[test]
fn a_harness_finds_its_own_files_beside_itself() {
    let temp = TempDir::new("beside");
    let policy = confined(&temp);
    temp.write("harness/roles/writer.md", "You write.\n");
    temp.write("harness/personas/dry.md", "## Persona\nBone dry.\n");
    temp.write(
        "harness/skills/house-style/SKILL.md",
        "---\nname: house-style\ndescription: How we write.\n---\n\nNo adjectives.\n",
    );
    let guide = temp.write(
        "harness/skills/house-style/references/guide.md",
        "THE GUIDE",
    );

    let run = |trusted: bool| {
        let provider = ToolProvider::new(
            ToolDialect::Openai,
            vec![
                tool_call_reply("Skill", json!({"name": "house-style"}), "c"),
                tool_call_reply(
                    "read_file",
                    json!({"path": guide.display().to_string()}),
                    "c",
                ),
                ProviderResponse::text("Finished."),
            ],
        )
        .shared();
        let mut session = session(&temp, SKILLED, provider.clone(), |settings| {
            settings.trust_harness = trusted;
            settings.access_policy = Some(policy.clone());
        })
        .expect("it loads");
        session.run().expect("every file was found");
        let system = provider.calls()[0].system();
        assert!(system.contains("You write."), "{system}");
        assert!(system.contains("Persona: Bone dry."), "{system}");
        answers(&provider)
    };

    // The skill is instructions, so it loads either way. What it brings along
    // is files on the caller's machine, and opens with the caller's trust.
    let untrusted = run(false);
    assert!(untrusted.contains("No adjectives."), "{untrusted}");
    assert!(!untrusted.contains("THE GUIDE"), "{untrusted}");
    assert!(run(true).contains("THE GUIDE"));
}
