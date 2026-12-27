//! Agent harnesses as Markdown files.
//!
//! A harness says who works on a task, in what order, with what tools, and what has
//! to come out. The header of the file is a contract: it is checked before the first
//! request, and the run is held to it. The text under it is for the agents to read.
//!
//! ```no_run
//! let result = kerness::run("review", "The last commit")?;
//! println!("{}", result.fields["verdict"]);
//! # Ok::<(), kerness::Error>(())
//! ```
//!
//! - [`run`] takes a harness from the start to the end.
//! - A [`Session`] takes agents, tools, skills, servers and a policy from a program.
//! - A [`SessionRun`] can be watched, limited, stopped, saved, and taken up again.
//! - [`gameplan`] loads harness files, and [`harness`] is what they can say.
//! - [`Provider`], [`Channel`], [`memory::MemoryStore`] and [`ContextSource`] are the
//!   parts to replace. Each has a working default.
//!
//! Calls block, and there is no async runtime. Requests to models have threads of their
//! own, which is how several agents work at the same time and how a run is stopped in
//! the middle of one. Tools, channels and events are called on the thread that called
//! [`SessionRun::run`].
//!
//! The crate also has the `kerness` command in it, see [`cli`]. The guide is in the
//! repository: [the harness file], [Rust], [runs], [access and trust].
//!
//! [the harness file]: https://github.com/xwings/kerness/blob/main/docs/harness-file.md
//! [Rust]: https://github.com/xwings/kerness/blob/main/docs/rust.md
//! [runs]: https://github.com/xwings/kerness/blob/main/docs/runs.md
//! [access and trust]: https://github.com/xwings/kerness/blob/main/docs/access.md

pub mod access;
pub mod agent;
pub mod agent_runtime;
pub mod assets;
pub mod channel;
pub mod cli;
pub mod compaction;
pub mod context;
pub mod conversation;
pub mod error;
pub mod exec;
pub mod files;
pub mod gameplan;
pub mod harness;
pub mod http;
pub mod jsonschema;
pub mod logging;
pub mod mcp;
pub mod memory;
pub mod orchestrator;
mod outcome;
pub mod persona;
pub mod prompting;
pub mod provider;
pub mod pyfmt;
pub mod role;
pub mod session;
pub mod sessionfile;
pub mod skill;
pub mod stream;
pub mod tooling;
pub mod toolkit;
pub mod toolschema;
pub mod usage;
pub mod utils;
pub mod yaml;

#[cfg(test)]
mod testing;

pub use crate::agent::Agent;
pub use crate::channel::{Channel, ConsoleChannel, FileChannel, LogChannel, MultiChannel};
pub use crate::context::ContextSource;
pub use crate::conversation::{ChatMessage, Conversation, Message, Turn};
pub use crate::error::{Error, Result};
pub use crate::mcp::{McpAddress, McpServer};
pub use crate::memory::Memory;
pub use crate::orchestrator::AgentAssignment;
pub use crate::persona::PersonaConfig;
pub use crate::provider::{Provider, ProviderResponse, ReasoningEffort};
pub use crate::role::{Position, RoleConfig};
pub use crate::session::{
    ApprovalMode, ApprovalRequest, ContextToolHandler, ContextToolSpec, EventSink, PreflightAction,
    ResultDiagnostics, ResultIssue, ResultValidation, RunControl, RunDelta, RunDeltaSink, RunEvent,
    RunEventKind, RunInput, RunMode, RunOptions, RunOutcome, RunReason, Session, SessionConfig,
    SessionResult, SessionRun, StepOutcome, ToolContext, ToolIdentity, WaitReason,
};
pub use crate::stream::Delta;
pub use crate::tooling::{ToolCall, ToolHandler, ToolSpec};
pub use crate::toolkit::{ToolDispatcher, ToolResult};
pub use crate::toolschema::ToolDialect;

/// This release. The Python bindings expose the same string as
/// `kerness.__version__`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Run a harness on *topic* to its end: one of those built in, by name, a file by
/// its path, or the text of one.
///
/// ```no_run
/// let result = kerness::run("research", "Is WebAssembly ready for plugins?")?;
/// println!("{}", result.summary());
/// # Ok::<(), kerness::Error>(())
/// ```
///
/// Whatever the harness leaves open has its default, and what is said is printed
/// as it comes. To give the agents tools, to put a limit on what they may do or
/// spend, or to keep a run and go on with it, there is [`Session`].
///
/// # Errors
///
/// Whatever keeps a session from starting or from coming to its end. That a
/// harness asks for commands or files is one of those: see
/// [`SessionConfig::trust_harness`].
pub fn run(gameplan: impl Into<String>, topic: impl Into<String>) -> Result<SessionResult> {
    Session::new(SessionConfig {
        gameplan: gameplan.into(),
        topic: topic.into(),
        ..SessionConfig::default()
    })?
    .run()
}

/// The programs in the pages, compiled together with the documentation tests.
#[cfg(doctest)]
mod pages {
    #[doc = include_str!("../../../README.md")]
    struct Readme;

    #[doc = include_str!("../../../docs/rust.md")]
    struct Rust;
}
