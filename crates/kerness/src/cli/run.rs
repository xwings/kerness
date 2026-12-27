//! `kerness run` and `kerness chat`: a harness file at work.
//!
//! Everything that can be wrong is found before anybody is asked anything, and
//! everybody is asked before anything is spent.

use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::args::{count, option, switch, Flag, Parsed};
use super::console::{self, Input, Interrupts, Terminal};
use super::screen::{self, Screen, Show, DIM, GREEN, YELLOW};
use super::{fetch, inspect, COMPLETED, INTERRUPTED, STOPPED_SHORT};
use crate::access::AccessPolicy;
use crate::agent::Agent;
use crate::gameplan::GameplanConfig;
use crate::harness::AccessSpec;
use crate::mcp::McpServer;
use crate::provider::{fallback_model, ReasoningEffort};
use crate::session::{
    absolute, ApprovalMode, RunControl, RunInput, RunOptions, RunOutcome, RunReason, Session,
    SessionConfig, SessionResult, SessionRun, StepOutcome, WaitReason, DEFAULT_MAX_CONTEXT_TOKENS,
};
use crate::sessionfile::load_snapshot;
use crate::toolkit::ToolResult;
use crate::usage::{BudgetMode, RunBudget};
use crate::utils::{closest, visible};

pub(super) static MODEL: Flag = option(
    "model",
    Some('m'),
    "MODEL",
    "provider/model for every agent, or for one: NAME=MODEL",
);
pub(super) static EFFORT: Flag = option(
    "effort",
    None,
    "LEVEL",
    "Thinking: minimal, low, medium, high, xhigh or max",
);
pub(super) static WORKSPACE: Flag = option(
    "workspace",
    Some('C'),
    "DIR",
    "Where the agents work (this directory unless given)",
);
pub(super) static READ: Flag = option("read", None, "PATH", "Let them read this too");
pub(super) static WRITE: Flag = option(
    "write",
    None,
    "PATH",
    "Let them create and change files here",
);
pub(super) static ALLOW: Flag = option(
    "allow",
    None,
    "COMMAND",
    "Let them run this command, such as 'cargo test*'",
);
pub(super) static MCP: Flag = option(
    "mcp",
    None,
    "NAME=SERVER",
    "Let them use an MCP server: its command or its URL",
);
pub(super) static TRUST: Flag = switch(
    "trust",
    None,
    "Grant all that the harness file asks for, unasked",
);
static SESSION: Flag = option(
    "session",
    Some('s'),
    "FILE",
    "Keep the run in FILE, or go on with the one in it",
);
pub(super) static MEMORY: Flag = option(
    "memory",
    None,
    "FILE",
    "Notes that they read and add to, from run to run",
);
pub(super) static ROUNDS: Flag = option("rounds", None, "N", "At most N rounds in every phase");
pub(super) static BUDGET: Flag = option(
    "budget",
    None,
    "TOKENS",
    "Stop once this many tokens are spent, such as 200k",
);
pub(super) static MINUTES: Flag = option("minutes", None, "N", "Stop after N minutes");
pub(super) static CONTEXT: Flag = option(
    "context",
    None,
    "TOKENS",
    "Keep each request below this, for a small model",
);
static JSON: Flag = switch("json", None, "Print the whole outcome as JSON");
static EVENTS: Flag = switch(
    "events",
    None,
    "Print all that happens, one JSON object to the line",
);
static QUIET: Flag = switch("quiet", Some('q'), "Print the answer and nothing else");

pub(super) static RUN: [&Flag; 17] = [
    &MODEL, &EFFORT, &CONTEXT, &WORKSPACE, &READ, &WRITE, &ALLOW, &MCP, &TRUST, &SESSION, &MEMORY,
    &ROUNDS, &BUDGET, &MINUTES, &JSON, &EVENTS, &QUIET,
];
pub(super) static CHAT: [&Flag; 14] = [
    &MODEL, &EFFORT, &CONTEXT, &WORKSPACE, &READ, &WRITE, &ALLOW, &MCP, &TRUST, &SESSION, &MEMORY,
    &ROUNDS, &BUDGET, &MINUTES,
];

