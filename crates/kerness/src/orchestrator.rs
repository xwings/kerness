//! The loop: whose turn it is, and when the session is over.
//!
//! With an orchestrator seated the loop asks it who speaks next, routes the
//! turn to that participant, checks for termination, and runs the closing turn.
//! Routing lives here once, so the normal path and the retry path cannot drift
//! apart.
//!
//! Without one the loop calls on the participants itself: the phases in order,
//! and in each the agents it names, one after another or all at once. That is
//! every pipeline, every panel and every agent working alone, and none of them
//! should pay a model to be told what the harness file already says. What an
//! orchestrator would decide is left to whoever closes a round: only its last
//! word can end a phase early.
//!
//! Everything that bounds the loop comes from [`LoopSpec`], which is parsed
//! from the gameplan's frontmatter. That is the point: a gameplan declaring
//! `terminate_on: [ALL_DONE]` ends on `ALL_DONE` and does not end on
//! `END_SESSION`, with no Rust change.
//!
//! Provider calls, conversation, channels, and memory belong to the caller.
//! The blocking adapter accesses them through [`LoopHost`].

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::harness::{LoopSpec, ResultField, ResultType, DEFAULT_MAX_ROUNDS};
use crate::outcome;
use crate::pyfmt;
use crate::stream;
use crate::utils::{
    keyword_in_text, keyword_on_own_line, parse_orchestrator_call, parse_session_end,
    without_keyword_lines,
};

/// Emitted when the orchestrator cannot produce a routable reply. The literal
/// is a message to a human, not a protocol keyword — termination itself comes
/// from [`LoopSpec::terminate_on`].
pub const FORCED_END_NOTE: &str =
    "Orchestrator output unparseable after retries. Forcing END_SESSION.";

/// What a participant is told when the active phase is a rethink phase.
const RETHINK_INSTRUCTION: &str = "This is a rethink phase. Re-examine the position you took \
earlier against everything said since, and state plainly whether it changed and why. Repeating \
your opening position unchanged is only acceptable if you say what you considered and why it did \
not move you.";

static JSON_FENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)```(?:json)?\s*\n(\{.*?\})\s*\n```").expect("static pattern")
});

/// What the loop needs from the session, and nothing more.
///
/// Every call can fail, because every one of them reaches a provider, a
/// channel, or the session file. The loop propagates those to its caller and
/// takes no view on which are recoverable: retry policy belongs to the
/// provider, and a run that cannot reach its channel has nowhere left to
/// report a recovery anyway.
pub trait LoopHost {
    /// Run one orchestrator turn and return its reply.
    ///
    /// *instruction* is the standing briefing for this turn, carried the same
    /// way [`LoopHost::participant_turn`] carries the phase requirement: as a
    /// user-role prompt appended for this turn only, never persisted.
    fn orchestrator_turn(&mut self, purpose: &str, instruction: Option<&str>) -> Result<String>;

    /// Run one participant turn and return its reply.
    fn participant_turn(&mut self, name: &str, instruction: &str) -> Result<String>;

    /// Process memory markers, record the turn, and emit it.
    fn deliver(&mut self, sender: &str, text: &str, turn: i64, msg_type: &str) -> Result<()>;

    /// Emit a system message.
    fn note(&mut self, message: &str) -> Result<()>;

    /// Append a user-role directive to the conversation.
    fn directive(&mut self, text: &str) -> Result<()>;

    /// Run the final orchestrator turn and return its raw reply.
    fn closing_turn(&mut self, prompt: &str) -> Result<String>;

    /// Record and emit the closing summary.
    fn record_summary(&mut self, text: &str, turn: i64) -> Result<()>;

    /// Take a copy of the loop's position, for a host that persists it.
    ///
    /// A host that persists its state needs the position at the moment it
    /// writes, but it cannot ask for it: [`OrchestratorLoop::run`] borrows the
    /// host for the whole run, so the host cannot also hold the loop and call
    /// [`OrchestratorLoop::snapshot`] on it. The loop pushes instead of being
    /// polled: this is called whenever the position changes and always before
    /// a callback that might write it to disk. A host that keeps no session
    /// file ignores it, which is the default.
    fn record_position(&mut self, _snapshot: Map<String, Value>) {}
}

/// Why the loop stopped, for callers that need to tell "the harness said so"
/// from "the budget ran out".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// A terminator from `terminate_on` appeared in an orchestrator reply, or
    /// was the last word of whoever closed a round without one.
    Keyword,
    /// The declared phase list ran out.
    PhasesComplete,
    /// A phase-less harness ran its rounds with nobody seated to end it sooner,
    /// which is the whole of what it set out to do.
    RoundsComplete,
    /// A phase-less harness ran its `max_rounds` before its orchestrator ended
    /// it.
    MaxRounds,
    /// The turn budget ran out.
    #[default]
    MaxTurns,
    /// The orchestrator never produced a routable reply.
    Forced,
}

impl EndReason {
    /// The name this reason is reported with, as it reaches callers on
    /// `SessionResult::end_reason`.
    pub fn as_str(self) -> &'static str {
        match self {
            EndReason::Keyword => "keyword",
            EndReason::PhasesComplete => "phases_complete",
            EndReason::RoundsComplete => "rounds_complete",
            EndReason::MaxRounds => "max_rounds",
            EndReason::MaxTurns => "max_turns",
            EndReason::Forced => "forced",
        }
    }
}

/// Everything the loop tracks across turns.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoopState {
    pub turn_count: i64,
    pub consensus_reached: bool,
    pub final_summary: String,
    pub fields: Map<String, Value>,
    /// Rounds completed across the whole session. A round completes when every
    /// participant has spoken once since the last one closed.
    pub rounds_run: i64,
    /// Name of the phase the session was in when it stopped; empty for a
    /// harness that declares none.
    pub phase_reached: String,
    pub end_reason: EndReason,
}

/// A phase with its round budget already clamped by `max_rounds`.
#[derive(Clone, Debug)]
struct Phase {
    name: String,
    instruction: String,
    rethink: bool,
    rounds: i64,
    agents: Vec<String>,
    parallel: Option<usize>,
    advance_on: String,
}

/// Owns the round counter and the phase pointer.
///
/// - A round completes when everybody who works in the phase has spoken since
///   the last one closed. Repeated turns by one participant do not advance it.
/// - A phase lasts `min(phase.rounds, max_rounds)` rounds; a declared
///   `max_rounds` caps each phase separately.
/// - Without declared phases, one implicit phase of `max_rounds` rounds bounds
///   the whole session.
/// - `advance_on` ends the current phase early. Exhausting the last phase
///   requests the closing turn; `terminate_on` and `max_turns` can end it sooner.
struct PhaseTracker {
    participants: Vec<String>,
    /// Rounds of the implicit phase, where none are declared.
    max_rounds: i64,
    phases: Vec<Phase>,
    index: usize,
    round_in_phase: i64,
    pending: Vec<String>,
    rounds_run: i64,
    exhausted: bool,
}

impl PhaseTracker {
    fn new(spec: &LoopSpec, participants: &[String]) -> Self {
        // Parsed gameplans require at least one, but a caller passing
        // `max_rounds = 0` means "skip participant rounds and go straight to
        // the closing verdict".
        let ceiling = spec.max_rounds.map(|rounds| rounds.max(0));
        let phases = spec
            .phases
            .iter()
            .map(|p| Phase {
                name: p.name.clone(),
                instruction: p.instruction.trim().to_string(),
                rethink: p.rethink,
                rounds: p.rounds.max(1).min(ceiling.unwrap_or(i64::MAX)),
                agents: if p.agents.is_empty() {
                    participants.to_vec()
                } else {
                    p.agents.clone()
                },
                parallel: p.parallel,
                advance_on: p
                    .advance_on
                    .as_deref()
                    .unwrap_or(&spec.advance_on)
                    .trim()
                    .to_string(),
            })
            .collect();
        let mut tracker = PhaseTracker {
            participants: participants.to_vec(),
            max_rounds: ceiling.unwrap_or(DEFAULT_MAX_ROUNDS),
            phases,
            index: 0,
            round_in_phase: 0,
            pending: Vec::new(),
            rounds_run: 0,
            exhausted: ceiling == Some(0),
        };
        tracker.pending = tracker.members().to_vec();
        tracker
    }

    /// Whether this harness declared phases.
    ///
    /// When it did not, the tracker still counts rounds so `max_rounds` can
    /// bound the session, but composes no instruction and issues no briefing —
    /// there is no phase to name, and a harness that declared no structure
    /// should not have one narrated at it.
    fn phased(&self) -> bool {
        !self.phases.is_empty()
    }

    fn active(&self) -> Option<&Phase> {
        self.phases.get(self.index)
    }

    fn phase_name(&self) -> &str {
        self.active().map(|p| p.name.as_str()).unwrap_or("")
    }

    /// Everybody a round of the active phase waits for, in speaking order.
    fn members(&self) -> &[String] {
        self.active().map_or(&self.participants, |p| &p.agents)
    }

    /// How many of them work at the same time, when they do.
    fn parallel(&self) -> Option<usize> {
        self.active().and_then(|p| p.parallel)
    }

    /// The keyword that ends the active phase early; empty when there is none.
    fn advance_on(&self) -> &str {
        self.active().map_or("", |p| p.advance_on.as_str())
    }

    /// How many rounds the active phase lasts at most.
    fn limit(&self) -> i64 {
        self.active().map_or(self.max_rounds, |p| p.rounds)
    }

    /// The round in progress, counted from one.
    fn round(&self) -> i64 {
        self.round_in_phase.saturating_add(1)
    }

    /// Whether the turn owed next closes the last round of the last phase.
    fn on_last_turn(&self) -> bool {
        self.pending.len() == 1
            && self.round() >= self.limit()
            && self.index + 1 >= self.phases.len()
    }

    /// The standing requirement for a turn taken right now.
    fn instruction(&self) -> String {
        let Some(phase) = self.active() else {
            return String::new();
        };
        let mut parts = vec![format!("[Phase: {}]", phase.name)];
        if !phase.instruction.is_empty() {
            parts.push(phase.instruction.clone());
        }
        if phase.rethink {
            parts.push(RETHINK_INSTRUCTION.to_string());
        }
        parts.join(" ")
    }

    /// A directive naming the active phase and who still owes a turn.
    ///
    /// Injected at the start and at every boundary. Without it an orchestrator
    /// has no way to know the loop closed a round underneath it, and will
    /// happily re-call a participant who has already spoken while the round
    /// never closes.
    fn briefing(&self) -> String {
        let Some(phase) = self.active() else {
            return String::new();
        };
        let total = phase.rounds;
        let current = self.round().min(total);
        let owing = if self.pending.is_empty() {
            "nobody".to_string()
        } else {
            self.pending.join(", ")
        };
        let mut lines = vec![format!(
            "Active phase: {} (round {current} of {total}).",
            phase.name
        )];
        if !phase.instruction.is_empty() {
            lines.push(format!(
                "Instruction for participants: {}",
                phase.instruction
            ));
        }
        lines.push(format!("Yet to speak this round: {owing}."));
        if !phase.advance_on.is_empty() {
            lines.push(format!(
                "Write {} to move to the next phase before its rounds are up.",
                phase.advance_on
            ));
        }
        lines.join("\n")
    }

    /// The next participant owed a turn, if anyone is.
    ///
    /// [`PhaseTracker::briefing`] names the whole pending set for an
    /// orchestrator that is choosing; this names the head of it for one that
    /// has stopped choosing and needs a single concrete move.
    fn next_owed(&self) -> Option<&str> {
        self.pending.first().map(String::as_str)
    }

    /// Note that *name* spoke.
    ///
    /// Returns true when that turn closed a round — the caller's cue to
    /// re-brief the orchestrator, and to check [`PhaseTracker::exhausted`].
    fn record_turn(&mut self, name: &str) -> bool {
        if let Some(at) = self.pending.iter().position(|p| p == name) {
            self.pending.remove(at);
        }
        if !self.pending.is_empty() {
            return false;
        }
        self.rounds_run = self.rounds_run.saturating_add(1);
        self.round_in_phase = self.round();
        self.pending = self.members().to_vec();
        if self.round_in_phase >= self.limit() {
            self.next_phase();
        }
        true
    }

    /// Capture the phase pointer for a session file.
    ///
    /// The pointer is five private fields, none of which reach [`LoopState`].
    /// Without them a resumed run restarts its phase: a debate interrupted
    /// halfway through `rethink` would replay the whole rethink phase, having
    /// already paid for it once.
    fn snapshot(&self) -> Map<String, Value> {
        let mut state = Map::new();
        state.insert("index".to_string(), Value::from(self.index));
        state.insert(
            "round_in_phase".to_string(),
            Value::from(self.round_in_phase),
        );
        state.insert(
            "pending".to_string(),
            Value::from(self.pending.as_slice().to_vec()),
        );
        state.insert("rounds_run".to_string(), Value::from(self.rounds_run));
        state.insert("exhausted".to_string(), Value::from(self.exhausted));
        state
    }

    /// Put the phase pointer back where [`PhaseTracker::snapshot`] found it.
    ///
    /// The phase *list* is rebuilt from the harness rather than restored, so a
    /// clamped index is not paranoia: a gameplan edited between runs can leave
    /// a saved index pointing past the end.
    fn restore(&mut self, state: &Map<String, Value>) {
        if !self.phases.is_empty() {
            let last = self.phases.len() as i64 - 1;
            self.index = int_at(state, "index", 0).clamp(0, last) as usize;
        }
        self.round_in_phase = int_at(state, "round_in_phase", 0);
        // Whoever has no part in the phase any more owes it nothing.
        if let Some(Value::Array(pending)) = state.get("pending") {
            let kept = pending
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| self.members().iter().any(|p| p == name))
                .map(str::to_string)
                .collect();
            self.pending = kept;
        }
        self.rounds_run = int_at(state, "rounds_run", 0);
        self.exhausted = state
            .get("exhausted")
            .map(pyfmt::truthy)
            .unwrap_or(self.max_rounds == 0);
    }

    /// Whether *reply* asks to end the current phase early.
    ///
    /// This is the read-back that closes `advance_on`'s dead round-trip.
    fn advance_requested(&mut self, reply: &str) -> bool {
        if !keyword_in_text(reply, self.advance_on()) {
            return false;
        }
        self.next_phase();
        true
    }

    fn next_phase(&mut self) {
        self.round_in_phase = 0;
        if self.index + 1 < self.phases.len() {
            self.index += 1;
        } else {
            // Without a phase list the implicit single phase just ended, and
            // this is where max_rounds stops a phase-less harness.
            self.exhausted = true;
        }
        self.pending = self.members().to_vec();
    }
}

/// Which host entry point a requested turn uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopTurnKind {
    Orchestrator,
    Participant,
    Closing,
}

/// One participant's instruction in an explicitly selected group of turns.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentAssignment {
    pub agent: String,
    pub instruction: String,
}

