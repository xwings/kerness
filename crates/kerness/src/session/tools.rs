//! The tools every session comes with, and what an agent is told about them.
//!
//! They are registered like any tool a host adds, so a gameplan's `tools:` list
//! narrows them the same way. What sets them apart is that some can never work
//! under a given policy: a session with nowhere to write has no use for an
//! editor. [`usable`] takes those out before a model sees them, because a tool
//! that always refuses costs a schema in every request and a wasted call from
//! every agent that tries it.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::{lock, remember, revise_memory, store_for, Memories};
use crate::access::AccessManager;
use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::exec::{self, CommandOutput};
use crate::files;
use crate::memory::MemoryFilter;
use crate::pyfmt;
use crate::stream::stopped;
use crate::tooling::{Arguments, ToolSpec};

/// The tool that runs commands. The run engine knows it by name, because a
/// command may have to wait for somebody's approval.
pub(super) const COMMAND_TOOL: &str = "cmd";

/// The tools that change files, registered when the policy opens a path.
pub(super) const WRITE_TOOLS: [&str; 2] = ["write_file", "edit_file"];

/// The tools for memory. `write_memory` and `edit_memory` are registered when
/// the session may write to it.
pub(super) const MEMORY_TOOLS: [&str; 3] = ["read_memory", "write_memory", "edit_memory"];

const READ_TOOLS: [&str; 4] = ["read_file", "list_dir", "find_files", "search_files"];

/// Whether *name* is that of a tool every session comes with.
pub(super) fn built_in(name: &str) -> bool {
    name == COMMAND_TOOL
        || [&WRITE_TOOLS[..], &MEMORY_TOOLS, &READ_TOOLS]
            .iter()
            .any(|tools| tools.contains(&name))
}

/// Leave out the built-in tools that could only refuse *actor*.
///
/// *approvable* says whether somebody can say yes to a command that is not
/// listed, *remembers* whether this agent has a memory, and *takes_notes*
/// whether it can add to that. A session with nothing to write has no write tools
/// of its own, so under those names it finds a host's, and leaves them alone.
pub(super) fn usable(
    mut tools: Vec<ToolSpec>,
    access: &AccessManager,
    approvable: bool,
    remembers: bool,
    takes_notes: bool,
    actor: &str,
) -> Vec<ToolSpec> {
    let ours = !access.policy().allowed_writes.is_empty();
    tools.retain(|tool| match tool.name.as_str() {
        COMMAND_TOOL => approvable || !access.command_list().is_empty(),
        name if ours && WRITE_TOOLS.contains(&name) => !access.writable_paths(actor).is_empty(),
        "read_memory" => remembers,
        name if MEMORY_TOOLS.contains(&name) => takes_notes,
        _ => true,
    });
    tools
}

/// Why a built-in tool that *names* lists is not there, when the policy is why.
///
/// `None` when nothing is missing, or when what is missing was never one of
/// ours. A list that asks for an editor in a session with nothing to edit would
/// otherwise be told to register one.
pub(super) fn closed(names: &[String], registered: &[String]) -> Option<String> {
    let missing: Vec<&str> = WRITE_TOOLS
        .into_iter()
        .filter(|tool| names.iter().any(|name| name == tool))
        .filter(|tool| !registered.iter().any(|name| name == tool))
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "{} cannot be offered, because nothing is writable in this session. Say what is: \
             access.write in the harness file, or allowed_writes in the AccessPolicy.",
            missing.join(" and ")
        )
    })
}

/// Where an agent works and what it may do there, for its system prompt.
///
/// An agent that has to find its limits by running into them spends a call on
/// each one. Empty for an agent with no tool this could matter to.
pub(super) fn workspace_block(
    tools: &[ToolSpec],
    access: &AccessManager,
    approvable: bool,
    actor: &str,
) -> String {
    let has = |names: &[&str]| tools.iter().any(|tool| names.contains(&tool.name.as_str()));
    let (reads, writes, runs) = (has(&READ_TOOLS), has(&WRITE_TOOLS), has(&[COMMAND_TOOL]));
    if !(reads || writes || runs) {
        return String::new();
    }
    let mut lines = vec![format!(
        "You work in {}. Relative paths start there.",
        access.workspace_for(actor).display()
    )];
    if writes {
        lines.push(format!(
            "You may write under: {}.",
            access.writable_paths(actor).join(", ")
        ));
    } else if reads {
        lines.push("Files are read-only.".to_string());
    }
    if runs {
        let listed = access.command_list();
        lines.push(match (listed.is_empty(), approvable) {
            (true, _) => "Every command needs approval before it runs.".to_string(),
            (_, true) => format!("Commands you may run: {listed}. Others need approval."),
            (_, false) => format!("Commands you may run: {listed}. Others are refused."),
        });
    }
    format!("\n\n## Workspace\n{}", lines.join("\n"))
}

