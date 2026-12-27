//! One agent turn: assemble, call, run tools until the model stops asking.
//!
//! [`AgentRunner`] keeps calling until the model stops requesting tools, so a
//! model that needs two rounds of tool use — read a file, then run a command
//! based on what it found — does it inside a single turn.
//!
//! The loop runs in a private scratch buffer seeded from the shared
//! conversation, and only the final text goes back into the conversation. That
//! isolation is the point: the buffer holds tool exchanges in one provider's
//! message shape, and no other agent should have to read them.
//!
//! Within a turn the buffer only ever grows, and every request opens with the
//! system prompt and tools the turn began with. That is what lets a provider
//! cache the shared part, and what keeps a model's signed reasoning valid when
//! it is replayed.
//!
//! The caller may limit tool rounds. [`MAX_INVALID_CALLS`] and
//! [`MAX_REPEATED_FAILURES`] always apply and end only the current turn.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::agent::Agent;
use crate::compaction::{estimate_message, CHARS_PER_TOKEN};
use crate::error::{Error, Result};
use crate::logging;
use crate::provider::{Provider, ProviderResponse};
use crate::stream;
use crate::tooling::{parse_tool_calls, ToolCall, ToolSpec, INVALID_CALL};
use crate::toolkit::{ToolDispatcher, ToolResult};
use crate::toolschema::{
    calls_in, clear_tool_result, drop_reasoning, is_tool_result, render_assistant_turn,
    render_tool_result, shorten_tool_result, ToolDialect,
};
use crate::utils::fingerprint;

/// Prompt sent after tool results so the model continues with them in view.
pub const FOLLOWUP_PROMPT: &str = "Tool results are available above. Continue.";

/// Sent when the last thing said was the agent's own and nothing new was asked
/// of it. A request has to end with somebody else speaking: current Claude
/// models refuse one that does not, and others go on writing the old message.
pub const CONTINUE_PROMPT: &str = "Continue.";

/// The answer to a call the output limit cut short.
///
/// Such a call can parse and still be wrong — a file body missing its second
/// half is a valid string — so none is run, and the model is told why.
const CUT_OFF: &str = "This was not run: your reply reached the output limit before it was \
complete. Send the call again on its own with shorter arguments, and split anything long \
into several calls.";

/// How many consecutive unparseable tool-call blocks to tolerate before giving
/// up on the turn.
pub const MAX_INVALID_CALLS: u32 = 3;

/// How many times an all-error tool round may repeat the previous round's
/// failures, word for word, before giving up on the turn.
pub const MAX_REPEATED_FAILURES: u32 = 3;

/// How often a call may give the same result before the model is told. It is not
/// stopped: waiting for something to change looks just like this.
const SAME_AGAIN: u32 = 3;

/// Sent with the results of the last round of calls a turn may make. Whatever it
/// says next is taken for its answer.
const LAST_ROUND: &str = "That was the last round of tool calls this turn has. Answer now, with \
what you have.";

/// How many tool results a turn keeps however little room there is. They are
/// what the model is working from.
const KEEP_RESULTS: usize = 3;

/// The characters that each of them keeps at least.
const KEEP_CHARS: usize = 1_000;

/// Why an agent turn stopped. Legacy callers continue to receive its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnReason {
    Completed,
    ToolIterations,
    InvalidCalls,
    RepeatedFailures,
    ProviderFailure,
}

/// What every request of a turn opens with, ahead of the conversation.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Preamble {
    dialect: ToolDialect,
    /// The system message as first sent. Memory an agent writes half-way
    /// through its turn is in the result of the call that wrote it, so holding
    /// the prompt still costs it nothing.
    system: Option<Value>,
    /// The tools offered. These may change: loading a skill can unlock one.
    tools: Vec<String>,
}

/// The owned continuation of one agent turn, including every completed tool
/// result. Providers, handlers, and prompt callbacks are bound by the driver.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTurn {
    scratch: Vec<Value>,
    history_len: usize,
    purpose: String,
    dialect: ToolDialect,
    max_tool_iterations: Option<u32>,
    iterations: u32,
    invalid: u32,
    repeated: u32,
    previous: Option<Vec<ToolResult>>,
    calls: Vec<ToolCall>,
    next_call: usize,
    results: Vec<ToolResult>,
    response_content: String,
    final_text: Option<String>,
    reason: Option<TurnReason>,
    failure: Option<String>,
    recorded: Vec<Value>,
    /// How often each call of this turn worked and gave the result it did, by
    /// the fingerprint of both.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seen: BTreeMap<String, u32>,
    #[serde(default)]
    preamble: Option<Preamble>,
    /// What was said to the agent while calls of its were out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    asides: Vec<String>,
}

impl AgentTurn {
    pub fn new(
        history: &[Value],
        purpose: &str,
        instruction: Option<&str>,
        dialect: ToolDialect,
        max_tool_iterations: Option<u32>,
    ) -> Self {
        let mut scratch = history.to_vec();
        if let Some(instruction) = instruction {
            scratch.push(json!({"role": "user", "content": instruction}));
        } else if scratch
            .last()
            .is_some_and(|message| message["role"] == "assistant")
        {
            scratch.push(json!({"role": "user", "content": CONTINUE_PROMPT}));
        }
        Self {
            scratch,
            history_len: history.len(),
            purpose: purpose.to_string(),
            dialect,
            max_tool_iterations,
            iterations: 0,
            invalid: 0,
            repeated: 0,
            previous: None,
            calls: Vec::new(),
            next_call: 0,
            results: Vec::new(),
            response_content: String::new(),
            final_text: None,
            reason: None,
            failure: None,
            recorded: Vec::new(),
            seen: BTreeMap::new(),
            preamble: None,
            asides: Vec::new(),
        }
    }

    /// Say something to the agent in the middle of its turn.
    ///
    /// It reads *text* in the next request, or in the one after its last open
    /// call has a result: nothing may stand between a call and its result.
    pub fn steer(&mut self, text: impl Into<String>) {
        self.asides.push(text.into());
        if self.pending_call().is_none() {
            self.hear();
        }
    }

    fn hear(&mut self) {
        for text in std::mem::take(&mut self.asides) {
            self.scratch.push(json!({"role": "user", "content": text}));
        }
    }

    /// Every call of this turn that has its result, oldest first.
    pub(crate) fn calls_made(&self) -> Vec<ToolCall> {
        let mut made: Vec<ToolCall> = self.scratch[self.history_len..]
            .iter()
            .flat_map(calls_in)
            .collect();
        // The last of them may still be out.
        let open = self.calls.len() - self.next_call;
        made.truncate(made.len().saturating_sub(open));
        made
    }

    pub fn scratch(&self) -> &[Value] {
        &self.scratch
    }

    pub fn purpose(&self) -> &str {
        &self.purpose
    }

    /// The next unexecuted call. Inspect it before approval or journalling;
    /// only accepting its result advances this cursor.
    pub fn pending_call(&self) -> Option<&ToolCall> {
        if self.is_complete() {
            None
        } else {
            self.calls.get(self.next_call)
        }
    }

    pub fn is_complete(&self) -> bool {
        self.final_text.is_some()
    }

    pub fn text(&self) -> Option<&str> {
        self.final_text.as_deref()
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn reason(&self) -> Option<TurnReason> {
        self.reason
    }

    /// Messages newly appended by this continuation. Draining consumes the
    /// outbox, so a later snapshot cannot emit the same records again.
    pub fn take_recorded(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.recorded)
    }

    /// Replace the shared-history prefix after compaction, keeping the turn's
    /// instruction and complete tool exchanges. No completed tool is replayed.
    pub fn replace_history(&mut self, history: &[Value]) -> Result<()> {
        self.validate()?;
        self.scratch
            .splice(..self.history_len, history.iter().cloned());
        self.history_len = history.len();
        // Reasoning was signed for the history that has just been replaced.
        // With the cache lost as well, there is no reason to hold on to the
        // old system prompt either.
        drop_reasoning(&mut self.scratch[self.history_len..]);
        self.preamble = None;
        Ok(())
    }

    /// Estimated tokens of every message this turn sends after its system
    /// prompt.
    pub(crate) fn size(&self) -> usize {
        self.scratch.iter().map(estimate_message).sum()
    }