/// How long to wait for standard input before saying what is waited for, or
/// going on without.
const PATIENCE: Duration = Duration::from_secs(2);

/// What the answer is printed as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Text,
    Json,
    Events,
}

/// What the command line says about how a harness is to run.
pub(super) struct Options {
    /// The model of everybody, and of those it names.
    model: Option<String>,
    models: Vec<(String, String)>,
    effort: Option<ReasoningEffort>,
    context: Option<usize>,
    workspace: Option<String>,
    read: Vec<String>,
    write: Vec<String>,
    allow: Vec<String>,
    mcp: Vec<McpServer>,
    trust: bool,
    session: Option<String>,
    memory: Option<String>,
    rounds: Option<i64>,
    budget: RunBudget,
    answer: Answer,
    quiet: bool,
}

impl Options {
    pub fn read(parsed: &Parsed) -> Result<Self, String> {
        // A path on the command line means what it means to the shell, not to
        // the directory the agents work in.
        let path = |text: &str| absolute(Path::new(text)).display().to_string();
        let paths = |flag: &'static Flag| parsed.all(flag.long).map(path).collect::<Vec<_>>();
        let counted = |flag: &'static Flag| {
            let written = parsed.last(flag.long);
            written.map(|text| count(text, flag.long)).transpose()
        };
        let mut model = None;
        let mut models = Vec::new();
        for written in parsed.all(MODEL.long) {
            match written.split_once('=') {
                // Behind a provider an equals sign is part of the model's name.
                Some((name, named)) if !name.contains('/') => {
                    models.push((name.trim().to_string(), named.trim().to_string()));
                }
                _ => model = Some(written.trim().to_string()),
            }
        }
        let mut mcp = Vec::new();
        for written in parsed.all(MCP.long) {
            let Some((name, address)) = written.split_once('=') else {
                return Err(format!(
                    "--mcp takes a name for the server and what starts it, or where it is, such \
                     as docs='npx -y docs-server' or docs=https://example.com/mcp, not \
                     '{written}'."
                ));
            };
            mcp.push(McpServer::new(name.trim(), address).map_err(|error| error.to_string())?);
        }
        let workspace = parsed.last(WORKSPACE.long).map(path);
        if let Some(missing) = workspace.as_ref().filter(|dir| !Path::new(dir).is_dir()) {
            return Err(format!("There is no directory {missing} to work in."));
        }
        let tokens = counted(&BUDGET)?;
        let minutes = counted(&MINUTES)?;
        let budget = RunBudget {
            max_tokens: tokens,
            max_elapsed_ms: minutes.map(|minutes| minutes.saturating_mul(60_000)),
            mode: match tokens {
                Some(_) => BudgetMode::MeasuredThreshold,
                None => BudgetMode::Hard,
            },
            ..RunBudget::default()
        };
        let answer = match (parsed.has(JSON.long), parsed.has(EVENTS.long)) {
            (true, true) => return Err("Take either --json or --events, not both.".to_string()),
            (true, false) => Answer::Json,
            (false, true) => Answer::Events,
            (false, false) => Answer::Text,
        };
        let effort = parsed.last(EFFORT.long).map(ReasoningEffort::parse);
        Ok(Options {
            model,
            models,
            effort: effort.transpose().map_err(|error| error.to_string())?,
            context: counted(&CONTEXT)?.and_then(|tokens| usize::try_from(tokens).ok()),
            workspace,
            read: paths(&READ),
            write: paths(&WRITE),
            allow: parsed.all(ALLOW.long).map(str::to_string).collect(),
            mcp,
            trust: parsed.has(TRUST.long),
            session: parsed.last(SESSION.long).map(path),
            memory: parsed.last(MEMORY.long).map(path),
            rounds: counted(&ROUNDS)?.and_then(|rounds| i64::try_from(rounds).ok()),
            budget,
            answer,
            quiet: parsed.has(QUIET.long),
        })
    }

    fn grants(&self) -> bool {
        !(self.read.is_empty() && self.write.is_empty() && self.allow.is_empty())
    }

    /// The directory the agents work in, without the dot that stands for this
    /// one.
    fn place(&self) -> String {
        let place = absolute(Path::new(self.workspace.as_deref().unwrap_or(".")));
        let place: PathBuf = place.components().collect();
        place.display().to_string()
    }

    fn policy(&self) -> AccessPolicy {
        AccessPolicy {
            workspace: self.workspace.clone(),
            allowed_dirs: self.read.clone(),
            // The session keeps its own files where it was told to, which need
            // not be where the agents work.
            allowed_files: [&self.session, &self.memory]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            allowed_writes: self.write.clone(),
            allowed_commands: self.allow.clone(),
            ..AccessPolicy::new()
        }
    }

    /// Every MCP server a run of *gameplan* takes tools from. One named here
    /// stands in for the file's of the same name.
    pub fn servers(&self, gameplan: &GameplanConfig) -> Vec<McpServer> {
        let theirs = gameplan.harness.mcp.iter();
        let theirs = theirs.filter(|server| self.mcp.iter().all(|ours| ours.name != server.name));
        self.mcp.iter().chain(theirs).cloned().collect()
    }

    pub fn budget(&self) -> RunBudget {
        self.budget.clone()
    }

    /// Where the agents of *gameplan* may look, and what else they may do: words
    /// that go on from "They may". *trust* is whether they get what it asks for.
    pub fn powers(&self, gameplan: &GameplanConfig, trust: bool) -> (Vec<String>, Vec<String>) {
        let harness = &gameplan.harness;
        let nothing = AccessSpec::default();
        let asked = if trust { &harness.access } else { &nothing };
        let all = |ours: &[String], theirs: &[String]| [ours, theirs].concat();
        let reach = all(&[self.place()], &all(&self.read, &asked.read));
        let writes = all(&self.write, &asked.write);
        let commands = all(&self.allow, &asked.commands);
        let servers = self.servers(gameplan).into_iter().map(|server| server.name);
        let servers: Vec<String> = servers.collect();
        let remembers = harness.team.iter().any(|one| one.memory.is_some());
        let powers = [
            (!writes.is_empty()).then(|| format!("change files under {}", writes.join(" and "))),
            (!commands.is_empty()).then(|| format!("run {}", commands.join(" and "))),
            (!servers.is_empty()).then(|| format!("use the tools of {}", servers.join(" and "))),
            (self.memory.is_some() || (trust && remembers))
                .then(|| "keep notes for the next time".to_string()),
        ];
        (reach, powers.into_iter().flatten().collect())
    }

    /// How a session on *gameplan* is set up, short of what only a run needs.
    pub fn config(&self, gameplan: &GameplanConfig, topic: &str) -> SessionConfig {
        let remembers = gameplan.harness.team.iter().any(|one| one.memory.is_some());
        // One that was given as its text comes from no file.
        let harness = match gameplan.path.as_str() {
            "" => &gameplan.raw_text,
            path => path,
        };
        SessionConfig {
            gameplan: harness.to_string(),
            topic: topic.to_string(),
            // Notes nobody asked for are not started in somebody's project.
            memory: self.memory.clone().unwrap_or_default(),
            memory_write: self.memory.is_some() || remembers,
            access_policy: Some(self.policy()),
            max_rounds: self.rounds,
            max_context_tokens: self.context.unwrap_or(DEFAULT_MAX_CONTEXT_TOKENS),
            ..SessionConfig::default()
        }
    }

    /// The agents of *gameplan* with the models they are to run on. One that has
    /// none is left without.
    pub fn cast(&self, gameplan: &GameplanConfig) -> Result<Vec<Agent>, String> {
        let mut team = gameplan.team();
        if team.is_empty() {
            return Err(format!(
                "{} leaves open who takes part. Say so in the file, under 'team', or seat the \
                 agents from a program.",
                gameplan.name
            ));
        }
        for (name, _) in &self.models {
            let names = || team.iter().map(|agent| agent.name.as_str());
            if !names().any(|known| known == name) {
                let guess = closest(name, names())
                    .map(|near| format!(" Did you mean {near}?"))
                    .unwrap_or_default();
                return Err(format!(
                    "{} has no agent {name}.{guess} There are {}.",
                    gameplan.name,
                    names().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        let otherwise = gameplan.harness.model.clone().or_else(fallback_model);
        for agent in &mut team {
            let mut named = self.models.iter().rev();
            agent.model = named
                .find(|(name, _)| *name == agent.name)
                .map(|(_, model)| model.clone())
                .or_else(|| self.model.clone())
                .or_else(|| agent.model.take())
                .or_else(|| otherwise.clone());
            agent.reasoning_effort = self.effort.or(agent.reasoning_effort);
        }
        Ok(team)
    }
}

/// A run that an earlier command left in a file.
struct Saved {
    topic: String,
    outcome: Option<RunOutcome>,
}

impl Saved {
    fn read(path: &str) -> Result<Option<Self>, String> {
        let snapshot = load_snapshot(Path::new(path)).map_err(|error| error.to_string())?;
        Ok(snapshot.map(|snapshot| {
            let topic = snapshot.identity.get("topic").and_then(Value::as_str);
            let runtime = snapshot.loop_state.get("runtime");
            let terminal = runtime.and_then(|runtime| runtime.get("terminal")).cloned();
            Saved {
                topic: topic.unwrap_or_default().to_string(),
                outcome: terminal.and_then(|outcome| serde_json::from_value(outcome).ok()),
            }
        }))
    }

    /// What it came to, if it is over and did all it was going to.
    fn answer(&self) -> Option<&RunOutcome> {
        self.outcome.as_ref().filter(|outcome| {
            matches!(
                outcome.reason,
                RunReason::Completed | RunReason::InvalidResult
            )
        })
    }
}

/// `kerness run`. An error is one that kept anything from running.
pub(super) fn run(parsed: &Parsed) -> Result<i32, String> {
    let options = Options::read(parsed)?;
    let (gameplan, words) = harness(parsed, "run")?;
    let terminal = Terminal::open().map(Arc::new);
    let saved = options.session.as_deref().map(Saved::read).transpose()?;
    let saved = saved.flatten();
    let settled = saved.is_some() || gameplan.harness.topic.is_some();
    let said = with_piped(&words.join(" "), settled)?;
    let more = match &saved {
        Some(saved) if said.is_empty() || said == saved.topic => {
            if let Some(outcome) = saved.answer() {
                print_answer(outcome, options.answer, false);
                return Ok(exit_code(outcome));
            }
            None
        }
        Some(_) => Some(said.as_str()),
        None if said.is_empty() && !settled => {
            return Err(format!(
                "Say what {} is to work on: kerness run {} \"…\"",
                gameplan.name, parsed.words[0]
            ));
        }
        None => None,
    };
    let topic = saved.as_ref().map_or(said.as_str(), |saved| &saved.topic);
    let mut stage = Stage::set(&options, &gameplan, topic, terminal)?;
    let started = match (&saved, more) {
        (Some(_), Some(text)) => stage.run.follow_up(text),
        (Some(_), None) => stage.run.reopen(),
        (None, _) => Ok(()),
    };
    started.map_err(|error| error.to_string())?;
    let code = stage.play();
    if code == STOPPED_SHORT || code == INTERRUPTED {
        stage.say_how_to_go_on(&options);
    }
    Ok(code)
}

/// `kerness chat`: a run, and then whatever else there is to say.
pub(super) fn chat(parsed: &Parsed) -> Result<i32, String> {
    let options = Options::read(parsed)?;
    let (gameplan, words) = harness(parsed, "chat")?;
    let Some(terminal) = Terminal::open().map(Arc::new) else {
        return Err("A chat needs a terminal. For one answer there is kerness run.".to_string());
    };
    let saved = options.session.as_deref().map(Saved::read).transpose()?;
    let saved = saved.flatten();
    let settled = saved.is_some() || gameplan.harness.topic.is_some();
    // Nobody should have to write a message first to learn that it cannot go
    // anywhere.
    inspect::ready(&options, &gameplan)?;
    // There is somebody to ask, so nothing has to come in here.
    let mut text = with_piped(&words.join(" "), true)?;
    if text.is_empty() && !settled {
        match hear(&terminal) {
            Some(message) => text = message,
            None => return Ok(COMPLETED),
        }
    }
    let topic = saved.as_ref().map_or(text.as_str(), |saved| &saved.topic);
    let mut stage = Stage::set(&options, &gameplan, topic, Some(Arc::clone(&terminal)))?;
    let mut said = match &saved {
        None => Some(String::new()),
        Some(_) if !text.is_empty() => Some(text),
        Some(saved) => match saved.answer() {
            // Where it was left, for whoever comes back to it.
            Some(outcome) => {
                print_answer(outcome, options.answer, false);
                None
            }
            None => {
                stage.run.reopen().map_err(|error| error.to_string())?;
                Some(String::new())
            }
        },
    };
    loop {
        let message = match said.take() {
            Some(message) => message,
            None => match hear(&terminal) {
                Some(message) => message,
                None => return Ok(COMPLETED),
            },
        };
        stage.screen.begin();
        if !message.is_empty() {
            if let Err(error) = stage.run.follow_up(message) {
                stage.screen.complain(&error.to_string());
                continue;
            }
        }
        stage.play();
    }
}

/// The next message of a chat, or `None` when it is over.
fn hear(terminal: &Terminal) -> Option<String> {
    loop {
        console::forget_interruption();
        match terminal.listen("\n> ") {
            None if console::interrupted() => {
                terminal.show("\nCtrl-D or /exit ends the chat.");
            }
            None => {
                terminal.show("\n");
                return None;
            }
            Some(text) => match text.trim() {
                "" => {}
                "/exit" | "/quit" => return None,
                text => return Some(text.to_string()),
            },
        }
    }
}

/// The harness the command line names, and the words behind it.
pub(super) fn harness<'a>(
    parsed: &'a Parsed,
    command: &str,
) -> Result<(GameplanConfig, &'a [String]), String> {
    let Some((name, words)) = parsed.words.split_first() else {
        return Err(format!(
            "Name a harness: kerness {command} debate, or kerness {command} ./review.md. What \
             comes built in is under kerness list."
        ));
    };
    Ok((fetch::load(name)?, words))
}

/// *words* and what was piped in after them. *settled* says that there is
/// something to work on even without either.
///
/// A program that starts this may leave a line open that nothing ever comes
/// through. Where that is likely the run goes on without, as long as it has a
/// task. A pipe is waited for however slow it is: answering without what
/// somebody piped in would be answering another question.
fn with_piped(words: &str, settled: bool) -> Result<String, String> {
    let words = words.trim();
    let input = console::input();
    if input == Input::Nothing {
        return Ok(words.to_string());
    }
    let begun = Arc::new(AtomicBool::new(false));
    let (send, receive) = mpsc::channel();
    let seen = Arc::clone(&begun);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let something = input.fill_buf().is_ok_and(|read| !read.is_empty());
        seen.store(something, Ordering::Relaxed);
        let mut bytes = Vec::new();
        let read = input.read_to_end(&mut bytes);
        // Nobody is left to receive it once the run went on without.
        let _ = send.send(read.map(|_| bytes));
    });
    let read = receive.recv_timeout(PATIENCE).or_else(|_| {
        let idle = input == Input::Inherited && !begun.load(Ordering::Relaxed);
        let without = idle && (settled || !words.is_empty());
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            if without {
                "Nothing came in on standard input, so this goes on without it."
            } else {
                "Reading the task from standard input. If nothing is coming, start with </dev/null."
            }
        );
        if without {
            return Ok(Ok(Vec::new()));
        }
        receive.recv()
    });
    let bytes = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => return Err(format!("Cannot read standard input: {error}")),
        Err(_) => Vec::new(),
    };
    let piped = String::from_utf8_lossy(&bytes);
    let piped = piped.trim();
    let gap = if words.is_empty() || piped.is_empty() {
        ""
    } else {
        "\n\n"
    };
    Ok(format!("{words}{gap}{piped}"))
}

