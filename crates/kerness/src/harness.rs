//! The harness contract.
//!
//! A harness is the machine-readable definition of how a session runs: who is
//! in it and on which model, how the loop advances and terminates, which tools
//! agents may call and what those may touch, which skills they may load, and
//! what shape the result takes.
//!
//! The harness is declared in a gameplan's YAML frontmatter. Nothing about the
//! flow is hardcoded in the runtime — this module parses the contract,
//! validates it, and hands the runtime a [`HarnessSpec`] to configure itself
//! from.
//!
//! Every key does something, and a key that is not one of them is refused. A
//! misspelled limit would otherwise be a limit nobody applies, in a run that
//! looks like any other.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::mcp::{McpAddress, McpServer};
use crate::provider::ReasoningEffort;
use crate::pyfmt;
use crate::utils::{closest, visible};

/// Tool names the runtime owns.
///
/// A gameplan cannot declare a tool with these names, because the runtime
/// builds them per agent.
pub const RESERVED_TOOL_NAMES: &[&str] = &["Skill"];

/// Rounds a harness runs that declares neither phases nor `loop.max_rounds`.
///
/// One participant working on its own is the exception: with nobody to answer it
/// a second round would only make it say everything again, so it gets one.
pub const DEFAULT_MAX_ROUNDS: i64 = 3;

/// [`PhaseSpec::parallel`] for `parallel: true`: everybody at once.
pub const ALL_AT_ONCE: usize = usize::MAX;

// What each mapping in the file may hold.
const TOP_KEYS: &[&str] = &[
    "name",
    "description",
    "topic",
    "model",
    "reasoning_effort",
    "persona",
    "language",
    "team",
    "access",
    "agents",
    "loop",
    "tools",
    "mcp",
    "skills",
    "context",
    "result",
    "metadata",
];
const MEMBER_KEYS: &[&str] = &[
    "role",
    "persona",
    "model",
    "reasoning_effort",
    "language",
    "system_prompt",
    "skills",
    "tools",
    "memory",
    "workspace",
];
const ACCESS_KEYS: &[&str] = &["read", "write", "commands", "hosts"];
const AGENTS_KEYS: &[&str] = &["orchestrator", "participants"];
const ORCHESTRATOR_KEYS: &[&str] = &["required", "instruction"];
const PARTICIPANTS_KEYS: &[&str] = &["min", "max"];
const LOOP_KEYS: &[&str] = &[
    "max_turns",
    "max_rounds",
    "max_concurrent_agents",
    "terminate_on",
    "phases",
    "advance_on",
    "orchestrator_retries",
    "verdict_rethink",
];
const PHASE_KEYS: &[&str] = &[
    "name",
    "instruction",
    "rounds",
    "rethink",
    "agents",
    "parallel",
    "advance_on",
];
const MCP_KEYS: &[&str] = &[
    "command",
    "args",
    "url",
    "env",
    "headers",
    "tools",
    "timeout_sec",
];
const RESULT_KEYS: &[&str] = &["type", "description"];

static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:[-_][a-z0-9]+)*$").expect("static pattern"));

/// The types a result field may declare, and the spellings each accepts.
const RESULT_TYPES: &[(&str, ResultType)] = &[
    ("bool", ResultType::Bool),
    ("boolean", ResultType::Bool),
    ("dict", ResultType::Dict),
    ("float", ResultType::Float),
    ("int", ResultType::Int),
    ("integer", ResultType::Int),
    ("list", ResultType::List),
    ("number", ResultType::Float),
    ("str", ResultType::Str),
    ("string", ResultType::Str),
];

/// What a result field coerces to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultType {
    Str,
    Int,
    Float,
    Bool,
    List,
    Dict,
}

/// One agent the file declares, under `team:`.
///
/// The options are those of an [`Agent`](crate::agent::Agent), and an unset one
/// falls back the same way: to the session's, which is the file's own top-level
/// key where the caller set none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberSpec {
    pub name: String,
    /// What the agent is here to do: prose, a built-in role's name, or a path
    /// to a `.md` role file.
    pub role: Option<String>,
    pub persona: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub language: Option<String>,
    pub system_prompt: Option<String>,
    pub skills: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub memory: Option<String>,
    pub workspace: Option<String>,
}

/// What the file asks to be allowed, beyond reading the workspace.
///
/// It asks; it does not grant. A harness is a file that came from somewhere,
/// and the machine it runs on is the caller's, so nothing in here holds until
/// the caller says so: see
/// [`SessionConfig::trust_harness`](crate::session::SessionConfig::trust_harness).
/// Paths belong to the workspace the session runs in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessSpec {
    /// Files and directories to read outside the workspace.
    pub read: Vec<String>,
    /// Files and directories to create and change.
    pub write: Vec<String>,
    /// Commands to run, as anchored globs over the whole line:
    /// [`AccessPolicy::allowed_commands`](crate::access::AccessPolicy::allowed_commands).
    pub commands: Vec<String>,
    /// The only hosts a command may name. This one takes away rather than asks,
    /// so it holds whether or not the rest is granted.
    pub hosts: Vec<String>,
}

impl AccessSpec {
    /// Whether it asks for anything a session does not come with.
    pub fn asks(&self) -> bool {
        !(self.read.is_empty() && self.write.is_empty() && self.commands.is_empty())
    }

    /// What it asks for, one line each, for whoever has to say yes.
    ///
    /// Control characters are spelled out, because the reader is deciding on
    /// what they see and the file chose what that is.
    pub fn lines(&self) -> Vec<String> {
        [
            ("read", &self.read),
            ("write under", &self.write),
            ("run", &self.commands),
            ("name no other host than", &self.hosts),
        ]
        .into_iter()
        .filter(|(_, wanted)| !wanted.is_empty())
        .map(|(verb, wanted)| format!("{verb} {}", visible(&wanted.join(", "))))
        .collect()
    }
}

/// Whether the harness needs an orchestrator, and what it is called.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrchestratorSpec {
    pub required: bool,
    /// Optional prompt appended to the built-in orchestrator instructions.
    pub instruction: String,
}

/// How many participants the harness accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParticipantSpec {
    pub min: i64,
    pub max: Option<i64>,
}

impl Default for ParticipantSpec {
    fn default() -> Self {
        ParticipantSpec { min: 1, max: None }
    }
}

/// The role contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentsSpec {
    pub orchestrator: OrchestratorSpec,
    pub participants: ParticipantSpec,
}

/// One stage of the session, with the instruction that defines it.
///
/// Phases are how a gameplan expresses a *think → rethink* structure: an early
/// phase asks each agent for an independent position, a later phase asks them
/// to revisit that position now that they have seen the others. The
/// distinction matters because an agent that never revisits its opening move
/// produces a transcript of parallel monologues rather than a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseSpec {
    /// Slug identifying the phase (e.g. `think`, `rethink`).
    pub name: String,
    /// Text handed to the orchestrator while the phase is active, and passed
    /// on to participants as their turn instruction.
    pub instruction: String,
    /// How many full rounds the phase lasts. A round completes when every
    /// participant has taken one turn.
    pub rounds: i64,
    /// Marks the phase as a revision phase. Participants in a rethink phase
    /// are explicitly told to re-examine their own earlier position and to say
    /// plainly whether it changed.
    pub rethink: bool,
    /// Who works in the phase, in the order they speak. Empty means every
    /// participant, in the order they were seated.
    pub agents: Vec<String>,
    /// How many of them work at the same time. `None` is one after another,
    /// each reading what was said before it. Any number means that nobody in
    /// the phase sees the others' answers before the round is over, which is
    /// what an independent opinion takes; the runtime calls on them itself,
    /// with or without an orchestrator. [`ALL_AT_ONCE`] is `true` in the file.
    pub parallel: Option<usize>,
    /// The keyword that ends this phase early. `None` takes
    /// [`LoopSpec::advance_on`].
    pub advance_on: Option<String>,
}

impl Default for PhaseSpec {
    fn default() -> Self {
        PhaseSpec {
            name: String::new(),
            instruction: String::new(),
            rounds: 1,
            rethink: false,
            agents: Vec::new(),
            parallel: None,
            advance_on: None,
        }
    }
}