    /// Clear the oldest tool results until the turn is down to *limit* estimated
    /// tokens, and return how many results there is less of now.
    ///
    /// The shared conversation can be compacted, but a long piece of work is
    /// one turn, and what fills the window is what its own tools returned. An
    /// old result has usually served its purpose, and the call that fetched it
    /// stays in view, so the model can tell what it has lost and fetch it again.
    ///
    /// The latest results are only shortened, and only where the turn is still
    /// above *most* without the old ones.
    pub(crate) fn relieve(&mut self, limit: usize, most: usize) -> usize {
        let mut size = self.size();
        let results: Vec<usize> = (self.history_len..self.scratch.len())
            .filter(|at| is_tool_result(&mut self.scratch[*at]))
            .collect();
        let (old, latest) = results.split_at(results.len().saturating_sub(KEEP_RESULTS));
        let mut changed = 0;
        for message in old {
            if size <= limit {
                break;
            }
            let message = &mut self.scratch[*message];
            let before = estimate_message(message);
            if clear_tool_result(message) {
                size -= before - estimate_message(message).min(before);
                changed += 1;
            }
        }
        if size > most {
            changed += self.shorten(latest, most);
        }
        if changed > 0 {
            // Reasoning was signed for the results that are gone.
            drop_reasoning(&mut self.scratch[self.history_len..]);
        }
        changed
    }

    /// Bring the turn down to *most* estimated tokens by shortening the tool
    /// *results* in it. What each may keep is the same for all of them, so that
    /// the short ones stay whole.
    fn shorten(&mut self, results: &[usize], most: usize) -> usize {
        let mut sizes: Vec<(usize, usize)> = results
            .iter()
            .map(|at| (estimate_message(&self.scratch[*at]), *at))
            .collect();
        sizes.sort_unstable();
        let taken: usize = sizes.iter().map(|(size, _)| size).sum();
        let mut room = most.saturating_sub(self.size() - taken);
        let mut changed = 0;
        for (index, (size, at)) in sizes.iter().enumerate() {
            let share = room / (sizes.len() - index);
            room -= share.min(*size);
            if *size > share {
                let keep = (share * CHARS_PER_TOKEN).max(KEEP_CHARS);
                changed += usize::from(shorten_tool_result(&mut self.scratch[*at], keep));
            }
        }
        changed
    }

    pub fn snapshot(&self) -> Value {
        serde_json::to_value(self).expect("agent turn contains only JSON-compatible state")
    }

    pub fn from_snapshot(snapshot: &Value) -> Result<Self> {
        let turn: Self = serde_json::from_value(snapshot.clone())
            .map_err(|err| Error::session(format!("Invalid agent turn snapshot: {err}")))?;
        turn.validate()?;
        Ok(turn)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.history_len > self.scratch.len()
            || self.final_text.is_some() != self.reason.is_some()
            || self.next_call > self.calls.len()
            || self.results.len() != self.next_call
            || self
                .results
                .iter()
                .zip(&self.calls)
                .any(|(result, call)| result.name != call.name)
        {
            return Err(Error::session(
                "Invalid agent turn snapshot: inconsistent tool or history position",
            ));
        }
        // Each finished tool round retains at least an assistant message and
        // one result, even when the shared-history prefix was compacted.
        if u64::from(self.iterations) > ((self.scratch.len() - self.history_len) / 2) as u64
            || self.invalid > MAX_INVALID_CALLS
            || self.repeated > MAX_REPEATED_FAILURES
            || (!self.is_complete()
                && (self.invalid == MAX_INVALID_CALLS || self.repeated == MAX_REPEATED_FAILURES))
            || self.max_tool_iterations.is_some_and(|limit| {
                self.iterations > limit
                    || (self.iterations == limit && self.pending_call().is_some())
            })
        {
            return Err(Error::session(
                "Invalid agent turn snapshot: inconsistent loop guard counters",
            ));
        }
        Ok(())
    }

    fn append(&mut self, message: Value) {
        self.recorded.push(message.clone());
        self.scratch.push(message);
    }

    /// Record what the request that has just been answered opened with.
    fn settle(&mut self, preamble: Preamble) {
        if self.preamble.as_ref().is_some_and(|held| *held != preamble) {
            drop_reasoning(&mut self.scratch[self.history_len..]);
        }
        self.preamble = Some(preamble);
    }

    fn accept_response(&mut self, response: &ProviderResponse, dialect: ToolDialect) {
        let (calls, dialect) = calls_from(response, dialect);
        self.dialect = dialect;
        self.response_content = response.content.clone();
        self.calls = calls;
        self.next_call = 0;
        self.results.clear();
        if self.calls.is_empty()
            || self
                .max_tool_iterations
                .is_some_and(|limit| self.iterations >= limit)
        {
            if response.cut_off() {
                logging::warning(&format!(
                    "The reply for {} reached the output limit (stop reason: {}) and ends \
                     mid-way; raise max_tokens to get all of it",
                    self.purpose, response.stop_reason
                ));
            }
            self.final_text = Some(response.content.clone());
            self.reason = Some(if self.calls.is_empty() {
                TurnReason::Completed
            } else {
                TurnReason::ToolIterations
            });
            return;
        }
        self.invalid = if self.calls.iter().all(|call| call.name == INVALID_CALL) {
            self.invalid.saturating_add(1)
        } else {
            0
        };
        if self.invalid >= MAX_INVALID_CALLS {
            logging::warning(&format!(
                "Giving up on {} after {} unparseable tool-call blocks",
                self.purpose, self.invalid
            ));
            self.final_text = Some(response.content.clone());
            self.reason = Some(TurnReason::InvalidCalls);
            return;
        }
        self.append(render_assistant_turn(dialect, response));
    }

    /// Commit one tool result without executing another call or contacting a
    /// provider. Native call/result batches remain private until all calls have
    /// a result, at which point the provider may be advanced again.
    pub fn accept_tool_result(&mut self, result: ToolResult) -> Result<()> {
        self.validate()?;
        let call = self
            .pending_call()
            .cloned()
            .ok_or_else(|| Error::session("This agent turn has no pending tool call"))?;
        if result.name != call.name {
            return Err(Error::session(format!(
                "Tool result for '{}' does not answer pending call '{}'",
                result.name, call.name
            )));
        }
        self.append(render_tool_result(self.dialect, &call, &result));
        self.results.push(result);
        self.next_call += 1;
        if self.next_call != self.calls.len() {
            return Ok(());
        }
        let stuck = self.results.iter().all(|result| result.is_error)
            && self.previous.as_deref() == Some(self.results.as_slice());
        self.repeated = if stuck {
            self.repeated.saturating_add(1)
        } else {
            0
        };
        self.previous = Some(self.results.clone());
        if self.repeated >= MAX_REPEATED_FAILURES {
            logging::warning(&format!(
                "Giving up on {} after {} repeats of the same failing tool calls",
                self.purpose, self.repeated
            ));
            self.final_text = Some(self.response_content.clone());
            self.reason = Some(TurnReason::RepeatedFailures);
            return Ok(());
        }
        if self.dialect == ToolDialect::Text {
            self.append(json!({"role": "user", "content": FOLLOWUP_PROMPT}));
        }
        self.remark();
        self.hear();
        self.iterations = self.iterations.saturating_add(1);
        Ok(())
    }

    /// Say what a model tends not to notice about the round it has just had.
    fn remark(&mut self) {
        let mut again = Vec::new();
        for (call, result) in self.calls.iter().zip(&self.results) {
            if result.is_error {
                continue;
            }
            let arguments = json!(call.arguments).to_string();
            let mark = fingerprint(&[&call.name, &arguments, &result.content]);
            let times = self.seen.entry(format!("{mark:016x}")).or_default();
            *times = times.saturating_add(1);
            if *times >= SAME_AGAIN {
                again.push(format!("{} {times} times", call.name));
            }
        }
        if !again.is_empty() {
            self.asides.push(format!(
                "Nothing new came of that. In this turn you have called {} with the same \
                 arguments, and got the same result each time. Use what you have, or try \
                 something else.",
                again.join(" and ")
            ));
        }
        if self.max_tool_iterations == Some(self.iterations.saturating_add(1)) {
            self.asides.push(LAST_ROUND.to_string());
        }
    }
}

/// Builds the message list an agent is called with, from a rendered history.
type MessagesFor<'a> = Box<dyn Fn(&Agent, &[Value], &str) -> Result<Vec<Value>> + 'a>;

/// Sink for the tool messages a turn produces.
type RecordExchange<'a> = Box<dyn FnMut(&Value) + 'a>;

/// Runs a single agent turn, including its private tool loop.
pub struct AgentRunner<'a> {
    agent: &'a Agent,
    provider: &'a dyn Provider,
    messages_for: MessagesFor<'a>,
    dispatcher: &'a ToolDispatcher,
    base_prompt: String,
    max_tool_iterations: Option<u32>,
    record: Option<RecordExchange<'a>>,
    tools_for: Option<Box<dyn Fn() -> Vec<ToolSpec> + 'a>>,
    strict_errors: bool,
}