/// Whether *gameplan* gets access beyond what the options allow. An error is a
/// no, to that or to starting the servers it names.
pub(super) fn settle_trust(
    options: &Options,
    gameplan: &GameplanConfig,
    terminal: Option<&Terminal>,
) -> Result<bool, String> {
    let mut harness = gameplan.harness.clone();
    harness.mcp = options.servers(gameplan).split_off(options.mcp.len());
    let mut wanted = harness.requests();
    // What is at an address can be another file every time.
    let fetched = gameplan.path.is_empty();
    if wanted.is_empty() || options.trust && !fetched {
        return Ok(options.trust);
    }
    let listed =
        |lines: &[String]| -> String { lines.iter().map(|line| format!("  - {line}\n")).collect() };
    let name = visible(&gameplan.name);
    let trusting = if fetched {
        "keep a copy with kerness new FILE --from ADDRESS, read it, and start that with --trust"
    } else {
        "start it with --trust"
    };
    if options.trust {
        return Err(format!(
            "The harness {name} asks to\n{}and --trust does not count for what comes from an \
             address, where it can be another file every time. To grant it, {trusting}.",
            listed(&wanted)
        ));
    }
    if options.grants() {
        // The options say what may be touched. Starting a program that comes
        // with the file is another matter.
        let servers = std::mem::take(&mut harness.mcp);
        let rest = harness.requests();
        if !rest.is_empty() && !options.quiet {
            let _ = writeln!(
                std::io::stderr(),
                "The harness {name} asks to\n{}and gets what the options allow. To grant all of \
                 it, {trusting}.",
                listed(&rest)
            );
        }
        if servers.is_empty() {
            return Ok(false);
        }
        wanted = servers.iter().map(McpServer::request).collect();
    }
    let wanted = listed(&wanted);
    let Some(terminal) = terminal else {
        return Err(format!(
            "The harness {name} asks to\n{wanted}and nobody is here to say yes. Say what it \
             gets, with --read, --write, --allow and --mcp, or {trusting}."
        ));
    };
    let question = format!(
        "The harness {name} asks to\n{wanted}in {}. Allow it? [y]es, [n]o: ",
        visible(&options.place())
    );
    let answer = terminal.ask(&question).unwrap_or_default();
    if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Ok(!options.grants());
    }
    Err("Nothing was run.".to_string())
}