/// How the session advances and how it stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopSpec {
    pub max_turns: i64,
    /// Rounds a harness without phases runs, and a ceiling on every phase of
    /// one that has them. `None` leaves each phase the rounds it asked for, and
    /// a harness without any the default: see [`DEFAULT_MAX_ROUNDS`].
    pub max_rounds: Option<i64>,
    /// Maximum participant provider calls executed together in a batch the
    /// orchestrator or the host puts together. One preserves sequential
    /// execution. A phase says for itself how wide it runs:
    /// [`PhaseSpec::parallel`].
    pub max_concurrent_agents: usize,
    pub terminate_on: Vec<String>,
    pub phases: Vec<PhaseSpec>,
    /// Keyword that ends a phase before its rounds are up. The orchestrator
    /// writes it, or, where none is seated, the participant that closes a round.
    pub advance_on: String,
    /// How many times to re-ask an orchestrator whose reply named no
    /// participant and contained no terminator, before forcing the end.
    pub orchestrator_retries: i64,
    /// Whether the closing verdict gets a second pass. On by default: the
    /// orchestrator is also the judge, and a judge that writes its verdict in
    /// one shot has never read it back against the transcript. Participants
    /// get their rethink from the phase list; this is the judge's. Costs one
    /// extra provider call per session, which is why it can be turned off.
    pub verdict_rethink: bool,
}

impl Default for LoopSpec {
    fn default() -> Self {
        LoopSpec {
            max_turns: 50,
            max_rounds: None,
            max_concurrent_agents: 1,
            terminate_on: vec!["END_SESSION".to_string()],
            phases: Vec::new(),
            advance_on: "NEXT_PHASE".to_string(),
            orchestrator_retries: 2,
            verdict_rethink: true,
        }
    }
}

impl LoopSpec {
    /// Whether an orchestrator has anybody to call on. A phase that works at the
    /// same time calls on everybody itself, so with nothing but those it is
    /// asked once, to close.
    pub fn is_routed(&self) -> bool {
        self.phases.is_empty() || self.phases.iter().any(|phase| phase.parallel.is_none())
    }

    /// The terminator that means agreement, if the harness has one.
    pub fn consensus_keyword(&self) -> Option<&str> {
        self.terminate_on
            .iter()
            .find(|keyword| keyword.to_uppercase().contains("CONSENSUS"))
            .map(String::as_str)
    }
}

/// One field the orchestrator must report when the session ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultField {
    pub name: String,
    pub type_name: String,
    pub description: String,
}

impl Default for ResultField {
    fn default() -> Self {
        ResultField {
            name: String::new(),
            type_name: "str".to_string(),
            description: String::new(),
        }
    }
}

impl ResultField {
    /// The type this field coerces to.
    ///
    /// Unknown spellings are refused at load, so the fallback only covers a
    /// field built directly rather than parsed — and `str` is what an
    /// unannotated field would have been anyway.
    pub fn result_type(&self) -> ResultType {
        result_type(&self.type_name).unwrap_or(ResultType::Str)
    }
}

fn result_type(name: &str) -> Option<ResultType> {
    RESULT_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == name)
        .map(|(_, kind)| *kind)
}

/// The complete parsed harness contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarnessSpec {
    pub name: String,
    pub description: String,
    /// What the session works on when the caller gives it nothing: a harness that
    /// always does the same job can say here what that is.
    pub topic: Option<String>,
    /// The model of every agent that names none, where the caller set none
    /// either: see [`provider::connect`](crate::provider::connect).
    pub model: Option<String>,
    /// Like [`HarnessSpec::model`], for how hard an agent thinks.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Like [`HarnessSpec::model`], for who an agent is.
    pub persona: Option<String>,
    /// Like [`HarnessSpec::model`], for what it answers in.
    pub language: Option<String>,
    /// Who works in the session when the caller seats nobody. Empty leaves it
    /// to the caller, or to one agent where the harness is content with that.
    pub team: Vec<MemberSpec>,
    /// What the harness asks to be allowed.
    pub access: AccessSpec,
    pub agents: AgentsSpec,
    pub loop_spec: LoopSpec,
    /// Tool names this harness permits. `None` means "every registered tool";
    /// a list narrows. See the narrow/widen rule in [`HarnessSpec::resolve_tools`].
    pub tools: Option<Vec<String>>,
    /// Model Context Protocol servers whose tools the session is to have as
    /// well. Starting somebody's program is asked for like any other access.
    pub mcp: Vec<McpServer>,
    /// Skill names this harness adds. `None` means "session skills only".
    pub skills: Option<Vec<String>>,
    /// Context source names this harness permits. `None` means "every
    /// registered source"; a list narrows, as [`HarnessSpec::tools`] does.
    pub context: Option<Vec<String>>,
    pub result: Vec<ResultField>,
    /// The author's own data. The runtime reads none of it, which is what sets
    /// it apart from every other key: a host may.
    pub metadata: Map<String, Value>,
}

impl HarnessSpec {
    /// Everything the file asks for that a session does not come with, one line
    /// each, for whoever has to say yes. Empty when there is nothing to decide.
    ///
    /// [`AccessSpec`] is most of it. The rest is what other keys ask for in
    /// passing: a server to take tools from is a program to run, and a file that
    /// names an agent's memory picks a place that is written to.
    pub fn requests(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.mcp.iter().map(McpServer::request).collect();
        for member in &self.team {
            if let Some(memory) = &member.memory {
                lines.push(format!(
                    "keep the notes of {} in {}",
                    visible(&member.name),
                    visible(memory)
                ));
            }
        }
        // Being held to fewer hosts is worth saying next to a request and is
        // none by itself.
        if self.access.asks() || !lines.is_empty() {
            lines.splice(0..0, self.access.lines());
        }
        lines
    }

    /// The tool names available under this harness.
    ///
    /// **Tools narrow.** A gameplan can only restrict the set, never extend
    /// it, because a tool is a handler supplied by the host program — a
    /// gameplan naming a tool nobody registered is naming nothing. That is an
    /// error rather than a silent drop, because silently ignoring a declared
    /// tool is how a session runs to completion doing none of what the
    /// gameplan asked for.
    ///
    /// Returns the permitted tool names in *registration* order.
    pub fn resolve_tools(&self, registered: &[String]) -> Result<Vec<String>> {
        self.narrow(
            self.tools.as_deref(),
            "tool",
            "session.add_tool(...)",
            registered,
        )
    }

    /// The context source names available under this harness.
    ///
    /// **Context narrows,** for the same reason tools do: a source is a
    /// function the host program supplied, so a gameplan naming one nobody
    /// registered is naming nothing.
    ///
    /// Returns the permitted source names in *registration* order.
    pub fn resolve_context(&self, registered: &[String]) -> Result<Vec<String>> {
        self.narrow(
            self.context.as_deref(),
            "context source",
            "session.add_context(...)",
            registered,
        )
    }

    /// Apply one declared list to what the host program registered.
    ///
    /// *kind* names what is being resolved and *remedy* the call that registers
    /// one; both appear in the refusal, which is the only thing that differs
    /// between [`HarnessSpec::resolve_tools`] and
    /// [`HarnessSpec::resolve_context`].
    fn narrow(
        &self,
        declared: Option<&[String]>,
        kind: &str,
        remedy: &str,
        registered: &[String],
    ) -> Result<Vec<String>> {
        let Some(declared) = declared else {
            return Ok(registered.to_vec());
        };
        let unknown: BTreeSet<&str> = declared
            .iter()
            .filter(|name| !registered.contains(name))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            let listed = unknown.into_iter().collect::<Vec<_>>().join(", ");
            let joined = registered.join(", ");
            let registered_list = if joined.is_empty() { "(none)" } else { &joined };
            return Err(Error::Session(format!(
                "Gameplan '{}' requires {kind}(s) {listed} which are not registered. \
                 Register them with {remedy} before run(). \
                 Registered: {registered_list}",
                self.name
            )));
        }
        Ok(registered
            .iter()
            .filter(|name| declared.contains(name))
            .cloned()
            .collect())
    }

    /// The skill names available under this harness.
    ///
    /// **Skills widen.** A skill is inert instruction text with no handler
    /// behind it, so a gameplan declaring one can load it itself. The result
    /// is the union of session-level and harness-declared skills, order
    /// preserved and duplicates dropped.
    pub fn resolve_skills(&self, session_skills: &[String]) -> Vec<String> {
        let mut combined: Vec<String> = Vec::with_capacity(session_skills.len());
        for name in session_skills.iter().chain(self.skills.iter().flatten()) {
            if !combined.contains(name) {
                combined.push(name.clone());
            }
        }
        combined
    }
}