/// One resumable action. Reading it does no IO and does not consume it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LoopAction {
    Turn {
        agent: String,
        purpose: String,
        instruction: Option<String>,
        kind: LoopTurnKind,
    },
    Batch {
        assignments: Vec<AgentAssignment>,
    },
    Deliver {
        sender: String,
        text: String,
        turn: i64,
        msg_type: String,
    },
    Directive {
        text: String,
    },
    Note {
        text: String,
    },
    Summary {
        text: String,
        turn: i64,
    },
    Complete {
        state: LoopState,
    },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum LoopStage {
    Orchestrator { retry: i64 },
    Participant { name: String, instruction: String },
    Batch { assignments: Vec<AgentAssignment> },
    ClosingDraft,
    ClosingFinal { draft: String },
    ClosingRepair { report: String, problem: String },
    Complete,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedScheduler {
    stage: LoopStage,
    pending: VecDeque<LoopAction>,
    state: LoopState,
    raw_closing_result: Option<String>,
}

/// Runs one session's worth of turns.
pub struct OrchestratorLoop {
    spec: LoopSpec,
    /// Who routes the turns. Empty when nobody does and the loop calls on the
    /// participants itself.
    orchestrator: String,
    participants: Vec<String>,
    result_fields: Vec<ResultField>,
    max_turns: i64,
    retries: i64,
    phases: PhaseTracker,
    resume: Map<String, Value>,
    state: LoopState,
    initialized: bool,
    stage: LoopStage,
    pending: VecDeque<LoopAction>,
    raw_closing_result: Option<String>,
    /// What was said last, by whom: one reply, or a whole round that worked at
    /// the same time. Kept only where no orchestrator sums the session up,
    /// because there it is what the session came to.
    last_said: Vec<Said>,
}

/// One participant's reply.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Said {
    agent: String,
    text: String,
}

impl OrchestratorLoop {
    /// A loop bound by *spec* over *participant_names*, routed by
    /// *orchestrator_name* or, when that is empty, by the loop itself.
    ///
    /// The harness's own `max_turns` and `orchestrator_retries` apply until a
    /// caller overrides them, and the closing turn asks for prose until result
    /// fields are declared.
    pub fn new(
        spec: LoopSpec,
        orchestrator_name: impl Into<String>,
        participant_names: Vec<String>,
    ) -> Self {
        let phases = PhaseTracker::new(&spec, &participant_names);
        OrchestratorLoop {
            max_turns: spec.max_turns,
            retries: spec.orchestrator_retries,
            spec,
            orchestrator: orchestrator_name.into(),
            participants: participant_names,
            result_fields: Vec::new(),
            phases,
            resume: Map::new(),
            state: LoopState::default(),
            initialized: false,
            stage: LoopStage::Orchestrator { retry: 0 },
            pending: VecDeque::new(),
            raw_closing_result: None,
            last_said: Vec::new(),
        }
    }

    /// Declare the result shape the closing turn must report.
    pub fn with_result_fields(mut self, fields: Vec<ResultField>) -> Self {
        self.result_fields = fields;
        self
    }

    /// Override the harness's turn budget.
    pub fn with_max_turns(mut self, max_turns: i64) -> Self {
        self.max_turns = max_turns;
        self
    }

    /// Override the harness's retry budget.
    pub fn with_retries(mut self, retries: i64) -> Self {
        self.retries = retries;
        self
    }

    /// Continue from a previous run's [`OrchestratorLoop::snapshot`].
    pub fn with_resume_state(mut self, state: Map<String, Value>) -> Self {
        if let Some(Value::Object(phases)) = state.get("phases") {
            self.phases.restore(phases);
        }
        self.resume = state;
        self
    }

    /// Whether there is nothing left to do, to deliver or to report.
    pub fn is_complete(&self) -> bool {
        matches!(self.stage, LoopStage::Complete) && self.pending.is_empty()
    }

    /// Go round again from the first phase, for a session that is over and has
    /// been given something more to work on. What was said is the conversation's
    /// and stays there; turns, rounds and results are counted afresh.
    pub fn restart(&mut self) {
        let fields = std::mem::take(&mut self.result_fields);
        *self = OrchestratorLoop::new(
            self.spec.clone(),
            self.orchestrator.clone(),
            self.participants.clone(),
        )
        .with_result_fields(fields)
        .with_max_turns(self.max_turns)
        .with_retries(self.retries);
    }

    /// Drive the same action machine used by caller-controlled sessions.
    /// This low-level adapter executes batch members sequentially through its
    /// host, then delivers their replies together. `SessionRun` supplies the
    /// concurrent provider execution used by canonical sessions.
    pub fn run(&mut self, host: &mut dyn LoopHost) -> Result<LoopState> {
        if !self.initialized {
            // A completed legacy run can be extended with a larger turn
            // budget. Incomplete continuations retain their exact next action.
            let completed = self.resume.get("scheduler").is_some_and(|saved| {
                saved["stage"]["stage"].as_str() == Some("complete")
                    && saved["pending"].as_array().is_some_and(Vec::is_empty)
            });
            if completed {
                self.resume.remove("scheduler");
            }
        }
        loop {
            if stream::stopped() {
                return Err(stream::given_up());
            }
            let action = self.next_action()?;
            if !matches!(
                action,
                LoopAction::Turn { .. } | LoopAction::Batch { .. } | LoopAction::Complete { .. }
            ) {
                // A host callback can save immediately. Its snapshot must
                // already include the transition and consume this delivery.
                self.acknowledge()?;
            }
            host.record_position(self.snapshot());
            match action {
                LoopAction::Turn {
                    agent,
                    purpose,
                    instruction,
                    kind,
                } => {
                    let reply = match kind {
                        LoopTurnKind::Orchestrator => {
                            host.orchestrator_turn(&purpose, instruction.as_deref())?
                        }
                        LoopTurnKind::Participant => host
                            .participant_turn(&agent, instruction.as_deref().unwrap_or_default())?,
                        // Nobody is seated to close the session, so whoever
                        // spoke last reports for it.
                        LoopTurnKind::Closing if self.orchestrator.is_empty() => host
                            .participant_turn(&agent, instruction.as_deref().unwrap_or_default())?,
                        LoopTurnKind::Closing => {
                            host.closing_turn(instruction.as_deref().unwrap_or_default())?
                        }
                    };
                    self.submit_reply(reply)?;
                }
                LoopAction::Batch { assignments } => {
                    let mut replies = Vec::with_capacity(assignments.len());
                    for assignment in &assignments {
                        match host.participant_turn(&assignment.agent, &assignment.instruction) {
                            Ok(reply) => replies.push(reply),
                            Err(error) => {
                                self.submit_batch_partial(
                                    assignments
                                        .iter()
                                        .zip(replies)
                                        .map(|(assignment, reply)| {
                                            (assignment.agent.clone(), reply)
                                        })
                                        .collect(),
                                )?;
                                host.record_position(self.snapshot());
                                return Err(error);
                            }
                        }
                    }
                    self.submit_batch(replies)?;
                }
                LoopAction::Deliver {
                    sender,
                    text,
                    turn,
                    msg_type,
                } => host.deliver(&sender, &text, turn, &msg_type)?,
                LoopAction::Directive { text } => host.directive(&text)?,
                LoopAction::Note { text } => host.note(&text)?,
                LoopAction::Summary { text, turn } => host.record_summary(&text, turn)?,
                LoopAction::Complete { state } => return Ok(state),
            }
        }
    }

    /// Inspect the next action without running a provider or a callback.
    pub fn next_action(&mut self) -> Result<LoopAction> {
        self.initialize()?;
        if let Some(action) = self.pending.front() {
            return Ok(action.clone());
        }
        Ok(match &self.stage {
            LoopStage::Orchestrator { retry } => {
                let briefing = self.standing_briefing();
                LoopAction::Turn {
                    agent: self.orchestrator.clone(),
                    purpose: if *retry == 0 {
                        "orchestrator turn"
                    } else {
                        "orchestrator retry"
                    }
                    .to_string(),
                    instruction: (!briefing.is_empty()).then_some(briefing),
                    kind: LoopTurnKind::Orchestrator,
                }
            }
            LoopStage::Participant { name, instruction } => LoopAction::Turn {
                agent: name.clone(),
                purpose: format!("turn from {name}"),
                instruction: Some(instruction.clone()).filter(|text| !text.is_empty()),
                kind: LoopTurnKind::Participant,
            },
            LoopStage::Batch { assignments } => LoopAction::Batch {
                assignments: assignments.clone(),
            },
            LoopStage::ClosingDraft if self.orchestrator.is_empty() => {
                self.closing_turn(result_prompt(&self.result_fields))
            }
            LoopStage::ClosingDraft => self.closing_turn(closing_prompt(&self.result_fields)),
            LoopStage::ClosingFinal { draft } => {
                self.closing_turn(verdict_rethink_prompt(draft, &self.result_fields))
            }
            LoopStage::ClosingRepair { report, problem } => {
                self.closing_turn(repair_prompt(report, problem, &self.result_fields))
            }
            LoopStage::Complete => LoopAction::Complete {
                state: self.state.clone(),
            },
        })
    }

    /// A turn that reports on the session instead of taking part in it.
    fn closing_turn(&self, prompt: String) -> LoopAction {
        LoopAction::Turn {
            agent: self.reporter().to_string(),
            purpose: "final summary".to_string(),
            instruction: Some(prompt),
            kind: LoopTurnKind::Closing,
        }
    }

    /// Who reports: the orchestrator, or whoever spoke last without one.
    fn reporter(&self) -> &str {
        match self.last_said.last() {
            Some(said) if self.orchestrator.is_empty() => &said.agent,
            _ => &self.orchestrator,
        }
    }

    /// Accept one completed agent turn. The matching phase progress and queued
    /// delivery become one owned state before either can be persisted.
    pub fn submit_reply(&mut self, reply: String) -> Result<()> {
        if !matches!(self.next_action()?, LoopAction::Turn { .. }) {
            return Err(Error::session("The loop is not waiting for an agent reply"));
        }
        match self.stage.clone() {
            LoopStage::Orchestrator { retry } => self.accept_orchestrator(reply, retry),
            LoopStage::Participant { name, .. } => self.accept_participants(vec![Said {
                agent: name,
                text: reply,
            }]),
            // A second look is for the judge of a debate. Where nobody was
            // seated to judge there is a report to file and no verdict in it.
            LoopStage::ClosingDraft
                if self.spec.verdict_rethink && !self.orchestrator.is_empty() =>
            {
                self.stage = LoopStage::ClosingFinal { draft: reply };
            }
            LoopStage::ClosingDraft | LoopStage::ClosingFinal { .. } => {
                let (_, report) = outcome::parse(&reply, &self.result_fields);
                if report.valid {
                    self.conclude(reply.clone(), &reply);
                } else {
                    self.stage = LoopStage::ClosingRepair {
                        report: reply,
                        problem: report.to_string(),
                    };
                }
            }
            LoopStage::ClosingRepair { report, .. } => {
                // Asked for the block alone, so the words come from the report.
                // Still no block is no reason to lose the one that had faults.
                let (_, repaired) = outcome::parse(&reply, &self.result_fields);
                let unread = matches!(
                    repaired.issues.first(),
                    Some(
                        outcome::ResultIssue::MissingResult
                            | outcome::ResultIssue::MalformedResult { .. }
                    )
                );
                self.conclude(if unread { report.clone() } else { reply }, &report);
            }
            LoopStage::Batch { .. } | LoopStage::Complete => {
                unreachable!("next_action refused a non-single-turn loop")
            }
        }
        self.record_progress();
        Ok(())
    }

    /// Accept every reply in dispatch order, recording the whole group's
    /// progress before any queued delivery can reach host code.
    pub fn submit_batch(&mut self, replies: Vec<String>) -> Result<()> {
        let LoopAction::Batch { assignments } = self.next_action()? else {
            return Err(Error::session("The loop is not waiting for batch replies"));
        };
        if assignments.len() != replies.len() {
            return Err(Error::session(
                "The batch reply count does not match its assignments",
            ));
        }
        self.submit_batch_partial(
            assignments
                .into_iter()
                .zip(replies)
                .map(|(assignment, reply)| (assignment.agent, reply))
                .collect(),
        )
    }

    /// Settle successful members of an interrupted batch without replaying
    /// failed or unfinished members. Replies must follow assignment order;
    /// an empty subset is valid when no member completed.
    pub fn submit_batch_partial(&mut self, replies: Vec<(String, String)>) -> Result<()> {
        let LoopAction::Batch { assignments } = self.next_action()? else {
            return Err(Error::session("The loop is not waiting for batch replies"));
        };
        let mut next = 0;
        for (name, _) in &replies {
            let Some(offset) = assignments[next..]
                .iter()
                .position(|assignment| &assignment.agent == name)
            else {
                return Err(Error::session(
                    "Partial batch replies must name assigned participants once, in dispatch order",
                ));
            };
            next += offset + 1;
        }
        self.accept_participants(
            replies
                .into_iter()
                .map(|(agent, text)| Said { agent, text })
                .collect(),
        );
        self.record_progress();
        Ok(())
    }

    /// Record what participants said, in dispatch order, and settle what
    /// follows from it.
    fn accept_participants(&mut self, mut replies: Vec<Said>) {
        let phase = self.phases.index;
        let members = self.phases.members().to_vec();
        // Everybody at the same time is one answer, also where an interruption
        // had them give it in two goes.
        let begun = self.phases.parallel().is_some() && self.phases.pending.len() < members.len();
        let first_turn = self.state.turn_count.saturating_add(1);
        let mut round_complete = false;
        for said in &replies {
            self.state.turn_count = self.state.turn_count.saturating_add(1);
            round_complete |= self.phases.record_turn(&said.agent);
        }
        let mut ended = false;
        if self.orchestrator.is_empty() && !replies.is_empty() {
            let mut said = Vec::new();
            if begun {
                said = std::mem::take(&mut self.last_said);
            }
            said.extend(replies.iter().cloned());
            said.sort_by_key(|said| members.iter().position(|name| *name == said.agent));
            ended = round_complete && self.heed(&said, phase);
            self.last_said = said;
            if ended || self.out_of_turns() {
                // The block is read from here on, and is not prose for anyone
                // following along, unless it is all there is.
                if let [said] = replies.as_mut_slice() {
                    match outcome::take(&said.text, &self.result_fields) {
                        Some((_, rest)) if !rest.is_empty() => said.text = rest,
                        _ => {}
                    }
                }
            }
        }
        for (index, said) in replies.into_iter().enumerate() {
            self.pending.push_back(LoopAction::Deliver {
                sender: said.agent,
                text: said.text,
                turn: first_turn.saturating_add(index as i64),
                msg_type: "turn".to_string(),
            });
        }
        if ended {
            self.closing();
            return;
        }
        if round_complete && !self.phases.exhausted {
            self.open_round(self.phases.index != phase);
        }
        self.after_participant();
    }

    /// Act on the last word of a round that no orchestrator is there to judge.
    ///
    /// Only whoever closes the round has heard all of it, so only that one's
    /// word counts, and where everybody worked at the same time it takes all of
    /// them. A keyword has to stand on a line of its own: these are answers, and
    /// an answer may well mention the word.
    ///
    /// Returns whether the session is over.
    fn heed(&mut self, replies: &[Said], phase: usize) -> bool {
        let agreed = |keyword: &str| {
            replies
                .iter()
                .all(|said| keyword_on_own_line(&said.text, keyword))
        };
        let ended = self.spec.terminate_on.iter().find(|word| agreed(word));
        if let Some(keyword) = ended.cloned() {
            self.end_on(&keyword);
            return true;
        }
        // The rounds may have been up anyway, and then the word was about the
        // phase that is over and not about the one that follows.
        if self.phases.index == phase && !self.phases.exhausted && agreed(self.phases.advance_on())
        {
            self.phases.next_phase();
        }
        false
    }