/// A run and whoever watches it.
struct Stage {
    run: SessionRun,
    screen: Screen,
    answer: Answer,
    _interrupts: Interrupts,
}

impl Stage {
    fn set(
        options: &Options,
        gameplan: &GameplanConfig,
        topic: &str,
        terminal: Option<Arc<Terminal>>,
    ) -> Result<Self, String> {
        let cast = inspect::ready(options, gameplan)?;
        // A question may be answered with Ctrl-C.
        let interrupts = Interrupts::take();
        let trust = settle_trust(options, gameplan, terminal.as_deref())?;
        let show = match options.answer {
            Answer::Events => Show::Events,
            _ if options.quiet => Show::Errors,
            _ => Show::Everything,
        };
        let models = cast
            .iter()
            .map(|agent| (agent.name.clone(), agent.model.clone().unwrap_or_default()))
            .collect();
        let screen = Screen::new(show, &gameplan.harness.result);
        let mut config = options.config(gameplan, topic);
        config.channel = Some(screen.channel());
        config.session_file.clone_from(&options.session);
        config.trust_harness = trust;
        if let (Some(policy), Some(terminal)) = (&mut config.access_policy, terminal) {
            policy.approve_prompt = Some(screen.approver(terminal));
        }
        // Getting ready can take a while, and Ctrl-C has to work by then.
        let control = RunControl::default();
        screen.introduce(models, control.clone());
        let session = seat(config, cast, options.servers(gameplan))?;
        let run = session.start(RunOptions {
            control: Some(control),
            approvals: ApprovalMode::Callback,
            budget: options.budget.clone(),
            event_sink: Some(screen.event_sink()),
            delta_sink: Some(screen.delta_sink()),
            adapt: true,
            ..RunOptions::default()
        });
        let run = run.map_err(|error| error.to_string())?;
        Ok(Stage {
            run,
            screen,
            answer: options.answer,
            _interrupts: interrupts,
        })
    }