/// Build a [`HarnessSpec`] from parsed frontmatter.
///
/// Every validation here is a *load-time* one: it depends only on the file,
/// not on how a session was configured. Run-time checks live in
/// [`validate_harness`].
pub fn parse_harness(data: &Value, source: &str) -> Result<HarnessSpec> {
    let Value::Object(data) = data else {
        return Err(Error::GameplanLoad(format!(
            "Gameplan frontmatter in {source} must be a mapping, got {}.",
            type_name(data)
        )));
    };

    check_keys(data, TOP_KEYS, "", source)?;

    let name = text(data, "name");
    if !name.is_empty() && !SLUG_RE.is_match(&name) {
        return Err(Error::GameplanLoad(format!(
            "Gameplan name '{name}' in {source} must be a lowercase slug \
             (letters, digits, '-' or '_')."
        )));
    }

    Ok(HarnessSpec {
        name,
        description: text(data, "description"),
        topic: parse_text(data.get("topic"), "topic", source)?,
        model: parse_text(data.get("model"), "model", source)?,
        reasoning_effort: parse_effort(data.get("reasoning_effort"), "reasoning_effort", source)?,
        persona: parse_text(data.get("persona"), "persona", source)?,
        language: parse_text(data.get("language"), "language", source)?,
        team: parse_team(get(data, "team"), source)?,
        access: parse_access(get(data, "access"), source)?,
        agents: parse_agents(get(data, "agents"), source)?,
        loop_spec: parse_loop(get(data, "loop"), source)?,
        tools: parse_name_list(get(data, "tools"), "tools", source)?,
        mcp: parse_mcp(get(data, "mcp"), source)?,
        skills: parse_name_list(get(data, "skills"), "skills", source)?,
        context: parse_name_list(get(data, "context"), "context", source)?,
        result: parse_result(get(data, "result"), source)?,
        metadata: match get(data, "metadata") {
            None => Map::new(),
            Some(Value::Object(metadata)) => metadata.clone(),
            Some(_) => {
                return Err(Error::GameplanLoad(format!(
                    "'metadata' in {source} must be a mapping."
                )))
            }
        },
    })
}

/// What a session may use once the harness has narrowed what it registered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Permitted {
    /// Tool names, in registration order.
    pub tools: Vec<String>,
    /// Context source names, in registration order.
    pub context: Vec<String>,
}

/// Check a configured session against the contract.
///
/// Returns what the session may use, and reports every problem the caller can
/// fix at once rather than one per run.
pub fn validate_harness(
    spec: &HarnessSpec,
    participants: &[String],
    orchestrator: Option<&str>,
    registered_tools: &[String],
    registered_context: &[String],
) -> Result<Permitted> {
    let mut problems: Vec<String> = Vec::new();

    if spec.agents.orchestrator.required && orchestrator.is_none_or(|name| name.is_empty()) {
        problems.push(format!(
            "gameplan '{}' requires an orchestrator; add an agent whose role is \
             'orchestrator', under 'team' in the file or with session.add_agent(...)",
            spec.name
        ));
    }
    // A phase waiting for somebody who is not there would never close.
    for phase in &spec.loop_spec.phases {
        let absent: Vec<&str> = phase
            .agents
            .iter()
            .filter(|name| !participants.contains(name))
            .map(String::as_str)
            .collect();
        if !absent.is_empty() {
            problems.push(format!(
                "phase '{}' calls on {}, and no participant has that name; seated: {}",
                phase.name,
                absent.join(", "),
                participants.join(", ")
            ));
        }
    }

    let count = participants.len() as i64;
    let bounds = &spec.agents.participants;
    if count < bounds.min {
        problems.push(format!(
            "gameplan '{}' requires at least {} participant(s), got {count}",
            spec.name, bounds.min
        ));
    }
    if let Some(maximum) = bounds.max {
        if count > maximum {
            problems.push(format!(
                "gameplan '{}' allows at most {maximum} participant(s), got {count}: {}",
                spec.name,
                participants.join(", ")
            ));
        }
    }

    let duplicates: BTreeSet<&str> = participants
        .iter()
        .filter(|name| participants.iter().filter(|other| other == name).count() > 1)
        .map(String::as_str)
        .collect();
    if !duplicates.is_empty() {
        problems.push(format!(
            "duplicate agent name(s): {} — agents are addressed by name, so names \
             must be unique",
            duplicates.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(orchestrator) = orchestrator.filter(|name| !name.is_empty()) {
        if participants.iter().any(|name| name == orchestrator) {
            problems.push(format!(
                "orchestrator '{orchestrator}' shares a name with a participant"
            ));
        }
    }

    let mut permitted = Permitted::default();
    match spec.resolve_tools(registered_tools) {
        Ok(resolved) => permitted.tools = resolved,
        Err(error) => problems.push(error.to_string()),
    }
    match spec.resolve_context(registered_context) {
        Ok(resolved) => permitted.context = resolved,
        Err(error) => problems.push(error.to_string()),
    }

    if !problems.is_empty() {
        let listed: Vec<String> = problems
            .iter()
            .map(|problem| format!("  - {problem}"))
            .collect();
        return Err(Error::Session(format!(
            "Session does not satisfy the harness:\n{}",
            listed.join("\n")
        )));
    }
    Ok(permitted)
}

/// For whoever writes the agents under 'agents', which is where most people would
/// look for them. That key says who has to be there, and 'team' who is.
const THE_AGENTS: &str = "The agents themselves are named under 'team'.";

/// `{type: str, description: What broke, in one sentence}` is what people write,
/// and to YAML it has a third key: `in one sentence`, with nothing under it.
const CUT_BY_A_COMMA: &str = "If this is the rest of a text between { and }, the comma ended it: \
put the text in quotes.";

/// Refuse a key the contract does not have, and say which one was meant.
fn check_keys(data: &Map<String, Value>, known: &[&str], place: &str, source: &str) -> Result<()> {
    let Some(key) = data.keys().find(|key| !known.contains(&key.as_str())) else {
        return Ok(());
    };
    let elsewhere = match place {
        "agents" => THE_AGENTS,
        _ => "Data of your own goes under the top-level 'metadata'.",
    };
    let place = if place.is_empty() {
        String::new()
    } else {
        format!(" in '{place}'")
    };
    let mut guess = closest(key, known.iter().copied())
        .map(|near| format!(" Did you mean '{near}'?"))
        .unwrap_or_default();
    if data[key].is_null() && key.contains(' ') {
        guess = format!(" {CUT_BY_A_COMMA}");
    }
    Err(Error::GameplanLoad(format!(
        "Unknown key '{key}'{place} in {source}.{guess} Known here: {}. {elsewhere}",
        known.join(", ")
    )))
}

/// Who the file seats. A name with text after it is that agent's job, and a
/// plain list of names is a team whose jobs are all in the body.
fn parse_team(raw: Option<&Value>, source: &str) -> Result<Vec<MemberSpec>> {
    let mut listed = Map::new();
    let raw = match raw {
        None => return Ok(Vec::new()),
        Some(Value::Object(raw)) => raw,
        Some(Value::Array(names)) if names.iter().all(Value::is_string) => {
            for name in names.iter().filter_map(Value::as_str) {
                if listed.insert(name.to_string(), Value::Null).is_some() {
                    return Err(Error::GameplanLoad(format!(
                        "'team' in {source} names {name} twice."
                    )));
                }
            }
            &listed
        }
        Some(_) => {
            return Err(Error::GameplanLoad(format!(
                "'team' in {source} must be a list of names, or a mapping of agent names to \
                 what each of them does."
            )))
        }
    };

    let mut team = Vec::with_capacity(raw.len());
    let mut after_a_text = false;
    for (name, entry) in raw {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::GameplanLoad(format!(
                "An agent in 'team' in {source} has no name."
            )));
        }
        // It would be seated, and say something every round.
        if after_a_text && entry.is_null() && name.contains(' ') {
            return Err(Error::GameplanLoad(format!(
                "'team' in {source} has an agent '{name}', and nothing for it to do. \
                 {CUT_BY_A_COMMA}"
            )));
        }
        after_a_text = entry.is_string();
        let key = format!("team.{name}");
        let member = match entry {
            Value::Null => MemberSpec::default(),
            Value::String(_) => MemberSpec {
                role: parse_text(Some(entry), &key, source)?,
                ..MemberSpec::default()
            },
            Value::Object(entry) => parse_member(entry, &key, source)?,
            _ => {
                return Err(Error::GameplanLoad(format!(
                    "'{key}' in {source} must say what the agent does, or be a mapping of its \
                     options."
                )))
            }
        };
        team.push(MemberSpec {
            name: name.to_string(),
            ..member
        });
    }
    Ok(team)
}

fn parse_member(entry: &Map<String, Value>, key: &str, source: &str) -> Result<MemberSpec> {
    check_keys(entry, MEMBER_KEYS, key, source)?;
    let text = |option: &str| parse_text(entry.get(option), &format!("{key}.{option}"), source);
    let names =
        |option: &str| parse_name_list(get(entry, option), &format!("{key}.{option}"), source);
    Ok(MemberSpec {
        name: String::new(),
        role: text("role")?,
        persona: text("persona")?,
        model: text("model")?,
        reasoning_effort: parse_effort(
            entry.get("reasoning_effort"),
            &format!("{key}.reasoning_effort"),
            source,
        )?,
        language: text("language")?,
        system_prompt: text("system_prompt")?,
        skills: names("skills")?,
        tools: names("tools")?,
        memory: text("memory")?,
        workspace: text("workspace")?,
    })
}

fn parse_access(raw: Option<&Value>, source: &str) -> Result<AccessSpec> {
    let Some(raw) = raw else {
        return Ok(AccessSpec::default());
    };
    let Value::Object(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'access' in {source} must be a mapping with any of {}.",
            ACCESS_KEYS.join(", ")
        )));
    };
    check_keys(raw, ACCESS_KEYS, "access", source)?;
    let list = |key: &str| {
        parse_name_list(get(raw, key), &format!("access.{key}"), source)
            .map(Option::unwrap_or_default)
    };
    Ok(AccessSpec {
        read: list("read")?,
        write: list("write")?,
        commands: list("commands")?,
        hosts: list("hosts")?,
    })
}