    /// Record that *keyword* ended the session.
    fn end_on(&mut self, keyword: &str) {
        self.state.consensus_reached = self.spec.consensus_keyword() == Some(keyword);
        self.state.end_reason = EndReason::Keyword;
        self.pending.push_back(LoopAction::Note {
            text: format!("Session ended: {keyword}"),
        });
    }

    /// Whether the structure has run its course or the turns are spent.
    fn out_of_turns(&self) -> bool {
        self.phases.exhausted || self.state.turn_count >= self.max_turns
    }

    /// File the closing *reply*. The words come from *report*, which is the
    /// reply itself unless its block had to be asked for again.
    fn conclude(&mut self, reply: String, report: &str) {
        self.state.fields = parse_result_fields(&reply, &self.result_fields);
        if self.orchestrator.is_empty() {
            // What the session came to was said in the turn before this one.
            self.pending.push_back(LoopAction::Deliver {
                sender: self.reporter().to_string(),
                text: reply.clone(),
                turn: self.state.turn_count,
                msg_type: "result".to_string(),
            });
        } else {
            self.state.final_summary = strip_result_block(report);
            self.pending.push_back(LoopAction::Summary {
                text: self.state.final_summary.clone(),
                turn: self.state.turn_count,
            });
        }
        self.raw_closing_result = Some(reply);
        self.stage = LoopStage::Complete;
    }

    /// Consume a callback action before applying its effect and saving the
    /// resulting transcript. Turn actions are consumed only by submit_reply.
    pub fn acknowledge(&mut self) -> Result<()> {
        self.initialize()?;
        self.pending
            .pop_front()
            .ok_or_else(|| Error::session("There is no pending loop callback to acknowledge"))?;
        Ok(())
    }

    /// The initialized state. After restoration, call `next_action` or
    /// `host_limit_reached` to validate and initialize it before inspection.
    pub fn state(&self) -> &LoopState {
        &self.state
    }

    /// The uncoerced final closing reply, for strict result validation.
    pub fn raw_closing_result(&self) -> Option<&str> {
        self.raw_closing_result.as_deref()
    }

    /// How many members of a batch may work at the same time: as many as the
    /// active phase says, or as the harness allows a batch somebody put together.
    pub fn concurrency(&self) -> usize {
        self.phases
            .parallel()
            .unwrap_or(self.spec.max_concurrent_agents)
    }

    /// The same phase requirement used by scheduled participant turns.
    pub fn host_instruction(&self, asked: &str) -> String {
        self.turn_instruction(asked)
    }

    pub fn host_briefing(&self) -> String {
        self.standing_briefing()
    }

    /// Commit a participant turn whose timing the host chose. No automatic
    /// routing, closing turn, or callback is generated in this mode.
    pub fn commit_host_turn(&mut self, name: &str) -> Result<()> {
        self.initialize_mode(false)?;
        if !self
            .participants
            .iter()
            .any(|participant| participant == name)
        {
            return Err(Error::session(format!("Unknown participant '{name}'")));
        }
        if self.host_limit_reached()? {
            return Err(Error::session(
                "The host-driven run has reached its turn or phase limit",
            ));
        }
        self.state.turn_count = self.state.turn_count.saturating_add(1);
        self.phases.record_turn(name);
        self.record_progress();
        self.host_limit_reached()?;
        Ok(())
    }

    /// Validate a group before the host starts any of its work. A batch stays
    /// within the current round and reserves one remaining turn per member.
    pub fn validate_host_batch(&mut self, assignments: &[AgentAssignment]) -> Result<()> {
        self.initialize_mode(false)?;
        if self.host_limit_reached()? {
            return Err(Error::session(
                "The host-driven run has reached its turn or phase limit",
            ));
        }
        self.validate_batch(assignments, self.state.turn_count)
    }

    /// Commit a completed host-selected group without automatic routing,
    /// closing or delivery. Names retain the original assignment order.
    pub fn commit_host_batch(&mut self, names: &[String]) -> Result<()> {
        let assignments = names
            .iter()
            .map(|name| AgentAssignment {
                agent: name.clone(),
                instruction: String::new(),
            })
            .collect::<Vec<_>>();
        self.validate_host_batch(&assignments)?;
        for name in names {
            self.state.turn_count = self.state.turn_count.saturating_add(1);
            self.phases.record_turn(name);
        }
        self.record_progress();
        self.host_limit_reached()?;
        Ok(())
    }

    /// Commit and queue host-selected replies as one durable scheduler state.
    /// The caller drains the queued deliveries before accepting new input.
    pub fn submit_host_batch(&mut self, replies: Vec<(String, String)>) -> Result<()> {
        if replies.is_empty() {
            return Ok(());
        }
        let names = replies
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        self.commit_host_batch(&names)?;
        let first_turn = self.state.turn_count - replies.len() as i64 + 1;
        for (index, (sender, text)) in replies.into_iter().enumerate() {
            self.pending.push_back(LoopAction::Deliver {
                sender,
                text,
                turn: first_turn + index as i64,
                msg_type: "turn".to_string(),
            });
        }
        Ok(())
    }

    fn validate_batch(&self, assignments: &[AgentAssignment], turn_count: i64) -> Result<()> {
        if assignments.is_empty() {
            return Err(Error::session(
                "A batch must select at least one participant",
            ));
        }
        if i64::try_from(assignments.len()).map_or(true, |count| {
            count > self.max_turns.saturating_sub(turn_count)
        }) {
            return Err(Error::session(
                "The batch exceeds the remaining turn budget",
            ));
        }
        for (index, assignment) in assignments.iter().enumerate() {
            if !self.participants.contains(&assignment.agent) {
                return Err(Error::session(format!(
                    "Unknown participant '{}' in batch",
                    assignment.agent
                )));
            }
            if assignments[..index]
                .iter()
                .any(|earlier| earlier.agent == assignment.agent)
            {
                return Err(Error::session(format!(
                    "Duplicate participant '{}' in batch",
                    assignment.agent
                )));
            }
            if !self.phases.members().contains(&assignment.agent) {
                return Err(Error::session(format!(
                    "Participant '{}' has no part in phase '{}'",
                    assignment.agent,
                    self.phases.phase_name()
                )));
            }
            if !self.phases.pending.contains(&assignment.agent) {
                return Err(Error::session(format!(
                    "Participant '{}' already spoke this round",
                    assignment.agent
                )));
            }
        }
        Ok(())
    }

    pub fn host_limit_reached(&mut self) -> Result<bool> {
        self.initialize_mode(false)?;
        let reached = self.structure_complete() || self.state.turn_count >= self.max_turns;
        if reached {
            self.stage = LoopStage::Complete;
        }
        Ok(reached)
    }

    /// Keep the version-1 counters alongside the complete continuation.
    /// Snapshots without `scheduler` retain the old turn-boundary resume path.
    pub fn snapshot(&self) -> Map<String, Value> {
        if !self.initialized && !self.resume.is_empty() {
            return self.resume.clone();
        }
        let mut state = Map::new();
        state.insert("turn_count".to_string(), Value::from(self.state.turn_count));
        state.insert("phases".to_string(), Value::Object(self.phases.snapshot()));
        if !self.last_said.is_empty() {
            state.insert(
                "last_said".to_string(),
                serde_json::to_value(&self.last_said).expect("two strings each"),
            );
        }
        if self.initialized {
            let scheduler = SavedScheduler {
                stage: self.stage.clone(),
                pending: self.pending.clone(),
                state: self.state.clone(),
                raw_closing_result: self.raw_closing_result.clone(),
            };
            state.insert(
                "scheduler".to_string(),
                serde_json::to_value(scheduler)
                    .expect("scheduler contains only JSON-compatible state"),
            );
        }
        state
    }

    fn initialize(&mut self) -> Result<()> {
        self.initialize_mode(true)
    }

    fn initialize_mode(&mut self, automatic: bool) -> Result<()> {
        if self.initialized {
            return Ok(());
        }
        if self.spec.max_concurrent_agents == 0 {
            return Err(Error::session("max_concurrent_agents must be at least 1"));
        }
        let turn_count = int_at(&self.resume, "turn_count", 0);
        if turn_count < 0 || self.phases.rounds_run < 0 || self.phases.round_in_phase < 0 {
            return Err(Error::session(
                "Invalid loop scheduler snapshot: negative progress",
            ));
        }
        if let Some(said) = self.resume.get("last_said") {
            self.last_said = serde_json::from_value(said.clone())
                .map_err(|err| Error::session(format!("Invalid loop scheduler snapshot: {err}")))?;
        }
        if let Some(saved) = self.resume.get("scheduler") {
            let saved: SavedScheduler = serde_json::from_value(saved.clone())
                .map_err(|err| Error::session(format!("Invalid loop scheduler snapshot: {err}")))?;
            if saved.state.turn_count != turn_count
                || saved.state.rounds_run != self.phases.rounds_run
                || saved.state.rounds_run > turn_count
                || self.phases.round_in_phase > self.phases.rounds_run
                || (matches!(
                    saved.stage,
                    LoopStage::Orchestrator { .. }
                        | LoopStage::Participant { .. }
                        | LoopStage::Batch { .. }
                ) && turn_count >= self.max_turns)
                || matches!(saved.stage, LoopStage::Orchestrator { retry } if retry < 0 || retry > self.retries.max(0))
                || (matches!(
                    saved.stage,
                    LoopStage::ClosingDraft
                        | LoopStage::ClosingFinal { .. }
                        | LoopStage::ClosingRepair { .. }
                ) && self.reporter().is_empty())
                || saved.pending.iter().any(|action| {
                    matches!(
                        action,
                        LoopAction::Turn { .. }
                            | LoopAction::Batch { .. }
                            | LoopAction::Complete { .. }
                    )
                })
            {
                return Err(Error::session(
                    "Invalid loop scheduler snapshot: inconsistent pending actions or turn count",
                ));
            }
            if let LoopStage::Participant { name, .. } = &saved.stage {
                if !self.participants.contains(name) {
                    return Err(Error::session(format!(
                        "Cannot resume pending turn for unknown participant '{name}'"
                    )));
                }
            }
            if let LoopStage::Batch { assignments } = &saved.stage {
                self.validate_batch(assignments, turn_count)?;
            }
            self.state = saved.state;
            self.stage = saved.stage;
            self.pending = saved.pending;
            self.raw_closing_result = saved.raw_closing_result;
        } else {
            self.state.turn_count = turn_count;
            if automatic {
                self.open_round(turn_count == 0);
                self.after_participant();
            } else if self.structure_complete() || self.state.turn_count >= self.max_turns {
                self.stage = LoopStage::Complete;
            }
        }
        self.initialized = true;
        self.resume.clear();
        self.record_progress();
        Ok(())
    }

    /// Say where the session stands: at every boundary who still owes a turn, to
    /// an orchestrator that has anybody to call on, and to whoever is watching
    /// that another phase began.
    ///
    /// The latter only where phases call on their agents themselves. An
    /// orchestrator that calls for every turn says as much in its own words.
    fn open_round(&mut self, new_phase: bool) {
        let phases = &self.phases;
        if phases.exhausted || !phases.phased() {
            return;
        }
        let unled = self.orchestrator.is_empty();
        if new_phase && (unled || phases.phases.iter().any(|phase| phase.parallel.is_some())) {
            self.pending.push_back(LoopAction::Note {
                text: format!(
                    "Phase {} of {}: {}",
                    phases.index + 1,
                    phases.phases.len(),
                    phases.phase_name()
                ),
            });
        }
        if !unled && phases.parallel().is_none() {
            self.pending.push_back(LoopAction::Directive {
                text: phases.briefing(),
            });
        }
    }

    fn standing_briefing(&self) -> String {
        if !self.phases.phased() || self.phases.exhausted {
            String::new()
        } else {
            self.phases.briefing()
        }
    }

    fn record_progress(&mut self) {
        self.state.rounds_run = self.phases.rounds_run;
        self.state.phase_reached = self.phases.phase_name().to_string();
    }

    /// Go on to the closing turn, where one is needed.
    ///
    /// Without an orchestrator nobody is paid to sum up what was just said. The
    /// last word is what the session came to, and it is asked for the declared
    /// result only when it did not already carry it.
    fn closing(&mut self) {
        if !self.orchestrator.is_empty() {
            self.stage = LoopStage::ClosingDraft;
            return;
        }
        self.stage = LoopStage::Complete;
        self.state.final_summary = self.last_words();
        let Some(said) = self.last_said.last() else {
            return;
        };
        if self.result_fields.is_empty() {
            return;
        }
        let taken = outcome::take(&said.text, &self.result_fields);
        match taken.filter(|_| self.last_said.len() == 1) {
            Some((fields, _)) => {
                self.state.fields = fields;
                self.raw_closing_result = Some(said.text.clone());
            }
            None => self.stage = LoopStage::ClosingDraft,
        }
    }