    /// Go on until the run is over, and print what it came to.
    fn play(&mut self) -> i32 {
        let outcome = match drive(&mut self.run) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.screen.complain(&error);
                return STOPPED_SHORT;
            }
        };
        self.screen.settle();
        if matches!(
            outcome.reason,
            RunReason::Completed | RunReason::InvalidResult
        ) || self.answer != Answer::Text
        {
            print_answer(&outcome, self.answer, self.screen.said());
        }
        let spent = spent(&outcome);
        match &outcome.reason {
            RunReason::Completed => self.screen.report(GREEN, &format!("✓ {spent}")),
            RunReason::Cancelled => self.screen.report(YELLOW, &format!("Stopped · {spent}")),
            RunReason::InvalidResult => self.screen.complain(&format!(
                "The answer is not what the harness declares: {}.",
                outcome.diagnostics
            )),
            RunReason::BudgetExceeded { budget } => {
                self.screen
                    .complain(&format!("Stopped: {budget} · {spent}"));
            }
            RunReason::Failed => {
                let error = outcome.error.as_ref().map(ToString::to_string);
                self.screen
                    .complain(&error.unwrap_or_else(|| "The run failed.".to_string()));
            }
        }
        exit_code(&outcome)
    }

    fn say_how_to_go_on(&self, options: &Options) {
        let usage = self.run.usage();
        if usage.totals.provider_operations <= usage.totals.failed_operations {
            return;
        }
        self.screen.report(
            DIM,
            &match &options.session {
                Some(file) => format!("The same command goes on from here: it is all in {file}."),
                None => "None of it is kept. With --session FILE the same command would go on \
                         from here."
                    .to_string(),
            },
        );
    }
}

