//! The framework's error type.
//!
//! One flat enum, which the Python bindings fan back out into an exception
//! class per variant.
//! The hierarchy is only two levels deep and callers branch on exactly one
//! relationship — "is this a provider error?" — so [`Error::is_provider`]
//! carries what a nested enum would have cost a type to express.

use std::fmt;

/// Every way a run can fail.
///
/// `Display` is the message a caller reads, and the bindings surface each
/// variant as its own exception class — so the split drawn here is the split
/// every caller sees, in either language.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Error {
    /// A provider failed in a way none of the specific variants describe.
    Provider(String),
    /// The provider answered with a non-2xx status.
    ProviderHttp {
        status_code: u16,
        url: String,
        body: String,
        /// How long the service asked to be left alone, when it said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_sec: Option<u64>,
    },
    /// The provider could not be reached at all.
    ProviderNetwork { url: String, cause: String },
    /// The provider answered with neither content nor tool calls.
    ProviderEmpty(String),
    /// The model declined to answer.
    ///
    /// Its own variant because nothing went wrong in transit: the request
    /// arrived, was read, and was turned down, so sending it again buys the
    /// same answer at the same price. A caller that catches this has a prompt
    /// to change or another model to ask.
    ProviderRefused(String),
    /// The session cannot proceed: a broken contract, limit, or configuration.
    Session(String),
    /// A gameplan file could not be read or parsed.
    GameplanLoad(String),
    /// The access policy refused a command or path.
    AccessDenied(String),
    /// A required file is absent. Surfaced as Python's `FileNotFoundError`,
    /// which is what the loaders raise rather than a framework exception —
    /// a missing persona or skill file is the caller's typo, not a broken
    /// contract.
    NotFound(String),
    /// A file the caller wrote is malformed. Surfaced as Python's `ValueError`,
    /// which is what the skill loader and agent validation raise rather than a
    /// framework exception — a bad skill name is the author's typo, not a
    /// broken session contract.
    Value(String),
    /// Any other filesystem failure. Surfaced as Python's `OSError`.
    Io(String),
}

impl Error {
    /// Whether this is one of the provider variants.
    ///
    /// Used after retry exhaustion to distinguish provider failures for
    /// capability fallback, and by runtime compatibility paths that handle
    /// provider failures separately from host errors.
    pub fn is_provider(&self) -> bool {
        matches!(
            self,
            Error::Provider(_)
                | Error::ProviderHttp { .. }
                | Error::ProviderNetwork { .. }
                | Error::ProviderEmpty(_)
                | Error::ProviderRefused(_)
        )
    }

    /// Whether sending the same request again could end differently.
    ///
    /// A rejected key or a malformed request fails the same way every time, so
    /// repeating one only delays the message its author needs. What earns a
    /// second attempt is a service that was busy, unreachable, or answered with
    /// something nobody could read.
    ///
    /// A failure from outside the provider family comes out of a host's own
    /// provider. This list knows nothing about those, so they keep the whole
    /// retry budget.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::ProviderHttp {
                status_code, body, ..
            } => {
                matches!(status_code, 408 | 409 | 425 | 429 | 500..=599)
                    // Groq's word for "the model wrote a tool call I could not
                    // parse". The status blames the request; what failed was
                    // one sample, and the next one may well parse.
                    || body.contains("tool_use_failed")
            }
            Error::ProviderRefused(_) => false,
            _ => true,
        }
    }

    /// Whether this is the provider refusing a request for being too long.
    ///
    /// The one provider failure a session can do something about. The
    /// framework's token counting is a character heuristic — see
    /// [`crate::compaction`] — so a request it measured as fitting can still
    /// come back refused, and the answer is to compact and call again rather
    /// than to write the turn off.
    ///
    /// Recognised by phrase because no backend gives the condition a status
    /// code of its own: OpenAI and OpenRouter answer 400, Anthropic 400 or 413,
    /// and all of them say what actually happened only in the body. A phrase
    /// list is wrong when a vendor rewrites its message, and wrong in the safe
    /// direction — an unrecognised refusal remains an ordinary provider
    /// failure and reaches the caller when recovery is exhausted.
    pub fn is_context_overflow(&self) -> bool {
        let Error::ProviderHttp {
            status_code, body, ..
        } = self
        else {
            return false;
        };
        if !matches!(status_code, 400 | 413) {
            return false;
        }
        let body = body.to_lowercase();
        [
            "context length",
            "context_length",
            "context window",
            "maximum context",
            "too many tokens",
            "prompt is too long",
            "input length",
        ]
        .iter()
        .any(|phrase| body.contains(phrase))
    }

    /// Shorthand for an [`Error::ProviderHttp`] that named no wait.
    pub fn http(status_code: u16, url: impl Into<String>, body: impl Into<String>) -> Self {
        Error::ProviderHttp {
            status_code,
            url: url.into(),
            body: body.into(),
            retry_after_sec: None,
        }
    }

    /// Shorthand for [`Error::Session`] over anything string-like.
    pub fn session(message: impl Into<String>) -> Self {
        Error::Session(message.into())
    }

    /// Shorthand for [`Error::Provider`] over anything string-like.
    pub fn provider(message: impl Into<String>) -> Self {
        Error::Provider(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Provider(msg)
            | Error::ProviderEmpty(msg)
            | Error::ProviderRefused(msg)
            | Error::Session(msg)
            | Error::GameplanLoad(msg)
            | Error::AccessDenied(msg)
            | Error::NotFound(msg)
            | Error::Value(msg)
            | Error::Io(msg) => f.write_str(msg),
            Error::ProviderHttp {
                status_code,
                url,
                body,
                ..
            } => write!(f, "HTTP {status_code} from {url}: {body}"),
            Error::ProviderNetwork { url, cause } => {
                write!(f, "Network error for {url}: {cause}")
            }
        }
    }
}