    /// What was said last, without what was only meant for the loop.
    fn last_words(&self) -> String {
        let mut keywords = self.spec.terminate_on.clone();
        keywords.extend(
            self.phases
                .phases
                .iter()
                .map(|phase| phase.advance_on.clone()),
        );
        let words = |said: &Said| {
            let text = outcome::take(&said.text, &self.result_fields)
                .map_or_else(|| said.text.clone(), |(_, rest)| rest);
            without_keyword_lines(&text, &keywords)
        };
        match self.last_said.as_slice() {
            [said] => words(said),
            round => round
                .iter()
                .map(|said| format!("## {}\n\n{}", said.agent, words(said)))
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }

    fn structure_complete(&mut self) -> bool {
        if !self.phases.exhausted {
            return false;
        }
        self.state.end_reason = if self.phases.phased() {
            EndReason::PhasesComplete
        } else if self.orchestrator.is_empty() {
            EndReason::RoundsComplete
        } else {
            EndReason::MaxRounds
        };
        true
    }

    fn after_participant(&mut self) {
        if self.structure_complete() || self.state.turn_count >= self.max_turns {
            self.closing();
        } else {
            self.stage = self.next_stage();
        }
    }

    /// Whose turn it is now that everything said has been taken in.
    ///
    /// The loop calls on a phase that works at the same time itself even where
    /// an orchestrator is seated: there is nothing to route when everybody goes,
    /// and calling on them one by one is what would let the second hear the first.
    fn next_stage(&self) -> LoopStage {
        if self.phases.parallel().is_some() {
            let left = self.max_turns.saturating_sub(self.state.turn_count);
            let instruction = self.orders();
            return LoopStage::Batch {
                assignments: self
                    .phases
                    .pending
                    .iter()
                    .take(usize::try_from(left).unwrap_or(usize::MAX))
                    .map(|agent| AgentAssignment {
                        agent: agent.clone(),
                        instruction: instruction.clone(),
                    })
                    .collect(),
            };
        }
        if !self.orchestrator.is_empty() {
            return LoopStage::Orchestrator { retry: 0 };
        }
        match self.phases.next_owed() {
            Some(name) => LoopStage::Participant {
                name: name.to_string(),
                instruction: self.orders(),
            },
            None => LoopStage::Complete,
        }
    }

    /// What a participant is told when it is the loop that calls on it.
    ///
    /// The phase, where the run stands, what its last word decides, and what it
    /// has to leave behind. One agent doing one job is told nothing: there is
    /// nothing here it does not know from the topic.
    fn orders(&self) -> String {
        let phases = &self.phases;
        let mut parts = vec![phases.instruction()];
        let (round, limit) = (phases.round(), phases.limit());
        if limit > 1 {
            parts.push(format!("This is round {round} of {limit}."));
        }
        let together = phases.parallel().is_some();
        let (keyword, what) = if phases.phased() {
            (phases.advance_on(), "the phase")
        } else {
            let keyword = self.spec.terminate_on.first();
            (keyword.map_or("", String::as_str), "the session")
        };
        // Without an orchestrator the last word of a round decides. Saying so
        // to anyone else would have it announce what is not its to announce.
        if self.orchestrator.is_empty()
            && round < limit
            && !keyword.is_empty()
            && (together || phases.pending.len() == 1)
        {
            let alone = phases.members().len() == 1;
            parts.push(format!(
                "{}If nothing is left to do, write {keyword} on a line of its own at the end of \
                 your reply{} {what} is over. Otherwise another round follows.",
                if together || alone {
                    ""
                } else {
                    "You close it. "
                },
                if together && !alone {
                    ". When all of you do,"
                } else {
                    ", and"
                },
            ));
        }
        if self.orchestrator.is_empty() && !together && !self.result_fields.is_empty() {
            let spent = self.state.turn_count.saturating_add(1) >= self.max_turns;
            if spent || phases.on_last_turn() {
                parts.push(format!(
                    "This is the last turn of the session. End your reply with a fenced JSON \
                     block with exactly these fields:\n\n{}",
                    result_shape(&self.result_fields)
                ));
            }
        }
        parts.retain(|part| !part.is_empty());
        parts.join("\n\n")
    }

    fn accept_orchestrator(&mut self, reply: String, retry: i64) {
        self.state.turn_count = self.state.turn_count.saturating_add(1);
        let batch = parse_batch(&reply);
        // Explicit assignment instructions are data, including any keywords
        // or @mentions they contain. Only legacy prose carries text controls.
        let ended = batch
            .is_none()
            .then(|| parse_session_end(&reply, &self.spec.terminate_on))
            .flatten();
        let advanced = batch.is_none() && ended.is_none() && self.phases.advance_requested(&reply);
        self.pending.push_back(LoopAction::Deliver {
            sender: self.orchestrator.clone(),
            text: reply.clone(),
            turn: self.state.turn_count,
            msg_type: "orchestrator".to_string(),
        });
        if let Some(keyword) = ended {
            self.end_on(&keyword);
            self.closing();
            return;
        }
        if self.structure_complete() {
            self.closing();
            return;
        }
        if advanced {
            self.open_round(true);
        }
        if self.state.turn_count >= self.max_turns {
            self.closing();
            return;
        }
        if self.phases.parallel().is_some() {
            // The orchestrator has just moved on to a phase that runs itself.
            // Whoever else it called on gets its turn there with the others.
            self.stage = self.next_stage();
            return;
        }
        if let Some(batch) = batch {
            match batch.and_then(|assignments| {
                self.validate_batch(&assignments, self.state.turn_count)?;
                Ok(assignments)
            }) {
                Ok(assignments) => {
                    self.stage = LoopStage::Batch {
                        assignments: assignments
                            .into_iter()
                            .map(|assignment| AgentAssignment {
                                agent: assignment.agent,
                                instruction: self.turn_instruction(&assignment.instruction),
                            })
                            .collect(),
                    };
                }
                Err(error) => self.retry_or_close(retry, Some(error.to_string())),
            }
            return;
        }
        if let Some((name, instruction)) = parse_orchestrator_call(&reply, &self.participants) {
            let asked = if instruction.is_empty() {
                &reply
            } else {
                &instruction
            };
            self.stage = LoopStage::Participant {
                name,
                instruction: self.turn_instruction(asked),
            };
        } else if advanced {
            self.stage = LoopStage::Orchestrator { retry: 0 };
        } else {
            self.retry_or_close(retry, None);
        }
    }

    fn retry_or_close(&mut self, retry: i64, detail: Option<String>) {
        if retry < self.retries {
            let text = match detail {
                Some(detail) => format!("Invalid batch: {detail}. {}", self.hint()),
                None => self.hint(),
            };
            self.pending.push_back(LoopAction::Directive { text });
            self.stage = LoopStage::Orchestrator { retry: retry + 1 };
        } else {
            self.state.end_reason = EndReason::Forced;
            self.pending.push_back(LoopAction::Note {
                text: FORCED_END_NOTE.to_string(),
            });
            self.closing();
        }
    }

    fn turn_instruction(&self, asked: &str) -> String {
        let standing = self.phases.instruction();
        if standing.is_empty() {
            asked.to_string()
        } else if asked.is_empty() {
            standing
        } else {
            format!("{asked}\n\n{standing}")
        }
    }

    fn hint(&self) -> String {
        let mut hint = format!(
            "Your last response didn't contain an @Name mention or one of these keywords: {}. \
             Please either call on a participant using @Name or end the session.",
            self.spec.terminate_on.join(", ")
        );
        if let Some(next) = self.phases.next_owed() {
            hint.push_str(&format!(
                " {next} has not spoken this round. Reply with \"@{next}, \" and your instruction, \
                 and nothing else — {next} answers for itself, and a turn you write on its behalf \
                 is not one it took."
            ));
        }
        hint
    }
}

/// A dedicated fence makes assignment strings unambiguous with the legacy
/// text-control protocol. A malformed explicit fence must never fall back to
/// an @mention or terminator embedded in its payload.
fn parse_batch(reply: &str) -> Option<Result<Vec<AgentAssignment>>> {
    if !reply.contains("```kerness") {
        return None;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Batch {
        parallel: Vec<AgentAssignment>,
    }
    Some((|| {
        let body = reply
            .trim()
            .strip_prefix("```kerness")
            .and_then(|text| {
                text.strip_prefix('\n')
                    .or_else(|| text.strip_prefix("\r\n"))
            })
            .and_then(|text| text.strip_suffix("```"))
            .filter(|text| !text.contains("```"))
            .ok_or_else(|| Error::session("A batch reply must be one fenced kerness JSON block"))?;
        serde_json::from_str::<Batch>(body)
            .map(|batch| batch.parallel)
            .map_err(|error| Error::session(format!("Invalid batch assignments: {error}")))
    })())
}

/// Build the closing instruction, including the declared result shape.
///
/// What a session comes to is what it was run for, so how it is written up is
/// the harness author's to say, and the summary asked for here stands in where
/// nothing was said.
///
/// *fields* is the gameplan's `result:` declaration; empty asks for prose.
pub fn closing_prompt(fields: &[ResultField]) -> String {
    let prose = "The session has ended. Close it the way your instructions say. Where they say \
                 nothing about that, give a final, neutral summary of the discussion and any \
                 conclusions reached, in 3-5 sentences.";
    if fields.is_empty() {
        return prose.to_string();
    }

    format!(
        "{prose}\n\nThen append a fenced JSON block with exactly these fields:\n\n{}",
        result_shape(fields)
    )
}

/// The declared fields as the block a model is asked to fill in.
fn result_shape(fields: &[ResultField]) -> String {
    let lines = fields
        .iter()
        .map(|f| {
            let mut line = format!("  \"{}\": <{}>", f.name, f.type_name);
            if !f.description.is_empty() {
                line.push_str(&format!("   // {}", f.description));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("```json\n{{\n{lines}\n}}\n```")
}

/// Ask whoever spoke last for the result a session without an orchestrator owes.
fn result_prompt(fields: &[ResultField]) -> String {
    format!(
        "The work is finished. Report its result as a fenced JSON block with exactly these \
         fields, and write nothing else:\n\n{}",
        result_shape(fields)
    )
}

/// Hand a report back whose block does not say what the harness declared.
///
/// Once: a slip in the format should not cost the caller a finished session,
/// and a model that cannot put it right when told what is wrong will not on the
/// third attempt either.
fn repair_prompt(report: &str, problem: &str, fields: &[ResultField]) -> String {
    format!(
        "Your report:\n\n{report}\n\nIts result does not fit what was asked for: {problem}. \
         Reply with the corrected block alone:\n\n{}",
        result_shape(fields)
    )
}

/// Build the second closing pass: hand the draft back for revision.
///
/// The draft is embedded rather than referred to, because the judge's own reply
/// is not necessarily still in its context window by the time this is asked,
/// and "revise your draft" against a draft it cannot see produces a fresh one
/// written from the same single reading.
pub fn verdict_rethink_prompt(draft: &str, fields: &[ResultField]) -> String {
    let mut ask = String::from(
        "That was a draft. Before it is recorded, check it against the transcript you have just \
         moderated:\n\
         - Does it represent every participant's final position, or only the loudest?\n\
         - Did anyone change their mind? An account that misses a reversal misses the \
         session.\n\
         - Is anything asserted that nobody actually said?\n\n\
         Now write the final version. Reply with that alone — not your critique of the draft, \
         and not both versions. If the draft was already right, say so by repeating it.",
    );
    if !fields.is_empty() {
        ask.push_str(
            " Re-check the JSON block against the final version and include it, in the same \
             format, below the text.",
        );
    }
    format!("Your draft:\n\n{draft}\n\n{ask}")
}

/// Read the declared result fields out of a closing reply.
///
/// A model that ignores the instruction, or emits malformed JSON, yields
/// type-appropriate defaults rather than an error. The closing turn is the last
/// thing that happens in a session; failing it would discard the whole
/// transcript over a formatting mistake.
///
/// Returns one entry per declared field, always — never a partial map.
pub fn parse_result_fields(text: &str, fields: &[ResultField]) -> Map<String, Value> {
    let mut out = Map::new();
    if fields.is_empty() {
        return out;
    }

    let parsed = extract_json(text);
    for spec in fields {
        let kind = spec.result_type();
        let value = match parsed.get(&spec.name) {
            Some(raw) if !raw.is_null() => coerce(raw, kind),
            _ => default_for(kind),
        };
        out.insert(spec.name.clone(), value);
    }
    out
}

/// Remove the fenced result JSON so it does not read as prose.
pub fn strip_result_block(text: &str) -> String {
    JSON_FENCE_RE.replace_all(text, "").trim().to_string()
}

/// Find the result object: a fenced block first, then a bare trailing one.
fn extract_json(text: &str) -> Map<String, Value> {
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(captures) = JSON_FENCE_RE.captures(text) {
        candidates.push(captures.get(1).expect("group 1 is not optional").as_str());
    }
    if let Some(start) = text.rfind('{') {
        let end = text.rfind('}').map(|at| at + 1).unwrap_or(0);
        if end > start {
            candidates.push(&text[start..end]);
        }
    }
    for candidate in candidates {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(candidate) {
            return map;
        }
    }
    Map::new()
}

/// A fresh default for one declared result field.
fn default_for(kind: ResultType) -> Value {
    match kind {
        ResultType::Bool => Value::Bool(false),
        ResultType::Int => Value::from(0),
        ResultType::Float => Value::from(0.0),
        ResultType::List => Value::Array(Vec::new()),
        ResultType::Dict => Value::Object(Map::new()),
        ResultType::Str => Value::String(String::new()),
    }
}

/// Bend a model-supplied value to the declared type, or fall back.
fn coerce(value: &Value, kind: ResultType) -> Value {
    match kind {
        ResultType::Bool => match value {
            Value::Bool(_) => value.clone(),
            other => {
                let text = pyfmt::str(other).trim().to_lowercase();
                Value::Bool(matches!(text.as_str(), "true" | "yes" | "1"))
            }
        },
        ResultType::Int => Value::from(as_int(value).unwrap_or(0)),
        ResultType::Float => Value::from(as_float(value).unwrap_or(0.0)),
        ResultType::List => match value {
            Value::Array(_) => value.clone(),
            other => Value::Array(vec![other.clone()]),
        },
        ResultType::Dict => match value {
            Value::Object(_) => value.clone(),
            _ => Value::Object(Map::new()),
        },
        ResultType::Str => match value {
            Value::String(_) => value.clone(),
            other => Value::String(pyfmt::json_dumps(other)),
        },
    }
}

/// An integer, for the values JSON can hold.
///
/// A bool is refused rather than counted as 0 or 1. A harness that declared
/// `type: int` and got `true` has a field the orchestrator filled in wrongly,
/// and quietly reading it as 1 would put a made-up number in the result.
fn as_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// `float(value)`, with the same refusal of bools.
fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Read an integer out of a restored snapshot, tolerating the spellings a
/// hand-edited session file might carry.
fn int_at(state: &Map<String, Value>, key: &str, fallback: i64) -> i64 {
    state.get(key).and_then(as_int).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::json;

    use super::*;
    use crate::harness::PhaseSpec;

    /// Replays canned orchestrator replies and records what the loop did.
    struct StubHost {
        replies: VecDeque<String>,
        participant_reply: String,
        fail_participant: Option<String>,
        /// When set, the closing turn answers with this instead of popping the
        /// queue — so a test can oversupply routing replies without the
        /// leftovers standing in for the summary.
        closing_reply: Option<String>,
        /// An explicit script for the closing passes, in order. Only tests that
        /// care about the draft-vs-committed distinction need it.
        closing_replies: VecDeque<String>,
        last_closing: Option<String>,
        delivered: Vec<(String, String, String)>,
        notes: Vec<String>,
        directives: Vec<String>,
        /// The standing briefing carried into each orchestrator turn, in order.
        /// Empty string where the turn carried none.
        briefed: Vec<String>,
        /// Every closing prompt in order — `[0]` is the draft ask, the last is
        /// the one whose answer was committed.
        closing_prompts: Vec<String>,
        summary: Option<String>,
        /// `(name, instruction)` for every routed turn — what a participant was
        /// actually told, which is where the phase contract either lands or
        /// does not.
        routed: Vec<(String, String)>,
        position: Map<String, Value>,
        checkpoints: Vec<Map<String, Value>>,
    }

    impl StubHost {
        fn new<S: AsRef<str>>(replies: &[S]) -> Self {
            StubHost {
                replies: replies.iter().map(|r| r.as_ref().to_string()).collect(),
                participant_reply: "Said something.".to_string(),
                fail_participant: None,
                closing_reply: None,
                closing_replies: VecDeque::new(),
                last_closing: None,
                delivered: Vec::new(),
                notes: Vec::new(),
                directives: Vec::new(),
                briefed: Vec::new(),
                closing_prompts: Vec::new(),
                summary: None,
                routed: Vec::new(),
                position: Map::new(),
                checkpoints: Vec::new(),
            }
        }

        fn closing(mut self, reply: &str) -> Self {
            self.closing_reply = Some(reply.to_string());
            self
        }

        fn closing_script(mut self, replies: &[&str]) -> Self {
            self.closing_replies = replies.iter().map(|r| r.to_string()).collect();
            self
        }

        fn senders(&self) -> Vec<&str> {
            self.delivered.iter().map(|d| d.0.as_str()).collect()
        }
    }

    impl LoopHost for StubHost {
        fn orchestrator_turn(
            &mut self,
            _purpose: &str,
            instruction: Option<&str>,
        ) -> Result<String> {
            self.briefed
                .push(instruction.unwrap_or_default().to_string());
            Ok(self
                .replies
                .pop_front()
                .unwrap_or_else(|| "(exhausted)".to_string()))
        }

        fn participant_turn(&mut self, name: &str, instruction: &str) -> Result<String> {
            self.routed
                .push((name.to_string(), instruction.to_string()));
            if self.fail_participant.as_deref() == Some(name) {
                return Err(Error::session("Participant failed"));
            }
            Ok(self.participant_reply.clone())
        }

        fn deliver(&mut self, sender: &str, text: &str, _turn: i64, msg_type: &str) -> Result<()> {
            self.delivered
                .push((sender.to_string(), text.to_string(), msg_type.to_string()));
            self.checkpoints.push(self.position.clone());
            Ok(())
        }

        fn record_position(&mut self, snapshot: Map<String, Value>) {
            self.position = snapshot;
        }

        fn note(&mut self, message: &str) -> Result<()> {
            self.notes.push(message.to_string());
            Ok(())
        }

        fn directive(&mut self, text: &str) -> Result<()> {
            self.directives.push(text.to_string());
            Ok(())
        }

        fn closing_turn(&mut self, prompt: &str) -> Result<String> {
            self.closing_prompts.push(prompt.to_string());
            let reply = if let Some(scripted) = self.closing_replies.pop_front() {
                scripted
            } else if let Some(fixed) = &self.closing_reply {
                fixed.clone()
            } else if let Some(last) = &self.last_closing {
                // The verdict rethink hands the draft back and asks for a
                // revision. A stub with nothing further to say stands by its
                // draft, which is what the prompt tells a real orchestrator to
                // do when the draft was already right.
                last.clone()
            } else {
                self.replies
                    .pop_front()
                    .unwrap_or_else(|| "Final summary.".to_string())
            };
            self.last_closing = Some(reply.clone());
            Ok(reply)
        }

        fn record_summary(&mut self, text: &str, _turn: i64) -> Result<()> {
            self.summary = Some(text.to_string());
            Ok(())
        }
    }

    fn names() -> Vec<String> {
        vec!["Alice".to_string(), "Bob".to_string()]
    }

    fn driver(spec: LoopSpec) -> OrchestratorLoop {
        OrchestratorLoop::new(spec, "Mod", names())
    }

    fn run(host: &mut StubHost, spec: LoopSpec) -> LoopState {
        driver(spec).run(host).expect("the stub never fails")
    }

    fn think() -> PhaseSpec {
        PhaseSpec {
            name: "think".to_string(),
            instruction: "State your own view.".to_string(),
            rounds: 1,
            rethink: false,
            ..PhaseSpec::default()
        }
    }

    fn argue() -> PhaseSpec {
        PhaseSpec {
            name: "argue".to_string(),
            instruction: "Pick a side.".to_string(),
            rounds: 2,
            rethink: false,
            ..PhaseSpec::default()
        }
    }

    fn rethink() -> PhaseSpec {
        PhaseSpec {
            name: "rethink".to_string(),
            instruction: "Revisit your opening.".to_string(),
            rounds: 1,
            rethink: true,
            ..PhaseSpec::default()
        }
    }

    /// A spec whose structure is the thing under test.
    fn phased(phases: Vec<PhaseSpec>) -> LoopSpec {
        LoopSpec {
            phases,
            max_turns: 200,
            max_rounds: Some(10),
            ..LoopSpec::default()
        }
    }

    /// *n* orchestrator replies that each call on someone, alternating.
    fn routing(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("@{}, your turn.", ["Alice", "Bob"][i % 2]))
            .collect()
    }

    fn field(name: &str, type_name: &str) -> ResultField {
        ResultField {
            name: name.to_string(),
            type_name: type_name.to_string(),
            description: String::new(),
        }
    }

    // ---- Termination comes from the harness -------------------------------

    #[test]
    fn the_declared_keyword_ends_it_and_an_undeclared_one_does_not() {
        let spec = LoopSpec {
            terminate_on: vec!["ALL_DONE".to_string()],
            ..LoopSpec::default()
        };

        let mut declared = StubHost::new(&["ALL_DONE", "Summary."]);
        let state = run(&mut declared, spec.clone());
        assert_eq!(state.end_reason, EndReason::Keyword);
        assert!(declared
            .notes
            .contains(&"Session ended: ALL_DONE".to_string()));

        let mut undeclared = StubHost::new(&["END_SESSION", "@Alice, go.", "ALL_DONE", "Summary."]);
        let state = run(&mut undeclared, spec);
        assert!(undeclared
            .notes
            .contains(&"Session ended: ALL_DONE".to_string()));
        assert!(state.turn_count > 2, "{state:?}");
    }

    #[test]
    fn only_the_consensus_keyword_sets_the_consensus_flag() {
        let spec = LoopSpec {
            terminate_on: vec!["END_SESSION".to_string(), "CONSENSUS_REACHED".to_string()],
            ..LoopSpec::default()
        };

        let mut agreed = StubHost::new(&["CONSENSUS_REACHED", "Summary."]);
        assert!(run(&mut agreed, spec.clone()).consensus_reached);

        let mut plain = StubHost::new(&["END_SESSION", "Summary."]);
        assert!(!run(&mut plain, spec).consensus_reached);
    }

    #[test]
    fn the_hint_quotes_the_declared_keywords() {
        let mut host = StubHost::new(&["mumble", "ALL_DONE", "Summary."]);
        run(
            &mut host,
            LoopSpec {
                terminate_on: vec!["ALL_DONE".to_string()],
                ..LoopSpec::default()
            },
        );

        assert!(
            host.directives[0].contains("ALL_DONE"),
            "{:?}",
            host.directives
        );
    }

    // ---- Routing ----------------------------------------------------------

    #[test]
    fn an_at_mention_routes_only_to_a_participant_the_loop_knows() {
        let mut known = StubHost::new(&["@Alice, open.", "END_SESSION", "Summary."]);
        let state = run(&mut known, LoopSpec::default());
        assert_eq!(known.senders(), ["Mod", "Alice", "Mod"]);
        assert_eq!(state.turn_count, 3);

        let mut unknown = StubHost::new(&["@Carol, open.", "END_SESSION", "Summary."]);
        run(&mut unknown, LoopSpec::default());
        assert!(
            !unknown.directives.is_empty(),
            "an unroutable reply must be re-asked"
        );

        let mut several = StubHost::new(&["@Bob, ask @Alice later.", "END_SESSION"]);
        run(&mut several, LoopSpec::default());
        assert_eq!(
            several.routed[0].0, "Alice",
            "legacy roster order is unchanged"
        );
    }

    #[test]
    fn explicit_batches_preserve_instructions_and_order_across_checkpoints() {
        let spec = phased(vec![think(), argue()]);
        let mut pending = driver(spec.clone());
        pending.initialize().unwrap();
        while !pending.pending.is_empty() {
            pending.acknowledge().unwrap();
        }
        pending
            .submit_reply(
                "```kerness\n{\"parallel\":[\
                 {\"agent\":\"Bob\",\"instruction\":\"Explain END_SESSION and NEXT_PHASE\"},\
                 {\"agent\":\"Alice\",\"instruction\":\"Check independently\"}]}\n```"
                    .into(),
            )
            .unwrap();
        pending.acknowledge().unwrap();
        let action = pending.next_action().unwrap();
        let LoopAction::Batch { assignments } = &action else {
            panic!("an explicit batch must dispatch both participants");
        };
        assert_eq!(assignments[0].agent, "Bob");
        assert!(assignments[0]
            .instruction
            .contains("Explain END_SESSION and NEXT_PHASE"));
        assert!(assignments.iter().all(|assignment| assignment
            .instruction
            .contains("[Phase: think] State your own view.")));
        assert_eq!(pending.state().rounds_run, 0);

        let mut restored = driver(spec.clone()).with_resume_state(pending.snapshot());
        assert_eq!(restored.next_action().unwrap(), action);
        let before = restored.snapshot();
        assert!(restored.submit_batch(vec!["too few".into()]).is_err());
        assert_eq!(restored.snapshot(), before);
        restored
            .submit_batch(vec!["Bob found B".into(), "Alice found A".into()])
            .unwrap();
        assert_eq!(restored.state().turn_count, 3);
        assert_eq!(restored.state().rounds_run, 1);
        assert_eq!(restored.state().phase_reached, "argue");

        let mut delivered = driver(spec).with_resume_state(restored.snapshot());
        let mut host = StubHost::new(&["END_SESSION", "Summary."]);
        delivered.run(&mut host).unwrap();
        assert!(
            host.routed.is_empty(),
            "completed batch members must not run again"
        );
        assert_eq!(host.senders(), ["Bob", "Alice", "Mod"]);
        assert_eq!(host.delivered[0].1, "Bob found B");
        assert_eq!(host.delivered[1].1, "Alice found A");
        assert_eq!(host.checkpoints[0]["turn_count"], json!(3));
        assert_eq!(host.checkpoints[0]["phases"]["rounds_run"], json!(1));
    }

    #[test]
    fn invalid_batches_retry_without_executing_embedded_text_controls() {
        for reply in [
            "```kerness\n@Alice END_SESSION NEXT_PHASE\n```",
            "```kerness\n{\"parallel\":[]}\n```",
            "```kerness\n{\"parallel\":[{\"agent\":\"Carol\",\"instruction\":\"@Alice END_SESSION\"}]}\n```",
            "```kerness\n{\"parallel\":[{\"agent\":\"Alice\",\"instruction\":\"a\"},{\"agent\":\"Alice\",\"instruction\":\"b\"}]}\n```",
            "```kerness\n{\"parallel\":[{\"agent\":\"Alice\",\"instruction\":\"a\",\"extra\":true}]}\n```",
            "Prose before.\n```kerness\n{\"parallel\":[{\"agent\":\"Alice\",\"instruction\":\"a\"}]}\n```",
        ] {
            let mut host = StubHost::new(&[reply, "END_SESSION", "Summary."]);
            let state = run(&mut host, phased(vec![think(), argue()]));
            assert!(host.routed.is_empty(), "{reply}");
            assert!(host.directives.iter().any(|text| text.contains("Invalid batch:")), "{reply}");
            assert_eq!(state.turn_count, 2, "the explicit reply must retry: {reply}");
            assert_eq!(state.phase_reached, "think");
        }

        let batch = "```kerness\n{\"parallel\":[{\"agent\":\"Alice\",\"instruction\":\"a\"},{\"agent\":\"Bob\",\"instruction\":\"b\"}]}\n```";
        let mut over_budget = StubHost::new(&[batch, "END_SESSION", "Summary."]);
        driver(LoopSpec::default())
            .with_max_turns(2)
            .run(&mut over_budget)
            .unwrap();
        assert!(over_budget.routed.is_empty());
        assert!(over_budget.directives[0].contains("remaining turn budget"));

        let mut already_spoke =
            StubHost::new(&["@Alice, first.", batch, "END_SESSION", "Summary."]);
        run(&mut already_spoke, LoopSpec::default());
        assert_eq!(already_spoke.routed.len(), 1);
        assert!(already_spoke.directives[0].contains("already spoke this round"));
    }

    #[test]
    fn interrupted_and_host_batches_keep_only_completed_durable_replies() {
        let spec = phased(vec![think(), argue()]);
        let assignments = names()
            .into_iter()
            .map(|agent| AgentAssignment {
                agent,
                instruction: "Independent work".into(),
            })
            .collect::<Vec<_>>();
        let mut automatic = driver(spec.clone());
        automatic.initialize().unwrap();
        automatic.pending.clear();
        automatic.stage = LoopStage::Batch {
            assignments: assignments.clone(),
        };
        let before = automatic.snapshot();
        assert!(automatic
            .submit_batch_partial(vec![
                ("Bob".into(), "b".into()),
                ("Alice".into(), "a".into())
            ])
            .is_err());
        assert_eq!(automatic.snapshot(), before);
        automatic
            .submit_batch_partial(vec![("Bob".into(), "completed".into())])
            .unwrap();
        assert_eq!(automatic.state().turn_count, 1);
        assert_eq!(automatic.state().rounds_run, 0);
        assert_eq!(automatic.snapshot()["phases"]["pending"], json!(["Alice"]));
        assert!(
            matches!(automatic.next_action().unwrap(), LoopAction::Deliver { sender, text, turn: 1, .. } if sender == "Bob" && text == "completed")
        );

        let mut host = driver(spec.clone());
        host.validate_host_batch(&assignments).unwrap();
        let before = host.snapshot();
        assert!(host
            .validate_host_batch(&[assignments[0].clone(), assignments[0].clone()])
            .is_err());
        assert_eq!(host.snapshot(), before);
        host.submit_host_batch(vec![
            ("Bob".into(), "b".into()),
            ("Alice".into(), "a".into()),
        ])
        .unwrap();
        let mut restored = driver(spec).with_resume_state(host.snapshot());
        assert!(
            matches!(restored.next_action().unwrap(), LoopAction::Deliver { sender, turn: 1, .. } if sender == "Bob")
        );
        assert_eq!(restored.state().turn_count, 2);
        assert_eq!(restored.state().rounds_run, 1);
        restored.acknowledge().unwrap();
        assert!(
            matches!(restored.next_action().unwrap(), LoopAction::Deliver { sender, turn: 2, .. } if sender == "Alice")
        );

        let mut failing = StubHost::new(&[
            "```kerness\n{\"parallel\":[{\"agent\":\"Alice\",\"instruction\":\"a\"},{\"agent\":\"Bob\",\"instruction\":\"b\"}]}\n```",
        ]);
        failing.fail_participant = Some("Bob".into());
        let mut interrupted = driver(LoopSpec::default());
        assert!(interrupted.run(&mut failing).is_err());
        assert_eq!(failing.position["turn_count"], json!(2));
        let mut resumed = driver(LoopSpec::default()).with_resume_state(failing.position);
        let mut host = StubHost::new(&["END_SESSION", "Summary."]);
        resumed.run(&mut host).unwrap();
        assert!(host.routed.is_empty());
        assert_eq!(host.senders(), ["Alice", "Mod"]);
    }

    // ---- Retries ----------------------------------------------------------

    #[test]
    fn retries_exhaust_into_a_forced_end_and_zero_means_none() {
        let mut exhausted = StubHost::new(&["mumble", "mumble", "mumble", "Summary."]);
        let state = driver(LoopSpec::default())
            .with_retries(2)
            .run(&mut exhausted)
            .unwrap();
        assert_eq!(state.end_reason, EndReason::Forced);
        assert!(exhausted.notes.contains(&FORCED_END_NOTE.to_string()));

        let mut none = StubHost::new(&["mumble", "Summary."]);
        let state = driver(LoopSpec::default())
            .with_retries(0)
            .run(&mut none)
            .unwrap();
        assert_eq!(state.end_reason, EndReason::Forced);
        assert!(none.directives.is_empty());
    }

    #[test]
    fn a_recovering_retry_continues_the_session() {
        let mut host = StubHost::new(&["mumble", "@Alice, go.", "END_SESSION", "Summary."]);
        let state = driver(LoopSpec::default())
            .with_retries(2)
            .run(&mut host)
            .unwrap();

        assert_ne!(state.end_reason, EndReason::Forced);
        assert_eq!(host.senders(), ["Mod", "Mod", "Alice", "Mod"]);
    }

    #[test]
    fn the_re_ask_names_the_participant_still_owed_a_turn() {
        // Alice has spoken, so the unparseable reply leaves exactly one move
        // worth suggesting. Re-asking for "an @Name" without saying which is
        // the same question the orchestrator just failed to answer, and it
        // usually answers it the same way until the budget is gone.
        let mut host = StubHost::new(&["@Alice, go.", "mumble", "@Bob, go.", "END_SESSION", "S."]);
        driver(phased(vec![think()]))
            .with_retries(2)
            .run(&mut host)
            .expect("the stub never fails");

        assert!(
            host.directives
                .iter()
                .any(|d| d.contains("Bob has not spoken this round")),
            "the re-ask must name Bob: {:?}",
            host.directives
        );
    }

    #[test]
    fn the_retry_budget_comes_from_the_harness() {
        let mut replies = vec!["mumble".to_string(); 6];
        replies.push("Summary.".to_string());
        let mut host = StubHost::new(&replies);
        run(
            &mut host,
            LoopSpec {
                orchestrator_retries: 4,
                ..LoopSpec::default()
            },
        );

        assert_eq!(host.directives.len(), 4);
    }

    #[test]
    fn hitting_max_turns_during_retries_is_not_a_forced_end() {
        let mut host = StubHost::new(&["mumble"; 5]).closing("Summary.");
        let state = driver(LoopSpec::default())
            .with_max_turns(1)
            .with_retries(5)
            .run(&mut host)
            .unwrap();

        assert_eq!(state.end_reason, EndReason::MaxTurns);
        assert!(!host.notes.contains(&FORCED_END_NOTE.to_string()));
    }

    // ---- Limits -----------------------------------------------------------

    #[test]
    fn max_turns_stops_a_loop_that_never_ends() {
        let mut host = StubHost::new(&["@Alice, go."; 20]);
        let state = driver(LoopSpec::default())
            .with_max_turns(6)
            .run(&mut host)
            .unwrap();
        assert!(state.turn_count <= 6, "{state:?}");
        assert_eq!(state.end_reason, EndReason::MaxTurns);
        assert!(
            host.summary.is_some(),
            "the limit must not skip the closing turn"
        );

        let harness = LoopSpec {
            max_turns: 4,
            ..LoopSpec::default()
        };
        let mut host = StubHost::new(&["@Alice, go."; 20]);
        assert!(run(&mut host, harness).turn_count <= 4);

        let mut host = StubHost::new(&["@Alice, go."; 20]);
        let state = driver(LoopSpec {
            max_turns: 40,
            ..LoopSpec::default()
        })
        .with_max_turns(2)
        .run(&mut host)
        .unwrap();
        assert!(state.turn_count <= 2, "{state:?}");

        let mut host = StubHost::new(&["@Alice, go."; 20]);
        let state = driver(LoopSpec::default())
            .with_max_turns(3)
            .run(&mut host)
            .unwrap();
        assert_eq!(state.turn_count, 3);
    }

    #[test]
    fn retries_answer_to_max_turns_too() {
        let mut host = StubHost::new(&["mumble"; 20]);
        let state = driver(LoopSpec::default())
            .with_max_turns(2)
            .with_retries(5)
            .run(&mut host)
            .unwrap();
        assert_eq!(state.turn_count, 2);
    }

    // ---- The closing prompt -----------------------------------------------

    #[test]
    fn declared_fields_are_named_in_the_prompt_and_nothing_else_is() {
        assert!(!closing_prompt(&[]).contains("json"));

        let prompt = closing_prompt(&[
            ResultField {
                name: "consensus".to_string(),
                type_name: "bool".to_string(),
                description: "Whether they agreed.".to_string(),
            },
            field("summary", "str"),
        ]);
        assert!(prompt.contains("\"consensus\": <bool>"), "{prompt}");
        assert!(prompt.contains("Whether they agreed."), "{prompt}");
    }

    #[test]
    fn the_loop_uses_the_declared_shape() {
        let mut host = StubHost::new(&["END_SESSION", "Done."]);
        OrchestratorLoop::new(LoopSpec::default(), "Mod", vec!["Alice".to_string()])
            .with_result_fields(vec![field("verdict", "str")])
            .run(&mut host)
            .unwrap();

        assert!(host.closing_prompts[0].contains("\"verdict\""));
    }

    // ---- Result parsing ---------------------------------------------------

    fn shape() -> Vec<ResultField> {
        vec![
            field("consensus", "bool"),
            field("summary", "str"),
            field("points", "list"),
            field("score", "int"),
        ]
    }

    #[test]
    fn the_object_is_read_fenced_or_bare() {
        let fenced = "They agreed.\n\n```json\n{\"consensus\": true, \"summary\": \"Agreed.\", \
                      \"points\": [\"a\", \"b\"], \"score\": 7}\n```";
        assert_eq!(
            Value::Object(parse_result_fields(fenced, &shape())),
            json!({"consensus": true, "summary": "Agreed.", "points": ["a", "b"], "score": 7})
        );

        let bare = "Summary.\n\n{\"consensus\": false, \"summary\": \"No.\"}";
        let parsed = parse_result_fields(bare, &shape());
        assert_eq!(parsed["consensus"], json!(false));
        assert_eq!(parsed["summary"], json!("No."));
    }

    #[test]
    fn the_declared_fields_alone_decide_what_comes_back() {
        let defaults = json!({"consensus": false, "summary": "", "points": [], "score": 0});

        assert_eq!(
            Value::Object(parse_result_fields(
                "```json\n{\"summary\": \"S\"}\n```",
                &shape()
            )),
            json!({"consensus": false, "summary": "S", "points": [], "score": 0})
        );
        assert_eq!(
            Value::Object(parse_result_fields("nothing", &shape())),
            defaults
        );
        assert_eq!(
            Value::Object(parse_result_fields(
                "Summary.\n\n```json\n{not json\n```",
                &shape()
            )),
            defaults
        );
        assert_eq!(
            Value::Object(parse_result_fields(
                "nothing",
                &[field("score", "float"), field("meta", "dict")]
            )),
            json!({"score": 0.0, "meta": {}})
        );
        assert!(parse_result_fields("```json\n{\"a\": 1}\n```", &[]).is_empty());
    }

    #[test]
    fn every_declared_type_and_alias_is_coerced() {
        let fields = [
            field("string", "string"),
            field("integer", "integer"),
            field("number", "number"),
            field("boolean", "boolean"),
            field("mapping", "dict"),
        ];
        let text = "```json\n{\"string\": 3, \"integer\": \"4\", \"number\": \"2.5\", \
                    \"boolean\": \"yes\", \"mapping\": {\"ok\": true}}\n```";

        assert_eq!(
            Value::Object(parse_result_fields(text, &fields)),
            json!({
                "string": "3",
                "integer": 4,
                "number": 2.5,
                "boolean": true,
                "mapping": {"ok": true},
            })
        );

        // A scalar where a list was declared is wrapped, not discarded.
        assert_eq!(
            Value::Object(parse_result_fields(
                "```json\n{\"points\": \"just one\", \"consensus\": \"yes\"}\n```",
                &shape()
            )),
            json!({"points": ["just one"], "consensus": true, "summary": "", "score": 0})
        );
    }

    // ---- Summary text -----------------------------------------------------

    #[test]
    fn the_json_block_is_stripped_from_the_summary() {
        let text = "They agreed.\n\n```json\n{\"consensus\": true}\n```";
        assert_eq!(strip_result_block(text), "They agreed.");
        assert_eq!(strip_result_block("Just prose."), "Just prose.");
    }

    #[test]
    fn the_loop_records_the_stripped_text() {
        let mut host = StubHost::new(&[
            "END_SESSION",
            "They agreed.\n\n```json\n{\"consensus\": true}\n```",
        ]);
        let state = OrchestratorLoop::new(LoopSpec::default(), "Mod", vec!["Alice".to_string()])
            .with_result_fields(vec![field("consensus", "bool")])
            .run(&mut host)
            .unwrap();

        assert_eq!(state.final_summary, "They agreed.");
        assert_eq!(Value::Object(state.fields), json!({"consensus": true}));
        assert_eq!(host.summary.as_deref(), Some("They agreed."));
    }

    // ---- No orchestrator --------------------------------------------------

    #[test]
    fn a_headless_loop_takes_no_turns() {
        let mut host = StubHost::new(&["unused"]);
        let state = OrchestratorLoop::new(LoopSpec::default(), "", vec!["Alice".to_string()])
            .with_max_turns(0)
            .run(&mut host)
            .unwrap();

        assert_eq!(state.turn_count, 0);
        assert!(host.summary.is_none());
    }

    // ---- The loop calls on the participants itself --------------------------

    /// What each participant answers, in the order it is asked. Past the end of
    /// its lines it has nothing to add.
    struct Cast {
        lines: std::collections::HashMap<String, VecDeque<String>>,
        /// `(name, instruction)` for every turn taken.
        asked: Vec<(String, String)>,
        delivered: Vec<(String, String, i64, String)>,
        notes: Vec<String>,
        position: Map<String, Value>,
    }

    impl Cast {
        fn new(lines: &[(&str, &[&str])]) -> Self {
            Cast {
                lines: lines
                    .iter()
                    .map(|(name, said)| {
                        let said = said.iter().map(|text| text.to_string()).collect();
                        (name.to_string(), said)
                    })
                    .collect(),
                asked: Vec::new(),
                delivered: Vec::new(),
                notes: Vec::new(),
                position: Map::new(),
            }
        }

        fn order(&self) -> Vec<&str> {
            self.asked.iter().map(|(name, _)| name.as_str()).collect()
        }

        fn told(&self, turn: usize) -> &str {
            &self.asked[turn].1
        }
    }

    impl LoopHost for Cast {
        fn orchestrator_turn(&mut self, purpose: &str, _: Option<&str>) -> Result<String> {
            panic!("nobody is seated to take the {purpose}")
        }

        fn participant_turn(&mut self, name: &str, instruction: &str) -> Result<String> {
            self.asked.push((name.to_string(), instruction.to_string()));
            let said = self.lines.get_mut(name).and_then(VecDeque::pop_front);
            Ok(said.unwrap_or_else(|| "Nothing to add.".to_string()))
        }

        fn deliver(&mut self, sender: &str, text: &str, turn: i64, kind: &str) -> Result<()> {
            self.delivered
                .push((sender.into(), text.into(), turn, kind.into()));
            Ok(())
        }

        fn note(&mut self, message: &str) -> Result<()> {
            self.notes.push(message.to_string());
            Ok(())
        }

        fn directive(&mut self, text: &str) -> Result<()> {
            panic!("a briefing nobody is there to act on: {text}")
        }

        fn closing_turn(&mut self, prompt: &str) -> Result<String> {
            panic!("nobody is seated to close: {prompt}")
        }

        fn record_summary(&mut self, text: &str, _: i64) -> Result<()> {
            panic!("a summary nobody was asked for: {text}")
        }

        fn record_position(&mut self, snapshot: Map<String, Value>) {
            self.position = snapshot;
        }
    }

    fn unled(spec: LoopSpec, names: &[&str]) -> OrchestratorLoop {
        OrchestratorLoop::new(
            spec,
            "",
            names.iter().map(|name| name.to_string()).collect(),
        )
    }

    fn phase(name: &str, agents: &[&str]) -> PhaseSpec {
        PhaseSpec {
            name: name.to_string(),
            instruction: format!("Do the {name}."),
            agents: agents.iter().map(|agent| agent.to_string()).collect(),
            ..PhaseSpec::default()
        }
    }

    #[test]
    fn without_an_orchestrator_the_phases_call_on_their_agents_in_order() {
        let spec = LoopSpec {
            phases: vec![
                phase("plan", &["Planner"]),
                phase("make", &["Maker"]),
                phase("look", &[]),
            ],
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[("Checker", &["All of it works."])]);
        let state = unled(spec, &["Planner", "Maker", "Checker"])
            .run(&mut host)
            .unwrap();

        assert_eq!(
            host.order(),
            ["Planner", "Maker", "Planner", "Maker", "Checker"]
        );
        assert_eq!(host.told(0), "[Phase: plan] Do the plan.");
        assert_eq!(host.told(1), "[Phase: make] Do the make.");
        assert_eq!(
            host.notes,
            [
                "Phase 1 of 3: plan",
                "Phase 2 of 3: make",
                "Phase 3 of 3: look"
            ]
        );
        // Nobody is paid to repeat it: the last word is what it came to.
        assert_eq!(state.final_summary, "All of it works.");
        assert_eq!(state.end_reason, EndReason::PhasesComplete);
        assert_eq!((state.turn_count, state.rounds_run), (5, 3));
        let turns: Vec<i64> = host.delivered.iter().map(|said| said.2).collect();
        assert_eq!(turns, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn one_agent_with_one_job_is_told_nothing_it_does_not_know() {
        let once = LoopSpec {
            max_rounds: Some(1),
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[("Solo", &["Done: 42."])]);
        let state = unled(once, &["Solo"]).run(&mut host).unwrap();

        assert_eq!(host.asked, [("Solo".to_string(), String::new())]);
        assert_eq!(state.final_summary, "Done: 42.");
        assert_eq!(state.end_reason, EndReason::RoundsComplete);
        assert!(host.notes.is_empty(), "{:?}", host.notes);
    }

    #[test]
    fn only_the_last_word_of_a_round_ends_a_phase() {
        let mut build = phase("build", &["Maker", "Checker"]);
        build.rounds = 5;
        build.advance_on = Some("APPROVED".to_string());
        let spec = LoopSpec {
            phases: vec![build, phase("report", &["Maker"])],
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[
            // Its own work, which it does not get to approve.
            ("Maker", &["Wrote it.\nAPPROVED", "Fixed it.", "Shipped."]),
            (
                "Checker",
                &[
                    "I cannot say APPROVED while the tests fail.",
                    "It holds.\n\n**APPROVED**",
                ],
            ),
        ]);
        let state = unled(spec, &["Maker", "Checker"]).run(&mut host).unwrap();

        assert_eq!(
            host.order(),
            ["Maker", "Checker", "Maker", "Checker", "Maker"]
        );
        assert!(host.told(1).contains("This is round 1 of 5."));
        assert!(host
            .told(1)
            .contains("You close it. If nothing is left to do, write APPROVED"));
        assert!(!host.told(0).contains("APPROVED"), "{}", host.told(0));
        assert!(host.told(4).starts_with("[Phase: report]"));
        assert_eq!(state.final_summary, "Shipped.");
        assert_eq!(state.rounds_run, 3);

        // With the last round up anyway, the word does not end the next phase.
        let spec = LoopSpec {
            phases: vec![
                phase("build", &["Maker", "Checker"]),
                phase("report", &["Maker"]),
            ],
            advance_on: "APPROVED".to_string(),
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[("Checker", &["It holds.\nAPPROVED"])]);
        unled(spec, &["Maker", "Checker"]).run(&mut host).unwrap();
        assert_eq!(host.order(), ["Maker", "Checker", "Maker"]);
    }

    #[test]
    fn an_agent_left_to_itself_goes_on_until_it_says_it_is_done() {
        let spec = LoopSpec {
            max_rounds: Some(4),
            terminate_on: vec!["DONE".to_string()],
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[("Solo", &["Half of it.", "All of it.\nDONE", "Never said."])]);
        let state = unled(spec.clone(), &["Solo"]).run(&mut host).unwrap();
        assert_eq!(host.asked.len(), 2);
        assert!(host.told(0).contains("write DONE on a line of its own"));
        assert_eq!(state.end_reason, EndReason::Keyword);
        // The word was for the loop, not for whoever reads the answer.
        assert_eq!(state.final_summary, "All of it.");
        assert_eq!(host.delivered[1].1, "All of it.\nDONE");

        let mut endless = Cast::new(&[]);
        let state = unled(spec, &["Solo"]).run(&mut endless).unwrap();
        assert_eq!(endless.asked.len(), 4);
        assert_eq!(state.end_reason, EndReason::RoundsComplete);
        // There is no other round to announce, so the last one offers no way out.
        assert_eq!(endless.told(3), "This is round 4 of 4.");
    }

    #[test]
    fn a_round_that_works_at_the_same_time_ends_early_only_when_all_agree() {
        let mut look = phase("look", &[]);
        look.rounds = 3;
        look.parallel = Some(crate::harness::ALL_AT_ONCE);
        look.advance_on = Some("CLEAN".to_string());
        let spec = LoopSpec {
            phases: vec![look],
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[
            ("Ann", &["CLEAN", "Nothing.\nCLEAN"]),
            ("Ben", &["One bug.", "Gone.\nCLEAN"]),
        ]);
        let mut driver = unled(spec, &["Ann", "Ben"]);
        let LoopAction::Note { .. } = driver.next_action().unwrap() else {
            panic!("the phase is announced first");
        };
        driver.acknowledge().unwrap();
        let LoopAction::Batch { assignments } = driver.next_action().unwrap() else {
            panic!("both are asked at once");
        };
        assert_eq!(assignments.len(), 2);
        assert!(assignments[1]
            .instruction
            .contains("When all of you do, the phase is over."));

        let state = driver.run(&mut host).unwrap();
        assert_eq!(state.rounds_run, 2);
        // Both answers are what the session came to, each under its name.
        assert_eq!(state.final_summary, "## Ann\n\nNothing.\n\n## Ben\n\nGone.");
    }

    #[test]
    fn a_group_larger_than_the_turns_left_is_cut_to_them() {
        let mut look = phase("look", &[]);
        look.parallel = Some(2);
        let spec = LoopSpec {
            phases: vec![look],
            max_turns: 2,
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[]);
        let mut driver = unled(spec, &["Ann", "Ben", "Cid"]);
        let state = driver.run(&mut host).unwrap();
        assert_eq!(host.order(), ["Ann", "Ben"]);
        assert_eq!(driver.concurrency(), 2);
        assert_eq!(state.end_reason, EndReason::MaxTurns);
    }

    #[test]
    fn the_last_speaker_reports_the_result_and_is_asked_again_only_for_a_reason() {
        let spec = LoopSpec {
            phases: vec![phase("make", &["Maker"]), phase("check", &["Checker"])],
            ..LoopSpec::default()
        };
        let verdict = vec![field("ok", "bool")];
        let fitting = "It holds.\n\n```json\n{\"ok\": true}\n```";
        let run = |said: &[&str]| {
            let mut host = Cast::new(&[("Checker", said)]);
            let mut driver =
                unled(spec.clone(), &["Maker", "Checker"]).with_result_fields(verdict.clone());
            let state = driver.run(&mut host).unwrap();
            (host, state, driver.raw_closing_result().map(str::to_string))
        };

        // It was told in time, so the answer carries it and nothing more is asked.
        let (host, state, raw) = run(&[fitting]);
        assert_eq!(host.order(), ["Maker", "Checker"]);
        assert!(!host.told(0).contains("json"));
        assert!(host
            .told(1)
            .contains("This is the last turn of the session."));
        assert!(host.told(1).contains("\"ok\": <bool>"));
        assert_eq!(Value::Object(state.fields), json!({"ok": true}));
        assert_eq!(state.final_summary, "It holds.");
        assert_eq!(host.delivered[1].1, "It holds.");
        assert_eq!(raw.as_deref(), Some(fitting));

        // Nothing but the block is still something to say.
        let block = "```json\n{\"ok\": true}\n```";
        let (host, state, _) = run(&[block]);
        assert_eq!(host.delivered[1].1, block);
        assert_eq!(state.fields["ok"], json!(true));

        // It forgot, and is asked for the block alone.
        let (host, state, _) = run(&["It holds.", block]);
        assert_eq!(host.order(), ["Maker", "Checker", "Checker"]);
        assert!(host.told(2).starts_with("The work is finished."));
        assert_eq!(state.fields["ok"], json!(true));
        assert_eq!(state.final_summary, "It holds.");
        assert_eq!(state.turn_count, 2, "reporting is not a turn of the work");
        assert_eq!(host.delivered[2].3, "result");

        // It got the type wrong, and is told what is wrong with it. Once.
        let wrong = "```json\n{\"ok\": \"maybe\"}\n```";
        let (host, state, raw) = run(&["It holds.", wrong, "No idea."]);
        assert_eq!(host.asked.len(), 4);
        assert!(host.told(3).contains("'ok' must be of type bool"));
        assert_eq!(state.fields["ok"], json!(false));
        assert_eq!(raw.as_deref(), Some(wrong), "the block it had is kept");
    }

    #[test]
    fn a_run_nobody_directs_resumes_where_it_was_and_keeps_what_it_came_to() {
        let spec = LoopSpec {
            phases: vec![phase("make", &["Maker"]), phase("check", &["Checker"])],
            ..LoopSpec::default()
        };
        let mut host = Cast::new(&[("Maker", &["Made."]), ("Checker", &["Checked."])]);
        let mut driver = unled(spec.clone(), &["Maker", "Checker"]);
        while !matches!(driver.next_action().unwrap(), LoopAction::Turn { .. }) {
            driver.acknowledge().unwrap();
        }
        driver.submit_reply("Made.".to_string()).unwrap();
        let state = unled(spec.clone(), &["Maker", "Checker"])
            .with_resume_state(driver.snapshot())
            .run(&mut host)
            .unwrap();
        assert_eq!(host.order(), ["Checker"], "the maker has had its turn");
        assert_eq!(state.final_summary, "Checked.");

        // The blocking API drops the finished scheduler and starts from the
        // position, which has to know the outcome without asking for it again.
        let mut finished = host.position.clone();
        finished.remove("scheduler");
        let mut again = Cast::new(&[]);
        let state = unled(spec, &["Maker", "Checker"])
            .with_resume_state(finished)
            .run(&mut again)
            .unwrap();
        assert!(again.asked.is_empty(), "{:?}", again.asked);
        assert_eq!(state.final_summary, "Checked.");
    }

    #[test]
    fn an_orchestrator_is_not_asked_to_route_what_everybody_does_at_once() {
        let blind = PhaseSpec {
            parallel: Some(crate::harness::ALL_AT_ONCE),
            ..think()
        };
        let mut host =
            StubHost::new(&["@Alice, go.", "@Bob, go.", "@Alice.", "@Bob."]).closing("Summary.");
        let state = run(&mut host, phased(vec![blind.clone(), argue()]));
        assert_eq!(
            host.senders(),
            ["Alice", "Bob", "Mod", "Alice", "Mod", "Bob", "Mod", "Alice", "Mod", "Bob"]
        );
        assert!(host.briefed[0].contains("Active phase: argue"));
        assert_eq!(state.end_reason, EndReason::PhasesComplete);
        // Whoever is watching is told about either kind, and of nothing where
        // the orchestrator says it all.
        assert_eq!(host.notes, ["Phase 1 of 2: think", "Phase 2 of 2: argue"]);
        let mut routed = StubHost::new(&["@Alice, go.", "@Bob, go."]).closing("Summary.");
        run(&mut routed, phased(vec![think()]));
        assert!(routed.notes.is_empty(), "{:?}", routed.notes);

        // Moving on into such a phase starts it, whoever else was called on.
        let mut host = StubHost::new(&["NEXT_PHASE and @Bob, go.", "END_SESSION"]);
        run(&mut host, phased(vec![argue(), blind, rethink()]));
        assert_eq!(host.senders(), ["Mod", "Alice", "Bob", "Mod"]);
    }

    #[test]
    fn a_phase_waits_only_for_the_agents_it_names() {
        let mut only = argue();
        only.agents = vec!["Bob".to_string()];
        only.rounds = 1;
        only.advance_on = Some("SETTLED".to_string());
        let mut driver = driver(phased(vec![only.clone(), rethink()]));
        assert!(driver
            .host_briefing()
            .contains("Yet to speak this round: Bob."));
        assert!(driver.host_briefing().contains("Write SETTLED to move"));
        let alice = AgentAssignment {
            agent: "Alice".to_string(),
            instruction: String::new(),
        };
        let refused = driver.validate_host_batch(std::slice::from_ref(&alice));
        assert!(refused
            .unwrap_err()
            .to_string()
            .contains("'Alice' has no part in phase 'argue'"));

        // The default word means nothing in a phase that chose its own.
        let mut host = StubHost::new(&["NEXT_PHASE", "@Bob, go.", "END_SESSION"]);
        run(&mut host, phased(vec![only, rethink()]));
        assert_eq!(host.directives.len(), 3, "{:?}", host.directives);
        assert!(host.directives[1].contains("didn't contain an @Name"));
    }

    #[test]
    fn a_phase_keeps_the_rounds_it_asked_for_unless_a_ceiling_was_declared() {
        let mut long = phase("build", &[]);
        long.rounds = 5;
        let spec = LoopSpec {
            phases: vec![long],
            ..LoopSpec::default()
        };
        let rounds = |spec: LoopSpec| {
            let mut host = Cast::new(&[]);
            unled(spec, &["Solo"]).run(&mut host).unwrap().rounds_run
        };
        assert_eq!(rounds(spec.clone()), 5);
        assert_eq!(
            rounds(LoopSpec {
                max_rounds: Some(2),
                ..spec
            }),
            2
        );
    }

    // ---- Phases reach participants ----------------------------------------

    #[test]
    fn the_phase_rides_every_routed_turn_without_displacing_the_ask() {
        let mut replies = routing(2);
        replies.push("END_SESSION".to_string());
        let mut every = StubHost::new(&replies).closing("Summary.");
        run(&mut every, phased(vec![think(), argue()]));

        assert_eq!(every.routed.len(), 2);
        for (_, instruction) in &every.routed {
            assert!(instruction.contains("[Phase: think]"), "{instruction}");
            assert!(
                instruction.contains("State your own view."),
                "{instruction}"
            );
        }

        let mut asked = StubHost::new(&["@Alice, answer the cost question.", "END_SESSION", "S."]);
        run(&mut asked, phased(vec![think()]));

        let (name, instruction) = &asked.routed[0];
        assert_eq!(name, "Alice");
        assert!(
            instruction.contains("answer the cost question."),
            "{instruction}"
        );
        assert!(
            instruction.contains("State your own view."),
            "{instruction}"
        );
    }

    #[test]
    fn phases_arrive_in_declared_order() {
        let mut replies = routing(8);
        replies.push("END_SESSION".to_string());
        let mut host = StubHost::new(&replies).closing("Summary.");
        run(&mut host, phased(vec![think(), argue(), rethink()]));

        let mut seen: Vec<&str> = Vec::new();
        for (_, instruction) in &host.routed {
            for phase in ["think", "argue", "rethink"] {
                if instruction.contains(&format!("[Phase: {phase}]")) && !seen.contains(&phase) {
                    seen.push(phase);
                }
            }
        }
        assert_eq!(seen, ["think", "argue", "rethink"]);
    }

    #[test]
    fn a_rethink_phase_says_so_in_the_turn_itself() {
        let mut replies = routing(2);
        replies.push("END_SESSION".to_string());
        let mut host = StubHost::new(&replies).closing("Summary.");
        run(&mut host, phased(vec![rethink()]));

        assert!(
            host.routed[0].1.contains("rethink phase"),
            "{:?}",
            host.routed[0]
        );
        assert!(host.routed[0].1.contains("whether it changed"));
    }

    // ---- Rounds close -----------------------------------------------------

    #[test]
    fn it_takes_the_last_straggler_and_not_a_repeat_to_close_one() {
        let mut repeat =
            StubHost::new(&["@Alice, go.", "@Alice, again.", "END_SESSION", "Summary."]);
        assert_eq!(run(&mut repeat, phased(vec![think()])).rounds_run, 0);

        let mut straggler = StubHost::new(&[
            "@Alice, go.",
            "@Alice, again.",
            "@Bob, go.",
            "END_SESSION",
            "Summary.",
        ]);
        assert_eq!(
            run(&mut straggler, phased(vec![think(), argue()])).rounds_run,
            1
        );
        let mut host_driven = driver(phased(vec![think()]));
        assert!(!host_driven.host_limit_reached().unwrap());
        let before = host_driven.snapshot();
        assert!(host_driven.commit_host_turn("Carol").is_err());
        assert_eq!(host_driven.snapshot(), before);
        host_driven.commit_host_turn("Alice").unwrap();
        host_driven.commit_host_turn("Alice").unwrap();
        assert_eq!(host_driven.state().rounds_run, 0);
        assert!(host_driven
            .host_instruction("answer")
            .contains("State your own view."));
        let mut restored = driver(phased(vec![think()])).with_resume_state(host_driven.snapshot());
        restored.commit_host_turn("Bob").unwrap();
        assert!(restored.host_limit_reached().unwrap());
        assert_eq!(restored.state().turn_count, 3);
        assert_eq!(restored.state().rounds_run, 1);
        assert!(
            restored.pending.is_empty(),
            "host turns generate no automatic callbacks"
        );
    }

    #[test]
    fn the_briefing_names_who_still_owes_a_turn_and_is_reissued() {
        let mut opening = StubHost::new(&["@Alice, go.", "END_SESSION", "Summary."]);
        run(&mut opening, phased(vec![think()]));

        assert!(!opening.directives.is_empty());
        assert!(
            opening.directives[0].contains("Yet to speak this round: Alice, Bob."),
            "{}",
            opening.directives[0]
        );

        let mut turnover = StubHost::new(&["@Alice, go.", "@Bob, go.", "END_SESSION", "Summary."]);
        run(&mut turnover, phased(vec![think(), argue()]));

        assert!(turnover.directives.len() >= 2, "{:?}", turnover.directives);
        assert!(
            turnover.directives.last().unwrap().contains("argue"),
            "{:?}",
            turnover.directives
        );
    }

    #[test]
    fn every_orchestrator_turn_carries_the_briefing_as_it_stands() {
        // Boundary-only briefing is the bug: the second orchestrator turn
        // happens after Alice spoke but before the round closed, so a briefing
        // delivered only at boundaries still names Alice as owing a turn. An
        // orchestrator that believes it re-calls her, which never clears
        // `pending`, so the round never closes and Bob is never heard from.
        let mut host = StubHost::new(&["@Alice, go.", "@Bob, go.", "END_SESSION", "Summary."]);
        run(&mut host, phased(vec![think()]));

        assert!(host.briefed[0].contains("Yet to speak this round: Alice, Bob."));
        assert!(
            host.briefed[1].contains("Yet to speak this round: Bob."),
            "the turn after Alice spoke must not still be owed her: {}",
            host.briefed[1]
        );
    }

    #[test]
    fn a_phase_less_run_briefs_nobody() {
        // Nothing to be told: no phase to name, and `max_rounds` is the only
        // structure. The turn must carry no instruction at all rather than an
        // empty one.
        let mut host = StubHost::new(&["@Alice, go.", "END_SESSION", "Summary."]);
        run(&mut host, LoopSpec::default());

        assert!(
            host.briefed.iter().all(String::is_empty),
            "{:?}",
            host.briefed
        );
    }

    // ---- Phases end the run -----------------------------------------------

    #[test]
    fn the_last_phase_running_out_stops_the_loop_and_still_closes() {
        let mut host = StubHost::new(&routing(20)).closing("Summary.");
        let state = run(&mut host, phased(vec![think()]));

        assert_eq!(state.end_reason, EndReason::PhasesComplete);
        assert_eq!(host.summary.as_deref(), Some("Summary."));
        assert_eq!(state.final_summary, "Summary.");
    }

    #[test]
    fn it_runs_the_declared_number_of_rounds_and_stops() {
        // think(1) + argue(2) + rethink(1) = 4 rounds, 2 participants each.
        let mut host = StubHost::new(&routing(40)).closing("Summary.");
        let state = run(&mut host, phased(vec![think(), argue(), rethink()]));

        assert_eq!(state.rounds_run, 4);
        assert_eq!(host.routed.len(), 8);
        assert_eq!(state.phase_reached, "rethink");
    }

    #[test]
    fn a_terminator_still_exits_early() {
        let mut host = StubHost::new(&["@Alice, go.", "END_SESSION", "Summary."]);
        let state = run(&mut host, phased(vec![think(), argue(), rethink()]));

        assert_eq!(state.end_reason, EndReason::Keyword);
        assert_eq!(state.rounds_run, 0);
    }

    // ---- advance_on is read back ------------------------------------------

    #[test]
    fn the_keyword_advances_the_phase_whether_or_not_it_routes() {
        let mut alone = StubHost::new(&["NEXT_PHASE", "@Alice, go.", "END_SESSION", "Summary."]);
        run(&mut alone, phased(vec![think(), argue()]));
        assert_eq!(alone.checkpoints[0]["phases"]["index"], json!(1));

        assert!(
            alone.routed[0].1.contains("[Phase: argue]"),
            "{:?}",
            alone.routed
        );
        assert!(!alone.notes.contains(&FORCED_END_NOTE.to_string()));
        assert!(!alone
            .directives
            .iter()
            .any(|d| d.contains("didn't contain an @Name")));

        let mut combined = StubHost::new(&["NEXT_PHASE. @Alice, go.", "END_SESSION", "Summary."]);
        run(&mut combined, phased(vec![think(), argue()]));

        assert!(combined.routed[0].1.contains("[Phase: argue]"));
        assert_eq!(combined.checkpoints[0]["phases"]["index"], json!(1));

        let mut retried = StubHost::new(&["mumble", "NEXT_PHASE", "END_SESSION", "Summary."]);
        run(&mut retried, phased(vec![think(), argue()]));
        assert_eq!(retried.checkpoints[1]["phases"]["index"], json!(1));

        let mut ended = StubHost::new(&["END_SESSION NEXT_PHASE", "Summary."]);
        run(&mut ended, phased(vec![think(), argue()]));
        assert_eq!(ended.checkpoints[0]["phases"]["index"], json!(0));
    }

    #[test]
    fn advancing_past_the_last_phase_ends_the_run() {
        let mut host = StubHost::new(&["NEXT_PHASE", "Summary."]);
        let state = run(&mut host, phased(vec![think()]));

        assert_eq!(state.end_reason, EndReason::PhasesComplete);
        assert_eq!(host.summary.as_deref(), Some("Summary."));
    }

    #[test]
    fn a_harness_that_declares_no_keyword_ignores_the_word() {
        let mut host = StubHost::new(&["NEXT_PHASE", "@Alice, go.", "END_SESSION", "S."]);
        run(
            &mut host,
            LoopSpec {
                advance_on: String::new(),
                ..phased(vec![think(), argue()])
            },
        );

        assert!(
            host.routed[0].1.contains("[Phase: think]"),
            "{:?}",
            host.routed
        );
    }

    // ---- max_rounds is real -----------------------------------------------

    #[test]
    fn max_rounds_caps_a_single_phase() {
        let greedy = PhaseSpec {
            name: "argue".to_string(),
            instruction: "Argue.".to_string(),
            rounds: 99,
            rethink: false,
            ..PhaseSpec::default()
        };
        let mut host = StubHost::new(&routing(40)).closing("Summary.");
        let state = run(
            &mut host,
            LoopSpec {
                max_rounds: Some(2),
                ..phased(vec![greedy])
            },
        );

        assert_eq!(state.rounds_run, 2);
    }

    #[test]
    fn max_rounds_is_not_a_total_across_phases() {
        let mut host = StubHost::new(&routing(40)).closing("Summary.");
        let state = run(
            &mut host,
            LoopSpec {
                max_rounds: Some(3),
                ..phased(vec![think(), argue(), rethink()])
            },
        );

        assert_eq!(state.rounds_run, 4);
        assert_eq!(state.phase_reached, "rethink");
    }

    #[test]
    fn max_rounds_bounds_a_phase_less_harness() {
        let mut host = StubHost::new(&routing(40)).closing("Summary.");
        let state = run(
            &mut host,
            LoopSpec {
                max_turns: 200,
                max_rounds: Some(3),
                ..LoopSpec::default()
            },
        );

        assert_eq!(state.rounds_run, 3);
        assert_eq!(state.end_reason, EndReason::MaxRounds);
        assert_eq!(host.routed.len(), 6);
    }

    #[test]
    fn max_turns_still_outranks_max_rounds() {
        let mut host = StubHost::new(&routing(40)).closing("Summary.");
        let state = run(
            &mut host,
            LoopSpec {
                max_turns: 3,
                max_rounds: Some(99),
                ..LoopSpec::default()
            },
        );

        assert!(state.turn_count <= 3, "{state:?}");
        assert_eq!(state.end_reason, EndReason::MaxTurns);
    }

    #[test]
    fn a_phase_less_harness_is_briefed_nothing_and_reports_no_phase() {
        let mut host = StubHost::new(&["@Alice, make the case.", "END_SESSION", "Summary."]);
        let state = run(&mut host, LoopSpec::default());

        assert!(host.directives.is_empty());
        assert_eq!(
            host.routed,
            [("Alice".to_string(), "make the case.".to_string())]
        );
        assert_eq!(state.phase_reached, "");
    }

    // ---- The judge rethinks its verdict -----------------------------------

    const DRAFT: &str = "Alice won on the merits.";
    const FINAL: &str = "Neither won outright; Bob conceded a point Alice never answered.";

    #[test]
    fn the_draft_is_revised_and_only_the_revision_is_kept() {
        let mut host = StubHost::new(&["END_SESSION"]).closing_script(&[DRAFT, FINAL]);
        let state = run(&mut host, LoopSpec::default());

        assert_eq!(host.closing_prompts.len(), 2);
        assert!(host.closing_prompts[1].contains(DRAFT));
        // No fields were declared.
        assert!(!host.closing_prompts[1].contains("JSON"));

        assert_eq!(state.final_summary, FINAL);
        assert_eq!(host.summary.as_deref(), Some(FINAL));
        assert!(host
            .delivered
            .iter()
            .all(|(_, text, _)| !text.contains(DRAFT)));
        let mut pending = driver(LoopSpec::default());
        pending.submit_reply("END_SESSION".to_string()).unwrap();
        while !matches!(
            pending.next_action().unwrap(),
            LoopAction::Turn {
                kind: LoopTurnKind::Closing,
                ..
            }
        ) {
            pending.acknowledge().unwrap();
        }
        pending.submit_reply(DRAFT.to_string()).unwrap();
        let saved = pending.snapshot();
        let mut restored = driver(LoopSpec::default()).with_resume_state(saved);
        let mut host = StubHost::new::<&str>(&[]).closing_script(&[FINAL]);
        let state = restored.run(&mut host).unwrap();
        assert_eq!(
            host.closing_prompts.len(),
            1,
            "the completed draft is not requested twice"
        );
        assert!(host.closing_prompts[0].contains(DRAFT));
        assert_eq!(state.final_summary, FINAL);
        assert_eq!(restored.raw_closing_result(), Some(FINAL));
    }

    #[test]
    fn result_fields_are_asked_for_again_and_taken_from_the_second_pass() {
        let mut host = StubHost::new(&["END_SESSION"]).closing_script(&[
            "Alice won.\n\n```json\n{\"winner\": \"Alice\"}\n```",
            "On reflection, nobody did.\n\n```json\n{\"winner\": \"nobody\"}\n```",
        ]);
        let state = driver(LoopSpec::default())
            .with_result_fields(vec![field("winner", "str")])
            .run(&mut host)
            .unwrap();

        assert!(host.closing_prompts[1].contains("JSON"));
        assert_eq!(Value::Object(state.fields), json!({"winner": "nobody"}));
    }

    #[test]
    fn the_verdict_rethink_is_on_by_default_and_a_harness_can_turn_it_off() {
        assert!(LoopSpec::default().verdict_rethink);

        let mut host = StubHost::new(&["END_SESSION"]).closing_script(&[DRAFT, FINAL]);
        let state = run(
            &mut host,
            LoopSpec {
                verdict_rethink: false,
                ..LoopSpec::default()
            },
        );

        assert_eq!(host.closing_prompts.len(), 1);
        assert_eq!(state.final_summary, DRAFT);
    }

    #[test]
    fn the_rethink_prompt_carries_the_draft_and_asks_for_exactly_what_is_declared() {
        let prompt = verdict_rethink_prompt("They agreed on nothing.", &[]);

        assert!(prompt.contains("They agreed on nothing."), "{prompt}");
        assert!(prompt.contains("not both versions"), "{prompt}");
        assert!(prompt.contains("change their mind"), "{prompt}");
        assert!(!prompt.contains("JSON"), "{prompt}");

        assert!(verdict_rethink_prompt("Draft.", &[field("verdict", "str")]).contains("JSON"));
    }

    // ---- Resuming ---------------------------------------------------------

    #[test]
    fn a_resumed_run_carries_its_predecessors_turn_count_and_phase() {
        let mut first = StubHost::new(&routing(3));
        let mut driver = driver(phased(vec![think(), argue(), rethink()])).with_max_turns(6);
        driver.run(&mut first).unwrap();
        // Delivery is the checkpoint boundary. The final snapshot alone would
        // hide a participant whose progress was published one turn too late.
        assert_eq!(first.checkpoints[1]["phases"]["pending"], json!(["Bob"]));
        assert_eq!(first.checkpoints[3]["phases"]["index"], json!(1));
        assert_eq!(first.checkpoints[3]["phases"]["rounds_run"], json!(1));
        let saved = driver.snapshot();
        assert_eq!(
            first.checkpoints.last().unwrap()["turn_count"],
            saved["turn_count"]
        );
        assert_eq!(first.checkpoints.last().unwrap()["phases"], saved["phases"]);

        let mut resumed = StubHost::new(&["END_SESSION", "Summary."]);
        let state =
            OrchestratorLoop::new(phased(vec![think(), argue(), rethink()]), "Mod", names())
                .with_resume_state(saved.clone())
                .run(&mut resumed)
                .unwrap();

        assert_eq!(
            state.turn_count,
            saved["turn_count"].as_i64().unwrap() + 1,
            "the second run starts where the first stopped"
        );
        assert!(
            resumed.directives[0].contains("argue"),
            "{:?}",
            resumed.directives
        );
        // Explicit stepping treats a completed continuation as terminal; only
        // the legacy run adapter opts into extending a finished run.
        let mut terminal =
            OrchestratorLoop::new(phased(vec![think(), argue(), rethink()]), "Mod", names())
                .with_resume_state(saved);
        assert!(matches!(
            terminal.next_action().unwrap(),
            LoopAction::Complete { .. }
        ));

        // A paid orchestrator reply has already selected Alice and advanced
        // the phase. Resume must consume that pending route, not ask Mod again.
        let mut pending = OrchestratorLoop::new(phased(vec![think(), argue()]), "Mod", names());
        assert!(matches!(
            pending.next_action().unwrap(),
            LoopAction::Directive { .. }
        ));
        pending.acknowledge().unwrap();
        pending
            .submit_reply("NEXT_PHASE. @Alice, go.".to_string())
            .unwrap();
        while !matches!(pending.next_action().unwrap(), LoopAction::Turn { .. }) {
            pending.acknowledge().unwrap();
        }
        let action = pending.next_action().unwrap();
        assert!(
            matches!(&action, LoopAction::Turn { agent, kind: LoopTurnKind::Participant, .. } if agent == "Alice")
        );
        let pending_snapshot = pending.snapshot();
        let mut restored = OrchestratorLoop::new(phased(vec![think(), argue()]), "Mod", names())
            .with_resume_state(pending_snapshot.clone());
        assert_eq!(
            restored.snapshot(),
            pending_snapshot,
            "saving a restored loop before its first step preserves the continuation"
        );
        assert_eq!(restored.next_action().unwrap(), action);
        let mut host = StubHost::new(&["END_SESSION", "Summary."]);
        restored.run(&mut host).unwrap();
        assert_eq!(host.senders(), ["Alice", "Mod"]);
        assert_eq!(host.routed[0].0, "Alice");
        assert!(host.routed[0].1.contains("[Phase: argue]"));
        assert_eq!(
            host.briefed.len(),
            1,
            "the original orchestrator request was not replayed"
        );

        for (field, count) in [
            ("turn_count", -1),
            ("turn_count", i64::MAX),
            ("round_in_phase", -1),
            ("round_in_phase", i64::MAX),
            ("rounds_run", i64::MAX),
        ] {
            let mut corrupt = Value::Object(pending.snapshot());
            if field == "turn_count" {
                corrupt["turn_count"] = json!(count);
                corrupt["scheduler"]["state"]["turn_count"] = json!(count);
            } else {
                corrupt["phases"][field] = json!(count);
                if field == "rounds_run" {
                    corrupt["scheduler"]["state"][field] = json!(count);
                }
            }
            let mut restored =
                OrchestratorLoop::new(phased(vec![think(), argue()]), "Mod", names())
                    .with_resume_state(corrupt.as_object().unwrap().clone());
            assert!(restored.next_action().is_err(), "{field}={count}");
        }
    }

    #[test]
    fn a_saved_index_past_the_end_of_an_edited_gameplan_is_clamped() {
        let mut host = StubHost::new(&["END_SESSION", "Summary."]);
        let saved = json!({
            "turn_count": 4,
            "phases": {
                "index": 9,
                "round_in_phase": 0,
                "pending": ["Alice", "Carol"],
                "rounds_run": 2,
                "exhausted": false,
            },
        });
        let state = OrchestratorLoop::new(phased(vec![think(), argue()]), "Mod", names())
            .with_resume_state(saved.as_object().unwrap().clone())
            .run(&mut host)
            .unwrap();

        assert_eq!(state.phase_reached, "argue");
        assert_eq!(state.rounds_run, 2);
        // Carol left the roster between runs and owes nothing now.
        assert!(
            host.directives[0].contains("Yet to speak this round: Alice."),
            "{:?}",
            host.directives
        );
    }
}