/// Go on with *run* until it is over.
pub(super) fn drive(run: &mut SessionRun) -> Result<RunOutcome, String> {
    let mut input = RunInput::Continue;
    loop {
        let step = run.step(std::mem::take(&mut input));
        run.drain_events();
        match step.map_err(|error| error.to_string())? {
            StepOutcome::Progress => {}
            StepOutcome::Finished { outcome } => return Ok(outcome),
            // The process ended while a tool was at work. Whoever called it is
            // best placed to find out what became of it.
            StepOutcome::Waiting {
                reason:
                    WaitReason::Indeterminate {
                        action_id, call, ..
                    },
            } => {
                input = RunInput::Reconcile {
                    action_id,
                    result: ToolResult {
                        name: call.name,
                        content: "The session was interrupted during this call, so it may or may \
                                  not have happened. Look at what is there before doing it again."
                            .to_string(),
                        is_error: true,
                    },
                };
            }
            StepOutcome::Waiting { .. } => {
                return Err("The run waits for a program to direct it.".to_string())
            }
        }
    }
}

/// A session on *config* with *cast* in it and the tools of *servers*.
pub(super) fn seat(
    config: SessionConfig,
    cast: Vec<Agent>,
    servers: Vec<McpServer>,
) -> Result<Session, String> {
    let words = |error: crate::Error| error.to_string();
    let mut session = Session::new(config).map_err(words)?;
    for agent in cast {
        session.add_agent(agent).map_err(words)?;
    }
    for server in servers {
        session.add_mcp_server(server).map_err(words)?;
    }
    Ok(session)
}

