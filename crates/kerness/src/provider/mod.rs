//! LLM backends and the shape of what they answer.
//!
//! A backend is anything that implements [`Provider`]. The trait supplies the
//! parts every backend shares — the retry budget, the empty-reply guard, and
//! the one-way fallback from native tool calling to the text protocol — so a
//! new backend only has to write one request and read one response.
//!
//! The built-in backends send what their caller asked for and nothing else. A
//! sampling setting nobody chose is left out rather than filled in, because
//! models disagree about which ones they accept: current Claude models answer a
//! `temperature` with a 400, whatever its value.

mod assemble;
mod claude;
mod custom;
mod messages;
mod openai;
mod openrouter;
mod registry;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::http::{self, Headers};
use crate::logging;
use crate::pyfmt;
use crate::stream;
use crate::tooling::{ToolCall, ToolSpec};
use crate::toolschema::{parse_openai_tool_calls, tool_schemas, ToolDialect};
use crate::usage;
use crate::utils::keyword_in_text;

use assemble::{Assemble, ChatChunks};

pub use claude::{
    ClaudeConfig, ClaudeCredential, ClaudeProvider, CLAUDE_BASE_URL, DEFAULT_CLAUDE_MAX_TOKENS,
};
pub use custom::{CustomConfig, CustomProvider};
pub use messages::convert_messages_for_claude;
pub use openai::{OpenAiConfig, OpenAiProvider, OPENAI_BASE_URL};
pub use openrouter::{OpenRouterConfig, OpenRouterProvider, OPENROUTER_BASE_URL};
pub use registry::{connect, fallback_model, known_providers, ModelRef, MODEL_VARIABLE};

/// The request defaults every built-in backend starts from.
///
/// Named rather than written into each `Default` impl because the bindings
/// declare the same values a second time, as the defaults of the Python
/// constructors. Two literals for one contract drift apart silently; a
/// constant both sides name cannot. This is the rule the base URLs already
/// follow.
///
/// Ten minutes, because the wait covers the whole reply: a model that thinks
/// before it answers a long prompt passes a minute routinely, and giving up on
/// one costs the tokens it had already produced.
pub const DEFAULT_REQUEST_TIMEOUT_SEC: u64 = 600;
/// Extra attempts after the first, so this many retries means this many + 1 calls.
pub const DEFAULT_RETRIES: u32 = 2;
/// Seconds to wait before the first retry; later waits grow by this amount.
pub const DEFAULT_BACKOFF_SEC: f64 = 2.0;

/// The longest wait a service may ask for and get.
///
/// Past this the request is retried on the ordinary schedule instead. A run
/// that goes silent for ten minutes on a header's say-so is worse than one that
/// reports the limit it hit.
const MAX_RETRY_AFTER_SEC: u64 = 60;

/// How hard the model should think before answering.
///
/// A closed set rather than a string, so a misspelling is caught where it is
/// written instead of becoming a 400 on the first turn. Not every backend
/// accepts every level — Anthropic has no `minimal`, and a model with no
/// reasoning mode at all rejects the parameter outright — which is what
/// [`Provider::note_reasoning_effort_rejected`] is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    /// The level an agent reasons at when its caller names none.
    #[default]
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    /// The name this level is written with, and sent as.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasoningEffort::Minimal => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
            ReasoningEffort::Max => "max",
        }
    }

    /// Read a level from its written name.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "minimal" => Ok(ReasoningEffort::Minimal),
            "low" => Ok(ReasoningEffort::Low),
            "medium" => Ok(ReasoningEffort::Medium),
            "high" => Ok(ReasoningEffort::High),
            "xhigh" => Ok(ReasoningEffort::XHigh),
            "max" => Ok(ReasoningEffort::Max),
            other => Err(Error::Value(format!(
                "Unknown reasoning effort {}. Expected 'minimal', 'low', \
                 'medium', 'high', 'xhigh', or 'max'.",
                pyfmt::repr_str(other)
            ))),
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One reply from a provider, normalized across backends.
///
/// Every field above `content` is optional detail a caller may want and the
/// framework mostly does not read: `raw` is the untouched response body,
/// `usage` is whatever token counts the backend reported, and `structured`
/// holds the decoded JSON when the caller asked for structured output. Keeping
/// them means a caller never has to re-issue a request to see something the
/// provider already sent.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProviderResponse {
    /// The text the model produced. Empty on a pure tool-calling turn.
    pub content: String,
    /// The model that answered, as the backend named it.
    pub model: String,
    /// Token counts as reported, unchanged. Run accounting derives a separate
    /// [`crate::usage::NormalizedUsage`] without discarding backend detail.
    pub usage: Map<String, Value>,
    /// The response body, untouched.
    pub raw: Value,
    /// The decoded JSON body when structured output was requested.
    pub structured: Option<Value>,
    /// Tool calls the model made, in the order it made them.
    pub tool_calls: Vec<ToolCall>,
    /// Why the model stopped, as the backend named it.
    pub stop_reason: String,
}

impl ProviderResponse {
    /// A plain text reply, with no tool calls and no backend detail.
    pub fn text(content: impl Into<String>) -> Self {
        ProviderResponse {
            content: content.into(),
            ..ProviderResponse::default()
        }
    }

    /// Whether the model ran out of room rather than out of things to say.
    ///
    /// What such a reply ends with is not what the model meant to end with. Its
    /// text is only short; its last tool call may be missing half its
    /// arguments and still parse.
    pub fn cut_off(&self) -> bool {
        matches!(
            self.stop_reason.as_str(),
            "length" | "max_tokens" | "model_context_window_exceeded"
        )
    }
}

/// The state [`Provider`]'s supplied methods keep, which a trait cannot hold.
///
/// Every backend owns one and hands it back from [`Provider::base`]. The
/// degrade latches are atomic rather than behind a lock because each only ever
/// moves in one direction, so a racing pair of turns cannot disagree about
/// where any of them ended up.
#[derive(Debug)]
pub struct ProviderBase {
    retries: u32,
    backoff_sec: f64,
    interval_sec: Option<f64>,
    context_window: Option<usize>,
    native_tools_disabled: AtomicBool,
    reasoning_effort_disabled: AtomicBool,
    prompt_cache_disabled: AtomicBool,
    streaming_disabled: AtomicBool,
}

impl ProviderBase {
    /// *retries* is the number of **extra** attempts, so `0` still calls once.
    pub fn new(retries: u32, backoff_sec: f64, interval_sec: Option<f64>) -> Self {
        ProviderBase {
            retries,
            backoff_sec,
            interval_sec,
            context_window: None,
            native_tools_disabled: AtomicBool::new(false),
            reasoning_effort_disabled: AtomicBool::new(false),
            prompt_cache_disabled: AtomicBool::new(false),
            streaming_disabled: AtomicBool::new(false),
        }
    }

    /// Declare how many tokens this backend's model can hold.
    ///
    /// Answered by [`Provider::context_window`], and the reason the four
    /// built-in backends can answer it at all. A builder rather than a
    /// constructor argument so that the caller who does not know the figure —
    /// which is most of them — writes nothing.
    pub fn with_context_window(mut self, tokens: Option<usize>) -> Self {
        self.context_window = tokens;
        self
    }

    /// Whether to mark the prompt for caching.
    fn caches_prompts(&self) -> bool {
        !self.prompt_cache_disabled.load(Ordering::Relaxed)
    }

    /// Whether this reply should arrive as it is written.
    fn streams(&self) -> bool {
        !self.streaming_disabled.load(Ordering::Relaxed) && stream::listening() && http::streams()
    }

    /// Stop sending a part of the request the framework added on its own
    /// account, if *error* names one, and report whether it did.
    ///
    /// The caller never asked for a cache marker or for a stream, so a gateway
    /// that knows neither word is not a problem to report to them. True once
    /// per part, for the reason [`Provider::note_reasoning_effort_rejected`]
    /// gives.
    fn note_extra_rejected(&self, provider: &str, error: &Error) -> bool {
        let Some((status_code, body)) = interpretable_refusal(error) else {
            return false;
        };
        let parts: [(&str, &[&str], &AtomicBool); 2] = [
            (
                "prompt caching",
                &["cache_control"],
                &self.prompt_cache_disabled,
            ),
            (
                "streaming",
                &["stream", "stream_options"],
                &self.streaming_disabled,
            ),
        ];
        for (what, names, latch) in parts {
            if names.iter().any(|name| keyword_in_text(&body, name))
                && !latch.swap(true, Ordering::Relaxed)
            {
                logging::warning(&format!(
                    "Provider {provider} rejected {what} (HTTP {status_code}: {}); \
                     leaving it out for the rest of this session.",
                    excerpt(error)
                ));
                return true;
            }
        }
        false
    }

    /// Seconds to wait before the attempt that follows failure number
    /// *failures*.
    fn wait_after(&self, failures: u32, error: &Error) -> f64 {
        let scheduled = match self.interval_sec {
            Some(fixed) if fixed > 0.0 => fixed,
            _ => self.backoff_sec * f64::from(failures),
        };
        let asked = match error {
            Error::ProviderHttp {
                retry_after_sec: Some(seconds),
                ..
            } if *seconds <= MAX_RETRY_AFTER_SEC => *seconds as f64,
            _ => 0.0,
        };
        scheduled.max(asked)
    }
}

impl Default for ProviderBase {
    fn default() -> Self {
        ProviderBase::new(DEFAULT_RETRIES, DEFAULT_BACKOFF_SEC, None)
    }
}

/// An LLM backend.
///
/// Implementors write [`Provider::chat`] — one request, one response — and
/// declare which native tool dialect they speak. Everything else is supplied.
pub trait Provider: Send + Sync {
    /// What to call this backend in a log line.
    fn name(&self) -> &str;

    /// The retry budget and degrade latch this backend owns.
    fn base(&self) -> &ProviderBase;

