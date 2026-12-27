//! The `kerness` command: a harness file, run from a shell.
//!
//! A front end and nothing more. It does what any program can do with
//! [`Session`](crate::session::Session) and [`SessionRun`](crate::session::SessionRun),
//! for a person at a terminal, for a script and for a pipeline.

use std::ffi::OsString;
use std::io::Write as _;

mod args;
mod console;
mod fetch;
mod inspect;
mod run;
mod screen;
mod serve;

use crate::gameplan::list_builtin_gameplans;
use crate::utils::closest;
use args::{describe, parse, switch, Flag, Parsed};

/// The run did what it set out to do.
const COMPLETED: i32 = 0;
/// It started, and did not get to its end.
const STOPPED_SHORT: i32 = 1;
/// Nothing was run.
const NOTHING_RUN: i32 = 2;
/// It was stopped from the keyboard: what a shell reports for that signal.
const INTERRUPTED: i32 = 130;

struct Command {
    name: &'static str,
    words: &'static str,
    /// One line for the list of commands.
    about: &'static str,
    /// The rest of what there is to know.
    more: &'static str,
    flags: &'static [&'static Flag],
    run: fn(&Parsed) -> Result<i32, String>,
}

static HELP: Flag = switch("help", Some('h'), "Print this");

static COMMANDS: [Command; 7] = [
    Command {
        name: "run",
        words: "<harness> [task…]",
        about: "Run a harness on a task",
        more: "What is piped in is added to the task: git diff | kerness run ./review.md

The answer goes to standard output, everything else to standard error. The exit
code is 0 when the run was completed, 1 when it stopped short of that, 2 when
nothing was run, and 130 when it was stopped with Ctrl-C.",
        flags: &run::RUN,
        run: run::run,
    },
    Command {
        name: "chat",
        words: "<harness> [message…]",
        about: "Run it, and go on talking to it",
        more: "Ctrl-C stops what is going on, and Ctrl-D or /exit ends the chat.",
        flags: &run::CHAT,
        run: run::chat,
    },
    Command {
        name: "mcp",
        words: "<harness…>",
        about: "Offer harnesses as tools to another agent",
        more: "This is a server for the Model Context Protocol on standard input and output,
and another program starts it. For Claude Code:
  claude mcp add review -- kerness mcp review --minutes 20
For others, name kerness as the command, and mcp review as its arguments.

Nobody can be asked while it runs. What a harness file asks for is granted with
--trust or left out, and an agent runs no command that --allow does not name. A
call ends after an hour, unless --minutes or --budget sets another limit.",
        flags: &serve::FLAGS,
        run: serve::serve,
    },
    Command {
        name: "check",
        words: "<harness>",
        about: "Say what a harness would do, and whether it can",
        more: "Nothing is sent to a model.",
        flags: &inspect::CHECK,
        run: inspect::check,
    },
    Command {
        name: "new",
        words: "<file>",
        about: "Write a harness file to start from",
        more: "",
        flags: &inspect::NEW,
        run: inspect::new,
    },
    Command {
        name: "list",
        words: "",
        about: "Say what comes built in",
        more: "",
        flags: &[],
        run: inspect::list,
    },
    Command {
        name: "show",
        words: "<harness>",
        about: "Print a harness file",
        more: "",
        flags: &[],
        run: inspect::show,
    },
];

/// Run the command line *args*, without the name of the program, and return the
/// exit code.
pub fn main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let args = args.into_iter();
    let args = args.map(|arg| arg.to_string_lossy().into_owned());
    match dispatch(args.collect()) {
        Ok(code) => code,
        // Whoever pressed Ctrl-C at a question knows why nothing was run.
        Err(_) if console::interrupted() => INTERRUPTED,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "kerness: {message}");
            NOTHING_RUN
        }
    }
}

fn dispatch(mut args: Vec<String>) -> Result<i32, String> {
    let first = args.first().cloned().unwrap_or_default();
    let command = match first.as_str() {
        "" | "-h" | "--help" | "help" => {
            match args.get(1) {
                Some(name) => print(&manual(known(name)?)),
                None => print(&overview()),
            }
            return Ok(COMPLETED);
        }
        "-V" | "--version" | "version" => {
            print(&format!("kerness {}\n", crate::VERSION));
            return Ok(COMPLETED);
        }
        // What a harness file with a first line of its own is started as.
        path if path.contains('/') || path.ends_with(".md") => known("run")?,
        name => {
            let command = known(name)?;
            args.remove(0);
            command
        }
    };
    let mut flags = command.flags.to_vec();
    flags.push(&HELP);
    let parsed = parse(&flags, args)?;
    if parsed.has(HELP.long) {
        print(&manual(command));
        return Ok(COMPLETED);
    }
    (command.run)(&parsed)
}

fn known(name: &str) -> Result<&'static Command, String> {
    let names = || COMMANDS.iter().map(|command| command.name);
    if let Some(command) = COMMANDS.iter().find(|command| command.name == name) {
        return Ok(command);
    }
    let guess = if list_builtin_gameplans().iter().any(|known| known == name) {
        format!(" To run the harness of that name: kerness run {name}")
    } else {
        closest(name, names())
            .map(|near| format!(" Did you mean {near}?"))
            .unwrap_or_default()
    };
    Err(format!(
        "There is no command {name}.{guess}\nThere are {}. More is under kerness help.",
        names().collect::<Vec<_>>().join(", ")
    ))
}

fn overview() -> String {
    let left = |command: &Command| format!("{} {}", command.name, command.words);
    let widest = COMMANDS.iter().map(|command| left(command).chars().count());
    let widest = widest.max().unwrap_or_default();
    let commands = COMMANDS.iter().map(|command| {
        let left = left(command);
        format!("  {left:widest$}  {}\n", command.about)
    });
    let commands: String = commands.collect();
    format!(
        "Kerness {} runs agent harnesses: Markdown files that say who works\non a task, in what \
         order, with what tools, and what comes out.\n\nUsage: kerness <command> \
         [options]\n\n{commands}\nA harness is the name of a built-in one, such as debate, the \
         path of a file,\nsuch as ./review.md, or an address, such as \
         https://example.com/review.md. The\noptions of a command are under kerness help \
         <command>.\n",
        crate::VERSION
    )
}

fn manual(command: &Command) -> String {
    let Command {
        name,
        words,
        about,
        more,
        flags,
        ..
    } = command;
    let mut flags = flags.to_vec();
    flags.push(&HELP);
    let gap = if more.is_empty() { "" } else { "\n" };
    let usage = format!("kerness {name} {words}");
    format!(
        "{about}\n\nUsage: {} [options]\n\n{}{gap}{more}{gap}",
        usage.trim_end(),
        describe(&flags)
    )
}

/// Print on standard output. A reader that is gone needs no more of it.
fn print(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}