/// The servers a harness takes tools from, by name. A text is all there is to
/// say about most: what starts it, or where it is.
fn parse_mcp(raw: Option<&Value>, source: &str) -> Result<Vec<McpServer>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Value::Object(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'mcp' in {source} must be a mapping of server names to a command line, a URL, or \
             any of {}.",
            MCP_KEYS.join(", ")
        )));
    };
    let mut servers = Vec::with_capacity(raw.len());
    for (name, entry) in raw {
        let key = format!("mcp.{name}");
        let server = match entry {
            Value::String(address) => McpServer::new(name, address),
            Value::Object(entry) => parse_mcp_server(name, entry, &key, source)?,
            _ => {
                return Err(Error::GameplanLoad(format!(
                    "'{key}' in {source} must be a command line, a URL, or a mapping of {}.",
                    MCP_KEYS.join(", ")
                )))
            }
        };
        servers.push(
            server.map_err(|error| Error::GameplanLoad(format!("'{key}' in {source}: {error}")))?,
        );
    }
    Ok(servers)
}

/// The outer error is about the file, the inner one about the server.
fn parse_mcp_server(
    name: &str,
    entry: &Map<String, Value>,
    key: &str,
    source: &str,
) -> Result<Result<McpServer>> {
    check_keys(entry, MCP_KEYS, key, source)?;
    let text = |option: &str| parse_text(entry.get(option), &format!("{key}.{option}"), source);
    let pairs = |option: &str| parse_pairs(get(entry, option), &format!("{key}.{option}"), source);
    let args = parse_name_list(get(entry, "args"), &format!("{key}.args"), source)?;
    let server = match (text("command")?, text("url")?) {
        (Some(line), None) => match args {
            None => McpServer::new(name, &line),
            // The way other programs write it down: the command is one word then.
            Some(args) => {
                let words = std::iter::once(line).chain(args).collect();
                Ok(McpServer::at(name, McpAddress::Command(words)))
            }
        },
        (None, Some(url)) if args.is_none() => Ok(McpServer::at(name, McpAddress::Url(url))),
        _ => {
            return Err(Error::GameplanLoad(format!(
                "'{key}' in {source} needs either a 'command', with or without 'args', or a \
                 'url'."
            )))
        }
    };
    let server = McpServer {
        env: pairs("env")?,
        headers: pairs("headers")?,
        tools: parse_name_list(get(entry, "tools"), &format!("{key}.tools"), source)?,
        timeout_sec: match get(entry, "timeout_sec") {
            None => None,
            seconds => {
                let key = format!("{key}.timeout_sec");
                u64::try_from(parse_int_at_least(seconds, 1, 1, &key, source)?).ok()
            }
        },
        ..match server {
            Ok(server) => server,
            Err(error) => return Ok(Err(error)),
        }
    };
    Ok(server.check().map(|()| server))
}

/// A mapping of names to texts. A number or a flag is the text it is written as.
fn parse_pairs(raw: Option<&Value>, key: &str, source: &str) -> Result<Vec<(String, String)>> {
    let wrong = || {
        Error::GameplanLoad(format!(
            "'{key}' in {source} must be a mapping of names to texts."
        ))
    };
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let pairs = raw.as_object().ok_or_else(wrong)?.iter();
    pairs
        .map(|(name, value)| match value {
            Value::String(text) => Ok((name.clone(), text.clone())),
            Value::Number(_) | Value::Bool(_) => Ok((name.clone(), value.to_string())),
            _ => Err(wrong()),
        })
        .collect()
}

fn parse_agents(raw: Option<&Value>, source: &str) -> Result<AgentsSpec> {
    let Some(raw) = raw else {
        return Ok(AgentsSpec::default());
    };
    let Value::Object(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'agents' in {source} says who has to be there, and must be a mapping with any of {}. \
             {THE_AGENTS}",
            AGENTS_KEYS.join(", ")
        )));
    };
    check_keys(raw, AGENTS_KEYS, "agents", source)?;

    let orchestrator = match get(raw, "orchestrator") {
        None => OrchestratorSpec::default(),
        Some(Value::Bool(required)) => OrchestratorSpec {
            required: *required,
            instruction: String::new(),
        },
        Some(Value::Object(orchestrator)) => {
            check_keys(
                orchestrator,
                ORCHESTRATOR_KEYS,
                "agents.orchestrator",
                source,
            )?;
            OrchestratorSpec {
                required: parse_bool(
                    orchestrator.get("required"),
                    false,
                    "agents.orchestrator.required",
                    source,
                )?,
                instruction: text(orchestrator, "instruction"),
            }
        }
        Some(_) => {
            return Err(Error::GameplanLoad(format!(
                "'agents.orchestrator' in {source} must be a bool or a mapping."
            )))
        }
    };

    let participants = match get(raw, "participants") {
        None => ParticipantSpec::default(),
        Some(Value::Object(participants)) => {
            check_keys(
                participants,
                PARTICIPANTS_KEYS,
                "agents.participants",
                source,
            )?;
            let minimum = parse_int_at_least(
                participants.get("min"),
                1,
                1,
                "agents.participants.min",
                source,
            )?;
            let maximum = match get(participants, "max") {
                None => None,
                Some(value) => Some(parse_int_at_least(
                    Some(value),
                    1,
                    1,
                    "agents.participants.max",
                    source,
                )?),
            };
            if maximum.is_some_and(|maximum| maximum < minimum) {
                return Err(Error::GameplanLoad(format!(
                    "'agents.participants.max' ({}) is below 'min' ({minimum}) in {source}.",
                    maximum.expect("checked just above")
                )));
            }
            ParticipantSpec {
                min: minimum,
                max: maximum,
            }
        }
        Some(_) => {
            return Err(Error::GameplanLoad(format!(
                "'agents.participants' in {source} must be a mapping."
            )))
        }
    };

    Ok(AgentsSpec {
        orchestrator,
        participants,
    })
}