    /// Send one chat request.
    ///
    /// *tools* arrives only when the effective dialect can carry it, so an
    /// implementation never has to re-check that latch. *effort* arrives as the
    /// agent asked for it and still has to be run through
    /// [`Provider::effective_effort`], because whether the endpoint will take
    /// it is only known once it has refused it.
    fn chat(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Result<ProviderResponse>;

    /// The dialect this backend speaks natively.
    fn tool_dialect(&self) -> ToolDialect {
        ToolDialect::Text
    }

    /// How many tokens *model* can hold, or `None` when nobody has said.
    ///
    /// The session takes the smaller of this and its own `max_context_tokens`,
    /// so a mixed-provider session compacts each agent against the window its
    /// own model actually has instead of one figure for all of them.
    ///
    /// The framework ships no table of published window sizes. A table is wrong
    /// the week a vendor changes one and wrong silently, and it would have to be
    /// maintained for models the framework has never heard of. The built-in
    /// backends answer from the figure their config was given; a caller with a
    /// model registry of their own overrides this and answers from that.
    fn context_window(&self, model: &str) -> Option<usize> {
        supplied_context_window(self, model)
    }

    /// Whether [`Provider::chat`] can actually carry tool specs.
    ///
    /// Always true for a Rust implementation, whose signature says so. The
    /// Python bindings answer it by inspecting the subclass's `chat`, which is
    /// what keeps hand-written test doubles working untouched.
    fn accepts_tools(&self) -> bool {
        true
    }

    /// The dialect to actually use.
    ///
    /// Three tiers, checked in order and never sniffing a successful response
    /// body: the one-way degrade latch, then the declared dialect, then the
    /// capability answer from [`Provider::accepts_tools`].
    fn effective_dialect(&self) -> ToolDialect {
        supplied_effective_dialect(self)
    }

    /// The effort to actually send, or `None` once this provider has been
    /// latched down by [`Provider::note_reasoning_effort_rejected`].
    ///
    /// The counterpart of [`Provider::effective_dialect`], and read at the same
    /// point: while the payload is being built.
    fn effective_effort(&self, effort: ReasoningEffort) -> Option<ReasoningEffort> {
        supplied_effective_effort(self, effort)
    }

    /// Latch this provider down to the text protocol if *error* means "no tool
    /// support", and report whether it fired.
    ///
    /// One-way: once dropped, the provider never re-attempts native calling for
    /// the rest of its life. Flipping back would put two dialects in one
    /// conversation.
    fn note_native_tools_rejected(&self, error: &Error) -> bool {
        supplied_note_native_tools_rejected(self, error)
    }

    /// Latch this provider's reasoning effort off if *error* means "no such
    /// parameter", and report whether it fired.
    ///
    /// One-way, and false on every call after the first: the retry that follows
    /// sends the same arguments, so a latch that reported itself twice would be
    /// a loop rather than a fallback.
    fn note_reasoning_effort_rejected(&self, error: &Error) -> bool {
        supplied_note_reasoning_effort_rejected(self, error)
    }

    /// Send a chat request, retrying a failure that could end differently.
    ///
    /// *purpose* names the call in the failure message. An endpoint that
    /// rejects the tool schemas, or the effort level, is asked again at once
    /// without the part it refused rather than failing the turn. A failure that
    /// would repeat itself — a bad key, a refusal — is reported at once.
    fn chat_with_retries(
        &self,
        model: &str,
        messages: &[Value],
        purpose: &str,
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        supplied_chat_with_retries(self, model, messages, purpose, tools, effort)
    }

    /// Call [`Provider::chat`], passing *tools* only when they can be used.
    fn chat_dispatch(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        supplied_chat_dispatch(self, model, messages, tools, effort)
    }
}

// The supplied methods, written once as free functions so they can be run
// against a provider without being the thing that provider's own method calls.
// The Python bindings need exactly that: `Provider.effective_dialect` in Python
// has to forward down here, and what it forwards to cannot be the trait method
// it is standing in for.

/// The body of [`Provider::effective_dialect`].
pub fn supplied_effective_dialect<P: Provider + ?Sized>(provider: &P) -> ToolDialect {
    if provider
        .base()
        .native_tools_disabled
        .load(Ordering::Relaxed)
    {
        return ToolDialect::Text;
    }
    let declared = provider.tool_dialect();
    if declared == ToolDialect::Text || !provider.accepts_tools() {
        return ToolDialect::Text;
    }
    declared
}

/// The body of [`Provider::context_window`].
///
/// *model* goes unread here: a [`ProviderBase`] holds one figure, and a backend
/// that serves several models with different windows is a backend whose owner
/// overrides the trait method.
pub fn supplied_context_window<P: Provider + ?Sized>(provider: &P, model: &str) -> Option<usize> {
    let _ = model;
    provider.base().context_window
}

/// The body of [`Provider::effective_effort`].
pub fn supplied_effective_effort<P: Provider + ?Sized>(
    provider: &P,
    effort: ReasoningEffort,
) -> Option<ReasoningEffort> {
    if provider
        .base()
        .reasoning_effort_disabled
        .load(Ordering::Relaxed)
    {
        return None;
    }
    Some(effort)
}

/// The status and lowercased body of a refusal the latches can interpret, or
/// `None` for anything else.
///
/// Only these three codes mean "your request"; a 500 or a timeout says nothing
/// about whether the parameter is supported, and latching on one would degrade
/// a session for the rest of its life over a blip. The body is lowercased once
/// here because each caller only goes on to look for a substring in it.
fn interpretable_refusal(error: &Error) -> Option<(u16, String)> {
    let Error::ProviderHttp {
        status_code, body, ..
    } = error
    else {
        return None;
    };
    matches!(status_code, 400 | 404 | 422).then(|| (*status_code, body.to_lowercase()))
}

/// The start of what the endpoint said, for a log line.
///
/// A latch acts on a guess about what a message meant. Quoting the message is
/// what lets a reader notice a wrong one.
fn excerpt(error: &Error) -> String {
    let Error::ProviderHttp { body, .. } = error else {
        return error.to_string();
    };
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    match body.char_indices().nth(200) {
        Some((end, _)) => format!("{}...", &body[..end]),
        None => body,
    }
}

/// Names that appear in a complaint about the *conversation* — a result with no
/// call before it, a call whose result never came — or about one badly written
/// call. All of them come from an endpoint that supports tools, so none is a
/// reason to stop offering any.
const NOT_ABOUT_SUPPORT: [&str; 6] = [
    "tool_result",
    "tool_use_id",
    "tool_call_id",
    "role 'tool'",
    "role \\\"tool\\\"",
    "tool_use_failed",
];

/// The body of [`Provider::note_native_tools_rejected`].
pub fn supplied_note_native_tools_rejected<P: Provider + ?Sized>(
    provider: &P,
    error: &Error,
) -> bool {
    let Some((status_code, body)) = interpretable_refusal(error) else {
        return false;
    };
    if !body.contains("tool") || NOT_ABOUT_SUPPORT.iter().any(|name| body.contains(name)) {
        return false;
    }
    logging::warning(&format!(
        "Provider {} rejected native tool calling (HTTP {status_code}: {}); \
         falling back to the text protocol for the rest of this session.",
        provider.name(),
        excerpt(error)
    ));
    provider
        .base()
        .native_tools_disabled
        .store(true, Ordering::Relaxed);
    true
}

/// The body of [`Provider::note_reasoning_effort_rejected`].
pub fn supplied_note_reasoning_effort_rejected<P: Provider + ?Sized>(
    provider: &P,
    error: &Error,
) -> bool {
    let Some((status_code, body)) = interpretable_refusal(error) else {
        return false;
    };
    // The four backends spell the parameter four ways, so the refusal is
    // recognised by any of them rather than by one canonical name.
    let names_the_parameter = ["reasoning_effort", "output_config", "effort", "reasoning"]
        .iter()
        .any(|name| body.contains(name));
    if !names_the_parameter {
        return false;
    }
    // `swap` rather than `store`: the retry that follows a `true` sends the
    // same arguments back, so reporting the latch twice would recurse.
    if provider
        .base()
        .reasoning_effort_disabled
        .swap(true, Ordering::Relaxed)
    {
        return false;
    }
    logging::warning(&format!(
        "Provider {} rejected the reasoning effort parameter (HTTP {status_code}: {}); \
         omitting it for the rest of this session.",
        provider.name(),
        excerpt(error)
    ));
    true
}

/// The body of [`Provider::chat_with_retries`].
pub fn supplied_chat_with_retries<P: Provider + ?Sized>(
    provider: &P,
    model: &str,
    messages: &[Value],
    purpose: &str,
    tools: Option<&[ToolSpec]>,
    effort: ReasoningEffort,
) -> Result<ProviderResponse> {
    let base = provider.base();
    let mut tools = tools.filter(|tools| !tools.is_empty());
    let mut dropped_effort = false;
    let mut failures = 0;
    if stream::stopped() {
        return Err(stream::given_up());
    }
    loop {
        let answer = usage::observe_provider_call(provider.name(), model, purpose, || {
            provider.chat_dispatch(model, messages, tools, effort)
        });
        let error = match answer {
            // A native tool-use response legitimately carries empty text, so
            // emptiness is only an error when there is no tool call either.
            Ok(response)
                if response.content.trim().is_empty() && response.tool_calls.is_empty() =>
            {
                let error = empty_reply(&response, model, purpose);
                if response.cut_off() {
                    // The same request would run into the same limit, at the
                    // same price.
                    return Err(error);
                }
                error
            }
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        // Whatever a listener saw of this attempt belongs to no reply.
        stream::discard();
        if usage::calls_are_over() || stream::stopped() {
            return Err(error);
        }

        // A refused part is left out and the request sent again at once. This
        // spends nothing from the retry budget: the endpoint answered, and
        // waiting would not change what it said. Tools go first, so a body
        // naming both drops the schemas, and the level gets its own turn if the
        // next attempt fails the same way. Each is tried once per call even if
        // an overridden latch says yes for ever.
        if error.is_provider() {
            if tools.is_some() && provider.note_native_tools_rejected(&error) {
                tools = None;
                continue;
            }
            if !dropped_effort && provider.note_reasoning_effort_rejected(&error) {
                dropped_effort = true;
                continue;
            }
            if base.note_extra_rejected(provider.name(), &error) {
                continue;
            }
        }

        if failures < base.retries && error.is_transient() {
            failures += 1;
            let wait = base.wait_after(failures, &error);
            if wait > 0.0 {
                stream::pause(Duration::from_secs_f64(wait));
            }
            if stream::stopped() {
                return Err(error);
            }
            continue;
        }
        if error.is_provider() {
            return Err(error);
        }
        logging::warning(&format!("Provider failed for {purpose}: {error}"));
        return Err(Error::provider(format!(
            "All retries exhausted for {purpose}: {error}"
        )));
    }
}

/// Describe a reply with nothing in it, and what to do about the one kind the
/// caller can fix.
fn empty_reply(response: &ProviderResponse, model: &str, purpose: &str) -> Error {
    let mut message = format!("Empty response from {model} for {purpose}");
    if !response.stop_reason.is_empty() {
        message.push_str(&format!(" (stop reason: {})", response.stop_reason));
    }
    if response.cut_off() {
        message.push_str(
            ". The model spent its whole output limit before writing an answer; raise max_tokens.",
        );
    }
    Error::ProviderEmpty(message)
}

/// The body of [`Provider::chat_dispatch`].
pub fn supplied_chat_dispatch<P: Provider + ?Sized>(
    provider: &P,
    model: &str,
    messages: &[Value],
    tools: Option<&[ToolSpec]>,
    effort: ReasoningEffort,
) -> Result<ProviderResponse> {
    usage::observe_attempt(provider.name(), model, || {
        if tools.is_some_and(|tools| !tools.is_empty())
            && provider.effective_dialect() != ToolDialect::Text
        {
            return provider.chat(model, messages, tools, effort);
        }
        provider.chat(model, messages, None, effort)
    })
}

/// The body every OpenAI-compatible endpoint takes, before the parts that
/// differ between backends.
///
/// *max_tokens* is a pair because the endpoints disagree about the name of the
/// limit as well as about whether it is required.
fn chat_completions_payload(
    model: &str,
    messages: &[Value],
    temperature: Option<f64>,
    top_p: Option<f64>,
    max_tokens: (&str, Option<i64>),
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("model".to_string(), json!(model));
    payload.insert(
        "messages".to_string(),
        Value::Array(messages::merged(messages)),
    );
    payload.insert("stream".to_string(), json!(false));
    for (name, value) in [
        ("temperature", temperature.map(|value| json!(value))),
        ("top_p", top_p.map(|value| json!(value))),
        (max_tokens.0, max_tokens.1.map(|value| json!(value))),
    ] {
        if let Some(value) = value {
            payload.insert(name.to_string(), value);
        }
    }
    payload
}

/// Send *payload* and return the reply as one body, showing it to whoever is
/// listening as it is written.
fn request<A: Assemble>(
    base: &ProviderBase,
    url: &str,
    mut payload: Map<String, Value>,
    headers: &Headers,
    timeout_sec: u64,
) -> Result<Value> {
    if !base.streams() {
        return http::post_json(url, &Value::Object(payload), headers, timeout_sec);
    }
    A::request(&mut payload);
    let mut reply = A::default();
    let whole = http::post_events(
        url,
        &Value::Object(payload),
        headers,
        timeout_sec,
        &mut |data| {
            // A transport of the host's need not ask.
            if stream::stopped() {
                return Err(stream::given_up());
            }
            reply.event(data)
        },
    )?;
    match whole {
        Some(body) => Ok(body),
        None => reply.finish().ok_or_else(|| Error::ProviderNetwork {
            url: url.to_string(),
            cause: "the connection closed before the reply was complete".to_string(),
        }),
    }
}

/// The headers of a request with the caller's own merged over them.
fn with_extra_headers(mut headers: Headers, extra: &Headers) -> Headers {
    for (name, value) in extra {
        match headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            Some(slot) => slot.1 = value.clone(),
            None => headers.push((name.clone(), value.clone())),
        }
    }
    headers
}

/// The `Bearer` credential header, plus the JSON content type.
///
/// A server that wants no key gets no credential. A bare `Bearer` with nothing
/// after it is not one, and some proxies answer it with a 401.
fn bearer_headers(token: &str) -> Headers {
    let mut headers = Headers::new();
    if !token.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    headers
}

/// A body that is not the shape the API documents.
///
/// Refusing it is the point: a [`ProviderResponse`] carrying junk would be put
/// in front of a model on the next turn.
fn unexpected_response(model: &str, response: &Value) -> Error {
    Error::provider(format!(
        "Unexpected response structure from {model}: {}",
        pyfmt::repr(response)
    ))
}

/// Some gateways return an error envelope with a successful HTTP status.
/// Keep its code, message, and vendor metadata without inventing an HTTP status.
fn check_api_error(response: &Value, model: &str) -> Result<()> {
    if response.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Error::provider(format!(
            "API error from {model}: {}",
            pyfmt::repr(response)
        )));
    }
    Ok(())
}

