# Rust

The kernel is a crate. It needs Rust 1.88, no async runtime and no system
libraries:

```toml
[dependencies]
kerness = { git = "https://github.com/xwings/kerness" }
```

```rust,no_run
fn main() -> kerness::Result<()> {
    let result = kerness::run("debate", "Should this service cache its reads?")?;

    println!("{}", result.summary());
    println!("{}", result.fields["consensus"]);
    Ok(())
}
```

The first argument is the name of a built-in harness, the path of a file, or the
[harness itself](harness-file.md) as a text of several lines, such as
`include_str!("triage.md")`. The model is the one the file names, or
`KERNESS_MODEL`. See [models](models.md).

`SessionResult` has what came out: `summary()`, the declared `fields` as JSON values,
the whole `history`, and `end_reason`.

## A session

`kerness::run` is short for a `Session` with nothing but its defaults. To set
anything, or to give the agents tools, make the session yourself:

```rust,no_run
use std::sync::Arc;

use kerness::access::AccessPolicy;
use kerness::tooling::Arguments;
use kerness::{Agent, Session, SessionConfig};
use serde_json::json;

fn main() -> kerness::Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "review".to_string(),
        topic: "The last commit".to_string(),
        model: Some("anthropic/claude-sonnet-5-6".to_string()),
        access_policy: Some(AccessPolicy {
            allowed_commands: vec!["git show*".to_string()],
            ..AccessPolicy::new()
        }),
        ..Default::default()
    })?;

    // The team of the file, with a better model for whoever decides.
    for mut agent in session.team() {
        if agent.name == "lead" {
            agent.model = Some("anthropic/claude-opus-5-6".to_string());
        }
        session.add_agent(agent)?;
    }
    session.add_agent(Agent::new("performance").with_role("Look for what it makes slower."))?;

    session.add_tool(
        "coverage",
        "Say how much of a file the tests cover, in percent.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        }),
        Arc::new(|arguments: &Arguments, _agent: &str| {
            let path = arguments["path"].as_str().unwrap_or_default();
            Ok(format!("{path}: 81.5"))
        }),
    )?;

    let result = session.run()?;
    println!("{}", result.fields["verdict"]);
    Ok(())
}
```

The arguments of a tool are checked against its schema before the function is called.
An error that it returns goes to the model, which can try something else. A tool runs
with the rights of your program: [an access policy](access.md) limits the tools that
come with Kerness, and not yours.

Agents without a policy read the directory the program was started in, and that is
all. A harness file that asks for more is refused until `trust_harness` or a policy
decides about it.

## Watching it, and going on

`session.start` hands over a run that you can follow, stop, save and go on with. This
one prints the words as they are written:

```rust,no_run
use std::io::Write as _;
use std::sync::Arc;

use kerness::{Delta, MultiChannel, RunDelta, RunOptions, Session, SessionConfig};

fn main() -> kerness::Result<()> {
    let session = Session::new(SessionConfig {
        gameplan: "solo".to_string(),
        topic: "What does this project do?".to_string(),
        // Nobody else needs to print what is said.
        channel: Some(Arc::new(MultiChannel::new(Vec::new()))),
        ..Default::default()
    })?;
    let mut run = session.start(RunOptions {
        delta_sink: Some(Arc::new(|piece: &RunDelta| {
            if let Delta::Text(text) = &piece.delta {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
        })),
        ..Default::default()
    })?;
    run.run()?;
    run.follow_up("And who is it for?")?;
    let outcome = run.run()?;
    println!("\n{}", outcome.usage.totals.provider_operations);
    Ok(())
}
```

Budgets, cancelling, sessions on disk and leading a run yourself are under
[runs](runs.md).

## The parts to replace

Everything that a session talks to is a trait with a working default:

| Trait | What it stands for | What you have to write |
| --- | --- | --- |
| `Provider` | A model. | `name`, `base` and `chat`: one request, one answer. Retries, budgets and tool calls come on top. |
| `Channel` | Where to show what is said. | `send`. |
| `memory::MemoryStore` | Where notes are kept. | `read` and `append`. |
| `ContextSource` | Background that every agent is given. | One function. |
| `access::ApprovePrompt` | Who decides about a command that is not listed. | One function, or a closure. |
| `logging::Logger` | Where warnings go. | `log`. |

The examples have one of most of them. They need a key in the environment, except for
`offline_debate`, `host_control` and `resume_approval`:

```sh
cargo run -p kerness --example offline_debate
```

| Example | What it shows |
| --- | --- |
| [`chat`](../crates/kerness/examples/chat.rs) | A conversation, printed while it is written. |
| [`debate`](../crates/kerness/examples/debate.rs) | Models of two providers against each other. |
| [`custom_tool`](../crates/kerness/examples/custom_tool.rs) | A function as a tool. |
| [`custom_channel`](../crates/kerness/examples/custom_channel.rs) | What is said, as lines of JSON. |
| [`structured_output`](../crates/kerness/examples/structured_output.rs) | An answer as a type of yours. |
| [`host_control`](../crates/kerness/examples/host_control.rs) | A run that the program leads. |
| [`resume_approval`](../crates/kerness/examples/resume_approval.rs) | Waiting for a yes, across a restart. |

## Without the command

The crate has the `kerness` command in it, as a small binary. A program that uses the
crate as a library does not build it.