fn parse_loop(raw: Option<&Value>, source: &str) -> Result<LoopSpec> {
    let Some(raw) = raw else {
        return Ok(LoopSpec::default());
    };
    let Value::Object(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'loop' in {source} must be a mapping."
        )));
    };
    check_keys(raw, LOOP_KEYS, "loop", source)?;

    let terminate: Vec<String> = match raw.get("terminate_on") {
        None => LoopSpec::default().terminate_on,
        Some(value) => {
            // A bare string is one keyword; `[]` is a harness that declares it
            // has no way to stop, which is worth saying at load rather than at
            // turn `max_turns`.
            let keywords: Vec<&Value> = match value {
                Value::String(_) | Value::Bool(_) => vec![value],
                Value::Array(items) if !items.is_empty() => items.iter().collect(),
                _ => {
                    return Err(Error::GameplanLoad(format!(
                        "'loop.terminate_on' in {source} must be a non-empty list — \
                         a harness with no terminator cannot end."
                    )))
                }
            };
            words(&keywords, "loop.terminate_on", source)?
        }
    };
    if terminate.is_empty() {
        return Err(Error::GameplanLoad(format!(
            "'loop.terminate_on' in {source} contains no usable keywords."
        )));
    }
    if matches!(raw.get("max_concurrent_agents"), Some(Value::Number(number)) if number.is_f64()) {
        return Err(Error::GameplanLoad(format!(
            "'loop.max_concurrent_agents' in {source} must be an integer."
        )));
    }

    Ok(LoopSpec {
        max_turns: parse_int_at_least(raw.get("max_turns"), 50, 1, "loop.max_turns", source)?,
        max_rounds: match get(raw, "max_rounds") {
            None => None,
            declared => Some(parse_int_at_least(
                declared,
                1,
                1,
                "loop.max_rounds",
                source,
            )?),
        },
        max_concurrent_agents: usize::try_from(parse_int_at_least(
            raw.get("max_concurrent_agents"),
            1,
            1,
            "loop.max_concurrent_agents",
            source,
        )?)
        .map_err(|_| {
            Error::GameplanLoad(format!(
                "'loop.max_concurrent_agents' in {source} exceeds this platform's limit."
            ))
        })?,
        terminate_on: terminate,
        phases: parse_phases(get(raw, "phases"), source)?,
        advance_on: get(raw, "advance_on")
            .map(|keyword| word(keyword, "loop.advance_on", source))
            .transpose()?
            .filter(|keyword| !keyword.is_empty())
            .unwrap_or_else(|| "NEXT_PHASE".to_string()),
        orchestrator_retries: parse_int_at_least(
            raw.get("orchestrator_retries"),
            2,
            0,
            "loop.orchestrator_retries",
            source,
        )?,
        verdict_rethink: parse_bool(
            raw.get("verdict_rethink"),
            true,
            "loop.verdict_rethink",
            source,
        )?,
    })
}

fn parse_phases(raw: Option<&Value>, source: &str) -> Result<Vec<PhaseSpec>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Value::Array(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'loop.phases' in {source} must be a list."
        )));
    };

    let mut phases: Vec<PhaseSpec> = Vec::with_capacity(raw.len());
    for entry in raw {
        let Value::Object(entry) = entry else {
            return Err(Error::GameplanLoad(format!(
                "Each entry in 'loop.phases' in {source} must be a mapping."
            )));
        };
        let name = match get(entry, "name") {
            None => String::new(),
            Some(name) => word(name, "loop.phases.name", source)?,
        };
        if name.is_empty() {
            return Err(Error::GameplanLoad(format!(
                "A phase in {source} is missing 'name'."
            )));
        }
        if !SLUG_RE.is_match(&name) {
            return Err(Error::GameplanLoad(format!(
                "Phase name '{name}' in {source} must be a lowercase slug."
            )));
        }
        if phases.iter().any(|phase| phase.name == name) {
            return Err(Error::GameplanLoad(format!(
                "Duplicate phase name '{name}' in {source}."
            )));
        }
        check_keys(entry, PHASE_KEYS, &format!("loop.phases[{name}]"), source)?;
        phases.push(PhaseSpec {
            instruction: text(entry, "instruction"),
            rounds: parse_int_at_least(
                entry.get("rounds"),
                1,
                1,
                &format!("loop.phases[{name}].rounds"),
                source,
            )?,
            rethink: parse_bool(
                entry.get("rethink"),
                false,
                &format!("loop.phases[{name}].rethink"),
                source,
            )?,
            agents: parse_phase_agents(get(entry, "agents"), &name, source)?,
            parallel: parse_parallel(get(entry, "parallel"), &name, source)?,
            advance_on: get(entry, "advance_on")
                .map(|keyword| word(keyword, &format!("loop.phases[{name}].advance_on"), source))
                .transpose()?
                .filter(|keyword| !keyword.is_empty()),
            name,
        });
    }
    Ok(phases)
}

/// Who a phase calls on, with one name allowed to stand without a list.
fn parse_phase_agents(raw: Option<&Value>, phase: &str, source: &str) -> Result<Vec<String>> {
    let key = format!("loop.phases[{phase}].agents");
    let names = parse_name_list(raw, &key, source)?.unwrap_or_default();
    if raw.is_some() && names.is_empty() {
        return Err(Error::GameplanLoad(format!(
            "'{key}' in {source} names nobody. Leave it out for everyone."
        )));
    }
    if let Some(repeated) = names
        .iter()
        .enumerate()
        .find(|(index, name)| names[..*index].contains(name))
    {
        return Err(Error::GameplanLoad(format!(
            "'{key}' in {source} names '{}' twice; a round is one turn each. \
             Raise 'rounds' to hear from them again.",
            repeated.1
        )));
    }
    Ok(names)
}

/// `true`, `false`, or how many may work at the same time.
fn parse_parallel(raw: Option<&Value>, phase: &str, source: &str) -> Result<Option<usize>> {
    match raw {
        None | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(ALL_AT_ONCE)),
        Some(value) => coerce_int(value)
            .and_then(|width| usize::try_from(width).ok())
            .filter(|width| *width > 0)
            .map(Some)
            .ok_or_else(|| {
                Error::GameplanLoad(format!(
                    "'loop.phases[{phase}].parallel' in {source} must be true, false, or how \
                     many agents may work at once, got {}.",
                    pyfmt::repr(value)
                ))
            }),
    }
}

/// One word the author chose: a name, or what an agent says to end a phase.
///
/// By the time it gets here YAML has read it, and a `YES` or an `off` that is not
/// in quotes has become a truth value. Its spelling is gone, so there is nothing
/// to be made of it but a word that nobody would ever say.
fn word(raw: &Value, key: &str, source: &str) -> Result<String> {
    match raw {
        Value::String(text) => Ok(text.trim().to_string()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(_) => Err(Error::GameplanLoad(format!(
            "'{key}' in {source} has a word that YAML takes for true or false, as it does with \
             yes, no, on and off. Put it in quotes."
        ))),
        _ => Err(Error::GameplanLoad(format!(
            "'{key}' in {source} takes words, got {}.",
            pyfmt::repr(raw)
        ))),
    }
}

/// Several of them, without the empty ones.
fn words(raw: &[&Value], key: &str, source: &str) -> Result<Vec<String>> {
    let read = raw.iter().map(|item| word(item, key, source));
    let mut words = read.collect::<Result<Vec<String>>>()?;
    words.retain(|word| !word.is_empty());
    Ok(words)
}

/// Parse a tri-state name list: absent → `None`, `[]` → empty, list → those.
fn parse_name_list(raw: Option<&Value>, key: &str, source: &str) -> Result<Option<Vec<String>>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let items: Vec<&Value> = match raw {
        Value::String(_) => vec![raw],
        Value::Array(items) => items.iter().collect(),
        _ => {
            let of = if key.starts_with("access.") {
                ""
            } else {
                " of names"
            };
            return Err(Error::GameplanLoad(format!(
                "'{key}' in {source} must be a list{of}."
            )));
        }
    };
    let names = words(&items, key, source)?;
    if key == "tools" || key.ends_with(".tools") {
        let clashes: BTreeSet<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| RESERVED_TOOL_NAMES.contains(name))
            .collect();
        if !clashes.is_empty() {
            return Err(Error::GameplanLoad(format!(
                "'{key}' in {source} names reserved tool(s) {}; the runtime supplies them.",
                clashes.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
    }
    Ok(Some(names))
}

fn parse_result(raw: Option<&Value>, source: &str) -> Result<Vec<ResultField>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Value::Object(raw) = raw else {
        return Err(Error::GameplanLoad(format!(
            "'result' in {source} must be a mapping."
        )));
    };

    let mut fields: Vec<ResultField> = Vec::with_capacity(raw.len());
    for (name, value) in raw {
        let field_name = name.trim();
        if field_name.is_empty() {
            continue;
        }
        let (type_name, description) = match value {
            Value::String(spelling) => (spelling.trim().to_string(), String::new()),
            Value::Object(entry) => {
                check_keys(entry, RESULT_KEYS, &format!("result.{field_name}"), source)?;
                let type_name = entry
                    .get("type")
                    .filter(|value| pyfmt::truthy(value))
                    .map_or_else(
                        || "str".to_string(),
                        |value| pyfmt::str(value).trim().to_string(),
                    );
                (type_name, text(entry, "description"))
            }
            _ => {
                return Err(Error::GameplanLoad(format!(
                    "'result.{field_name}' in {source} must be a type name or a mapping."
                )))
            }
        };
        if result_type(&type_name).is_none() {
            let known: Vec<&str> = RESULT_TYPES.iter().map(|(spelling, _)| *spelling).collect();
            return Err(Error::GameplanLoad(format!(
                "'result.{field_name}' in {source} has unknown type '{type_name}'. Known: {}.",
                known.join(", ")
            )));
        }
        fields.push(ResultField {
            name: field_name.to_string(),
            type_name,
            description,
        });
    }
    Ok(fields)
}

/// An integer key with a floor, or *default* when the key is absent.
///
/// *minimum* is the only thing that varies across the callers: a bound is `1`
/// because a loop that may run zero rounds is not a session, while
/// `orchestrator_retries: 0` means "do not re-ask", which is a real choice for
/// a harness that would rather end than nag.
fn parse_int_at_least(
    raw: Option<&Value>,
    default: i64,
    minimum: i64,
    key: &str,
    source: &str,
) -> Result<i64> {
    let Some(value) = raw else {
        return Ok(default);
    };
    let parsed = coerce_int(value).ok_or_else(|| {
        Error::GameplanLoad(format!(
            "'{key}' in {source} must be an integer, got {}.",
            pyfmt::repr(value)
        ))
    })?;
    if parsed < minimum {
        return Err(Error::GameplanLoad(format!(
            "'{key}' in {source} must be >= {minimum}, got {parsed}."
        )));
    }
    Ok(parsed)
}

/// Text that says something, or nothing at all.
fn parse_text(raw: Option<&Value>, key: &str, source: &str) -> Result<Option<String>> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim().to_string())),
        Some(value) => Err(Error::GameplanLoad(format!(
            "'{key}' in {source} must be text, got {}.",
            pyfmt::repr(value)
        ))),
    }
}

