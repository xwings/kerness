//! What can be said about a harness without a model: whether it would run, what
//! it would do, what there is, and a new one to start from.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};

use serde_json::Value;

use super::args::{option, Flag, Parsed};
use super::run::{harness, seat, Options, EFFORT, MODEL, WORKSPACE};
use super::{fetch, print, COMPLETED};
use crate::agent::Agent;
use crate::error::{Error, Result};
use crate::gameplan::{list_builtin_gameplans, load_gameplan, GameplanConfig};
use crate::harness::ALL_AT_ONCE;
use crate::logging::{logger, set_logger, Level, Logger};
use crate::persona::list_builtin_personas;
use crate::provider::{known_providers, ModelRef};
use crate::provider::{Provider, ProviderBase, ProviderResponse, ReasoningEffort, MODEL_VARIABLE};
use crate::role::list_builtin_roles;
use crate::session::{RunOptions, SessionConfig};
use crate::skill::loader::list_builtin_skills;
use crate::tooling::ToolSpec;
use crate::utils::visible;

static FROM: Flag = option("from", None, "HARNESS", "Start from this one instead");

pub(super) static CHECK: [&Flag; 3] = [&MODEL, &EFFORT, &WORKSPACE];
pub(super) static NEW: [&Flag; 1] = [&FROM];

/// What a new harness starts as.
const STARTER: &str = include_str!("starter.md");

/// Stands in for every model while a harness is looked over.
#[derive(Default)]
struct Understudy(ProviderBase);

impl Provider for Understudy {
    fn name(&self) -> &str {
        "nobody"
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
    ) -> Result<ProviderResponse> {
        Err(Error::session("There is no model behind this session."))
    }
}

/// Keeps the diagnostics of a rehearsal, for whoever wants to see them.
///
/// The sink belongs to the whole process, so what other threads have to say in
/// the meantime goes where it would have gone.
struct Remarks {
    kept: Mutex<Vec<String>>,
    of: ThreadId,
    others: Arc<dyn Logger>,
}

impl Logger for Remarks {
    fn log(&self, level: Level, message: &str) {
        if thread::current().id() != self.of {
            return self.others.log(level, message);
        }
        if level != Level::Debug {
            let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            kept.push(message.to_string());
        }
    }
}

/// Everybody as they would be seated, and what the framework had to remark.
struct Rehearsal {
    cast: Vec<Agent>,
    remarks: Vec<String>,
}