/// Run a command and report the attempt through the channel.
///
/// The channel owns where output goes and how it is presented. Printing
/// straight to stdout would mean a session configured with a `FileChannel` or a
/// caller's own remote channel recorded every turn *except* the commands agents
/// actually ran. An unnamed actor is a direct call by the host program, which
/// nobody needs told about.
pub(super) fn run_and_log(
    access: &Mutex<AccessManager>,
    channel: &dyn Channel,
    command: &str,
    cwd: Option<&Path>,
    timeout: Option<Duration>,
    actor: &str,
) -> Result<CommandOutput> {
    let manager = lock(access).clone();
    // A command with no working directory of its own starts at the session
    // workspace, so a confined session's commands are *in* the confinement
    // rather than merely unable to name their way out of it.
    let cwd = cwd.unwrap_or_else(|| manager.workspace_for(actor));
    let outcome = exec::run_captured(&manager, command, Some(cwd), timeout, actor, &stopped);
    if actor.is_empty() {
        return outcome;
    }
    log_command(channel, command, actor, &outcome)?;
    outcome
}

pub(super) fn log_command<T>(
    channel: &dyn Channel,
    command: &str,
    actor: &str,
    outcome: &Result<T>,
) -> Result<()> {
    let status = match outcome {
        Ok(_) => "approved",
        Err(Error::AccessDenied(_)) => "denied",
        Err(_) => "failed",
    };
    channel.send_system(&format!("[Command:{status}] {actor}: {command}"))
}

/// The command a `cmd` call asks for, and how long it may take.
pub(super) fn command_call(arguments: &Arguments) -> (String, Duration) {
    let timeout = arguments
        .get("timeout_sec")
        .and_then(Value::as_f64)
        .filter(|seconds| *seconds >= 1.0)
        .map_or(exec::DEFAULT_TIMEOUT, |seconds| {
            Duration::from_secs_f64(seconds.min(exec::MAX_TIMEOUT.as_secs_f64()))
        });
    (argument(arguments, "command"), timeout)
}

/// One string argument as the model supplied it.
fn argument(arguments: &Arguments, name: &str) -> String {
    arguments.get(name).map(pyfmt::str).unwrap_or_default()
}

/// One count, or *fallback* when the model left it out.
fn number(arguments: &Arguments, name: &str, fallback: usize) -> usize {
    arguments
        .get(name)
        .and_then(Value::as_f64)
        .filter(|value| *value >= 1.0)
        .map_or(fallback, |value| value as usize)
}

fn flag(arguments: &Arguments, name: &str) -> bool {
    arguments.get(name).is_some_and(pyfmt::truthy)
}

/// The directory to look in, which is the workspace when none is named.
fn place(arguments: &Arguments) -> String {
    let path = argument(arguments, "path");
    if path.trim().is_empty() {
        ".".to_string()
    } else {
        path
    }
}

/// A tool that acts on files as the calling agent.
fn file_tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    access: &Arc<Mutex<AccessManager>>,
    run: impl Fn(&AccessManager, &Arguments, &str) -> Result<String> + Send + Sync + 'static,
) -> ToolSpec {
    let access = Arc::clone(access);
    ToolSpec::new(
        name,
        description,
        json!({"type": "object", "properties": properties, "required": required}),
        Arc::new(move |arguments: &Arguments, actor: &str| {
            let manager = lock(&access).clone();
            run(&manager, arguments, actor)
        }),
    )
    .with_actor()
}

