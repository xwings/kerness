//! What agents may do on this machine, and how to let them do more.
//!
//! They read the files of the directory they work in, and that is all until
//! somebody says otherwise. This program lets them run one command more, which is
//! what the `agent-browser` skill needs to look things up on the web. A command
//! that is not on the list is refused, and the agent is told what would be
//! allowed instead.
//!
//! It needs the `agent-browser` command. Without it the calls fail, the agents
//! are told so, and they answer from what they know.
//!
//! ```sh
//! export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
//! cargo run -p kerness --example web_research
//! ```

use kerness::access::AccessPolicy;
use kerness::error::Result;
use kerness::session::{Session, SessionConfig};

fn main() -> Result<()> {
    let mut session = Session::new(SessionConfig {
        gameplan: "research".to_string(),
        topic: "Sub-agents: what they are, and how far their development is.\n\n\
                Use the agent-browser skill. Open two or three sources, and cite \
                each with its title and its full address."
            .to_string(),
        access_policy: Some(AccessPolicy {
            allowed_commands: vec!["agent-browser *".to_string()],
            ..AccessPolicy::new()
        }),
        ..Default::default()
    })?;
    session.add_skill("agent-browser")?;
    session.add_skill("fact-check")?;

    let result = session.run()?;

    println!("\n--- What could not be established ---");
    println!("{}", result.fields["limitations"]);
    Ok(())
}