impl std::error::Error for Error {}

/// The crate's result alias.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status_code: u16, body: &str) -> Error {
        Error::http(
            status_code,
            "https://api.example.com/v1/chat/completions",
            body,
        )
    }

    /// One phrase per backend, as each of them actually words it.
    #[test]
    fn a_refusal_about_length_is_told_apart_from_every_other_refusal() {
        assert!(http(
            400,
            "This model's maximum context length is 128000 tokens, however you requested 131000"
        )
        .is_context_overflow());
        assert!(http(400, "prompt is too long: 210000 tokens > 200000").is_context_overflow());
        assert!(http(413, "Input length exceeds the context window").is_context_overflow());

        // A different 400 is a different problem, and compacting would not fix
        // it — it would just cost a summary call before failing the same way.
        assert!(!http(400, "invalid api key").is_context_overflow());
        assert!(!http(400, "tools is not supported").is_context_overflow());
        // Nothing about a server fault says the request was too long.
        assert!(!http(500, "maximum context length exceeded").is_context_overflow());
        assert!(!Error::provider("backend is down").is_context_overflow());
    }

    #[test]
    fn an_overflow_is_still_a_provider_error() {
        // The retry and dialect-fallback paths must keep seeing it as one.
        let error = http(400, "maximum context length is 128000 tokens");
        assert!(error.is_provider());
        assert!(error.is_context_overflow());
    }

    #[test]
    fn only_a_failure_that_could_end_differently_is_worth_repeating() {
        for status in [408, 409, 425, 429, 500, 502, 503, 529] {
            assert!(http(status, "busy").is_transient(), "{status}");
        }
        for status in [400, 401, 402, 403, 404, 413, 422] {
            assert!(!http(status, "no").is_transient(), "{status}");
        }
        assert!(Error::ProviderNetwork {
            url: "https://x".into(),
            cause: "connection reset".into(),
        }
        .is_transient());
        assert!(Error::provider("Invalid JSON response").is_transient());
        assert!(
            !Error::ProviderRefused("the model declined".into()).is_transient(),
            "asking again buys the same refusal at the same price"
        );
        // The status says the request was wrong; the body says one sample was.
        assert!(http(400, r#"{"error":{"code":"tool_use_failed"}}"#).is_transient());
        // A host's own provider may know better than this list.
        assert!(Error::session("a host failure").is_transient());
    }

    #[test]
    fn a_snapshot_written_before_the_wait_was_recorded_still_reads() {
        let saved = serde_json::json!({
            "ProviderHttp": {"status_code": 429, "url": "https://x", "body": "slow down"}
        });
        assert_eq!(
            serde_json::from_value::<Error>(saved).expect("the field has a default"),
            Error::http(429, "https://x", "slow down")
        );
    }
}