impl<'a> AgentRunner<'a> {
    /// Prepare one turn for *agent*, backed by *provider*.
    ///
    /// *base_prompt* is what the system prompt is assembled from; the tool loop
    /// is unbounded and nothing native is advertised until
    /// [`AgentRunner::with_max_tool_iterations`] and
    /// [`AgentRunner::with_tools`] say otherwise.
    pub fn new(
        agent: &'a Agent,
        provider: &'a dyn Provider,
        messages_for: impl Fn(&Agent, &[Value], &str) -> Result<Vec<Value>> + 'a,
        dispatcher: &'a ToolDispatcher,
        base_prompt: impl Into<String>,
    ) -> Self {
        AgentRunner {
            agent,
            provider,
            messages_for: Box::new(messages_for),
            dispatcher,
            base_prompt: base_prompt.into(),
            max_tool_iterations: None,
            record: None,
            tools_for: None,
            strict_errors: false,
        }
    }

    /// Stop the tool loop after *limit* rounds.
    pub fn with_max_tool_iterations(mut self, limit: u32) -> Self {
        self.max_tool_iterations = Some(limit);
        self
    }

    /// Send every tool message to *record* as well as the scratch buffer, for a
    /// session configured to keep them in the shared history.
    pub fn with_record(mut self, record: impl FnMut(&Value) + 'a) -> Self {
        self.record = Some(Box::new(record));
        self
    }

    /// Advertise these specs natively.
    ///
    /// Only consulted when the provider's effective dialect is not
    /// [`ToolDialect::Text`] — under text the same specs already reached the
    /// model through the system prompt.
    pub fn with_tools(mut self, tools_for: impl Fn() -> Vec<ToolSpec> + 'a) -> Self {
        self.tools_for = Some(Box::new(tools_for));
        self
    }

    /// Prepare owned state without contacting the provider.
    pub fn start(&self, history: &[Value], purpose: &str, instruction: Option<&str>) -> AgentTurn {
        AgentTurn::new(
            history,
            purpose,
            instruction,
            self.provider.effective_dialect(),
            self.max_tool_iterations,
        )
    }

    /// Propagate provider failures so a session driver can return a typed
    /// terminal outcome. The legacy runner absorbs them by default.
    pub fn with_strict_errors(mut self) -> Self {
        self.strict_errors = true;
        self
    }