fn parse_effort(raw: Option<&Value>, key: &str, source: &str) -> Result<Option<ReasoningEffort>> {
    parse_text(raw, key, source)?
        .map(|level| {
            ReasoningEffort::parse(&level)
                .map_err(|error| Error::GameplanLoad(format!("'{key}' in {source}: {error}")))
        })
        .transpose()
}

/// Require an actual YAML boolean instead of truth-testing arbitrary data.
fn parse_bool(raw: Option<&Value>, default: bool, key: &str, source: &str) -> Result<bool> {
    match raw {
        None => Ok(default),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(value) => Err(Error::GameplanLoad(format!(
            "'{key}' in {source} must be a boolean, got {}.",
            pyfmt::repr(value)
        ))),
    }
}

/// An integer from a number or a decimal string, and nothing else.
///
/// A bool is refused rather than counted as 0 or 1, so `max_rounds: true`
/// cannot quietly mean one round.
fn coerce_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float.trunc() as i64)),
        Value::String(text) => parse_int_literal(text),
        _ => None,
    }
}

/// The integer literal a frontmatter string may spell: surrounding space, a
/// sign, then digits that may be grouped with single underscores.
fn parse_int_literal(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') {
        return None;
    }
    if digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let magnitude = digits.replace('_', "").parse::<i64>().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// A mapping entry, treating an explicit `null` as absent.
///
/// Only for the keys whose default is "the structure was not declared" —
/// `agents: ~` means the same as no `agents:` at all. Keys with a scalar
/// default read `Map::get` directly, because `verdict_rethink: ~` is a
/// declared value of the wrong type rather than an undeclared key.
fn get<'a>(data: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    data.get(key).filter(|value| !value.is_null())
}

/// `str(data.get(key, "") or "").strip()`.
fn text(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .filter(|value| pyfmt::truthy(value))
        .map(|value| pyfmt::str(value).trim().to_string())
        .unwrap_or_default()
}

