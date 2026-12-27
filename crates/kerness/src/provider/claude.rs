//! The Anthropic Claude backend.

use serde_json::{json, Map, Value};

use super::assemble::ClaudeEvents;
use super::messages::{convert_messages_for_claude, merged_for_claude};
use super::{
    answering_model, anthropic_text, attach_tool_schemas, reported_usage, request,
    with_extra_headers, Provider, ProviderBase, ProviderResponse, ReasoningEffort,
    DEFAULT_BACKOFF_SEC, DEFAULT_REQUEST_TIMEOUT_SEC, DEFAULT_RETRIES,
};
use crate::error::{Error, Result};
use crate::http::Headers;
use crate::logging;
use crate::stream;
use crate::tooling::ToolSpec;
use crate::toolschema::{drop_reasoning, parse_anthropic_tool_calls, ToolDialect};

/// Where the API lives when the caller names no other host.
pub const CLAUDE_BASE_URL: &str = "https://api.anthropic.com/v1";

/// The API version header value the endpoint requires.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The reply ceiling sent when the caller names none.
///
/// Anthropic requires the field, so there is no "unset" to send; the bindings
/// declare the same number as a Python default, which is why it is named here
/// rather than written twice.
///
/// Every model the API serves can write more than this. The figure is large
/// because current models think before they answer and the thinking is counted
/// here, so a limit sized for the answer alone can be spent before the first
/// word of it. Nothing is billed for the part that goes unused.
pub const DEFAULT_CLAUDE_MAX_TOKENS: i64 = 32_000;

/// How the request proves who is asking.
///
/// The two forms are mutually exclusive headers rather than two backends: the
/// request they build is otherwise identical.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeCredential {
    ApiKey(String),
    OAuth(String),
}

impl ClaudeCredential {
    fn headers(&self) -> Headers {
        let credential = match self {
            ClaudeCredential::ApiKey(key) => ("x-api-key".to_string(), key.clone()),
            ClaudeCredential::OAuth(token) => {
                ("Authorization".to_string(), format!("Bearer {token}"))
            }
        };
        vec![
            credential,
            (
                "anthropic-version".to_string(),
                ANTHROPIC_VERSION.to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ]
    }
}

/// Everything [`ClaudeProvider`] is built from.
pub struct ClaudeConfig {
    pub credential: ClaudeCredential,
    pub base_url: String,
    pub timeout_sec: u64,
    /// Extra attempts after the first, so `0` still calls once.
    pub retries: u32,
    pub backoff_sec: f64,
    pub interval_sec: Option<f64>,
    /// How many tokens this model can hold, when the caller knows the figure.
    ///
    /// Answered by `Provider::context_window` and taken as the ceiling for the
    /// conversation. Unset leaves the session's own `max_context_tokens` as the
    /// only bound, which is what a caller who has not looked it up should get.
    pub context_window: Option<usize>,
    /// Sent only when set. Claude models from Opus 4.7 on refuse any request
    /// that names one, so leave it alone unless the model is known to take it.
    pub temperature: Option<f64>,
    /// Required by the endpoint, so it has a value rather than being optional.
    pub max_tokens: i64,
    /// Merged into every request's headers — a beta flag, a gateway's own key.
    pub extra_headers: Headers,
    /// Merged into every request's body, over whatever the framework wrote
    /// there except the tool schemas.
    pub extra_body: Map<String, Value>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        ClaudeConfig {
            credential: ClaudeCredential::ApiKey(String::new()),
            base_url: CLAUDE_BASE_URL.to_string(),
            timeout_sec: DEFAULT_REQUEST_TIMEOUT_SEC,
            retries: DEFAULT_RETRIES,
            backoff_sec: DEFAULT_BACKOFF_SEC,
            interval_sec: None,
            context_window: None,
            temperature: None,
            max_tokens: DEFAULT_CLAUDE_MAX_TOKENS,
            extra_headers: Vec::new(),
            extra_body: Map::new(),
        }
    }
}

/// The Anthropic messages API.
pub struct ClaudeProvider {
    base: ProviderBase,
    config: ClaudeConfig,
}