/// Set the session up as it would be, short of a model, a file to keep it in
/// and a yes to what the harness asks for. Whatever is wrong with the harness
/// comes to light here, before anybody is asked for anything.
fn rehearse(
    options: &Options,
    gameplan: &GameplanConfig,
    cast: &[Agent],
) -> std::result::Result<Rehearsal, String> {
    let topic = gameplan.harness.topic.as_deref().unwrap_or("…");
    let config = SessionConfig {
        provider: Some(Arc::new(Understudy::default())),
        trust_harness: true,
        ..options.config(gameplan, topic)
    };
    let mut cast = cast.to_vec();
    for agent in &mut cast {
        agent.model.get_or_insert_default();
    }
    let before = logger();
    let remarks = Arc::new(Remarks {
        kept: Mutex::default(),
        of: thread::current().id(),
        others: Arc::clone(&before),
    });
    set_logger(Arc::clone(&remarks) as Arc<dyn Logger>);
    let started = seat(config, cast, options.servers(gameplan)).and_then(|mut session| {
        session.rehearse();
        let run = session.start(RunOptions::default());
        run.map_err(|error| error.to_string())
    });
    set_logger(before);
    let cast = started?.agents().to_vec();
    let remarks = std::mem::take(&mut *remarks.kept.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(Rehearsal { cast, remarks })
}

/// The agents of *gameplan*, once nothing keeps them from starting.
pub(super) fn ready(
    options: &Options,
    gameplan: &GameplanConfig,
) -> std::result::Result<Vec<Agent>, String> {
    let cast = options.cast(gameplan)?;
    rehearse(options, gameplan, &cast)?;
    let without = |agent: &&Agent| agent.model.is_none();
    let nameless: Vec<&str> = cast
        .iter()
        .filter(without)
        .map(|agent| agent.name.as_str())
        .collect();
    if !nameless.is_empty() {
        return Err(no_model(&nameless, cast.len()));
    }
    let unset = unset(options, gameplan);
    if !unset.is_empty() {
        return Err(unset.join("\n"));
    }
    let problems: Vec<String> = cast
        .iter()
        .filter_map(|agent| Some(format!("  - {}: {}", agent.name, obstacle(agent)?)))
        .collect();
    if problems.is_empty() {
        return Ok(cast);
    }
    Err(format!(
        "Not every agent has a model to run on:\n{}\nAnother one can be named with --model.",
        problems.join("\n")
    ))
}

/// What the servers of a run need from the environment and do not find.
fn unset(options: &Options, gameplan: &GameplanConfig) -> Vec<String> {
    let servers = options.servers(gameplan);
    let filled = servers
        .iter()
        .map(|server| server.filled(&|name| gameplan.variable(name)));
    let unset = filled.filter_map(|filled| Some(filled.err()?.to_string()));
    unset.collect()
}

/// What keeps *agent*'s model from being asked anything.
fn obstacle(agent: &Agent) -> Option<String> {
    match ModelRef::parse(agent.model.as_deref()?) {
        Err(error) => Some(error.to_string()),
        Ok(model) => {
            let variable = model.missing()?;
            Some(format!("{model} needs {variable}, which is not set."))
        }
    }
}

/// The first thing most people hear from this program, so it says all there is
/// to do about it.
fn no_model(agents: &[&str], all: usize) -> String {
    let who = if agents.len() == all {
        String::new()
    } else {
        format!(" for {}", agents.join(", "))
    };
    // One that answers without a key says nothing about who can be reached.
    let keyed = |name: &&str| match *name {
        "ollama" | "lmstudio" | "custom" => false,
        name => ModelRef::parse(&format!("{name}/x")).is_ok_and(|model| model.missing().is_none()),
    };
    let keys: Vec<&str> = known_providers().into_iter().filter(keyed).collect();
    let keys = if keys.is_empty() {
        String::new()
    } else {
        format!("\nYour environment has a key for {}.", keys.join(", "))
    };
    format!(
        "There is no model to run on{who}. Name one as provider/model:\n  \
         --model anthropic/claude-opus-5-6    with ANTHROPIC_API_KEY set\n  \
         --model ollama/llama3.3              on this machine, without a key{keys}\n\
         To keep it, put 'model:' into the harness file or set {MODEL_VARIABLE}. Providers: {}.",
        known_providers().join(", ")
    )
}

/// `kerness check`: what a harness would do, and whether it can.
pub(super) fn check(parsed: &Parsed) -> std::result::Result<i32, String> {
    let options = Options::read(parsed)?;
    let (gameplan, _) = harness(parsed, "check")?;
    let cast = options.cast(&gameplan)?;
    let Rehearsal {
        cast: seated,
        remarks,
    } = rehearse(&options, &gameplan, &cast)?;
    let spec = &gameplan.harness;
    let mut page = Page::default();
    page.line(&visible(&gameplan.name));
    if !spec.description.is_empty() {
        page.line(&visible(&spec.description));
    }

    let widest = cast.iter().map(|agent| agent.name.chars().count()).max();
    let widest = widest.unwrap_or_default();
    let agents = cast.iter().map(|agent| {
        let model = agent.model.as_deref().unwrap_or("no model yet");
        let tools = agent.tools.as_ref().map(|tools| match tools.len() {
            0 => ", without tools".to_string(),
            _ => format!(", with nothing but {}", visible(&tools.join(", "))),
        });
        format!(
            "{:widest$}  {}{}",
            visible(&agent.name),
            visible(model),
            tools.unwrap_or_default()
        )
    });
    page.section("Agents", agents);
    page.section("Order", order(&gameplan, &seated));
    page.section(
        "Works on",
        [visible(
            spec.topic.as_deref().unwrap_or("the task it is given"),
        )],
    );
    page.section("Asks to", spec.requests());
    let fields = spec.result.iter().map(|field| {
        let about = visible(&field.description);
        let gap = if about.is_empty() { "" } else { ": " };
        format!("{} ({}){gap}{about}", field.name, field.type_name)
    });
    page.section("Answers with", fields);
    page.section("Remarks", remarks);

    let mut open: Vec<String> = Vec::new();
    for agent in &cast {
        let why = match &agent.model {
            None => "A model: --model, 'model:' in the file, or KERNESS_MODEL.".to_string(),
            Some(_) => match obstacle(agent) {
                Some(why) => why,
                None => continue,
            },
        };
        if !open.contains(&why) {
            open.push(why);
        }
    }
    open.extend(unset(&options, &gameplan));
    let ready = open.is_empty();
    page.section("Still needs", open);
    page.line("");
    page.line(if ready {
        "It is ready to run."
    } else {
        "The file is fine."
    });
    print(&page.text);
    Ok(COMPLETED)
}

/// How the work goes round, one line to a phase.
fn order(gameplan: &GameplanConfig, cast: &[Agent]) -> Vec<String> {
    let flow = &gameplan.harness.loop_spec;
    let workers: Vec<String> = cast
        .iter()
        .filter(|agent| agent.is_participant())
        .map(|agent| agent.name.clone())
        .collect();
    let mut lines = Vec::new();
    let director = cast.iter().find(|agent| agent.is_orchestrator());
    if let Some(director) = director.filter(|_| flow.is_routed()) {
        let name = visible(&director.name);
        lines.push(format!("{name} says who is next, and closes."));
    }
    let limit = |rounds: i64| flow.max_rounds.map_or(rounds, |most| most.min(rounds));
    let line = |start: String, notes: Vec<String>| match notes.as_slice() {
        [] => start,
        notes => format!("{start} ({})", notes.join(", ")),
    };
    if flow.phases.is_empty() {
        let mut notes = Vec::new();
        if workers.len() > 1 {
            notes.push("in turn".to_string());
        }
        // One agent with nobody to answer it says it once, unless told otherwise.
        let once = director.is_none() && workers.len() == 1 && flow.max_rounds.is_none();
        if !once && gameplan.max_rounds() > 1 {
            notes.push(format!("up to {} rounds", gameplan.max_rounds()));
        }
        lines.push(line(visible(&workers.join(", ")), notes));
    }
    for (index, phase) in flow.phases.iter().enumerate() {
        let agents = if phase.agents.is_empty() {
            &workers
        } else {
            &phase.agents
        };
        let mut notes = Vec::new();
        match phase.parallel.filter(|_| agents.len() > 1) {
            Some(ALL_AT_ONCE) => notes.push("at the same time".to_string()),
            Some(most) => notes.push(format!("{most} at a time")),
            None => {}
        }
        let rounds = limit(phase.rounds);
        if rounds > 1 {
            let early = phase.advance_on.as_deref().unwrap_or(&flow.advance_on);
            // With an orchestrator only its word ends a phase early, and it is
            // not asked in the middle of one that works at the same time.
            if early.is_empty() || director.is_some() && phase.parallel.is_some() {
                notes.push(format!("{rounds} rounds"));
            } else {
                notes.push(format!("up to {rounds} rounds"));
                notes.push(format!("or until {}", visible(early)));
            }
        }
        let name = visible(&phase.name);
        let agents = visible(&agents.join(", "));
        lines.push(line(format!("{}. {name}: {agents}", index + 1), notes));
    }
    if let Some(director) = director.filter(|_| !flow.is_routed()) {
        lines.push(format!("{} closes.", visible(&director.name)));
    }
    lines
}

/// Text in sections.
#[derive(Default)]
struct Page {
    text: String,
}

impl Page {
    fn line(&mut self, line: &str) {
        self.text.push_str(line.trim_end());
        self.text.push('\n');
    }

    /// A heading and *lines* under it, or nothing where there are none.
    fn section(&mut self, title: &str, lines: impl IntoIterator<Item = String>) {
        let mut lines = lines.into_iter().peekable();
        if lines.peek().is_none() {
            return;
        }
        self.line("");
        self.line(title);
        for line in lines {
            self.line(&format!("  {}", line.replace('\n', "\n  ")));
        }
    }
}

/// `kerness list`: what comes built in.
pub(super) fn list(_: &Parsed) -> std::result::Result<i32, String> {
    let names = list_builtin_gameplans();
    let widest = names.iter().map(String::len).max().unwrap_or_default();
    let mut page = Page::default();
    page.line("Harnesses");
    for name in &names {
        let gameplan = load_gameplan(name).map_err(|error| error.to_string())?;
        page.line(&format!(
            "  {name:widest$}  {}",
            gameplan.harness.description
        ));
    }
    for (title, names) in [
        ("Roles, for 'role' of an agent", list_builtin_roles()),
        ("Personas, for 'persona'", list_builtin_personas()),
        ("Skills, for 'skills'", list_builtin_skills()),
    ] {
        page.section(title, [names.join(", ")]);
    }
    page.line("");
    page.line("kerness show NAME prints a harness, and kerness new FILE starts one of your own.");
    print(&page.text);
    Ok(COMPLETED)
}

/// `kerness show`: a harness file as it is written.
pub(super) fn show(parsed: &Parsed) -> std::result::Result<i32, String> {
    let (gameplan, _) = harness(parsed, "show")?;
    print(&gameplan.raw_text);
    Ok(COMPLETED)
}

/// `kerness new`: a harness file to start from.
pub(super) fn new(parsed: &Parsed) -> std::result::Result<i32, String> {
    let Some(name) = parsed.words.first() else {
        return Err("Name the file: kerness new review.md".to_string());
    };
    let path = if name.ends_with(".md") {
        name.clone()
    } else {
        format!("{name}.md")
    };
    let text = match parsed.last(FROM.long) {
        Some(from) => fetch::load(from)?.raw_text,
        None => STARTER.to_string(),
    };
    // Never over something that is there: it may be somebody's work.
    let created = OpenOptions::new().write(true).create_new(true).open(&path);
    let written = created.and_then(|mut file| file.write_all(text.as_bytes()));
    written.map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => format!("{path} is there already and was left as it is."),
        _ => format!("Cannot write {path}: {error}"),
    })?;
    let written = if Path::new(&path).components().count() > 1 {
        path
    } else {
        format!("./{path}")
    };
    print(&format!(
        "Wrote {written}. What it would do: kerness check {written}\nTo see it at work: kerness \
         run {written} \"…\"\n"
    ));
    Ok(COMPLETED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    /// The starter with every key it only mentions put to use.
    fn uncommented() -> String {
        let contract = |line: &str| {
            let rest = line.strip_prefix("# ")?;
            let key = rest.trim_start().split(':').next()?;
            let named = key.chars().all(|c| c.is_ascii_lowercase() || c == '_');
            (named && rest.contains(':')).then(|| rest.to_string())
        };
        STARTER
            .lines()
            .map(|line| contract(line).unwrap_or_else(|| line.to_string()) + "\n")
            .collect()
    }

    #[test]
    fn a_new_harness_is_one_that_works() {
        let temp = TempDir::new("starter");
        for (name, text) in [("plain", STARTER.to_string()), ("full", uncommented())] {
            let path = temp.write(&format!("{name}.md"), &text);
            let path = path.display().to_string();
            let gameplan = load_gameplan(&path).expect("it can be read");
            let options = Options::read(&Parsed::default()).expect("no options");
            let cast = options.cast(&gameplan).expect("it brings its own team");
            let rehearsal = rehearse(&options, &gameplan, &cast).expect("it would start");
            assert_eq!(rehearsal.remarks, [] as [&str; 0]);
            assert_eq!(gameplan.harness.model.is_some(), name == "full");
            assert_eq!(gameplan.harness.access.asks(), name == "full");
            assert_eq!(gameplan.harness.mcp.len() == 2, name == "full");
        }
    }
}