    /// Make one logical provider request. Provider-owned retries remain inside
    /// that invocation; no tool is executed by this method. An overflow leaves
    /// the continuation untouched so compaction can retry without replaying tools.
    pub fn advance(&mut self, turn: &mut AgentTurn) -> Result<Option<ProviderResponse>> {
        turn.validate()?;
        if turn.is_complete() {
            return Ok(None);
        }
        if turn.pending_call().is_some() {
            return Err(Error::session(
                "Accept the pending tool result before advancing the provider",
            ));
        }
        // Nobody pays for what nobody wants any more.
        if stream::stopped() {
            return Err(stream::given_up());
        }
        let purpose = if turn.iterations == 0 {
            turn.purpose.clone()
        } else {
            format!("{} (tool followup)", turn.purpose)
        };
        let (response, preamble) = match self.ask(turn, &purpose) {
            Ok(answer) => answer,
            Err(error)
                if !self.strict_errors && error.is_provider() && !error.is_context_overflow() =>
            {
                turn.failure = Some(error.to_string());
                turn.final_text = Some(no_response(&turn.purpose));
                turn.reason = Some(TurnReason::ProviderFailure);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        // Another request can disable native tools while this one is in flight.
        // Returned native calls still require their original call/result shape.
        let mut dialect = self.provider.effective_dialect();
        if dialect == ToolDialect::Text && !response.tool_calls.is_empty() {
            dialect = self.provider.tool_dialect();
        }
        turn.settle(preamble);
        turn.accept_response(&response, dialect);
        self.record_pending(turn);
        Ok(Some(response))
    }

    /// Drive the same owned continuation to completion, dispatching each tool
    /// through the registered dispatcher before advancing the provider again.
    pub fn run(
        &mut self,
        history: &[Value],
        purpose: &str,
        instruction: Option<&str>,
    ) -> Result<String> {
        let mut turn = self.start(history, purpose, instruction);
        loop {
            if let Some(text) = turn.text() {
                return Ok(text.to_string());
            }
            if let Some(call) = turn.pending_call().cloned() {
                let result = self.dispatcher.execute(&call, &self.agent.name);
                turn.accept_tool_result(result)?;
                self.record_pending(&mut turn);
            } else if let Err(error) = self.advance(&mut turn) {
                // Legacy callers cannot carry this private continuation
                // into a retry. Absorb followup overflow as before rather
                // than inviting a retry that would replay completed tools.
                if !self.strict_errors && turn.iterations > 0 && error.is_provider() {
                    return Ok(no_response(purpose));
                }
                return Err(error);
            }
        }
    }

    fn record_pending(&mut self, turn: &mut AgentTurn) {
        if let Some(record) = self.record.as_mut() {
            for message in turn.take_recorded() {
                record(&message);
            }
        }
    }

    /// Make the request, and make it over when the endpoint turned out to want
    /// the other protocol.
    ///
    /// An endpoint that refuses tool schemas is asked again without them, by
    /// the provider, which has no prompt to rewrite. The answer that comes back
    /// was therefore written by a model that was never told it had tools. This
    /// happens at most once in a provider's life, and the second request
    /// describes them in the system prompt.
    fn ask(&self, turn: &AgentTurn, purpose: &str) -> Result<(ProviderResponse, Preamble)> {
        let (response, preamble) = self.chat(turn, purpose)?;
        let offered = preamble.dialect != ToolDialect::Text && !preamble.tools.is_empty();
        if offered
            && self.provider.effective_dialect() == ToolDialect::Text
            && calls_from(&response, preamble.dialect).0.is_empty()
        {
            stream::discard();
            return self.chat(turn, purpose);
        }
        Ok((response, preamble))
    }

    fn chat(&self, turn: &AgentTurn, purpose: &str) -> Result<(ProviderResponse, Preamble)> {
        let mut messages = (self.messages_for)(self.agent, turn.scratch(), &self.base_prompt)?;
        let dialect = self.provider.effective_dialect();
        let tools = match (dialect, self.tools_for.as_ref()) {
            (ToolDialect::Text, _) | (_, None) => None,
            (_, Some(tools_for)) => Some(tools_for()),
        };
        let mut preamble = Preamble {
            dialect,
            system: messages
                .first()
                .filter(|message| message["role"] == "system")
                .cloned(),
            tools: tools
                .iter()
                .flatten()
                .map(|tool| tool.name.clone())
                .collect(),
        };
        // A protocol change rewrites the prompt itself, so only then does the
        // turn take a new one.
        if let Some(held) = turn
            .preamble
            .as_ref()
            .filter(|held| held.dialect == dialect)
        {
            if let (Some(system), true) = (&held.system, preamble.system.is_some()) {
                messages[0] = system.clone();
                preamble.system = Some(system.clone());
            }
            if held.tools != preamble.tools {
                drop_reasoning(&mut messages);
            }
        }
        let response = crate::usage::observe_provider_call(
            self.provider.name(),
            self.agent.model_name(),
            purpose,
            || {
                self.provider.chat_with_retries(
                    self.agent.model_name(),
                    &messages,
                    purpose,
                    tools.as_deref(),
                    self.agent.effort(),
                )
            },
        )?;
        Ok((response, preamble))
    }
}

/// Read tool calls from wherever the model put them, and name the protocol
/// they arrived in.
///
/// Native calls are authoritative when present. Falling back to the fence
/// parser regardless is deliberate: a model told about tools natively may still
/// narrate one in prose, and refusing to read that would strand the turn. The
/// answer has to go back the way the question came, though. A native result for
/// a call written in prose answers an id the API never issued, and is refused.
fn calls_from(response: &ProviderResponse, dialect: ToolDialect) -> (Vec<ToolCall>, ToolDialect) {
    if dialect == ToolDialect::Text || response.tool_calls.is_empty() {
        let mut calls = parse_tool_calls(&response.content);
        if response.cut_off() {
            // A block that closed is complete whatever came after it.
            for call in calls.iter_mut().filter(|call| call.name == INVALID_CALL) {
                *call = ToolCall::withheld(CUT_OFF);
            }
        }
        return (calls, ToolDialect::Text);
    }
    let withhold = |call: &ToolCall| ToolCall::withheld(CUT_OFF).with_id(call.id.clone());
    let calls = if response.cut_off() {
        response.tool_calls.iter().map(withhold).collect()
    } else {
        response.tool_calls.clone()
    };
    (calls, dialect)
}

fn no_response(purpose: &str) -> String {
    logging::warning(&format!("Provider error for {purpose}"));
    format!("[No response from model for {purpose}]")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::error::Error;
    use crate::provider::{ProviderBase, ReasoningEffort};
    use crate::tooling::Arguments;

    fn call_block(name: &str) -> String {
        format!(
            "```tool_calls\n\
             {{\"tool_calls\":[{{\"id\":\"c1\",\"type\":\"function\",\
             \"function\":{{\"name\":\"{name}\",\"arguments\":\"{{}}\"}}}}]}}\n\
             ```\n"
        )
    }

    fn spec(name: &str, output: &'static str) -> ToolSpec {
        ToolSpec::new(
            name,
            format!("{name} tool"),
            json!({"type": "object", "properties": {}}),
            Arc::new(move |_: &Arguments, _: &str| Ok(output.to_string())),
        )
    }

    fn ping() -> Vec<ToolSpec> {
        vec![spec("ping", "pong")]
    }

    /// A turn whose tools have returned *results*, one call after the other.
    fn turn_after(dialect: ToolDialect, results: &[String]) -> AgentTurn {
        let mut turn = AgentTurn::new(
            &[json!({"role": "user", "content": "topic"})],
            "turn",
            Some("Do it."),
            dialect,
            None,
        );
        for (index, result) in results.iter().enumerate() {
            let mut response = ProviderResponse::text(call_block("ping"));
            if dialect != ToolDialect::Text {
                let call = ToolCall::new("ping", Arguments::new()).with_id(format!("c{index}"));
                response = ProviderResponse {
                    content: String::new(),
                    tool_calls: vec![call],
                    ..ProviderResponse::text("")
                };
            }
            turn.accept_response(&response, dialect);
            turn.accept_tool_result(ToolResult {
                name: "ping".into(),
                content: result.clone(),
                is_error: false,
            })
            .expect("a result");
        }
        turn
    }

    #[test]
    fn a_turn_short_of_room_gives_up_its_oldest_results_and_keeps_every_answer() {
        for dialect in [
            ToolDialect::Text,
            ToolDialect::Openai,
            ToolDialect::Anthropic,
        ] {
            let results: Vec<String> = (0..6)
                .map(|index| format!("result {index} {}", "x".repeat(4_000)))
                .collect();
            let mut turn = turn_after(dialect, &results);
            let messages = turn.scratch().len();
            let calls = |turn: &AgentTurn| {
                let text = serde_json::to_string(turn.scratch()).expect("json");
                (0..6)
                    .map(|index| text.contains(&format!("result {index} ")))
                    .collect::<Vec<_>>()
            };

            let before = turn.size();
            assert_eq!(turn.relieve(before, before), 0, "{dialect}: there was room");
            assert_eq!(
                turn.relieve(before - 1_500, before),
                2,
                "{dialect}: no more than it takes"
            );
            assert_eq!(calls(&turn), [false, false, true, true, true, true]);
            assert_eq!(turn.relieve(0, before), 1, "{dialect}: the latest stay");
            assert_eq!(calls(&turn), [false, false, false, true, true, true]);
            // Without the old ones it is still twice what it may be.
            let most = turn.size() / 2;
            assert_eq!(turn.relieve(0, most), 3, "{dialect}");
            assert_eq!(calls(&turn), [false, false, false, true, true, true]);
            let size = turn.size();
            assert!(
                (most * 9 / 10..most * 11 / 10).contains(&size),
                "{size} of {most}"
            );
            assert_eq!(turn.scratch().len(), messages, "{dialect}");
            turn.validate().expect("still a consistent turn");
        }
    }

    #[test]
    fn what_is_long_gives_way_to_what_is_short() {
        let results = ["a".repeat(30_000), "b".repeat(900), "c".repeat(12_000)];
        let mut turn = turn_after(ToolDialect::Openai, &results);
        let kept = |turn: &AgentTurn| {
            let text = serde_json::to_string(turn.scratch()).expect("json");
            ["a", "b", "c"].map(|letter| text.matches(&letter.repeat(10)).count() * 10)
        };
        assert_eq!(turn.relieve(0, 7_000), 1);
        let [first, second, third] = kept(&turn);
        assert_eq!((second, third), (900, 12_000), "two that fit stay whole");
        assert!((14_500..15_100).contains(&first), "{first}");

        // There is no room at all, and each still says how it begins and ends.
        assert_eq!(turn.relieve(0, 0), 2);
        assert_eq!(kept(&turn), [1_000, 900, 1_000]);
        assert_eq!(turn.relieve(0, 0), 0, "nothing more to give");
    }

    /// The agent taking the turn and the dispatcher behind it.
    ///
    /// Returned as owned values because the runner borrows both, so they have
    /// to outlive it in the test's own scope.
    fn fixture(tools: Vec<ToolSpec>) -> (Agent, ToolDispatcher) {
        (
            Agent::new("Alice").with_model("m"),
            ToolDispatcher::new(Arc::new(move || tools.clone())),
        )
    }

    /// The plainest possible assembly: a system message, then the scratch.
    fn messages_for(_agent: &Agent, history: &[Value], base: &str) -> Result<Vec<Value>> {
        let mut messages = vec![json!({"role": "system", "content": base})];
        messages.extend(history.iter().cloned());
        Ok(messages)
    }

    fn contents(messages: &[Value]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message["content"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// One call as the provider saw it.
    #[derive(Clone)]
    struct Recorded {
        messages: Vec<Value>,
        tools: Option<Vec<ToolSpec>>,
        purpose: String,
        effort: ReasoningEffort,
    }

    /// Replies in order, repeating the last one, and records every call.
    ///
    /// `None` stands for a backend that is down, which is the only failure the
    /// runner is meant to absorb.
    struct MockProvider {
        base: ProviderBase,
        dialect: ToolDialect,
        replies: Vec<Option<ProviderResponse>>,
        failure: Error,
        calls: Mutex<Vec<Recorded>>,
    }

    impl MockProvider {
        fn new(dialect: ToolDialect, replies: Vec<Option<ProviderResponse>>) -> Self {
            MockProvider {
                base: ProviderBase::new(0, 0.0, None),
                dialect,
                replies,
                failure: Error::provider("down"),
                calls: Mutex::new(Vec::new()),
            }
        }

        /// Plain text replies over the fenced protocol.
        fn text(replies: &[&str]) -> Self {
            MockProvider::new(
                ToolDialect::Text,
                replies
                    .iter()
                    .map(|reply| Some(ProviderResponse::text(*reply)))
                    .collect(),
            )
        }

        fn call(&self, index: usize) -> Recorded {
            self.calls.lock().expect("lock")[index].clone()
        }

        fn call_count(&self) -> usize {
            self.calls.lock().expect("lock").len()
        }
    }

    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "MockProvider"
        }

        fn base(&self) -> &ProviderBase {
            &self.base
        }

        fn tool_dialect(&self) -> ToolDialect {
            self.dialect
        }

        fn chat(
            &self,
            _model: &str,
            _messages: &[Value],
            _tools: Option<&[ToolSpec]>,
            _effort: ReasoningEffort,
        ) -> Result<ProviderResponse> {
            unreachable!("the runner goes through chat_with_retries")
        }

        fn chat_with_retries(
            &self,
            _model: &str,
            messages: &[Value],
            purpose: &str,
            tools: Option<&[ToolSpec]>,
            effort: ReasoningEffort,
        ) -> Result<ProviderResponse> {
            let mut calls = self.calls.lock().expect("lock");
            calls.push(Recorded {
                messages: messages.to_vec(),
                tools: tools.map(<[ToolSpec]>::to_vec),
                purpose: purpose.to_string(),
                effort,
            });
            let index = (calls.len() - 1).min(self.replies.len() - 1);
            self.replies[index]
                .clone()
                .ok_or_else(|| self.failure.clone())
        }
    }

    fn step_to_completion(
        runner: &mut AgentRunner<'_>,
        dispatcher: &ToolDispatcher,
        reason: TurnReason,
    ) -> Result<String> {
        let mut turn = runner.start(&[], "turn", None);
        for _ in 0..100 {
            if let Some(text) = turn.text() {
                assert_eq!(turn.reason(), Some(reason));
                return Ok(text.to_string());
            }
            if let Some(call) = turn.pending_call().cloned() {
                turn.accept_tool_result(dispatcher.execute(&call, "Alice"))?;
            } else {
                runner.advance(&mut turn)?;
            }
            turn = AgentTurn::from_snapshot(&turn.snapshot())?;
        }
        Err(Error::session(
            "The scripted turn did not complete in 100 steps",
        ))
    }

    #[test]
    fn a_reply_without_tool_calls_is_returned_as_is() {
        let provider = MockProvider::text(&["My view."]);
        let (agent, dispatcher) = fixture(Vec::new());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(runner.run(&[], "turn", None).expect("a turn"), "My view.");
    }

    /// The level is configured on the agent and read on every call the agent
    /// makes, follow-ups included — a turn that thinks hard until it uses a
    /// tool and then coasts would be the wrong shape.
    #[test]
    fn the_agents_own_effort_rides_along_on_every_call_of_the_turn() {
        let provider = MockProvider::text(&[call_block("ping").as_str(), "Got pong."]);
        let (mut agent, dispatcher) = fixture(ping());
        agent.reasoning_effort = Some(ReasoningEffort::Low);
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        runner.run(&[], "turn", None).expect("a turn");

        assert_eq!(provider.call_count(), 2);
        assert_eq!(provider.call(0).effort, ReasoningEffort::Low);
        assert_eq!(provider.call(1).effort, ReasoningEffort::Low);
    }

    #[test]
    fn the_instruction_is_appended_after_the_history() {
        let provider = MockProvider::text(&["ok"]);
        let (agent, dispatcher) = fixture(Vec::new());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");
        let history = [json!({"role": "assistant", "content": "[Mod] @Alice, go."})];

        runner
            .run(&history, "turn", Some("Speak now."))
            .expect("a turn");

        assert_eq!(
            provider.call(0).messages,
            vec![
                json!({"role": "system", "content": "BASE"}),
                history[0].clone(),
                json!({"role": "user", "content": "Speak now."}),
            ]
        );
    }

    #[test]
    fn tool_output_is_fed_back_and_the_final_text_returned() {
        // The instruction rides along into the follow-up. Rebuilding the
        // follow-up from shared history alone would drop it, and the model
        // would come back from its tool call not knowing what it was asked.
        let provider = MockProvider::text(&[call_block("ping").as_str(), "Got pong."]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        let text = runner
            .run(&[], "orchestrator turn", Some("Open the debate."))
            .expect("a turn");
        assert_eq!(text, "Got pong.");

        let followup = provider.call(1);
        assert!(followup
            .messages
            .contains(&json!({"role": "user", "content": "[Tool:ping] pong"})));
        let said = contents(&followup.messages);
        assert_eq!(said.last().expect("a follow-up prompt"), FOLLOWUP_PROMPT);
        assert!(said.contains(&"Open the debate.".to_string()), "{said:?}");
        assert_eq!(followup.purpose, "orchestrator turn (tool followup)");
    }

    #[test]
    fn the_loop_runs_more_than_one_round() {
        // A model that reads a file and then runs a command based on what it
        // found needs two rounds inside one turn.
        let provider = MockProvider::text(&[
            call_block("read").as_str(),
            call_block("ping").as_str(),
            "Done after two rounds.",
        ]);
        let (agent, dispatcher) = fixture(vec![spec("ping", "pong"), spec("read", "contents")]);
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            step_to_completion(&mut runner, &dispatcher, TurnReason::Completed).expect("a turn"),
            "Done after two rounds."
        );
        assert_eq!(provider.call_count(), 3);
    }

    #[test]
    fn an_error_result_is_fed_back_rather_than_re_prompted() {
        // A bad call is the model's own to correct on the next iteration.
        let provider = MockProvider::text(&[
            call_block("teleport").as_str(),
            "Sorry, I'll use ping instead.",
        ]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            runner.run(&[], "turn", None).expect("a turn"),
            "Sorry, I'll use ping instead."
        );
        let fed_back = contents(&provider.call(1).messages).join("\n");
        assert!(
            fed_back.contains("[ToolError] Unknown tool: teleport"),
            "{fed_back}"
        );
    }

    #[test]
    fn a_model_stuck_on_invalid_json_does_not_loop_forever() {
        // An invalid block returns the same text every time, so a model that
        // cannot fix it makes no progress — and the tool-iteration bound is
        // unset by default, so nothing else stops the loop.
        let provider = MockProvider::text(&["```tool_calls\n{bad\n```"]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            step_to_completion(&mut runner, &dispatcher, TurnReason::InvalidCalls).expect("a turn"),
            "```tool_calls\n{bad\n```"
        );
        // Each bad response costs one call; the third trips the bound.
        assert_eq!(provider.call_count(), MAX_INVALID_CALLS as usize);
    }

    #[test]
    fn a_model_repeating_one_failing_call_does_not_loop_forever() {
        // The block parses, so MAX_INVALID_CALLS never sees it, and the tool
        // result is an error the model declines to act on. Nothing else in the
        // turn is watching for the model making no progress.
        let block = call_block("teleport");
        let provider = MockProvider::text(&[block.as_str()]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            step_to_completion(&mut runner, &dispatcher, TurnReason::RepeatedFailures)
                .expect("a turn"),
            block
        );
        // The opening call, then one per repeat until the bound trips.
        assert_eq!(
            provider.call_count(),
            MAX_REPEATED_FAILURES as usize + 1,
            "{:?}",
            provider.call_count()
        );
    }

    #[test]
    fn a_failing_call_the_model_varies_is_left_alone() {
        // Only an identical round is no progress. A model working through
        // different wrong calls is still working, and the guard has to let it.
        let provider = MockProvider::text(&[
            call_block("teleport").as_str(),
            call_block("levitate").as_str(),
            call_block("teleport").as_str(),
            call_block("levitate").as_str(),
            "I give up, here is my answer.",
        ]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            runner.run(&[], "turn", None).expect("a turn"),
            "I give up, here is my answer."
        );
    }

    #[test]
    fn a_tool_that_keeps_succeeding_is_never_cut_off() {
        // Every result carries new information as far as the turn can tell, so
        // repeating a *working* call is the model's business, not the guard's.
        let block = call_block("ping");
        let provider = MockProvider::text(&[block.as_str()]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
            .with_max_tool_iterations(MAX_REPEATED_FAILURES + 4);

        assert_eq!(runner.run(&[], "turn", None).expect("a turn"), block);
        // Only the iteration bound stopped it.
        assert_eq!(
            provider.call_count(),
            MAX_REPEATED_FAILURES as usize + 5,
            "the repeat guard fired on a succeeding tool"
        );
    }

    /// Not only the call before: a model can go round in a circle of several.
    #[test]
    fn a_model_that_goes_round_in_circles_is_told() {
        let (first, second) = (call_block("ping"), call_block("now"));
        let mut replies = [first.as_str(), &second].repeat(3);
        replies.push("I have seen enough.");
        let provider = MockProvider::text(&replies);
        let now = std::sync::atomic::AtomicU32::new(0);
        let clock = ToolSpec::new(
            "now",
            "Say the time.",
            json!({"type": "object"}),
            Arc::new(move |_: &Arguments, _: &str| {
                let tick = now.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(format!("It is {tick}."))
            }),
        );
        let (agent, dispatcher) = fixture(vec![ping().remove(0), clock]);
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");
        let mut turn = runner.start(&[], "turn", None);
        let mut told = Vec::new();
        while !turn.is_complete() {
            runner.advance(&mut turn).expect("it is scripted");
            // Whoever goes on with a saved turn has not forgotten any of it.
            turn = AgentTurn::from_snapshot(&turn.snapshot()).expect("a whole turn");
            while let Some(call) = turn.pending_call().cloned() {
                let result = dispatcher.execute(&call, "A");
                turn.accept_tool_result(result)
                    .expect("it answers the call");
            }
            told.push(
                turn.scratch()
                    .iter()
                    .filter(|m| m["role"] == "user")
                    .count(),
            );
        }
        // A result and a prompt to go on in every round, and once the remark.
        assert_eq!(told, [2, 4, 6, 8, 11, 13, 13]);
        let said = turn.scratch().iter().map(ToString::to_string);
        let said: Vec<String> = said.filter(|m| m.contains("Nothing new came")).collect();
        assert_eq!(said.len(), 1, "the clock did give something new");
        assert!(said[0].contains("you have called ping 3 times with the same"));
    }

    #[test]
    fn the_last_round_of_calls_is_announced() {
        let block = call_block("ping");
        let provider = MockProvider::text(&[&block, &block, "With what I have: pong."]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
            .with_max_tool_iterations(2);
        let mut turn = runner.start(&[], "turn", None);
        let mut announced = Vec::new();
        while !turn.is_complete() {
            runner.advance(&mut turn).expect("it is scripted");
            if let Some(call) = turn.pending_call().cloned() {
                let result = dispatcher.execute(&call, "A");
                turn.accept_tool_result(result)
                    .expect("it answers the call");
            }
            announced.push(turn.scratch().last().unwrap()["content"] == LAST_ROUND);
        }
        assert_eq!(turn.reason(), Some(TurnReason::Completed));
        assert_eq!(announced[..2], [false, true]);
    }

    #[test]
    fn a_recovering_model_is_not_penalised_for_an_earlier_bad_block() {
        // The counter tracks *consecutive* failures — one bad block followed by
        // a good one must not count toward the next run of bad ones.
        let provider = MockProvider::text(&[
            "```tool_calls\n{bad\n```",
            call_block("ping").as_str(),
            "Recovered.",
        ]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(runner.run(&[], "turn", None).expect("a turn"), "Recovered.");
    }

    #[test]
    fn the_tool_iteration_bound_stops_the_loop() {
        let block = call_block("ping");
        let provider = MockProvider::text(&[block.as_str()]);
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
            .with_max_tool_iterations(2);

        assert_eq!(
            step_to_completion(&mut runner, &dispatcher, TurnReason::ToolIterations)
                .expect("a turn"),
            block
        );
        // 1 opening call + 2 followups, then the bound stops it.
        assert_eq!(provider.call_count(), 3);

        let mut turn = runner.start(&[], "turn", None);
        runner.advance(&mut turn).expect("pending tool");
        let pending = turn.snapshot();
        for (field, value) in [
            ("iterations", u32::MAX),
            ("invalid", u32::MAX),
            ("repeated", u32::MAX),
            ("invalid", MAX_INVALID_CALLS),
            ("repeated", MAX_REPEATED_FAILURES),
        ] {
            let mut corrupt = pending.clone();
            corrupt[field] = json!(value);
            assert!(AgentTurn::from_snapshot(&corrupt).is_err(), "{field}");
            // The public serde implementation is also a restoration path.
            let mut unchecked: AgentTurn = serde_json::from_value(corrupt).unwrap();
            assert!(
                unchecked
                    .accept_tool_result(ToolResult {
                        name: "ping".into(),
                        content: "pong".into(),
                        is_error: false,
                    })
                    .is_err(),
                "{field}"
            );
            assert!(runner.advance(&mut unchecked).is_err(), "{field}");
        }
    }

    #[test]
    fn recording_captures_the_whole_exchange_when_asked() {
        let provider = MockProvider::text(&[call_block("ping").as_str(), "done"]);
        let (agent, dispatcher) = fixture(ping());
        let recorded: Mutex<Vec<Value>> = Mutex::new(Vec::new());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
            .with_record(|message| recorded.lock().expect("lock").push(message.clone()));

        runner.run(&[], "turn", None).expect("a turn");

        assert_eq!(
            contents(&recorded.lock().expect("lock")),
            [
                call_block("ping"),
                "[Tool:ping] pong".to_string(),
                FOLLOWUP_PROMPT.to_string()
            ]
        );
        let provider = MockProvider::text(&[call_block("ping").as_str(), "done"]);
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");
        let mut turn = runner.start(&[], "turn", None);
        runner.advance(&mut turn).expect("opening");
        assert_eq!(turn.take_recorded().len(), 1);
        turn = AgentTurn::from_snapshot(&turn.snapshot()).expect("restore drained outbox");
        assert!(turn.take_recorded().is_empty());
        let call = turn.pending_call().cloned().expect("ping");
        turn.accept_tool_result(dispatcher.execute(&call, "Alice"))
            .expect("result");
        assert_eq!(turn.take_recorded().len(), 2);
        assert!(turn.take_recorded().is_empty());
    }

    #[test]
    fn a_failed_opening_call_returns_a_placeholder() {
        let provider = MockProvider::new(ToolDialect::Text, vec![None]);
        let (agent, dispatcher) = fixture(Vec::new());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            runner.run(&[], "turn from Alice", None).expect("a turn"),
            "[No response from model for turn from Alice]"
        );
        let mut turn = runner.start(&[], "turn from Alice", None);
        runner
            .advance(&mut turn)
            .expect("legacy failure is absorbed");
        assert_eq!(turn.failure(), Some("down"));
        assert_eq!(turn.reason(), Some(TurnReason::ProviderFailure));
        let mut runner = runner.with_strict_errors();
        let mut turn = runner.start(&[], "turn from Alice", None);
        let before = turn.snapshot();
        assert!(runner
            .advance(&mut turn)
            .expect_err("strict failure")
            .is_provider());
        assert_eq!(
            turn.snapshot(),
            before,
            "failure leaves a retryable continuation"
        );
    }

    #[test]
    fn a_failed_followup_returns_a_placeholder() {
        let provider = MockProvider::new(
            ToolDialect::Text,
            vec![Some(ProviderResponse::text(call_block("ping"))), None],
        );
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        assert_eq!(
            runner.run(&[], "turn", None).expect("a turn"),
            "[No response from model for turn]"
        );
        let mut provider = MockProvider::new(
            ToolDialect::Text,
            vec![
                Some(ProviderResponse::text(call_block("ping"))),
                None,
                Some(ProviderResponse::text("done after compaction")),
            ],
        );
        provider.failure = Error::http(413, "https://provider.test", "maximum context length");
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");
        let mut turn = runner.start(
            &[json!({"role":"user", "content":"old history"})],
            "turn",
            Some("keep instruction"),
        );
        runner.advance(&mut turn).expect("opening tool call");
        let call = turn.pending_call().cloned().expect("ping");
        turn.accept_tool_result(dispatcher.execute(&call, "Alice"))
            .expect("tool result");
        let before = turn.snapshot();
        assert!(runner
            .advance(&mut turn)
            .expect_err("overflow reaches the session")
            .is_context_overflow());
        assert_eq!(turn.snapshot(), before);
        turn.replace_history(&[])
            .expect("replace only shared history");
        turn = AgentTurn::from_snapshot(&turn.snapshot()).expect("resume after compaction");
        assert!(
            turn.pending_call().is_none(),
            "the completed tool must not be replayed"
        );
        runner
            .advance(&mut turn)
            .expect("retry with compacted history");
        assert_eq!(turn.text(), Some("done after compaction"));
        let sent = contents(&provider.call(2).messages);
        assert!(sent.iter().any(|text| text == "keep instruction"));
        assert_eq!(
            sent.iter()
                .filter(|text| text.as_str() == "[Tool:ping] pong")
                .count(),
            1
        );
        assert!(!sent.iter().any(|text| text == "old history"));
    }

    #[test]
    fn a_native_call_round_trips_through_the_response_not_the_text() {
        // The follow-up replays the assistant turn and its result — both native
        // APIs 400 without it — and adds no nudge of its own: a tool result is
        // already a turn, which is what text needs the extra prompt to fake.
        let provider = MockProvider::new(
            ToolDialect::Openai,
            vec![
                Some(ProviderResponse {
                    tool_calls: vec![
                        ToolCall::new("ping", Arguments::new()).with_id("c1"),
                        ToolCall::new("ping", Arguments::new()).with_id("c2"),
                    ],
                    stop_reason: "tool_calls".to_string(),
                    ..ProviderResponse::default()
                }),
                Some(ProviderResponse::text("Got pong.")),
            ],
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let tool = ToolSpec::new(
            "ping",
            "ping tool",
            json!({"type": "object", "properties": {}}),
            Arc::new(move |_: &Arguments, _: &str| {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok("pong".to_string())
            }),
        );
        let (agent, dispatcher) = fixture(vec![tool]);
        let mut runner =
            AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE").with_tools(ping);

        let mut turn = runner.start(&[], "turn", None);
        runner.advance(&mut turn).expect("provider reply");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "advance executes no tools");
        for id in ["c1", "c2"] {
            let call = turn.pending_call().cloned().expect("a pending call");
            assert_eq!(call.id, id);
            assert!(
                runner.advance(&mut turn).is_err(),
                "an incomplete native batch cannot reach the provider"
            );
            assert_eq!(provider.call_count(), 1);
            turn.accept_tool_result(dispatcher.execute(&call, "Alice"))
                .expect("accept result");
            turn = AgentTurn::from_snapshot(&turn.snapshot()).expect("restore between calls");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        runner.advance(&mut turn).expect("followup");
        assert_eq!(turn.text(), Some("Got pong."));
        assert_eq!(turn.reason(), Some(TurnReason::Completed));
        assert_eq!(provider.call_count(), 2);

        let followup = provider.call(1).messages;
        let [.., assistant, first_result, result] = followup.as_slice() else {
            panic!("the exchange is replayed: {followup:?}");
        };
        assert_eq!(assistant["tool_calls"][0]["id"], json!("c1"));
        assert_eq!(assistant["tool_calls"][1]["id"], json!("c2"));
        assert_eq!(first_result["tool_call_id"], json!("c1"));
        assert_eq!(
            *result,
            json!({"role": "tool", "tool_call_id": "c2", "content": "pong"})
        );
        assert!(
            !followup
                .iter()
                .any(|message| message.to_string().contains(FOLLOWUP_PROMPT)),
            "{followup:?}"
        );
    }

    #[test]
    fn concurrent_fallback_preserves_an_in_flight_native_tool_response() {
        struct Request {
            model: String,
            messages: Vec<Value>,
            native: bool,
        }
        struct SharedProvider {
            base: ProviderBase,
            dialect: ToolDialect,
            requests: Mutex<Vec<Request>>,
            changed: std::sync::Condvar,
        }
        impl Provider for SharedProvider {
            fn name(&self) -> &str {
                "shared"
            }
            fn base(&self) -> &ProviderBase {
                &self.base
            }
            fn tool_dialect(&self) -> ToolDialect {
                self.dialect
            }
            fn chat(
                &self,
                model: &str,
                messages: &[Value],
                tools: Option<&[ToolSpec]>,
                _: ReasoningEffort,
            ) -> Result<ProviderResponse> {
                let mut requests = self.requests.lock().unwrap();
                let prior = requests
                    .iter()
                    .filter(|request| request.model == model)
                    .count();
                requests.push(Request {
                    model: model.into(),
                    messages: messages.to_vec(),
                    native: tools.is_some(),
                });
                self.changed.notify_all();
                if prior == 0 {
                    let (waiting, timeout) = self
                        .changed
                        .wait_timeout_while(
                            requests,
                            std::time::Duration::from_secs(5),
                            |requests| {
                                if model == "native" {
                                    !requests.iter().any(|request| {
                                        request.model == "fallback" && !request.native
                                    })
                                } else {
                                    !requests.iter().any(|request| request.model == "native")
                                }
                            },
                        )
                        .unwrap();
                    requests = waiting;
                    if timeout.timed_out() {
                        return Err(Error::session(
                            "native and fallback requests did not overlap",
                        ));
                    }
                    drop(requests);
                    if model == "fallback" {
                        return Err(Error::http(
                            400,
                            "https://example.test",
                            "tools are unsupported",
                        ));
                    }
                    return Ok(ProviderResponse {
                        tool_calls: vec![
                            ToolCall::new("ping", Arguments::new()).with_id("native-id")
                        ],
                        ..ProviderResponse::default()
                    });
                }
                if model == "fallback" && prior == 1 {
                    return Ok(ProviderResponse::text(call_block("ping")));
                }
                Ok(ProviderResponse::text(format!("done {model}")))
            }
        }

        for dialect in [ToolDialect::Openai, ToolDialect::Anthropic] {
            let provider = SharedProvider {
                base: ProviderBase::new(0, 0.0, None),
                dialect,
                requests: Mutex::new(Vec::new()),
                changed: std::sync::Condvar::new(),
            };
            let (_, dispatcher) = fixture(ping());
            let turns = std::thread::scope(|threads| {
                let provider = &provider;
                let dispatcher = &dispatcher;
                let pending = ["native", "fallback"].map(|model| {
                    threads.spawn(move || {
                        let agent = Agent::new(model).with_model(model);
                        let mut runner =
                            AgentRunner::new(&agent, provider, messages_for, dispatcher, "BASE")
                                .with_tools(ping)
                                .with_strict_errors();
                        let mut turn = runner.start(&[], "turn", None);
                        runner.advance(&mut turn)?;
                        Ok::<_, Error>((model, turn))
                    })
                });
                pending.map(|thread| thread.join().unwrap().unwrap())
            });
            assert_eq!(provider.effective_dialect(), ToolDialect::Text);
            for (model, mut turn) in turns {
                let call = turn
                    .pending_call()
                    .cloned()
                    .expect("accepted response retains its tool call");
                assert_eq!(call.id, if model == "native" { "native-id" } else { "c1" });
                turn.accept_tool_result(dispatcher.execute(&call, model))
                    .unwrap();
                turn = AgentTurn::from_snapshot(&turn.snapshot()).unwrap();
                let agent = Agent::new(model).with_model(model);
                let mut runner =
                    AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
                        .with_tools(ping)
                        .with_strict_errors();
                runner.advance(&mut turn).unwrap();
                assert_eq!(turn.text(), Some(format!("done {model}").as_str()));
            }
            let requests = provider.requests.lock().unwrap();
            for model in ["native", "fallback"] {
                assert!(
                    requests
                        .iter()
                        .find(|request| request.model == model)
                        .unwrap()
                        .native
                );
            }
            let native = requests
                .iter()
                .rev()
                .find(|request| request.model == "native")
                .unwrap();
            assert!(
                !native.native,
                "future requests honor the shared fallback latch"
            );
            let [.., assistant, result] = native.messages.as_slice() else {
                panic!("native exchange");
            };
            match dialect {
                ToolDialect::Openai => {
                    assert_eq!(assistant["tool_calls"][0]["id"], "native-id");
                    assert_eq!(
                        result,
                        &json!({"role":"tool", "tool_call_id":"native-id", "content":"pong"})
                    );
                }
                ToolDialect::Anthropic => {
                    assert_eq!(assistant["content"][0]["id"], "native-id");
                    assert_eq!(result["content"][0]["tool_use_id"], "native-id");
                    assert_eq!(result["content"][0]["content"], "pong");
                }
                ToolDialect::Text => unreachable!(),
            }
            let fallback = requests
                .iter()
                .rev()
                .find(|request| request.model == "fallback")
                .unwrap();
            assert!(!fallback.native);
            assert!(fallback
                .messages
                .contains(&json!({"role":"user", "content":"[Tool:ping] pong"})));
            assert_eq!(
                fallback.messages.last().unwrap()["content"],
                FOLLOWUP_PROMPT
            );
        }
    }

    #[test]
    fn schemas_are_sent_natively_and_never_under_text() {
        // Under text the specs already reached the model in the prompt.
        for (dialect, sent) in [(ToolDialect::Openai, true), (ToolDialect::Text, false)] {
            let provider = MockProvider::new(dialect, vec![Some(ProviderResponse::text("hi"))]);
            let (agent, dispatcher) = fixture(ping());
            let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
                .with_tools(ping);
            runner.run(&[], "turn", None).expect("a turn");

            let names: Option<Vec<String>> = provider
                .call(0)
                .tools
                .map(|tools| tools.iter().map(|tool| tool.name.clone()).collect());
            assert_eq!(names, sent.then(|| vec!["ping".to_string()]), "{dialect:?}");
        }
    }

    #[test]
    fn anthropic_results_ride_in_a_user_message() {
        let provider = MockProvider::new(
            ToolDialect::Anthropic,
            vec![
                Some(ProviderResponse {
                    tool_calls: vec![ToolCall::new("ping", Arguments::new()).with_id("tu_1")],
                    ..ProviderResponse::default()
                }),
                Some(ProviderResponse::text("done")),
            ],
        );
        let (agent, dispatcher) = fixture(ping());
        let mut runner =
            AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE").with_tools(ping);
        runner.run(&[], "turn", None).expect("a turn");

        let messages = provider.call(1).messages;
        let last = messages.last().expect("a result message");
        assert_eq!(last["role"], json!("user"));
        assert_eq!(last["content"][0]["tool_use_id"], json!("tu_1"));
    }

    #[test]
    fn a_fenced_call_still_works_under_a_native_dialect() {
        // A natively-equipped model may still narrate a call in prose.
        let provider = MockProvider::new(
            ToolDialect::Openai,
            vec![
                Some(ProviderResponse::text(call_block("ping"))),
                Some(ProviderResponse::text("done")),
            ],
        );
        let (agent, dispatcher) = fixture(ping());
        let mut runner =
            AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE").with_tools(ping);

        assert_eq!(runner.run(&[], "turn", None).expect("a turn"), "done");
    }

    /// A native reply that asks for *calls*, given as `(id, name)`.
    fn native(calls: &[(&str, &str)]) -> ProviderResponse {
        ProviderResponse {
            tool_calls: calls
                .iter()
                .map(|(id, name)| ToolCall::new(*name, Arguments::new()).with_id(*id))
                .collect(),
            stop_reason: "tool_use".to_string(),
            ..ProviderResponse::default()
        }
    }

    /// A native result has to name the call it answers. One written in prose has
    /// no id the API ever issued, so answering it natively is a 400.
    #[test]
    fn a_call_written_in_prose_is_answered_in_prose_whatever_the_dialect() {
        for dialect in [ToolDialect::Openai, ToolDialect::Anthropic] {
            let provider = MockProvider::new(
                dialect,
                vec![
                    Some(ProviderResponse::text(call_block("ping"))),
                    Some(ProviderResponse::text("Got pong.")),
                ],
            );
            let (agent, dispatcher) = fixture(ping());
            let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
                .with_tools(ping);

            assert_eq!(runner.run(&[], "turn", None).expect("a turn"), "Got pong.");
            let sent = provider.call(1).messages;
            assert_eq!(
                sent[1..],
                [
                    json!({"role": "assistant", "content": call_block("ping")}),
                    json!({"role": "user", "content": "[Tool:ping] pong"}),
                    json!({"role": "user", "content": FOLLOWUP_PROMPT}),
                ],
                "{dialect}"
            );
        }
    }

    /// The provider drops the schemas on its own and has no prompt to rewrite,
    /// so the first answer after a refusal comes from a model that was never
    /// told it had tools.
    #[test]
    fn an_endpoint_that_refuses_schemas_is_asked_again_with_the_tools_described() {
        struct Refusing {
            base: ProviderBase,
            systems: Mutex<Vec<String>>,
        }
        impl Provider for Refusing {
            fn name(&self) -> &str {
                "Refusing"
            }
            fn base(&self) -> &ProviderBase {
                &self.base
            }
            fn tool_dialect(&self) -> ToolDialect {
                ToolDialect::Openai
            }
            fn chat(
                &self,
                _: &str,
                messages: &[Value],
                tools: Option<&[ToolSpec]>,
                _: ReasoningEffort,
            ) -> Result<ProviderResponse> {
                if tools.is_some() {
                    return Err(Error::http(400, "https://x", "tools are not supported"));
                }
                let system = messages[0]["content"].as_str().unwrap_or_default();
                self.systems.lock().unwrap().push(system.to_string());
                Ok(ProviderResponse::text(if !system.contains("TOOLS") {
                    "I have no tools.".to_string()
                } else if messages.len() == 1 {
                    call_block("ping")
                } else {
                    "Got pong.".to_string()
                }))
            }
        }
        let provider = Refusing {
            base: ProviderBase::new(0, 0.0, None),
            systems: Mutex::new(Vec::new()),
        };
        let (agent, dispatcher) = fixture(ping());
        let described = |_: &Agent, history: &[Value], base: &str| {
            let system = if provider.effective_dialect() == ToolDialect::Text {
                format!("{base} TOOLS")
            } else {
                base.to_string()
            };
            let mut messages = vec![json!({"role": "system", "content": system})];
            messages.extend(history.iter().cloned());
            Ok(messages)
        };
        let mut runner =
            AgentRunner::new(&agent, &provider, described, &dispatcher, "BASE").with_tools(ping);

        assert_eq!(runner.run(&[], "turn", None).expect("a turn"), "Got pong.");
        assert_eq!(
            *provider.systems.lock().unwrap(),
            ["BASE", "BASE TOOLS", "BASE TOOLS"],
            "one answer is thrown away, once"
        );
    }

    #[test]
    fn a_call_the_output_limit_cut_short_is_not_run() {
        let half = "```tool_calls\n{\"tool_calls\": [{\"name\": \"pi";
        for (dialect, reply) in [
            (
                ToolDialect::Anthropic,
                ProviderResponse {
                    stop_reason: "max_tokens".to_string(),
                    ..native(&[("a", "ping"), ("b", "ping")])
                },
            ),
            (
                ToolDialect::Text,
                ProviderResponse {
                    stop_reason: "length".to_string(),
                    ..ProviderResponse::text(half)
                },
            ),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&calls);
            let tool = ToolSpec::new(
                "ping",
                "ping tool",
                json!({"type": "object", "properties": {}}),
                Arc::new(move |_: &Arguments, _: &str| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok("pong".to_string())
                }),
            );
            let provider = MockProvider::new(
                dialect,
                vec![Some(reply), Some(ProviderResponse::text("Shorter now."))],
            );
            let (agent, dispatcher) = fixture(vec![tool]);
            let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE")
                .with_tools(ping);

            assert_eq!(
                runner.run(&[], "turn", None).expect("a turn"),
                "Shorter now."
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0, "{dialect}");
            let sent = Value::Array(provider.call(1).messages);
            assert!(
                sent.to_string().contains("reached the output limit"),
                "{sent}"
            );
            if dialect == ToolDialect::Anthropic {
                // Both ids are answered. A call with no result is a 400.
                assert_eq!(sent[2]["content"][0]["tool_use_id"], json!("a"));
                assert_eq!(sent[3]["content"][0]["tool_use_id"], json!("b"));
            }
        }
    }

    #[test]
    fn a_finished_call_is_run_even_when_the_words_after_it_were_cut() {
        let provider = MockProvider::new(
            ToolDialect::Text,
            vec![
                Some(ProviderResponse {
                    stop_reason: "length".to_string(),
                    ..ProviderResponse::text(format!("{}and then I", call_block("ping")))
                }),
                Some(ProviderResponse::text("Got pong.")),
            ],
        );
        let (agent, dispatcher) = fixture(ping());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");

        runner.run(&[], "turn", None).expect("a turn");
        assert!(contents(&provider.call(1).messages).contains(&"[Tool:ping] pong".to_string()));
    }

    /// Claude signs its reasoning for the request that produced it: the system
    /// prompt, the tools, and everything said before.
    #[test]
    fn what_a_turn_opens_with_is_held_so_that_replayed_reasoning_stays_valid() {
        let signed = |id: &str, name: &str| {
            let raw = json!({"content": [
                {"type": "thinking", "thinking": "", "signature": id},
                {"type": "tool_use", "id": id, "name": name, "input": {}},
            ]});
            Some(ProviderResponse {
                raw,
                ..native(&[(id, name)])
            })
        };
        let provider = MockProvider::new(
            ToolDialect::Anthropic,
            vec![
                signed("one", "ping"),
                signed("two", "unlock"),
                signed("three", "ping"),
                Some(ProviderResponse::text("Done.")),
            ],
        );
        let (agent, dispatcher) = fixture(vec![spec("ping", "pong"), spec("unlock", "open")]);
        // Memory written during the turn would reach the prompt this way, and
        // loading a skill would unlock a tool this way.
        let requests = AtomicUsize::new(0);
        let drifting = |_: &Agent, history: &[Value], _: &str| {
            let request = requests.fetch_add(1, Ordering::SeqCst);
            let mut messages = vec![json!({"role": "system", "content": format!("v{request}")})];
            messages.extend(history.iter().cloned());
            Ok(messages)
        };
        let mut runner = AgentRunner::new(&agent, &provider, drifting, &dispatcher, "BASE")
            .with_tools(|| {
                let mut tools = vec![spec("ping", "pong"), spec("unlock", "open")];
                if requests.load(Ordering::SeqCst) > 2 {
                    tools.push(spec("extra", "new"));
                }
                tools
            });

        // Restored between steps, because a run may be suspended between them.
        assert_eq!(
            step_to_completion(&mut runner, &dispatcher, TurnReason::Completed).expect("a turn"),
            "Done."
        );
        let signatures = |request: usize| -> Vec<String> {
            let sent = provider.call(request).messages;
            assert_eq!(sent[0]["content"], json!("v0"), "request {request}");
            sent.iter()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .filter_map(|block| block["signature"].as_str().map(str::to_string))
                .collect()
        };
        assert_eq!(signatures(1), ["one"]);
        assert!(
            signatures(2).is_empty(),
            "the tools changed, so nothing signed under the old ones may go back"
        );
        assert_eq!(
            signatures(3),
            ["three"],
            "what is signed under the new tools is good from there on"
        );
    }

    #[test]
    fn a_request_never_ends_on_the_agents_own_words() {
        let provider = MockProvider::text(&["More."]);
        let (agent, dispatcher) = fixture(Vec::new());
        let mut runner = AgentRunner::new(&agent, &provider, messages_for, &dispatcher, "BASE");
        let mine = json!({"role": "assistant", "content": "So far so good."});
        let theirs = json!({"role": "user", "content": "[Bob] Go on."});

        runner
            .run(std::slice::from_ref(&mine), "turn", None)
            .expect("a turn");
        assert_eq!(
            provider.call(0).messages[1..],
            [
                mine.clone(),
                json!({"role": "user", "content": CONTINUE_PROMPT})
            ]
        );
        runner
            .run(&[mine, theirs.clone()], "turn", None)
            .expect("a turn");
        assert_eq!(provider.call(1).messages.last(), Some(&theirs));
        runner.run(&[], "turn", None).expect("a turn");
        assert_eq!(provider.call(2).messages.len(), 1, "nothing was said yet");
    }
}
