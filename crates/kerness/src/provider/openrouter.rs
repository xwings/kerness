//! The OpenRouter backend.

use serde_json::{json, Value};

use super::{
    attach_tool_schemas, bearer_headers, chat_completions_payload, post_chat_completions, Provider,
    ProviderBase, ProviderResponse, ReasoningEffort, DEFAULT_BACKOFF_SEC,
    DEFAULT_REQUEST_TIMEOUT_SEC, DEFAULT_RETRIES,
};
use crate::error::Result;
use crate::tooling::ToolSpec;
use crate::toolschema::ToolDialect;

/// Where the API lives when the caller names no other host.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Everything [`OpenRouterProvider`] is built from.
pub struct OpenRouterConfig {
    pub api_key: String,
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
    /// Sent only when set, as is *top_p*. Reasoning models refuse both.
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    /// Sent as `HTTP-Referer`; one half of what OpenRouter ranks apps by.
    pub app_url: String,
    /// Sent as `X-Title`; the other half.
    pub app_name: String,
}

impl Default for OpenRouterConfig {
    fn default() -> Self {
        OpenRouterConfig {
            api_key: String::new(),
            base_url: OPENROUTER_BASE_URL.to_string(),
            timeout_sec: DEFAULT_REQUEST_TIMEOUT_SEC,
            retries: DEFAULT_RETRIES,
            backoff_sec: DEFAULT_BACKOFF_SEC,
            interval_sec: None,
            context_window: None,
            temperature: None,
            top_p: None,
            max_tokens: None,
            app_url: String::new(),
            app_name: String::new(),
        }
    }
}

/// The OpenRouter API.
pub struct OpenRouterProvider {
    base: ProviderBase,
    api_key: String,
    base_url: String,
    timeout_sec: u64,
    temperature: Option<f64>,
    top_p: Option<f64>,
    max_tokens: Option<i64>,
    app_url: String,
    app_name: String,
}

impl OpenRouterProvider {
    pub fn new(config: OpenRouterConfig) -> Self {
        OpenRouterProvider {
            base: ProviderBase::new(config.retries, config.backoff_sec, config.interval_sec)
                .with_context_window(config.context_window),
            api_key: config.api_key,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            timeout_sec: config.timeout_sec,
            temperature: config.temperature,
            top_p: config.top_p,
            max_tokens: config.max_tokens,
            app_url: config.app_url,
            app_name: config.app_name,
        }
    }
}

impl Provider for OpenRouterProvider {
    fn name(&self) -> &str {
        "OpenRouterProvider"
    }

    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn tool_dialect(&self) -> ToolDialect {
        ToolDialect::Openai
    }

    fn chat(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&[ToolSpec]>,
        effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        let mut headers = bearer_headers(&self.api_key);
        if !self.app_url.is_empty() {
            headers.push(("HTTP-Referer".to_string(), self.app_url.clone()));
        }
        if !self.app_name.is_empty() {
            headers.push(("X-Title".to_string(), self.app_name.clone()));
        }

        let mut payload = chat_completions_payload(
            model,
            messages,
            self.temperature,
            self.top_p,
            ("max_tokens", self.max_tokens),
        );
        // OpenRouter nests the level rather than taking OpenAI's flat key, and
        // normalizes it onward to whatever the routed model actually wants.
        if let Some(effort) = self.effective_effort(effort) {
            payload.insert("reasoning".to_string(), json!({"effort": effort.as_str()}));
        }
        attach_tool_schemas(&mut payload, self.effective_dialect(), tools);

        post_chat_completions(
            &self.base,
            &self.base_url,
            payload,
            &headers,
            self.timeout_sec,
            model,
        )
    }
}