fn rejected_response(model: &str, response: &Value, reason: &str) -> Error {
    Error::ProviderRefused(format!(
        "Provider response from {model} indicates {reason}: {}",
        pyfmt::repr(response)
    ))
}

/// The model the backend says answered, which is not always the one asked for.
fn answering_model(response: &Value, requested: &str) -> String {
    response
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(requested)
        .to_string()
}

/// Reported token counts, or nothing when the backend sent none.
fn reported_usage(response: &Value) -> Map<String, Value> {
    response
        .get("usage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Read content, tool calls, and stop reason from an OpenAI-shaped body.
///
/// `content` is null on a pure tool-call turn, which is why it is coerced
/// rather than indexed strictly.
fn openai_response(response: &Value, model: &str) -> Result<(String, Vec<ToolCall>, String)> {
    check_api_error(response, model)?;
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| unexpected_response(model, response))?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if finish_reason == "content_filter" {
        return Err(rejected_response(model, response, &finish_reason));
    }
    let message = choice
        .get("message")
        .filter(|message| message.is_object())
        .ok_or_else(|| unexpected_response(model, response))?;
    let refusal = message
        .get("refusal")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
        || message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "refusal"));
    if refusal {
        return Err(rejected_response(model, response, "refusal"));
    }

    let tool_calls = parse_openai_tool_calls(message);
    let content = message.get("content").filter(|content| !content.is_null());
    if content.is_none() && tool_calls.is_empty() {
        return Err(unexpected_response(model, response));
    }
    let content = content.map(message_text).unwrap_or_default();
    Ok((content, tool_calls, finish_reason))
}

/// The text of a message whose content is a string, or a list of parts among
/// which some vendors put the model's reasoning beside its answer.
fn message_text(content: &Value) -> String {
    let text = match content {
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
        other => other.as_str().unwrap_or_default().to_string(),
    };
    text.trim().to_string()
}

/// POST a chat-completions payload and read the reply into a response.
///
/// Three backends speak this protocol — OpenAI, OpenRouter, and any
/// OpenAI-compatible endpoint — and they differ only in what they put *into*
/// the payload and the headers. The URL, the request, and the decode are the
/// same in all three, and `structured` is the one field they do not agree on:
/// only [`OpenAiProvider`] asks for a schema, so it is left `None` here and
/// filled in by the one caller that wants it.
fn post_chat_completions(
    base: &ProviderBase,
    base_url: &str,
    payload: Map<String, Value>,
    headers: &Headers,
    timeout_sec: u64,
    model: &str,
) -> Result<ProviderResponse> {
    let url = format!("{base_url}/chat/completions");
    let response = request::<ChatChunks>(base, &url, payload, headers, timeout_sec)?;
    let (content, tool_calls, stop_reason) = openai_response(&response, model)?;
    Ok(ProviderResponse {
        content,
        model: answering_model(&response, model),
        usage: reported_usage(&response),
        structured: None,
        tool_calls,
        stop_reason,
        raw: response,
    })
}

/// Join the text blocks of a Claude response.
///
/// A response that is only `tool_use` blocks has no text at all, which is
/// legitimate — so an empty result is an error only when no tool was called.
fn anthropic_text(response: &Value, model: &str, tool_calls: &[ToolCall]) -> Result<String> {
    check_api_error(response, model)?;
    if response["stop_reason"] == "refusal" {
        return Err(rejected_response(model, response, "refusal"));
    }
    let blocks = response
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| unexpected_response(model, response))?;
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|block| {
            block.is_object()
                && block.get("type").and_then(Value::as_str).unwrap_or("text") == "text"
        })
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    if parts.is_empty() && tool_calls.is_empty() {
        return Err(unexpected_response(model, response));
    }
    Ok(parts.join("\n").trim().to_string())
}

/// Add the native tool schemas to *payload*, or leave it alone when there is
/// nothing to send.
///
/// An empty `tools: []` is a 400 at OpenAI, and a latched provider offering
/// schemas again would earn the same 400 every turn.
fn attach_tool_schemas(
    payload: &mut Map<String, Value>,
    dialect: ToolDialect,
    tools: Option<&[ToolSpec]>,
) {
    if let Some(schemas) = tool_schemas(dialect, tools.unwrap_or(&[])) {
        payload.insert("tools".to_string(), Value::Array(schemas));
    }
}