impl ClaudeProvider {
    pub fn new(mut config: ClaudeConfig) -> Self {
        config
            .base_url
            .truncate(config.base_url.trim_end_matches('/').len());
        ClaudeProvider {
            base: ProviderBase::new(config.retries, config.backoff_sec, config.interval_sec)
                .with_context_window(config.context_window),
            config,
        }
    }

    fn payload(
        &self,
        model: &str,
        system: &str,
        messages: &[Value],
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Map<String, Value> {
        let mut payload = Map::new();
        // A harness file says who serves its model, and a host may hand the
        // file this provider for it. No model here has a slash in its name.
        let model = model.strip_prefix("anthropic/").unwrap_or(model);
        payload.insert("model".to_string(), json!(model));
        payload.insert("messages".to_string(), json!(messages));
        payload.insert("max_tokens".to_string(), json!(self.config.max_tokens));
        if let Some(temperature) = self.config.temperature {
            payload.insert("temperature".to_string(), json!(temperature));
        }
        if !system.is_empty() {
            payload.insert("system".to_string(), json!(system));
        }
        // The messages API carries the level inside `output_config`, and has no
        // word below `low`. The nearest one is sent instead of being refused:
        // a refusal drops the level, and a caller who asked for the least
        // thinking would get the default, which is a great deal of it.
        if let Some(effort) = self.effective_effort(effort) {
            let level = match effort {
                ReasoningEffort::Minimal => ReasoningEffort::Low,
                other => other,
            };
            payload.insert(
                "output_config".to_string(),
                json!({"effort": level.as_str()}),
            );
        }
        // Writing a prompt to the cache costs extra and pays off when the next
        // request starts the same way. A tool loop's next request does, and so
        // does a conversation already under way; a single question does not.
        let continues = messages
            .iter()
            .any(|message| message["role"] == "assistant");
        if self.base.caches_prompts() && (continues || tools.is_some()) {
            payload.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
        }
        for (key, value) in &self.config.extra_body {
            payload.insert(key.clone(), value.clone());
        }
        attach_tool_schemas(&mut payload, self.effective_dialect(), tools);
        payload
    }
}

/// Whether *error* is the API saying that a replayed `thinking` block does not
/// belong to the conversation it came back in.
///
/// A block is signed for the exact request that produced it, so anything that
/// rewrites what came before — compaction, a tool the turn has since unlocked —
/// invalidates every one that follows.
fn thinking_was_refused(error: &Error) -> bool {
    matches!(
        error,
        Error::ProviderHttp { status_code: 400, body, .. }
            if body.contains("thinking") && body.contains("signature")
    )
}

impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        "ClaudeProvider"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn tool_dialect(&self) -> ToolDialect {
        ToolDialect::Anthropic
    }

    fn chat(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        let (system, conversation) = convert_messages_for_claude(messages);
        let mut conversation = merged_for_claude(&conversation);
        let url = format!("{}/messages", self.config.base_url);
        let headers =
            with_extra_headers(self.config.credential.headers(), &self.config.extra_headers);
        let send = |conversation: &[Value]| {
            request::<ClaudeEvents>(
                &self.base,
                &url,
                self.payload(model, &system, conversation, tools, effort),
                &headers,
                self.config.timeout_sec,
            )
        };

        let response = match send(&conversation) {
            Err(error) if thinking_was_refused(&error) && drop_reasoning(&mut conversation) => {
                // The model loses its notes and keeps its work. The calls it
                // made and their results are still there.
                logging::warning(&format!(
                    "{model} refused the reasoning replayed from earlier in this turn; \
                     sending the turn again without it."
                ));
                stream::discard();
                send(&conversation)?
            }
            answer => answer?,
        };

        let tool_calls = parse_anthropic_tool_calls(&response);
        let content = anthropic_text(&response, model, &tool_calls)?;
        Ok(ProviderResponse {
            content,
            model: answering_model(&response, model),
            usage: reported_usage(&response),
            structured: None,
            tool_calls,
            stop_reason: response
                .get("stop_reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            raw: response,
        })
    }
}