/// Build the tools a session comes with: commands, files, and memory.
///
/// These take the calling agent's name because the access prompt, the command
/// log, and per-agent memory all identify who asked; `add_tool` handlers do
/// not, so the specs are built here rather than through the public method.
///
/// `write_file` and `edit_file` are registered only where the policy opens
/// something to them. `write_memory` is registered only for a writing session,
/// and `edit_memory` only for one whose store also answers
/// [`budget`](crate::memory::MemoryStore::budget). Advertising a tool whose
/// every call would be discarded is worse than not offering it, and under a
/// store that keeps notes as they were written every revision is refused.
pub(super) fn default_tools(
    access: &Arc<Mutex<AccessManager>>,
    memories: &Arc<Mutex<Memories>>,
    channel: &Arc<dyn Channel>,
    memory_write: bool,
    memory_filter: Option<&Arc<dyn MemoryFilter>>,
) -> Vec<ToolSpec> {
    let path = json!({
        "type": "string",
        "description": "File path, relative to your workspace.",
    });
    let directory = json!({
        "type": "string",
        "description": "Directory to look in. The whole workspace when left out.",
    });
    let mut tools = vec![
        ToolSpec::new(
            COMMAND_TOOL,
            "Run one command and return what it wrote. There is no shell, so pipes, \
             redirection, && and variables are passed on as plain text.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The program and its arguments, quoted as in a shell.",
                    },
                    "timeout_sec": {
                        "type": "integer",
                        "description": format!(
                            "Seconds to allow, at most {}. Default {}.",
                            exec::MAX_TIMEOUT.as_secs(),
                            exec::DEFAULT_TIMEOUT.as_secs()
                        ),
                    },
                },
                "required": ["command"],
            }),
            {
                let access = Arc::clone(access);
                let channel = Arc::clone(channel);
                Arc::new(move |arguments: &Arguments, actor: &str| {
                    let (command, timeout) = command_call(arguments);
                    run_and_log(
                        &access,
                        channel.as_ref(),
                        &command,
                        None,
                        Some(timeout),
                        actor,
                    )
                    .map(|output| output.for_agent())
                })
            },
        )
        .with_actor(),
        file_tool(
            "read_file",
            "Read a text file. Every line comes after its number and a tab, which are not \
             part of the file.",
            json!({
                "path": path,
                "offset": {"type": "integer", "description": "First line to read. Default 1."},
                "limit": {
                    "type": "integer",
                    "description": format!("Lines to read. Default {}.", files::DEFAULT_PAGE_LINES),
                },
            }),
            &["path"],
            access,
            |access, arguments, actor| {
                files::read_page(
                    access,
                    &argument(arguments, "path"),
                    number(arguments, "offset", 1),
                    number(arguments, "limit", files::DEFAULT_PAGE_LINES),
                    actor,
                )
            },
        ),
        file_tool(
            "list_dir",
            "List a directory. A name ending in / is a directory itself.",
            json!({"path": directory}),
            &[],
            access,
            |access, arguments, actor| files::list(access, &place(arguments), actor),
        ),
        file_tool(
            "find_files",
            "Find files by glob: *.rs matches at any depth, src/**/test_*.py from the \
             directory searched. Files that .gitignore excludes are left out.",
            json!({
                "pattern": {"type": "string", "description": "The glob."},
                "path": directory,
            }),
            &["pattern"],
            access,
            |access, arguments, actor| {
                files::find(
                    access,
                    &argument(arguments, "pattern"),
                    &place(arguments),
                    actor,
                )
            },
        ),
        file_tool(
            "search_files",
            "Search file contents line by line for a regular expression. Each match is \
             returned as path:line: text. Files that .gitignore excludes are left out.",
            json!({
                "pattern": {"type": "string", "description": "The regular expression."},
                "path": directory,
                "glob": {"type": "string", "description": "Search only files matching this glob."},
                "ignore_case": {"type": "boolean", "description": "Default false."},
            }),
            &["pattern"],
            access,
            |access, arguments, actor| {
                let glob = argument(arguments, "glob");
                files::search(
                    access,
                    &argument(arguments, "pattern"),
                    &place(arguments),
                    (!glob.is_empty()).then_some(glob.as_str()),
                    flag(arguments, "ignore_case"),
                    actor,
                )
            },
        ),
    ];

    if !lock(access).policy().allowed_writes.is_empty() {
        tools.push(file_tool(
            WRITE_TOOLS[0],
            "Create a file, or replace one whole. Missing directories are created. To \
             change part of a file, use edit_file.",
            json!({
                "path": path,
                "content": {"type": "string", "description": "Everything the file is to hold."},
            }),
            &["path", "content"],
            access,
            |access, arguments, actor| {
                files::write(
                    access,
                    &argument(arguments, "path"),
                    &argument(arguments, "content"),
                    actor,
                )
            },
        ));
        tools.push(file_tool(
            WRITE_TOOLS[1],
            "Replace text in a file. old_text has to match the file exactly, indentation \
             included, and to occur once unless replace_all is set.",
            json!({
                "path": path,
                "old_text": {"type": "string", "description": "The text to replace."},
                "new_text": {"type": "string", "description": "What to put there instead."},
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence. Default false.",
                },
            }),
            &["path", "old_text", "new_text"],
            access,
            |access, arguments, actor| {
                files::edit(
                    access,
                    &argument(arguments, "path"),
                    &argument(arguments, "old_text"),
                    &argument(arguments, "new_text"),
                    flag(arguments, "replace_all"),
                    actor,
                )
            },
        ));
    }

    tools.push(
        ToolSpec::new(
            "read_memory",
            "Read this session's memory and return it as written.",
            json!({"type": "object", "properties": {}}),
            {
                let memories = Arc::clone(memories);
                Arc::new(move |_arguments: &Arguments, actor: &str| {
                    let (store, scope) = store_for(&memories, actor);
                    let content = store.read(&scope)?.trim().to_string();
                    Ok(if content.is_empty() {
                        "(memory is empty)".to_string()
                    } else {
                        content
                    })
                })
            },
        )
        .with_actor(),
    );

    if memory_write {
        tools.push(
            ToolSpec::new(
                "write_memory",
                "Append a note to this session's memory, which every agent \
                 in the session reads. The note is stored as written: include \
                 whoever and whenever matters, because nothing is added around \
                 it. A session may filter what it keeps, so a note is not \
                 guaranteed to be stored.",
                json!({
                    "type": "object",
                    "properties": {
                        "note": {"type": "string", "description": "The note to store, as written."}
                    },
                    "required": ["note"],
                }),
                {
                    let memories = Arc::clone(memories);
                    let filter = memory_filter.cloned();
                    Arc::new(move |arguments: &Arguments, actor: &str| {
                        let stored = remember(
                            &memories,
                            filter.as_ref(),
                            actor,
                            &argument(arguments, "note"),
                        )?;
                        Ok(if stored {
                            "Saved to memory.".to_string()
                        } else {
                            "Not saved: this session did not keep that note.".to_string()
                        })
                    })
                },
            )
            .with_actor(),
        );

        if let Some(budget) = lock(memories).store.budget() {
            tools.push(
                ToolSpec::new(
                    "edit_memory",
                    format!(
                        "Revise this session's memory, which is capped at {budget} \
                         characters. `old_text` is any fragment appearing in exactly \
                         one stored entry and is how that entry is found; giving a \
                         fragment that matches none or several changes nothing and \
                         says so. `new_text` replaces that entry whole — not just \
                         the fragment — and leaving it out removes the entry \
                         instead. Use this when a write is refused for want of \
                         room: merge two overlapping entries into one shorter \
                         entry, or remove one that no longer matters, then write \
                         the note again.",
                    ),
                    json!({
                        "type": "object",
                        "properties": {
                            "old_text": {
                                "type": "string",
                                "description": "A fragment appearing in exactly one stored entry.",
                            },
                            "new_text": {
                                "type": "string",
                                "description": "The entry's replacement. Omit to remove the entry.",
                            },
                        },
                        "required": ["old_text"],
                    }),
                    {
                        let memories = Arc::clone(memories);
                        let filter = memory_filter.cloned();
                        Arc::new(move |arguments: &Arguments, actor: &str| {
                            let new = argument(arguments, "new_text");
                            let revised = revise_memory(
                                &memories,
                                filter.as_ref(),
                                actor,
                                &argument(arguments, "old_text"),
                                &new,
                            )?;
                            Ok(match (revised, new.trim().is_empty()) {
                                (true, true) => "Entry removed from memory.".to_string(),
                                (true, false) => "Entry replaced in memory.".to_string(),
                                (false, _) => {
                                    "Not changed: this session did not keep that revision."
                                        .to_string()
                                }
                            })
                        })
                    },
                )
                .with_actor(),
            );
        }
    }

    tools
}