/// Add the effort level to *payload* in the OpenAI spelling, shared by the two
/// backends that speak chat-completions natively.
///
/// `None` means this endpoint has already refused the parameter, so the key is
/// left off entirely rather than sent with a placeholder.
fn attach_reasoning_effort(payload: &mut Map<String, Value>, effort: Option<ReasoningEffort>) {
    if let Some(effort) = effort {
        payload.insert("reasoning_effort".to_string(), json!(effort.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    use serde_json::json;

    use super::*;
    use crate::http::{self, Headers, HttpTransport};
    use crate::tooling::Arguments;

    /// One captured request.
    struct Call {
        url: String,
        payload: Value,
        headers: Headers,
    }

    /// A transport that records what was sent and replays canned answers.
    ///
    /// The last queued answer repeats, so a test that only cares about the
    /// request queues one reply and calls as often as it likes.
    struct Recorder {
        calls: Mutex<Vec<Call>>,
        replies: Mutex<VecDeque<Result<Value>>>,
    }

    impl HttpTransport for Recorder {
        fn post_json(
            &self,
            url: &str,
            payload: &Value,
            headers: &Headers,
            _timeout_sec: u64,
        ) -> Result<Value> {
            self.calls.lock().unwrap().push(Call {
                url: url.to_string(),
                payload: payload.clone(),
                headers: headers.clone(),
            });
            let mut replies = self.replies.lock().unwrap();
            let reply = replies.front().expect("no reply queued").clone();
            if replies.len() > 1 {
                replies.pop_front();
            }
            reply
        }
    }

    impl Recorder {
        fn count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        /// The most recent request, as `(url, payload, headers)`.
        fn last(&self) -> (String, Value, Headers) {
            let calls = self.calls.lock().unwrap();
            let call = calls.last().expect("no request was sent");
            (call.url.clone(), call.payload.clone(), call.headers.clone())
        }

        fn payload(&self) -> Value {
            self.last().1
        }

        fn header(&self, name: &str) -> Option<String> {
            self.last()
                .2
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// The transport is process-global, so provider tests take turns.
    fn take_the_transport() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn install(replies: Vec<Result<Value>>) -> (MutexGuard<'static, ()>, Arc<Recorder>) {
        let guard = take_the_transport();
        let recorder = Arc::new(Recorder {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        });
        http::set_transport(recorder.clone());
        (guard, recorder)
    }

    /// The OpenAI-shaped envelope every chat-completions mock has to return.
    fn reply(content: &str, model: &str, usage: Value) -> Result<Value> {
        Ok(json!({
            "choices": [{"message": {"content": content}}],
            "model": model,
            "usage": usage,
        }))
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn cmd_spec() -> ToolSpec {
        ToolSpec::new(
            "cmd",
            "Run a shell command.",
            json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            Arc::new(|_: &Arguments, _: &str| Ok(String::new())),
        )
    }

    fn openrouter(api_key: &str) -> OpenRouterProvider {
        OpenRouterProvider::new(OpenRouterConfig {
            api_key: api_key.to_string(),
            ..OpenRouterConfig::default()
        })
    }

    fn openai(api_key: &str) -> OpenAiProvider {
        OpenAiProvider::new(OpenAiConfig {
            api_key: api_key.to_string(),
            ..OpenAiConfig::default()
        })
        .unwrap()
    }

    fn claude(api_key: &str) -> ClaudeProvider {
        ClaudeProvider::new(ClaudeConfig {
            credential: ClaudeCredential::ApiKey(api_key.to_string()),
            ..ClaudeConfig::default()
        })
    }

    fn custom(url: &str) -> CustomProvider {
        CustomProvider::new(CustomConfig {
            url: url.to_string(),
            api_key: "sk-test".to_string(),
            ..CustomConfig::default()
        })
    }

    #[test]
    fn only_content_is_required() {
        let bare = ProviderResponse::text("hi");
        assert_eq!(bare.content, "hi");
        assert_eq!(bare.model, "");
        assert!(bare.usage.is_empty());
        assert_eq!(
            usage::NormalizedUsage::from_reported(&bare.usage),
            usage::NormalizedUsage::default()
        );
        assert_eq!(bare.raw, Value::Null);
        assert_eq!(bare.structured, None);
    }

    #[test]
    fn openrouter_sends_its_attribution_and_reports_the_model_that_answered() {
        let (_guard, recorder) = install(vec![reply(
            "  parsed reply  ",
            "actual/model",
            json!({"prompt_tokens": 5}),
        )]);
        let provider = OpenRouterProvider::new(OpenRouterConfig {
            api_key: "sk-test".to_string(),
            app_name: "TestApp".to_string(),
            app_url: "http://test.com".to_string(),
            ..OpenRouterConfig::default()
        });
        let response = provider
            .chat("test/model", &[user("hi")], None, ReasoningEffort::High)
            .expect("the reply is well formed");

        let (url, payload, _) = recorder.last();
        assert!(url.contains("chat/completions"));
        assert_eq!(recorder.header("Authorization").unwrap(), "Bearer sk-test");
        assert_eq!(recorder.header("X-Title").unwrap(), "TestApp");
        assert_eq!(recorder.header("HTTP-Referer").unwrap(), "http://test.com");
        assert_eq!(payload["model"], json!("test/model"));
        assert_eq!(payload["messages"], json!([user("hi")]));

        assert_eq!(response.content, "parsed reply");
        assert_eq!(response.model, "actual/model");
        assert_eq!(response.usage["prompt_tokens"], json!(5));
        let counts = usage::NormalizedUsage::from_reported(&response.usage);
        assert_eq!(counts.input_tokens, Some(5));
        assert_eq!(counts.total_tokens, None);
        assert_eq!(response.raw["usage"], json!({"prompt_tokens": 5}));
    }

    #[test]
    fn a_plain_openai_turn_is_untouched() {
        let (_guard, recorder) = install(vec![reply("  openai reply  ", "gpt-4o", json!({}))]);
        let response = openai("sk-test")
            .chat("gpt-4o", &[user("hi")], None, ReasoningEffort::High)
            .expect("the reply is well formed");

        let (url, payload, _) = recorder.last();
        assert!(url.contains("api.openai.com"));
        assert!(url.contains("chat/completions"));
        assert_eq!(recorder.header("Authorization").unwrap(), "Bearer sk-test");
        assert_eq!(payload["model"], json!("gpt-4o"));
        assert_eq!(payload.get("response_format"), None);

        assert_eq!(response.content, "openai reply");
        assert_eq!(response.structured, None);
    }

    /// The schema pydantic emits for a two-field model, which is what the
    /// bindings hand down.
    fn answer_schema() -> Value {
        json!({
            "type": "object",
            "properties": {"answer": {"type": "string"}, "score": {"type": "integer"}},
            "required": ["answer", "score"],
        })
    }

    #[test]
    fn structured_output_builds_a_response_format() {
        let (_guard, recorder) = install(vec![reply(
            r#"{"answer":"yes","score":9}"#,
            "gpt-4o",
            json!({}),
        )]);
        let provider = OpenAiProvider::new(OpenAiConfig {
            api_key: "sk-test".to_string(),
            output_schema: Some(answer_schema()),
            output_schema_name: "my_schema".to_string(),
            ..OpenAiConfig::default()
        })
        .unwrap();
        provider
            .chat("gpt-4o", &[user("hi")], None, ReasoningEffort::High)
            .unwrap();

        let format = recorder.payload()["response_format"].clone();
        assert_eq!(format["type"], json!("json_schema"));
        assert_eq!(format["json_schema"]["name"], json!("my_schema"));
        assert_eq!(format["json_schema"]["strict"], json!(true));
        let schema = &format["json_schema"]["schema"];
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["answer", "score"]));
    }

    #[test]
    fn an_unnamed_schema_is_still_named() {
        let (_guard, recorder) = install(vec![reply(
            r#"{"answer":"yes","score":9}"#,
            "gpt-4o",
            json!({}),
        )]);
        OpenAiProvider::new(OpenAiConfig {
            api_key: "sk-test".to_string(),
            output_schema: Some(answer_schema()),
            ..OpenAiConfig::default()
        })
        .unwrap()
        .chat("gpt-4o", &[], None, ReasoningEffort::High)
        .unwrap();

        assert_eq!(
            recorder.payload()["response_format"]["json_schema"]["name"],
            json!("response_format")
        );
    }

    #[test]
    fn strict_mode_is_what_rewrites_the_schema() {
        for strict in [false, true] {
            let (_guard, recorder) =
                install(vec![reply(r#"{"answer":"yes"}"#, "gpt-4o", json!({}))]);
            OpenAiProvider::new(OpenAiConfig {
                api_key: "sk-test".to_string(),
                output_schema: Some(json!({
                    "type": "object",
                    "properties": {
                        "answer": {"type": "string"},
                        "note": {"type": ["string", "null"], "default": null},
                    },
                    "required": ["answer"],
                })),
                strict_json_schema: strict,
                ..OpenAiConfig::default()
            })
            .unwrap()
            .chat("gpt-4o", &[], None, ReasoningEffort::High)
            .unwrap();

            let format = recorder.payload()["response_format"]["json_schema"].clone();
            assert_eq!(format["strict"], json!(strict));
            let schema = &format["schema"];
            if strict {
                assert_eq!(schema["required"], json!(["answer", "note"]));
                assert_eq!(schema["additionalProperties"], json!(false));
                assert_eq!(schema["properties"]["note"].get("default"), None);
            } else {
                assert_eq!(schema["required"], json!(["answer"]));
                assert_eq!(schema.get("additionalProperties"), None);
                assert_eq!(schema["properties"]["note"]["default"], json!(null));
            }
        }
    }

    #[test]
    fn a_valid_reply_is_parsed_and_the_text_is_kept_beside_it() {
        let (_guard, _recorder) = install(vec![reply(
            r#"  {"answer":"ok","score":7}  "#,
            "gpt-4o",
            json!({}),
        )]);
        let response = OpenAiProvider::new(OpenAiConfig {
            api_key: "sk-test".to_string(),
            output_schema: Some(answer_schema()),
            ..OpenAiConfig::default()
        })
        .unwrap()
        .chat("gpt-4o", &[], None, ReasoningEffort::High)
        .unwrap();

        assert_eq!(response.content, r#"{"answer":"ok","score":7}"#);
        assert_eq!(
            response.structured,
            Some(json!({"answer": "ok", "score": 7}))
        );
    }

    #[test]
    fn a_reply_that_is_not_json_is_reported_with_the_response_shape() {
        for (content, stop_reason) in [("not json", ""), (r#"{"answer":"#, "length")] {
            let mut body = reply(content, "gpt-4o", json!({})).unwrap();
            body["choices"][0]["finish_reason"] = json!(stop_reason);
            let (_guard, _recorder) = install(vec![Ok(body)]);
            let error = OpenAiProvider::new(OpenAiConfig {
                api_key: "sk-test".to_string(),
                output_schema: Some(answer_schema()),
                ..OpenAiConfig::default()
            })
            .unwrap()
            .chat("gpt-4o", &[], None, ReasoningEffort::High)
            .expect_err("the body is not the schema");

            let message = error.to_string();
            assert!(
                message.starts_with("Structured output parsing failed for gpt-4o: "),
                "{message}"
            );
            let mut shape = json!({"keys": ["choices", "model", "usage"], "choice_count": 1});
            if !stop_reason.is_empty() {
                shape["finish_reason"] = json!(stop_reason);
            }
            assert!(
                message.ends_with(&format!("Response shape: {}", pyfmt::repr(&shape))),
                "{message}"
            );
        }
    }

    #[test]
    fn claude_takes_the_system_prompt_as_its_own_field() {
        let (_guard, recorder) = install(vec![Ok(json!({
            "content": [{"text": "  claude reply  "}],
            "model": "claude-sonnet-4-20250514",
            "usage": {"input_tokens": 10},
        }))]);
        let response = claude("sk-ant-test")
            .chat(
                "claude-sonnet-4-20250514",
                &[
                    json!({"role": "system", "content": "You are helpful."}),
                    user("hi"),
                ],
                None,
                ReasoningEffort::High,
            )
            .expect("the reply is well formed");

        let (url, payload, _) = recorder.last();
        assert!(url.contains("api.anthropic.com"));
        assert!(url.contains("/messages"));
        assert_eq!(recorder.header("x-api-key").unwrap(), "sk-ant-test");
        assert_eq!(recorder.header("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(payload["system"], json!("You are helpful."));
        assert_eq!(payload["messages"], json!([user("hi")]));

        assert_eq!(response.content, "claude reply");
    }

    #[test]
    fn an_oauth_credential_replaces_the_api_key_header() {
        let (_guard, recorder) = install(vec![Ok(json!({
            "content": [{"text": "reply"}],
            "model": "claude-sonnet-4-20250514",
            "usage": {},
        }))]);
        ClaudeProvider::new(ClaudeConfig {
            credential: ClaudeCredential::OAuth("oauth-token-456".to_string()),
            ..ClaudeConfig::default()
        })
        .chat(
            "claude-sonnet-4-20250514",
            &[user("hi")],
            None,
            ReasoningEffort::High,
        )
        .unwrap();

        assert_eq!(
            recorder.header("Authorization").unwrap(),
            "Bearer oauth-token-456"
        );
        assert_eq!(recorder.header("x-api-key"), None);
        assert_eq!(recorder.header("anthropic-version").unwrap(), "2023-06-01");
    }

    #[test]
    fn the_budget_is_spent_only_on_failure_and_then_reported() {
        use crate::usage::{BudgetExceeded, RunBudget, UsageCollector};

        let provider = OpenRouterProvider::new(OpenRouterConfig {
            api_key: "sk-test".to_string(),
            retries: 2,
            backoff_sec: 0.0,
            ..OpenRouterConfig::default()
        });
        let measured = || UsageCollector::new(RunBudget::default(), vec![]).unwrap();
        let run = |collector: &UsageCollector| {
            collector.provider_call("alice", provider.name(), "m", "test", || {
                provider.chat_with_retries("m", &[], "test", None, ReasoningEffort::High)
            })
        };
        let known_usage = json!({"prompt_tokens": 2, "completion_tokens": 3});
        let (guard, recorder) = install(vec![reply("ok", "m", known_usage.clone())]);
        let collector = measured();
        assert_eq!(run(&collector).unwrap().content, "ok");
        assert_eq!(recorder.count(), 1);
        let ledger = collector.snapshot();
        assert_eq!(ledger.totals.provider_operations, 1);
        assert_eq!(ledger.totals.failed_operations, 0);
        assert_eq!(ledger.totals.usage.total_tokens, Some(5));
        assert!(!ledger.records[0].opaque);
        assert_eq!(ledger.records[0].actor, "alice");
        drop(guard);

        let (guard, recorder) = install(vec![
            Err(Error::session("fail")),
            reply("ok", "m", known_usage),
        ]);
        let collector = measured();
        assert_eq!(run(&collector).unwrap().content, "ok");
        assert_eq!(recorder.count(), 2);
        let ledger = collector.snapshot();
        assert_eq!(ledger.totals.provider_operations, 2);
        assert_eq!(ledger.totals.failed_operations, 1);
        assert_eq!(ledger.totals.usage.total_tokens, None);
        assert_eq!(ledger.records[1].usage.total_tokens, Some(5));
        drop(guard);

        let (guard, recorder) = install(vec![Err(Error::session("always fail"))]);
        let collector = measured();
        let error = run(&collector).expect_err("the retry budget runs out");
        assert!(
            error.to_string().starts_with("All retries exhausted"),
            "{error}"
        );
        assert_eq!(recorder.count(), 3);
        assert_eq!(collector.snapshot().totals.provider_operations, 3);
        assert_eq!(collector.snapshot().totals.failed_operations, 3);
        drop(guard);

        let rejection = Error::http(
            429,
            "https://example.com/v1/chat/completions",
            r#"{"error":{"code":"rate_limit_exceeded","message":"Please slow down"}}"#,
        );
        let (guard, recorder) = install(vec![Err(rejection.clone())]);
        assert_eq!(run(&measured()).unwrap_err(), rejection);
        assert_eq!(recorder.count(), 3);
        drop(guard);

        let (_guard, recorder) = install(vec![Err(Error::session("always fail"))]);
        let collector = UsageCollector::new(
            RunBudget {
                max_provider_operations: Some(1),
                ..RunBudget::default()
            },
            vec![],
        )
        .unwrap();
        assert!(run(&collector).is_err());
        assert_eq!(recorder.count(), 1, "the run limit gates retry attempts");
        assert_eq!(collector.snapshot().totals.provider_operations, 1);
        assert_eq!(
            collector.blocked_reason(),
            Some(BudgetExceeded::ProviderOperations)
        );
    }

    #[test]
    fn a_custom_endpoint_is_a_bearer_token_and_a_joined_url() {
        let (_guard, recorder) = install(vec![reply(
            "  custom reply  ",
            "actual-model",
            json!({"prompt_tokens": 10}),
        )]);
        let response = custom("https://coding.dashscope.aliyuncs.com/v1/")
            .chat("qwen3.5-plus", &[user("hi")], None, ReasoningEffort::High)
            .expect("the reply is well formed");

        let (url, payload, _) = recorder.last();
        assert_eq!(
            url,
            "https://coding.dashscope.aliyuncs.com/v1/chat/completions"
        );
        assert_eq!(recorder.header("Authorization").unwrap(), "Bearer sk-test");
        assert_eq!(payload["model"], json!("qwen3.5-plus"));
        assert_eq!(payload["stream"], json!(false));
        assert_eq!(payload.get("max_tokens"), None);

        assert_eq!(response.content, "custom reply");
        assert_eq!(response.model, "actual-model");
        assert_eq!(response.usage["prompt_tokens"], json!(10));
    }

    #[test]
    fn an_explicit_max_tokens_outranks_the_model_config() {
        for (max_tokens, expected) in [(None, 65536), (Some(4096), 4096)] {
            let (_guard, recorder) = install(vec![reply("hi", "m", json!({}))]);
            CustomProvider::new(CustomConfig {
                url: "https://example.com/v1".to_string(),
                api_key: "sk-test".to_string(),
                model_config: json!({"id": "qwen3.5-plus", "maxTokens": 65536})
                    .as_object()
                    .unwrap()
                    .clone(),
                max_tokens,
                ..CustomConfig::default()
            })
            .chat("m", &[], None, ReasoningEffort::High)
            .unwrap();

            assert_eq!(recorder.payload()["max_tokens"], json!(expected));
        }
    }

    #[test]
    fn extra_headers_and_body_are_merged_not_replaced() {
        let (_guard, recorder) = install(vec![reply("hi", "m", json!({}))]);
        CustomProvider::new(CustomConfig {
            url: "https://example.com/v1".to_string(),
            api_key: "sk-test".to_string(),
            extra_headers: vec![("X-Custom".to_string(), "value".to_string())],
            extra_body: json!({"enable_search": true, "top_k": 50})
                .as_object()
                .unwrap()
                .clone(),
            ..CustomConfig::default()
        })
        .chat("m", &[], None, ReasoningEffort::High)
        .unwrap();

        assert_eq!(recorder.header("X-Custom").unwrap(), "value");
        assert_eq!(recorder.header("Authorization").unwrap(), "Bearer sk-test");
        let payload = recorder.payload();
        assert_eq!(payload["enable_search"], json!(true));
        assert_eq!(payload["top_k"], json!(50));
    }

    #[test]
    fn every_provider_refuses_a_body_it_cannot_read() {
        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(openai("sk-test")),
            Box::new(openrouter("sk-test")),
            Box::new(claude("sk-ant-test")),
            Box::new(custom("https://example.com/v1")),
        ];
        for (body, expected) in [
            (json!({"unexpected": "shape"}), "Unexpected response"),
            (json!({"error": "bad request"}), "API error"),
            (
                json!({"error": {"type": "rate_limit_error", "code": 429,
                "message": "Please slow down"}, "request_id": "req-123",
                "choices": [{"message": {"content": "must not succeed"}}],
                "content": [{"type": "text", "text": "must not succeed"}]}),
                "API error",
            ),
        ] {
            let (_guard, _recorder) = install(vec![Ok(body.clone())]);
            for provider in &providers {
                let error = provider
                    .chat("m", &[user("hi")], None, ReasoningEffort::High)
                    .expect_err("the body is not a reply");
                let message = error.to_string();
                assert!(
                    message.starts_with(expected),
                    "{}: {error}",
                    provider.name()
                );
                assert!(message.contains(&pyfmt::repr(&body)), "{error}");
            }
        }
    }

    #[test]
    fn explicit_refusals_and_filters_are_errors_even_beside_content_or_tools() {
        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(openai("k")),
            Box::new(openrouter("k")),
            Box::new(custom("https://example.com/v1")),
            Box::new(
                OpenAiProvider::new(OpenAiConfig {
                    output_schema: Some(answer_schema()),
                    ..OpenAiConfig::default()
                })
                .unwrap(),
            ),
        ];
        for (message, finish_reason, reason) in [
            (
                json!({"content": null, "refusal": "Cannot comply with this request"}),
                "stop",
                "refusal",
            ),
            (
                json!({"content": "", "refusal": "Cannot comply with this request"}),
                "stop",
                "refusal",
            ),
            (
                json!({"content": [{"type": "refusal", "refusal": "Cannot comply"}]}),
                "stop",
                "refusal",
            ),
            (
                json!({"content": "partial answer", "tool_calls": [{"id": "c1",
                "function": {"name": "cmd", "arguments": "{}"}}]}),
                "content_filter",
                "content_filter",
            ),
        ] {
            let body = json!({"choices": [{"message": message, "finish_reason": finish_reason}]});
            let (_guard, _recorder) = install(vec![Ok(body.clone())]);
            for provider in &providers {
                let error = provider
                    .chat("m", &[], None, ReasoningEffort::High)
                    .unwrap_err();
                assert!(matches!(error, Error::ProviderRefused(_)), "{error}");
                assert!(
                    error
                        .to_string()
                        .starts_with(&format!("Provider response from m indicates {reason}:")),
                    "{error}"
                );
                assert!(error.to_string().contains(&pyfmt::repr(&body)), "{error}");
            }
        }
        for content in [
            json!([]),
            json!([{"type": "text", "text": "Cannot comply"}]),
        ] {
            let body = json!({"content": content, "stop_reason": "refusal"});
            let (_guard, _recorder) = install(vec![Ok(body.clone())]);
            let error = claude("k")
                .chat("m", &[], None, ReasoningEffort::High)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("Provider response from m indicates refusal:"),
                "{error}"
            );
            assert!(error.to_string().contains(&pyfmt::repr(&body)), "{error}");
        }
    }

    #[test]
    fn a_declared_dialect_wins_when_chat_can_carry_tools() {
        assert_eq!(openai("k").effective_dialect(), ToolDialect::Openai);
        assert_eq!(claude("k").effective_dialect(), ToolDialect::Anthropic);
    }

    #[test]
    fn a_chat_that_cannot_carry_tools_falls_back_to_text() {
        struct ToolsUnaware(ProviderBase);
        impl Provider for ToolsUnaware {
            fn name(&self) -> &str {
                "ToolsUnaware"
            }
            fn base(&self) -> &ProviderBase {
                &self.0
            }
            fn tool_dialect(&self) -> ToolDialect {
                ToolDialect::Openai
            }
            fn accepts_tools(&self) -> bool {
                false
            }
            fn chat(
                &self,
                model: &str,
                _: &[Value],
                _: Option<&[ToolSpec]>,
                _: ReasoningEffort,
            ) -> Result<ProviderResponse> {
                Ok(ProviderResponse {
                    model: model.to_string(),
                    ..ProviderResponse::text("hi")
                })
            }
        }

        assert_eq!(
            ToolsUnaware(ProviderBase::default()).effective_dialect(),
            ToolDialect::Text
        );
    }

    #[test]
    fn a_400_naming_tools_latches_down_to_text_for_good() {
        let provider = openai("k");
        let rejection = Error::http(400, "https://x", "tools is not supported");

        assert!(provider.note_native_tools_rejected(&rejection));
        assert_eq!(provider.effective_dialect(), ToolDialect::Text);
        assert_eq!(provider.effective_dialect(), ToolDialect::Text);
    }

    #[test]
    fn a_failure_that_is_not_about_tools_does_not_latch() {
        let provider = openai("k");
        assert!(!provider.note_native_tools_rejected(&Error::http(
            400,
            "https://x",
            "invalid api key"
        )));
        assert!(!provider.note_native_tools_rejected(&Error::http(
            500,
            "https://x",
            "tools broke"
        )));
        assert_eq!(provider.effective_dialect(), ToolDialect::Openai);
    }

    #[test]
    fn each_dialect_sends_its_own_schema_shape() {
        let (guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        openai("k")
            .chat("m", &[], Some(&[cmd_spec()]), ReasoningEffort::High)
            .unwrap();
        assert_eq!(
            recorder.payload()["tools"][0]["function"]["name"],
            json!("cmd")
        );
        drop(guard);

        let (_guard, recorder) = install(vec![Ok(json!({
            "content": [{"text": "ok"}], "model": "m",
        }))]);
        claude("k")
            .chat("m", &[], Some(&[cmd_spec()]), ReasoningEffort::High)
            .unwrap();
        assert_eq!(
            recorder.payload()["tools"][0]["input_schema"],
            cmd_spec().parameters
        );
    }

    #[test]
    fn no_tools_key_when_there_is_nothing_to_send() {
        let (guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        openai("k")
            .chat("m", &[], None, ReasoningEffort::High)
            .unwrap();
        assert_eq!(recorder.payload().get("tools"), None);
        drop(guard);

        let (_guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        let latched = openai("k");
        latched.note_native_tools_rejected(&Error::http(400, "https://x", "tools unsupported"));
        latched
            .chat("m", &[], Some(&[cmd_spec()]), ReasoningEffort::High)
            .unwrap();
        assert_eq!(recorder.payload().get("tools"), None);
    }

    #[test]
    fn a_tool_call_with_null_content_is_a_turn() {
        let (_guard, _recorder) = install(vec![Ok(json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": "c1", "type": "function",
                        "function": {"name": "cmd", "arguments": "{\"command\":\"ls\"}"},
                    }],
                },
                "finish_reason": "tool_calls",
            }],
            "model": "m",
        }))]);
        let response = openai("k")
            .chat("m", &[], None, ReasoningEffort::High)
            .unwrap();

        assert_eq!(response.content, "");
        assert_eq!(
            response.tool_calls,
            vec![
                ToolCall::new("cmd", json!({"command": "ls"}).as_object().unwrap().clone())
                    .with_id("c1")
            ]
        );
        assert_eq!(response.stop_reason, "tool_calls");
    }

    #[test]
    fn claude_reads_every_block_in_the_content_list() {
        let (guard, _recorder) = install(vec![Ok(json!({
            "content": [{"type": "tool_use", "id": "tu_1", "name": "cmd",
                         "input": {"command": "ls"}}],
            "model": "m",
            "stop_reason": "tool_use",
        }))]);
        let response = claude("k")
            .chat("m", &[], None, ReasoningEffort::High)
            .unwrap();
        assert_eq!(response.content, "");
        assert_eq!(
            response.tool_calls,
            vec![
                ToolCall::new("cmd", json!({"command": "ls"}).as_object().unwrap().clone())
                    .with_id("tu_1")
            ]
        );
        assert_eq!(response.stop_reason, "tool_use");
        drop(guard);

        let (_guard, _recorder) = install(vec![Ok(json!({
            "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}],
            "model": "m",
        }))]);
        assert_eq!(
            claude("k")
                .chat("m", &[], None, ReasoningEffort::High)
                .unwrap()
                .content,
            "one\ntwo"
        );
    }

    #[test]
    fn structured_output_is_skipped_on_a_tool_calling_turn() {
        let (_guard, _recorder) = install(vec![Ok(json!({
            "choices": [{"message": {
                "content": null,
                "tool_calls": [{"id": "c1", "function": {"name": "cmd", "arguments": "{}"}}],
            }}],
            "model": "m",
        }))]);
        let response = OpenAiProvider::new(OpenAiConfig {
            api_key: "k".to_string(),
            output_schema: Some(answer_schema()),
            ..OpenAiConfig::default()
        })
        .unwrap()
        .chat("m", &[], None, ReasoningEffort::High)
        .unwrap();

        assert_eq!(response.structured, None);
        assert!(!response.tool_calls.is_empty());
    }

    #[test]
    fn it_is_the_tool_call_and_not_the_text_that_makes_a_turn_real() {
        let (guard, recorder) = install(vec![Ok(json!({
            "content": [{"type": "tool_use", "id": "tu_1", "name": "cmd", "input": {}}],
            "model": "m",
        }))]);
        let provider = ClaudeProvider::new(ClaudeConfig {
            credential: ClaudeCredential::ApiKey("k".to_string()),
            retries: 0,
            backoff_sec: 0.0,
            ..ClaudeConfig::default()
        });
        let response = provider
            .chat_with_retries("m", &[], "turn", Some(&[cmd_spec()]), ReasoningEffort::High)
            .expect("a tool-use turn carries no text");
        assert_eq!(response.content, "");
        assert_eq!(recorder.count(), 1);
        drop(guard);

        for stop_reason in ["", "length"] {
            let (_guard, _recorder) = install(vec![Ok(json!({
                "choices": [{"message": {"content": "   "}, "finish_reason": stop_reason}], "model": "m",
            }))]);
            let error = OpenAiProvider::new(OpenAiConfig {
                api_key: "k".to_string(),
                retries: 0,
                backoff_sec: 0.0,
                ..OpenAiConfig::default()
            })
            .unwrap()
            .chat_with_retries("m", &[], "turn", None, ReasoningEffort::High)
            .expect_err("an empty reply beside nothing at all is a failure");
            assert!(matches!(error, Error::ProviderEmpty(_)), "{error}");
            if !stop_reason.is_empty() {
                assert!(error.to_string().contains("stop reason: length"), "{error}");
            }
        }
    }

    /// Four backends, four spellings. Nothing normalizes between them, so the
    /// only thing that catches a wrong key is asserting each one.
    #[test]
    fn each_backend_spells_the_effort_level_its_own_way() {
        let (guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        openai("k")
            .chat("m", &[], None, ReasoningEffort::Low)
            .unwrap();
        assert_eq!(recorder.payload()["reasoning_effort"], json!("low"));
        drop(guard);

        let (guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        custom("https://x/v1")
            .chat("m", &[], None, ReasoningEffort::XHigh)
            .unwrap();
        assert_eq!(recorder.payload()["reasoning_effort"], json!("xhigh"));
        drop(guard);

        let (guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        openrouter("k")
            .chat("m", &[], None, ReasoningEffort::Max)
            .unwrap();
        assert_eq!(recorder.payload()["reasoning"], json!({"effort": "max"}));
        drop(guard);

        let (_guard, recorder) = install(vec![Ok(json!({
            "content": [{"text": "ok"}], "model": "m",
        }))]);
        claude("k")
            .chat("m", &[], None, ReasoningEffort::Minimal)
            .unwrap();
        // Claude has no word for it. Sent as it is, the refusal would drop the
        // level, and asking for the least thinking would buy the default.
        assert_eq!(
            recorder.payload()["output_config"],
            json!({"effort": "low"})
        );
    }

    /// The vendor's own body wins, because an endpoint that spells the level
    /// differently has no other way to say so.
    #[test]
    fn an_extra_body_outranks_the_effort_key_it_shares_a_name_with() {
        let (_guard, recorder) = install(vec![reply("ok", "m", json!({}))]);
        CustomProvider::new(CustomConfig {
            url: "https://x/v1".to_string(),
            api_key: "k".to_string(),
            extra_body: json!({"reasoning_effort": "vendor-special"})
                .as_object()
                .unwrap()
                .clone(),
            ..CustomConfig::default()
        })
        .chat("m", &[], None, ReasoningEffort::High)
        .unwrap();

        assert_eq!(
            recorder.payload()["reasoning_effort"],
            json!("vendor-special")
        );
    }

    #[test]
    fn a_400_naming_the_effort_parameter_latches_it_off_for_good() {
        let provider = openai("k");
        let rejection = Error::http(
            400,
            "https://x",
            "Unrecognized request argument supplied: reasoning_effort",
        );

        assert!(provider.note_reasoning_effort_rejected(&rejection));
        assert_eq!(provider.effective_effort(ReasoningEffort::High), None);
        // False the second time, and that is what stops the retry recursing:
        // the arm that fires on `true` re-sends the same arguments.
        assert!(!provider.note_reasoning_effort_rejected(&rejection));
        assert_eq!(provider.effective_effort(ReasoningEffort::High), None);
    }

    #[test]
    fn a_failure_that_is_not_about_the_effort_parameter_does_not_latch() {
        let provider = openai("k");
        assert!(!provider.note_reasoning_effort_rejected(&Error::http(
            400,
            "https://x",
            "invalid api key"
        )));
        assert!(!provider.note_reasoning_effort_rejected(&Error::http(
            500,
            "https://x",
            "reasoning_effort broke"
        )));
        assert_eq!(
            provider.effective_effort(ReasoningEffort::Medium),
            Some(ReasoningEffort::Medium)
        );
    }

    #[test]
    fn a_model_with_no_reasoning_mode_retries_once_without_the_level() {
        let (_guard, recorder) = install(vec![
            Err(Error::http(
                400,
                "https://x",
                "Unsupported parameter: 'reasoning_effort'",
            )),
            Ok(json!({"choices": [{"message": {"content": "plain reply"}}], "model": "m"})),
        ]);
        let provider = OpenAiProvider::new(OpenAiConfig {
            api_key: "k".to_string(),
            retries: 0,
            backoff_sec: 0.0,
            ..OpenAiConfig::default()
        })
        .unwrap();
        let collector =
            crate::usage::UsageCollector::new(crate::usage::RunBudget::default(), vec![]).unwrap();
        let response = collector
            .provider_call("alice", provider.name(), "m", "turn", || {
                provider.chat_with_retries("m", &[], "turn", None, ReasoningEffort::High)
            })
            .expect("the degrade latch salvages the turn");
        assert_eq!(collector.snapshot().totals.provider_operations, 2);
        assert_eq!(collector.snapshot().totals.failed_operations, 1);

        assert_eq!(response.content, "plain reply");
        assert_eq!(recorder.count(), 2);
        assert_eq!(recorder.payload().get("reasoning_effort"), None);
    }

    /// An endpoint that refuses the level twice is out of fallbacks, so the
    /// error reaches the caller rather than the retry going round again.
    #[test]
    fn a_second_refusal_is_reported_rather_than_retried() {
        let (_guard, recorder) = install(vec![Err(Error::http(
            400,
            "https://x",
            "Unsupported parameter: 'reasoning_effort'",
        ))]);
        let provider = OpenAiProvider::new(OpenAiConfig {
            api_key: "k".to_string(),
            retries: 0,
            backoff_sec: 0.0,
            ..OpenAiConfig::default()
        })
        .unwrap();
        let collector = usage::UsageCollector::new(usage::RunBudget::default(), vec![]).unwrap();
        let error = collector
            .provider_call("alice", provider.name(), "m", "turn", || {
                provider.chat_with_retries("m", &[], "turn", None, ReasoningEffort::High)
            })
            .expect_err("the endpoint refuses everything");

        assert!(error.is_provider(), "{error}");
        assert_eq!(recorder.count(), 2);
        assert_eq!(collector.snapshot().totals.provider_operations, 2);
        assert_eq!(collector.snapshot().totals.failed_operations, 2);
    }

    #[test]
    fn a_rejected_endpoint_retries_once_without_tools() {
        let (_guard, recorder) = install(vec![
            Err(Error::http(400, "https://x", "tools is not supported")),
            Ok(json!({"choices": [{"message": {"content": "plain reply"}}], "model": "m"})),
        ]);
        let provider = CustomProvider::new(CustomConfig {
            url: "https://x/v1".to_string(),
            api_key: "k".to_string(),
            retries: 0,
            backoff_sec: 0.0,
            ..CustomConfig::default()
        });
        let collector =
            crate::usage::UsageCollector::new(crate::usage::RunBudget::default(), vec![]).unwrap();
        let response = collector
            .provider_call("alice", provider.name(), "m", "turn", || {
                provider.chat_with_retries(
                    "m",
                    &[],
                    "turn",
                    Some(&[cmd_spec()]),
                    ReasoningEffort::High,
                )
            })
            .expect("the degrade latch salvages the turn");
        assert_eq!(collector.snapshot().totals.provider_operations, 2);
        assert_eq!(collector.snapshot().totals.failed_operations, 1);

        assert_eq!(response.content, "plain reply");
        assert_eq!(recorder.payload().get("tools"), None);
    }

    /// Every Claude Opus since 4.7 answers a `temperature` with a 400, whatever
    /// its value, so a default would make the backend useless with all of them.
    #[test]
    fn a_setting_nobody_chose_is_not_sent() {
        let ask = |provider: &dyn Provider, answer: Result<Value>| {
            let (_guard, recorder) = install(vec![answer]);
            provider
                .chat("m", &[user("hi")], None, ReasoningEffort::High)
                .expect("a reply");
            recorder.payload()
        };
        let chat = || reply("ok", "m", json!({}));
        let message = || Ok(json!({"content": [{"text": "ok"}], "model": "m"}));
        for payload in [
            ask(&openai("k"), chat()),
            ask(&openrouter("k"), chat()),
            ask(&custom("https://x/v1"), chat()),
            ask(&claude("k"), message()),
        ] {
            for key in ["temperature", "top_p"] {
                assert_eq!(payload.get(key), None, "{payload}");
            }
        }

        let payload = ask(
            &OpenAiProvider::new(OpenAiConfig {
                temperature: Some(0.2),
                top_p: Some(0.9),
                max_tokens: Some(500),
                ..OpenAiConfig::default()
            })
            .unwrap(),
            chat(),
        );
        assert_eq!(payload["temperature"], json!(0.2));
        assert_eq!(payload["top_p"], json!(0.9));
        assert_eq!(payload["max_completion_tokens"], json!(500));
        assert_eq!(
            payload.get("max_tokens"),
            None,
            "a reasoning model refuses the old name"
        );

        let payload = ask(
            &ClaudeProvider::new(ClaudeConfig {
                temperature: Some(0.5),
                extra_body: json!({"service_tier": "auto"}).as_object().unwrap().clone(),
                extra_headers: vec![("X-Api-Key".to_string(), "gateway".to_string())],
                ..ClaudeConfig::default()
            }),
            message(),
        );
        assert_eq!(payload["temperature"], json!(0.5));
        assert_eq!(payload["service_tier"], json!("auto"));
    }

    #[test]
    fn a_header_the_caller_names_replaces_ours_however_it_is_spelled() {
        let headers = with_extra_headers(
            bearer_headers("ours"),
            &vec![
                ("authorization".to_string(), "theirs".to_string()),
                ("X-Extra".to_string(), "1".to_string()),
            ],
        );
        let named = |name: &str| -> Vec<&str> {
            headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect()
        };
        assert_eq!(named("Authorization"), ["theirs"]);
        assert_eq!(named("x-extra"), ["1"]);
        assert!(
            !bearer_headers("")
                .iter()
                .any(|(name, _)| name == "Authorization"),
            "a server that wants no key is sent no credential"
        );
    }

    /// A provider that would sleep for a minute between attempts, so a test
    /// that waits even once is a test that visibly hangs.
    fn slow_to_retry() -> OpenAiProvider {
        OpenAiProvider::new(OpenAiConfig {
            api_key: "k".to_string(),
            retries: 2,
            backoff_sec: 60.0,
            ..OpenAiConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn a_failure_that_would_repeat_itself_is_reported_at_once() {
        let refusal = Ok(json!({"choices": [
            {"message": {"content": "", "refusal": "no"}, "finish_reason": "stop"},
        ]}));
        let cut_off = Ok(json!({"choices": [
            {"message": {"content": ""}, "finish_reason": "length"},
        ]}));
        for (answer, expected) in [
            (
                Err(Error::http(401, "https://x", "invalid api key")),
                "HTTP 401",
            ),
            (
                Err(Error::http(400, "https://x", "maximum context length")),
                "HTTP 400",
            ),
            (refusal, "indicates refusal"),
            (cut_off, "raise max_tokens"),
        ] {
            let (_guard, recorder) = install(vec![answer]);
            let error = slow_to_retry()
                .chat_with_retries("m", &[user("hi")], "turn", None, ReasoningEffort::High)
                .expect_err("it failed");
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(recorder.count(), 1, "{expected}");
        }
    }

    /// The endpoint answered, so there is nothing to wait for. This used to
    /// spend the whole retry budget on a request that could not succeed, and
    /// six seconds with it.
    #[test]
    fn a_refused_part_is_left_out_without_waiting() {
        let (_guard, recorder) = install(vec![
            Err(Error::http(400, "https://x", "tools are not supported")),
            Err(Error::http(
                400,
                "https://x",
                "Unsupported parameter: 'reasoning_effort'",
            )),
            reply("plain reply", "m", json!({})),
        ]);
        let provider = slow_to_retry();
        let response = provider
            .chat_with_retries(
                "m",
                &[user("hi")],
                "turn",
                Some(&[cmd_spec()]),
                ReasoningEffort::High,
            )
            .expect("both parts can go");
        assert_eq!(response.content, "plain reply");
        assert_eq!(recorder.count(), 3);
        let payload = recorder.payload();
        assert_eq!(payload.get("tools"), None);
        assert_eq!(payload.get("reasoning_effort"), None);
    }

    #[test]
    fn a_service_that_names_a_wait_is_given_it_within_reason() {
        let asked = |seconds| Error::ProviderHttp {
            status_code: 429,
            url: "https://x".to_string(),
            body: String::new(),
            retry_after_sec: seconds,
        };
        let base = ProviderBase::new(2, 2.0, None);
        assert_eq!(base.wait_after(1, &asked(None)), 2.0);
        assert_eq!(base.wait_after(2, &asked(None)), 4.0);
        assert_eq!(base.wait_after(1, &asked(Some(30))), 30.0);
        assert_eq!(base.wait_after(2, &asked(Some(1))), 4.0);
        assert_eq!(
            base.wait_after(1, &asked(Some(3600))),
            2.0,
            "nobody is watching a run that goes silent for an hour"
        );
        let fixed = ProviderBase::new(2, 2.0, Some(5.0));
        assert_eq!(fixed.wait_after(2, &asked(None)), 5.0);
        assert_eq!(fixed.wait_after(2, &asked(Some(9))), 9.0);
    }

    /// Each of these comes from an endpoint that supports tools and is telling
    /// the client about a mistake in one conversation.
    #[test]
    fn a_complaint_about_the_conversation_does_not_cost_the_session_its_tools() {
        for body in [
            r#"{"error":{"message":"messages.2: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_1"}}"#,
            r#"{"error":{"message":"An assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'."}}"#,
            r#"{"error":{"message":"Invalid parameter: messages with role 'tool' must be a response to a preceeding message with 'tool_calls'."}}"#,
            r#"{"error":{"message":"Failed to call a function.","code":"tool_use_failed"}}"#,
        ] {
            let provider = openai("k");
            assert!(!provider.note_native_tools_rejected(&Error::http(400, "https://x", body)));
            assert_eq!(provider.effective_dialect(), ToolDialect::Openai, "{body}");
        }
        for body in [
            r#"{"error":{"message":"No endpoints found that support tool use."}}"#,
            r#"{"error":"registry.ollama.ai/library/gemma:latest does not support tools"}"#,
            r#"{"message":"\"auto\" tool choice requires --enable-auto-tool-choice"}"#,
        ] {
            let provider = openai("k");
            assert!(
                provider.note_native_tools_rejected(&Error::http(404, "https://x", body)),
                "{body}"
            );
        }
    }

    #[test]
    fn claude_marks_a_prompt_for_caching_only_when_it_will_be_read_again() {
        let ask = |provider: &ClaudeProvider, messages: &[Value], tools: Option<&[ToolSpec]>| {
            provider
                .chat("m", messages, tools, ReasoningEffort::High)
                .expect("a reply");
        };
        let answer = json!({"content": [{"text": "ok"}], "model": "m"});
        let (_guard, recorder) = install(vec![Ok(answer.clone())]);
        let provider = claude("k");
        ask(&provider, &[user("one question")], None);
        assert_eq!(
            recorder.payload().get("cache_control"),
            None,
            "writing to a cache nobody reads costs more than not caching"
        );
        let marked = json!({"type": "ephemeral"});
        ask(&provider, &[user("hi")], Some(&[cmd_spec()]));
        assert_eq!(recorder.payload()["cache_control"], marked);
        ask(
            &provider,
            &[
                user("hi"),
                json!({"role": "assistant", "content": "a"}),
                user("b"),
            ],
            None,
        );
        assert_eq!(recorder.payload()["cache_control"], marked);
        drop(_guard);

        // A gateway that has never heard of it is not the caller's problem.
        let (_guard, recorder) = install(vec![
            Err(Error::http(
                400,
                "https://x",
                "cache_control: Extra inputs are not permitted",
            )),
            Ok(answer),
        ]);
        provider
            .chat_with_retries(
                "m",
                &[user("hi")],
                "turn",
                Some(&[cmd_spec()]),
                ReasoningEffort::High,
            )
            .expect("the marker can go");
        assert_eq!(recorder.count(), 2);
        assert_eq!(recorder.payload().get("cache_control"), None);
        assert!(recorder.payload().get("tools").is_some());
    }

    #[test]
    fn claude_is_asked_again_without_the_reasoning_it_will_not_take_back() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "old"});
        let call = json!({"type": "tool_use", "id": "tu", "name": "cmd", "input": {}});
        let messages = [
            user("go"),
            json!({"role": "assistant", "content": [thinking, call]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu", "content": "ok", "is_error": false},
            ]}),
        ];
        let refusal = Error::http(
            400,
            "https://x",
            "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound \
             to a different conversation.",
        );
        let (_guard, recorder) = install(vec![
            Err(refusal.clone()),
            Ok(json!({"content": [{"text": "ok"}], "model": "m"})),
        ]);
        claude("k")
            .chat("m", &messages, Some(&[cmd_spec()]), ReasoningEffort::High)
            .expect("the turn survives");
        assert_eq!(recorder.count(), 2);
        assert_eq!(
            recorder.payload()["messages"][1]["content"],
            json!([call]),
            "the call stays, or its result answers nothing"
        );
        drop(_guard);

        // With nothing to strip, the same words are an error like any other.
        let (_guard, recorder) = install(vec![Err(refusal)]);
        claude("k")
            .chat("m", &[user("go")], None, ReasoningEffort::High)
            .expect_err("there is no second form to try");
        assert_eq!(recorder.count(), 1);
    }

    #[test]
    fn an_answer_sent_in_parts_is_read_without_the_reasoning_beside_it() {
        let (_guard, _recorder) = install(vec![Ok(json!({"choices": [{"message": {"content": [
            {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
            {"type": "text", "text": "The "},
            {"type": "text", "text": "answer."},
        ]}}]}))]);
        let response = custom("https://x/v1")
            .chat("m", &[user("hi")], None, ReasoningEffort::High)
            .expect("a reply");
        assert_eq!(response.content, "The answer.");
    }

    /// A transport that streams: each reply is the events it is made of, and a
    /// `Value::Null` among them is the connection dropping.
    struct Streamer {
        payloads: Mutex<Vec<Value>>,
        replies: Mutex<VecDeque<Result<Vec<Value>>>>,
    }

    impl HttpTransport for Streamer {
        fn post_json(&self, _: &str, payload: &Value, _: &Headers, _: u64) -> Result<Value> {
            self.payloads.lock().unwrap().push(payload.clone());
            reply("whole", "m", json!({}))
        }

        fn streams(&self) -> bool {
            true
        }

        fn post_events(
            &self,
            url: &str,
            payload: &Value,
            _: &Headers,
            _: u64,
            on_event: http::OnEvent<'_>,
        ) -> Result<Option<Value>> {
            self.payloads.lock().unwrap().push(payload.clone());
            let events = self.replies.lock().unwrap().pop_front().expect("a reply")?;
            for event in events {
                if event.is_null() {
                    return Err(Error::ProviderNetwork {
                        url: url.to_string(),
                        cause: "reset".to_string(),
                    });
                }
                on_event(&event.to_string())?;
            }
            Ok(None)
        }
    }

    fn chunk(text: &str) -> Value {
        json!({"model": "m", "choices": [{"delta": {"content": text}}]})
    }

    fn stop() -> Value {
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
    }

    /// Ask *provider* once, with or without somebody watching.
    fn watch(
        provider: &dyn Provider,
        replies: Vec<Result<Vec<Value>>>,
        watched: bool,
    ) -> (Result<ProviderResponse>, Vec<Value>, Vec<stream::Delta>) {
        let _guard = take_the_transport();
        let streamer = Arc::new(Streamer {
            payloads: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        });
        http::set_transport(streamer.clone());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&heard);
        let sink: stream::DeltaSink = Arc::new(move |delta| kept.lock().unwrap().push(delta));
        let response = stream::with_sink(watched.then_some(sink), || {
            provider.chat_with_retries("m", &[user("hi")], "turn", None, ReasoningEffort::High)
        });
        let payloads = streamer.payloads.lock().unwrap().clone();
        let heard = heard.lock().unwrap().clone();
        (response, payloads, heard)
    }

    fn impatient(url: &str) -> CustomProvider {
        CustomProvider::new(CustomConfig {
            url: url.to_string(),
            retries: 1,
            backoff_sec: 0.0,
            ..CustomConfig::default()
        })
    }

    #[test]
    fn a_reply_is_streamed_only_while_somebody_is_watching() {
        let provider = impatient("https://x/v1");
        let events = || vec![Ok(vec![chunk("Hel"), chunk("lo"), stop()])];

        let (response, payloads, heard) = watch(&provider, events(), true);
        assert_eq!(response.expect("a reply").content, "Hello");
        assert_eq!(payloads[0]["stream"], json!(true));
        assert_eq!(
            payloads[0]["stream_options"],
            json!({"include_usage": true})
        );
        assert_eq!(
            heard,
            [
                stream::Delta::Text("Hel".into()),
                stream::Delta::Text("lo".into())
            ]
        );

        let (response, payloads, heard) = watch(&provider, events(), false);
        assert_eq!(response.expect("a reply").content, "whole");
        assert_eq!(payloads[0]["stream"], json!(false));
        assert_eq!(payloads[0].get("stream_options"), None);
        assert!(heard.is_empty());
    }

    #[test]
    fn a_stream_that_breaks_off_is_taken_back_and_asked_for_again() {
        // One connection drops and the other simply ends early. Neither is a
        // short answer.
        for broken in [vec![chunk("Hel"), Value::Null], vec![chunk("Hel")]] {
            let (response, payloads, heard) = watch(
                &impatient("https://x/v1"),
                vec![Ok(broken), Ok(vec![chunk("Hello"), stop()])],
                true,
            );
            assert_eq!(response.expect("the second one arrives").content, "Hello");
            assert_eq!(payloads.len(), 2);
            assert_eq!(
                heard,
                [
                    stream::Delta::Text("Hel".into()),
                    stream::Delta::Discard,
                    stream::Delta::Text("Hello".into()),
                ]
            );
        }
    }

    #[test]
    fn an_endpoint_that_will_not_stream_is_asked_for_the_whole_reply() {
        let provider = impatient("https://x/v1");
        let refusal = Err(Error::http(
            400,
            "https://x",
            "stream_options is not supported",
        ));
        let (response, payloads, heard) = watch(&provider, vec![refusal], true);
        assert_eq!(response.expect("a reply").content, "whole");
        assert_eq!(payloads.len(), 2);
        assert!(heard.is_empty());

        let (_, payloads, _) = watch(&provider, vec![], true);
        assert_eq!(payloads.len(), 1, "it is not asked to stream again");

        // A proxy that says "upstream" has said nothing about streaming.
        let provider = impatient("https://x/v1");
        let (response, ..) = watch(
            &provider,
            vec![Err(Error::http(400, "https://x", "bad upstream request"))],
            true,
        );
        response.expect_err("that one is final");
        assert!(!provider.base().streaming_disabled.load(Ordering::Relaxed));
    }
}