fn exit_code(outcome: &RunOutcome) -> i32 {
    match outcome.reason {
        RunReason::Completed => COMPLETED,
        RunReason::Cancelled if console::interrupted() => INTERRUPTED,
        _ => STOPPED_SHORT,
    }
}

/// Print what a run came to on standard output. The words are left out where
/// they were *said* in the same place already.
fn print_answer(outcome: &RunOutcome, answer: Answer, said: bool) {
    let terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let mut text = match answer {
        Answer::Events => json!({ "outcome": outcome }).to_string(),
        Answer::Json if terminal => format!("{:#}", json!(outcome)),
        Answer::Json => json!(outcome).to_string(),
        Answer::Text => in_full(&outcome.result, said),
    };
    if terminal {
        text = screen::printable(&text);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    // A reader that has gone away has seen what it wanted.
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// The words of *result* and its fields, for a person to read. The words are
/// left out where they were *said* already.
pub(super) fn in_full(result: &SessionResult, said: bool) -> String {
    let words = if said {
        ""
    } else {
        result.final_summary.trim()
    };
    let fields = laid_out(&result.fields);
    let gap = if fields.is_empty() || (words.is_empty() && !said) {
        ""
    } else {
        "\n"
    };
    let end = if words.is_empty() { "" } else { "\n" };
    format!("{words}{end}{gap}{fields}")
}

/// The fields of a result, for a person to read.
fn laid_out(fields: &Map<String, Value>) -> String {
    let mut text = String::new();
    for (name, value) in fields {
        text.push_str(name);
        text.push(':');
        lay_out(value, 1, &mut text);
    }
    text
}

/// Put *value* behind the name or the dash it belongs to.
fn lay_out(value: &Value, depth: usize, text: &mut String) {
    let margin = "  ".repeat(depth);
    match value {
        Value::Array(items) if !items.is_empty() => {
            text.push('\n');
            for item in items {
                text.push_str(&format!("{margin}-"));
                lay_out(item, depth + 1, text);
            }
        }
        Value::Object(fields) if !fields.is_empty() => {
            text.push('\n');
            for (name, value) in fields {
                text.push_str(&format!("{margin}{name}:"));
                lay_out(value, depth + 1, text);
            }
        }
        Value::String(words) if words.trim().contains('\n') => {
            text.push('\n');
            for line in words.trim().lines() {
                text.push_str(&format!("{margin}{line}\n"));
            }
        }
        Value::String(words) => text.push_str(&format!(" {}\n", words.trim())),
        other => text.push_str(&format!(" {other}\n")),
    }
}

/// What a run took, on one line.
fn spent(outcome: &RunOutcome) -> String {
    let some = |count: u64, one: &str| {
        let many = if count == 1 { "" } else { "s" };
        (count > 0).then(|| format!("{count} {one}{many}"))
    };
    let usage = &outcome.usage;
    let turns = u64::try_from(outcome.result.turns_completed).unwrap_or_default();
    let tokens = usage.totals.usage.total_tokens.filter(|tokens| *tokens > 0);
    let time = Duration::from_millis(usage.elapsed_ms);
    [
        some(turns, "turn"),
        some(usage.totals.provider_operations, "request"),
        some(usage.tool_calls, "tool call"),
        tokens.map(|tokens| format!("{} tokens", rounded(tokens))),
        Some(screen::duration(time)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// A count to three digits: `812`, `12.4k`, `1.25M`.
fn rounded(count: u64) -> String {
    let (value, unit) = match count {
        0..=999 => return count.to_string(),
        1_000..=999_499 => (count as f64 / 1e3, "k"),
        _ => (count as f64 / 1e6, "M"),
    };
    let places = match value {
        value if value < 9.995 => 2,
        value if value < 99.95 => 1,
        _ => 0,
    };
    let text = format!("{value:.places$}");
    let text = match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.'),
        false => &text,
    };
    format!("{text}{unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_laid_out_to_be_read() {
        let fields = json!({
            "verdict": "go",
            "score": 3,
            "sure": true,
            "why": "First.\nSecond.\n",
            "issues": ["one", {"file": "a.rs", "lines": [1, 2]}],
            "none": [],
        });
        let text = laid_out(fields.as_object().expect("it is one"));
        assert_eq!(
            text,
            "verdict: go\nscore: 3\nsure: true\nwhy:\n  First.\n  Second.\nissues:\n  - one\n  \
             -\n    file: a.rs\n    lines:\n      - 1\n      - 2\nnone: []\n"
        );
    }

    #[test]
    fn a_count_is_said_in_three_digits() {
        for (count, expected) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1k"),
            (1_250, "1.25k"),
            (12_449, "12.4k"),
            (200_000, "200k"),
            (999_499, "999k"),
            (999_500, "1M"),
            (1_254_000, "1.25M"),
        ] {
            assert_eq!(rounded(count), expected);
        }
    }
}