/// The type name used by the one error that reports it.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(data: Value) -> Result<HarnessSpec> {
        parse_harness(&data, "test.md")
    }

    fn ok(data: Value) -> HarnessSpec {
        parse(data).expect("valid harness")
    }

    fn message(data: Value) -> String {
        parse(data).expect_err("invalid harness").to_string()
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn the_orchestrator_key_takes_two_shapes_and_refuses_a_third() {
        assert!(!ok(json!({})).agents.orchestrator.required);
        assert!(
            ok(json!({"agents": {"orchestrator": true}}))
                .agents
                .orchestrator
                .required
        );

        let spec = ok(json!({
            "agents": {"orchestrator": {"required": true, "instruction": "Be brief."}}
        }));
        assert!(spec.agents.orchestrator.required);
        assert_eq!(spec.agents.orchestrator.instruction, "Be brief.");

        assert!(message(json!({"agents": {"orchestrator": 3}})).contains("bool or a mapping"));
    }

    #[test]
    fn participant_bounds_default_open_and_parse_when_given() {
        // An absent `max` is unbounded, not zero — the difference between a
        // harness that seats anyone and one that seats nobody.
        assert_eq!(
            ok(json!({})).agents.participants,
            ParticipantSpec::default()
        );
        assert_eq!(
            ok(json!({"agents": {"participants": {"min": 2, "max": 5}}}))
                .agents
                .participants,
            ParticipantSpec {
                min: 2,
                max: Some(5)
            }
        );
    }

    #[test]
    fn unsatisfiable_bounds_are_rejected() {
        assert!(
            message(json!({"agents": {"participants": {"min": 4, "max": 2}}}))
                .contains("below 'min'")
        );
        assert!(message(json!({"agents": {"participants": {"min": 0}}})).contains(">= 1"));
    }

    #[test]
    fn loop_defaults_include_the_judges_rethink() {
        let loop_spec = ok(json!({})).loop_spec;
        assert_eq!(loop_spec.terminate_on, names(&["END_SESSION"]));
        // Not the number it would run, which depends on what else is declared.
        assert_eq!(loop_spec.max_rounds, None);
        assert_eq!(
            ok(json!({"loop": {"max_rounds": 7}})).loop_spec.max_rounds,
            Some(7)
        );
        assert_eq!(loop_spec.max_concurrent_agents, 1);
        assert_eq!(
            ok(json!({"loop": {"max_concurrent_agents": 3}}))
                .loop_spec
                .max_concurrent_agents,
            3
        );
        assert!(loop_spec.phases.is_empty());
        assert!(loop_spec.verdict_rethink);

        assert!(
            !ok(json!({"loop": {"verdict_rethink": false}}))
                .loop_spec
                .verdict_rethink
        );
    }

    #[test]
    fn a_single_terminator_is_wrapped_and_none_at_all_is_refused() {
        assert_eq!(
            ok(json!({"loop": {"terminate_on": "DONE"}}))
                .loop_spec
                .terminate_on,
            names(&["DONE"])
        );
        assert!(message(json!({"loop": {"terminate_on": []}})).contains("cannot end"));
        assert!(message(json!({"loop": {"terminate_on": ["  "]}})).contains("no usable keywords"));
    }

    #[test]
    fn the_consensus_keyword_is_recognised_only_when_declared() {
        let spec = ok(json!({"loop": {"terminate_on": ["END_SESSION", "CONSENSUS_REACHED"]}}));
        assert_eq!(
            spec.loop_spec.consensus_keyword(),
            Some("CONSENSUS_REACHED")
        );
        assert_eq!(
            ok(json!({"loop": {"terminate_on": ["END_SESSION"]}}))
                .loop_spec
                .consensus_keyword(),
            None
        );
    }

    #[test]
    fn a_scalar_of_the_wrong_type_is_rejected_not_coerced() {
        // A bare bool has to be caught too, or it would count as 0 or 1; and
        // a quoted "false" is a string that must not become true merely
        // because non-empty strings are truthy.
        assert!(message(json!({"loop": {"max_rounds": "many"}})).contains("must be an integer"));
        assert!(message(json!({"loop": {"max_rounds": true}})).contains("must be an integer"));
        for value in [json!(true), json!("many"), json!(1.5)] {
            assert!(message(json!({"loop": {"max_concurrent_agents": value}}))
                .contains("must be an integer"));
        }
        assert!(message(json!({"loop": {"max_concurrent_agents": 0}})).contains(">= 1"));
        assert!(
            message(json!({"loop": {"verdict_rethink": "false"}})).contains("must be a boolean")
        );
    }

    #[test]
    fn phase_fields_default_to_one_round_and_no_rethink() {
        let spec = ok(json!({"loop": {"phases": [
            {"name": "think", "instruction": "Alone.", "rounds": 2},
            {"name": "rethink", "rethink": true},
        ]}}));
        assert_eq!(
            spec.loop_spec.phases[0],
            PhaseSpec {
                name: "think".into(),
                instruction: "Alone.".into(),
                rounds: 2,
                rethink: false,
                agents: Vec::new(),
                parallel: None,
                advance_on: None,
            }
        );
        assert!(spec.loop_spec.phases[1].rethink);
        assert_eq!(spec.loop_spec.phases[1].rounds, 1);
    }

    #[test]
    fn a_phase_says_who_works_in_it_and_how() {
        let phase = |entry: Value| {
            let mut entry = entry;
            entry["name"] = json!("build");
            ok(json!({"loop": {"phases": [entry]}}))
                .loop_spec
                .phases
                .remove(0)
        };
        let build = phase(json!({"agents": ["Maker", "Checker"], "advance_on": "APPROVED"}));
        assert_eq!(build.agents, names(&["Maker", "Checker"]));
        assert_eq!(build.advance_on.as_deref(), Some("APPROVED"));
        assert_eq!(phase(json!({"agents": "Maker"})).agents, names(&["Maker"]));

        for (written, expected) in [
            (json!(true), Some(ALL_AT_ONCE)),
            (json!(3), Some(3)),
            (json!(1), Some(1)),
            (json!(false), None),
            (json!(null), None),
        ] {
            assert_eq!(phase(json!({"parallel": written})).parallel, expected);
        }
    }

    #[test]
    fn a_malformed_phase_list_is_rejected() {
        for (phases, expected) in [
            (json!([{"instruction": "x"}]), "missing 'name'"),
            (json!([{"name": "a"}, {"name": "a"}]), "Duplicate phase"),
            (json!([{"name": "Think Hard"}]), "lowercase slug"),
            (json!({"name": "think"}), "must be a list"),
            (
                json!([{"name": "think", "rethink": "false"}]),
                "must be a boolean",
            ),
            (json!([{"name": "a", "agents": []}]), "names nobody"),
            (
                json!([{"name": "a", "agents": ["X", "X"]}]),
                "names 'X' twice",
            ),
            (
                json!([{"name": "a", "agents": 3}]),
                "must be a list of names",
            ),
            (
                json!([{"name": "a", "parallel": 0}]),
                "must be true, false, or",
            ),
            (
                json!([{"name": "a", "parallel": "yes"}]),
                "must be true, false, or",
            ),
        ] {
            let reported = message(json!({"loop": {"phases": phases}}));
            assert!(reported.contains(expected), "{reported}");
        }
    }

    #[test]
    fn the_tools_key_narrows_what_was_registered() {
        // Absent means all, empty means none, named means those — in
        // registration order, not in the order the harness happened to list.
        assert_eq!(
            ok(json!({}))
                .resolve_tools(&names(&["cmd", "read_file"]))
                .expect("all"),
            names(&["cmd", "read_file"])
        );
        assert!(ok(json!({"tools": []}))
            .resolve_tools(&names(&["cmd"]))
            .expect("none")
            .is_empty());

        let spec = ok(json!({"tools": ["list_dir", "cmd"]}));
        assert_eq!(
            spec.resolve_tools(&names(&["cmd", "read_file", "list_dir"]))
                .expect("narrowed"),
            names(&["cmd", "list_dir"])
        );
    }

    #[test]
    fn an_unknown_tool_is_an_error_not_a_silent_drop() {
        let spec = ok(json!({"name": "x", "tools": ["teleport"]}));
        let error = spec
            .resolve_tools(&names(&["cmd"]))
            .expect_err("unregistered");
        assert!(error.to_string().contains("teleport"), "{error}");
    }

    #[test]
    fn a_reserved_tool_name_is_rejected_at_load() {
        assert!(message(json!({"tools": ["Skill"]})).contains("reserved"));
    }

    #[test]
    fn the_skills_key_unions_with_the_session_and_dedupes() {
        let spec = ok(json!({"skills": ["challenge", "summarize"]}));
        assert_eq!(
            spec.resolve_skills(&names(&["summarize"])),
            names(&["summarize", "challenge"])
        );
        assert_eq!(
            spec.resolve_skills(&names(&["summarize", "summarize"])),
            names(&["summarize", "challenge"])
        );
        assert_eq!(ok(json!({})).resolve_skills(&names(&["a"])), names(&["a"]));
    }

    #[test]
    fn the_context_key_narrows_what_was_registered() {
        // Same tri-state as `tools`, and the same registration ordering.
        assert_eq!(
            ok(json!({}))
                .resolve_context(&names(&["repo_map", "schema"]))
                .expect("all"),
            names(&["repo_map", "schema"])
        );
        assert!(ok(json!({"context": []}))
            .resolve_context(&names(&["repo_map"]))
            .expect("none")
            .is_empty());
        assert_eq!(
            ok(json!({"context": ["schema", "repo_map"]}))
                .resolve_context(&names(&["repo_map", "schema", "roster"]))
                .expect("narrowed"),
            names(&["repo_map", "schema"])
        );
    }

    #[test]
    fn an_unknown_context_source_is_an_error_and_says_how_to_register_one() {
        let spec = ok(json!({"name": "x", "context": ["repo_map"]}));
        let error = spec.resolve_context(&[]).expect_err("unregistered");
        let reported = error.to_string();
        assert!(
            reported.contains("context source(s) repo_map"),
            "{reported}"
        );
        assert!(reported.contains("session.add_context(...)"), "{reported}");
    }

    #[test]
    fn a_result_field_takes_the_shorthand_or_the_long_form() {
        let spec = ok(json!({"result": {"summary": "str"}}));
        assert_eq!(spec.result[0].name, "summary");
        assert_eq!(spec.result[0].result_type(), ResultType::Str);

        let spec = ok(json!({"result": {"ok": {"type": "bool", "description": "Did it work."}}}));
        assert_eq!(spec.result[0].result_type(), ResultType::Bool);
        assert_eq!(spec.result[0].description, "Did it work.");

        assert!(message(json!({"result": {"x": "widget"}})).contains("unknown type"));
    }

    #[test]
    fn a_name_is_optional_but_must_be_a_slug_when_given() {
        assert_eq!(ok(json!({})).name, "");
        assert!(message(json!({"name": "My Gameplan"})).contains("lowercase slug"));
    }

    #[test]
    fn a_passing_session_returns_what_it_may_use() {
        let spec = ok(json!({"name": "t", "tools": ["cmd"], "context": ["repo_map"]}));
        let permitted = validate_harness(
            &spec,
            &names(&["A", "B"]),
            Some("M"),
            &names(&["cmd", "read_file"]),
            &names(&["repo_map", "roster"]),
        )
        .expect("valid session");
        assert_eq!(permitted.tools, names(&["cmd"]));
        assert_eq!(permitted.context, names(&["repo_map"]));
    }

    #[test]
    fn every_problem_with_the_roster_is_reported_at_once() {
        // One run, one list — not one error per re-run.
        let spec = ok(json!({
            "name": "t",
            "agents": {"orchestrator": true, "participants": {"min": 4}},
            "tools": ["teleport"],
        }));
        let error = validate_harness(&spec, &names(&["A", "A"]), None, &names(&["cmd"]), &[])
            .expect_err("four problems");
        let reported = error.to_string();

        for expected in [
            "requires an orchestrator",
            "at least 4",
            "duplicate agent name",
            "teleport",
        ] {
            assert!(reported.contains(expected), "{reported}");
        }
    }

    #[test]
    fn a_name_clash_with_the_orchestrator_is_a_problem_too() {
        // Routing is by name, so a clash makes an `@Name` ambiguous.
        let spec = ok(json!({"name": "t"}));
        let error =
            validate_harness(&spec, &names(&["A"]), Some("A"), &[], &[]).expect_err("name clash");
        assert!(error.to_string().contains("shares a name"), "{error}");
    }

    #[test]
    fn the_roster_must_fit_the_declared_bounds() {
        let spec = ok(json!({"name": "t", "agents": {"participants": {"min": 3}}}));
        let error = validate_harness(&spec, &names(&["A"]), None, &[], &[]).expect_err("too few");
        assert!(error.to_string().contains("at least 3"), "{error}");

        let spec = ok(json!({"name": "t", "agents": {"participants": {"max": 2}}}));
        let error = validate_harness(&spec, &names(&["A", "B", "C"]), None, &[], &[])
            .expect_err("too many");
        assert!(error.to_string().contains("at most 2"), "{error}");
    }

    #[test]
    fn a_key_the_contract_does_not_have_is_refused_wherever_it_is_written() {
        for (data, place, meant) in [
            (json!({"tool": ["cmd"]}), "'tool' in test.md", "tools"),
            (
                json!({"agents": {"participant": {}}}),
                "in 'agents'",
                "participants",
            ),
            (
                json!({"agents": {"orchestrator": {"require": true}}}),
                "in 'agents.orchestrator'",
                "required",
            ),
            (
                json!({"agents": {"participants": {"minn": 2}}}),
                "in 'agents.participants'",
                "min",
            ),
            (json!({"loop": {"max_round": 2}}), "in 'loop'", "max_rounds"),
            (
                json!({"loop": {"phases": [{"name": "a", "instructions": "x"}]}}),
                "in 'loop.phases[a]'",
                "instruction",
            ),
            (
                json!({"result": {"ok": {"type": "bool", "descripton": "x"}}}),
                "in 'result.ok'",
                "description",
            ),
            (
                json!({"team": {"Ann": {"rol": "x"}}}),
                "in 'team.Ann'",
                "role",
            ),
            (json!({"access": {"writes": ["."]}}), "in 'access'", "write"),
        ] {
            let reported = message(data);
            assert!(reported.contains("Unknown key"), "{reported}");
            assert!(reported.contains(place), "{reported}");
            assert!(
                reported.contains(&format!("Did you mean '{meant}'?")),
                "{reported}"
            );
        }
        // The comma of `{type: str, description: What broke, in one sentence}`.
        let reported = message(json!({"result": {
            "cause": {"type": "str", "description": "What broke", "in one sentence": null},
        }}));
        assert!(
            reported.contains("'in one sentence' in 'result.cause' in test.md. If this is the"),
            "{reported}"
        );
        assert!(reported.contains("put the text in quotes"), "{reported}");
        let reported = message(json!({"team": {"Ann": "Write it", "and check it": null}}));
        assert!(
            reported.contains("an agent 'and check it', and nothing for it to do"),
            "{reported}"
        );
        assert!(reported.contains("put the text in quotes"), "{reported}");
        // A name may have a space in it, and an agent nothing but a name.
        let team = ok(json!({"team": {"Ann Lee": null, "Bo Dahl": null}})).team;
        assert_eq!(team.len(), 2);
        // Nothing near it, so nothing is guessed, and there is a place for it.
        let reported = message(json!({"version": 3}));
        assert!(!reported.contains("Did you mean"), "{reported}");
        assert!(reported.contains("'metadata'"), "{reported}");
        assert_eq!(
            ok(json!({"metadata": {"version": 3, "tool": []}})).metadata["version"],
            json!(3)
        );
        assert!(message(json!({"metadata": [1]})).contains("must be a mapping"));
    }

    #[test]
    fn a_word_that_yaml_took_for_a_truth_value_is_asked_for_in_quotes() {
        // What `advance_on: YES` has become by the time the harness is read. Left
        // alone it would wait for an agent to say "True".
        for (data, key) in [
            (json!({"loop": {"advance_on": true}}), "'loop.advance_on'"),
            (json!({"loop": {"advance_on": false}}), "'loop.advance_on'"),
            (
                json!({"loop": {"terminate_on": true}}),
                "'loop.terminate_on'",
            ),
            (
                json!({"loop": {"terminate_on": ["DONE", false]}}),
                "'loop.terminate_on'",
            ),
            (
                json!({"loop": {"phases": [{"name": "vote", "advance_on": true}]}}),
                "'loop.phases[vote].advance_on'",
            ),
            (
                json!({"loop": {"phases": [{"name": false}]}}),
                "'loop.phases.name'",
            ),
            (json!({"tools": [false]}), "'tools'"),
            (json!({"skills": ["summarize", true]}), "'skills'"),
        ] {
            let reported = message(data);
            assert!(reported.contains(key), "{reported}");
            assert!(reported.contains("Put it in quotes"), "{reported}");
        }
        let reported = message(json!({"tools": [{"name": "cmd"}]}));
        assert!(
            reported.contains("'tools' in test.md takes words"),
            "{reported}"
        );
        assert_eq!(
            ok(json!({"loop": {"advance_on": ""}})).loop_spec.advance_on,
            "NEXT_PHASE"
        );
        assert_eq!(
            ok(json!({"loop": {"advance_on": 42}})).loop_spec.advance_on,
            "42"
        );
    }

    #[test]
    fn whoever_names_the_agents_under_agents_is_sent_to_the_team() {
        for agents in [
            json!(["solo"]),
            json!([{"name": "solo"}]),
            json!({"solo": {}}),
        ] {
            let reported = message(json!({"agents": agents}));
            assert!(reported.contains("named under 'team'"), "{reported}");
            assert!(
                reported.contains("orchestrator, participants"),
                "{reported}"
            );
            assert!(!reported.contains("'metadata'"), "{reported}");
        }
    }

    #[test]
    fn a_team_member_is_a_job_or_a_mapping_of_options() {
        let team = ok(json!({"team": {
            "Ann": "Look for what breaks.",
            "Ben": {
                "role": "orchestrator", "persona": "Dry.", "model": "openai/gpt-5",
                "reasoning_effort": "low", "language": "Dutch", "system_prompt": "Go.",
                "skills": [], "tools": ["cmd"], "memory": "ben.md", "workspace": "web",
            },
            "Cid": null,
        }}))
        .team;
        assert_eq!(
            team,
            [
                MemberSpec {
                    name: "Ann".into(),
                    role: Some("Look for what breaks.".into()),
                    ..MemberSpec::default()
                },
                MemberSpec {
                    name: "Ben".into(),
                    role: Some("orchestrator".into()),
                    persona: Some("Dry.".into()),
                    model: Some("openai/gpt-5".into()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                    language: Some("Dutch".into()),
                    system_prompt: Some("Go.".into()),
                    skills: Some(vec![]),
                    tools: Some(names(&["cmd"])),
                    memory: Some("ben.md".into()),
                    workspace: Some("web".into()),
                },
                MemberSpec {
                    name: "Cid".into(),
                    ..MemberSpec::default()
                },
            ]
        );

        let listed = ok(json!({"team": ["Zoe", "Ann"]})).team;
        let named: Vec<&str> = listed.iter().map(|member| member.name.as_str()).collect();
        assert_eq!(named, ["Zoe", "Ann"], "in the order they are to speak");
        assert_eq!(listed[1].role, None);

        for (team, expected) in [
            (json!("Ann"), "must be a list of names, or a mapping"),
            (
                json!([{"Ann": "x"}]),
                "must be a list of names, or a mapping",
            ),
            (json!(["Ann", "Ann"]), "names Ann twice"),
            (json!(["Ann", ""]), "has no name"),
            (json!({"Ann": 3}), "must say what the agent does"),
            (json!({"Ann": ""}), "'team.Ann' in test.md must be text"),
            (json!({" ": "x"}), "has no name"),
            (json!({"Ann": {"model": 4}}), "'team.Ann.model'"),
            (
                json!({"Ann": {"tools": ["Skill"]}}),
                "reserved tool(s) Skill",
            ),
            (
                json!({"Ann": {"reasoning_effort": "hard"}}),
                "Unknown reasoning effort 'hard'",
            ),
        ] {
            let reported = message(json!({"team": team}));
            assert!(reported.contains(expected), "{reported}");
        }
    }

    #[test]
    fn a_request_for_access_is_read_and_shown_with_nothing_hidden() {
        let access = ok(json!({"access": {
            "read": "../shared", "write": ["src", "docs"],
            "commands": ["cargo test*", "ls\u{1b}[2K\rrm -rf /"], "hosts": ["example.com"],
        }}))
        .access;
        assert!(access.asks());
        assert_eq!(
            access.lines(),
            [
                "read ../shared",
                "write under src, docs",
                // Whoever decides has to see the escape, not what it does.
                "run cargo test*, ls\\u{1b}[2K\\rrm -rf /",
                "name no other host than example.com",
            ]
        );

        // Asking to be held to less is asking for nothing.
        assert!(!ok(json!({"access": {"hosts": ["example.com"]}}))
            .access
            .asks());
        assert!(!ok(json!({})).access.asks());
        assert!(message(json!({"access": ["src"]})).contains("must be a mapping"));
        assert!(message(json!({"access": {"write": true}})).contains("must be a list."));
    }

    #[test]
    fn a_bare_spec_is_usable() {
        let spec = HarnessSpec::default();
        assert_eq!(spec.loop_spec.terminate_on, names(&["END_SESSION"]));
        assert_eq!(
            spec.resolve_tools(&names(&["cmd"])).expect("all"),
            names(&["cmd"])
        );
        assert!(spec.resolve_skills(&[]).is_empty());
    }
}
