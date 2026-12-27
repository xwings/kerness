//! Providers by name: what `provider/model` connects to.
//!
//! One string is enough to run on. `anthropic/claude-opus-5-6` says who serves
//! the model, the key comes from the environment under the name that provider's
//! own tools use, and what follows the first slash is passed on as it stands.
//!
//! The string may come out of a harness file somebody else wrote. So it can
//! pick a provider from this table and nothing more: where that provider lives
//! and which key it gets are settled by the table and the caller's environment.
//! A file that could name an address could have a key sent to it.

use std::sync::Arc;

use super::{
    ClaudeConfig, ClaudeCredential, ClaudeProvider, CustomConfig, CustomProvider, OpenAiConfig,
    OpenAiProvider, OpenRouterConfig, OpenRouterProvider, Provider, CLAUDE_BASE_URL,
    OPENAI_BASE_URL, OPENROUTER_BASE_URL,
};
use crate::error::{Error, Result};
use crate::pyfmt;
use crate::utils::closest;

/// The model of last resort: read where neither the caller nor the harness file
/// names one.
pub const MODEL_VARIABLE: &str = "KERNESS_MODEL";

/// One API a model string can name.
struct Vendor {
    name: &'static str,
    /// Where it lives unless [`Vendor::address`] says otherwise. Empty when only
    /// the environment knows.
    base_url: &'static str,
    /// The environment variable that moves it.
    address: &'static str,
    /// The environment variables its key may be in; the first one set wins.
    keys: &'static [&'static str],
    /// Whether it answers without a key.
    open: bool,
    /// How the names of its models begin, for one written without a provider.
    begins: &'static [&'static str],
}

const VENDORS: &[Vendor] = &[
    Vendor {
        name: "anthropic",
        base_url: CLAUDE_BASE_URL,
        address: "ANTHROPIC_BASE_URL",
        keys: &["ANTHROPIC_API_KEY"],
        open: false,
        begins: &["claude-"],
    },
    Vendor {
        name: "openai",
        base_url: OPENAI_BASE_URL,
        address: "OPENAI_BASE_URL",
        keys: &["OPENAI_API_KEY"],
        open: false,
        begins: &["gpt-"],
    },
    Vendor {
        name: "gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        address: "GEMINI_BASE_URL",
        keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        open: false,
        begins: &["gemini-"],
    },
    Vendor {
        name: "openrouter",
        base_url: OPENROUTER_BASE_URL,
        address: "OPENROUTER_BASE_URL",
        keys: &["OPENROUTER_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "groq",
        base_url: "https://api.groq.com/openai/v1",
        address: "GROQ_BASE_URL",
        keys: &["GROQ_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "mistral",
        base_url: "https://api.mistral.ai/v1",
        address: "MISTRAL_BASE_URL",
        keys: &["MISTRAL_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "deepseek",
        base_url: "https://api.deepseek.com/v1",
        address: "DEEPSEEK_BASE_URL",
        keys: &["DEEPSEEK_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "xai",
        base_url: "https://api.x.ai/v1",
        address: "XAI_BASE_URL",
        keys: &["XAI_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "together",
        base_url: "https://api.together.xyz/v1",
        address: "TOGETHER_BASE_URL",
        keys: &["TOGETHER_API_KEY"],
        open: false,
        begins: &[],
    },
    Vendor {
        name: "ollama",
        base_url: "http://localhost:11434/v1",
        address: "OLLAMA_BASE_URL",
        keys: &["OLLAMA_API_KEY"],
        open: true,
        begins: &[],
    },
    Vendor {
        name: "lmstudio",
        base_url: "http://localhost:1234/v1",
        address: "LMSTUDIO_BASE_URL",
        keys: &["LMSTUDIO_API_KEY"],
        open: true,
        begins: &[],
    },
    // Whatever else speaks the OpenAI protocol.
    Vendor {
        name: "custom",
        base_url: "",
        address: "KERNESS_BASE_URL",
        keys: &["KERNESS_API_KEY"],
        open: true,
        begins: &[],
    },
];

/// Every provider a model string can name.
pub fn known_providers() -> Vec<&'static str> {
    VENDORS.iter().map(|vendor| vendor.name).collect()
}

/// A model, and who serves it.
#[derive(Clone)]
pub struct ModelRef {
    vendor: &'static Vendor,
    model: String,
}

impl std::fmt::Debug for ModelRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ModelRef({self})")
    }
}

impl std::fmt::Display for ModelRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.vendor.name, self.model)
    }
}

impl ModelRef {
    /// Read `provider/model`.
    ///
    /// The provider may be left off a name only one of them could have, such as
    /// `claude-opus-5-6`. Everything after the first slash is the model, so a
    /// model whose own name has slashes in it is written whole:
    /// `openrouter/anthropic/claude-opus-5.6`.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let written = pyfmt::repr_str(text);
        let found = |vendor: &'static Vendor, model: &str| {
            if model.trim().is_empty() {
                return Err(Error::Value(format!(
                    "The model {written} names a provider and no model."
                )));
            }
            Ok(ModelRef {
                vendor,
                model: model.trim().to_string(),
            })
        };
        let Some((provider, model)) = text.split_once('/') else {
            let vendor = VENDORS
                .iter()
                .find(|vendor| vendor.begins.iter().any(|start| text.starts_with(start)));
            return match vendor {
                Some(vendor) => found(vendor, text),
                None => Err(Error::Value(format!(
                    "The model {written} does not say who serves it. Write it as \
                     provider/model, for example anthropic/claude-opus-5-6 or ollama/{}. \
                     Known providers: {}.",
                    if text.is_empty() { "llama3.3" } else { text },
                    known_providers().join(", ")
                ))),
            };
        };
        let provider = provider.trim().to_lowercase();
        if let Some(vendor) = VENDORS.iter().find(|vendor| vendor.name == provider) {
            return found(vendor, model);
        }
        let guess = closest(&provider, known_providers())
            .map(|near| format!(" Did you mean {near}/{model}?"))
            .unwrap_or_default();
        Err(Error::Value(format!(
            "The model {written} names a provider nobody here knows.{guess} Known providers: \
             {}. A model that lives on OpenRouter is written openrouter/{text}, and one behind \
             any other OpenAI-compatible API custom/{text}, with its address in \
             KERNESS_BASE_URL.",
            known_providers().join(", ")
        )))
    }

    /// Who serves it.
    pub fn provider(&self) -> &'static str {
        self.vendor.name
    }

    /// What they call it.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// What has to be set in the environment before [`ModelRef::connect`] can
    /// work, or `None` when it is ready to.
    pub fn missing(&self) -> Option<&'static str> {
        self.missing_from(&environment)
    }

    /// The provider, with its key and address taken from the environment.
    ///
    /// Nothing is sent: a wrong key shows on the first request.
    pub fn connect(&self) -> Result<Arc<dyn Provider>> {
        self.connect_with(&environment)
    }

    fn missing_from(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
        if self.vendor.base_url.is_empty() && env(self.vendor.address).is_none() {
            return Some(self.vendor.address);
        }
        let keyed = self.vendor.open || self.vendor.keys.iter().any(|name| env(name).is_some());
        (!keyed).then_some(self.vendor.keys[0])
    }

    /// Where requests go: the environment's address, or the provider's own.
    fn address(&self, env: &dyn Fn(&str) -> Option<String>) -> String {
        let Some(address) = env(self.vendor.address) else {
            return self.vendor.base_url.to_string();
        };
        // Every other tool that reads this one adds the version to it, so an
        // address set for them has none.
        let trimmed = address.trim_end_matches('/');
        if self.vendor.name == "anthropic" && !trimmed.ends_with("/v1") {
            return format!("{trimmed}/v1");
        }
        address
    }

    fn connect_with(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<Arc<dyn Provider>> {
        if let Some(variable) = self.missing_from(env) {
            return Err(Error::Value(format!(
                "{variable} is not set in the environment, and {self} needs it."
            )));
        }
        let api_key = self
            .vendor
            .keys
            .iter()
            .find_map(|name| env(name))
            .unwrap_or_default();
        let base_url = self.address(env);
        Ok(match self.vendor.name {
            "anthropic" => Arc::new(ClaudeProvider::new(ClaudeConfig {
                credential: ClaudeCredential::ApiKey(api_key),
                base_url,
                ..ClaudeConfig::default()
            })),
            "openai" => Arc::new(OpenAiProvider::new(OpenAiConfig {
                api_key,
                base_url,
                ..OpenAiConfig::default()
            })?),
            "openrouter" => Arc::new(OpenRouterProvider::new(OpenRouterConfig {
                api_key,
                base_url,
                ..OpenRouterConfig::default()
            })),
            name => Arc::new(CustomProvider::new(CustomConfig {
                name: name.to_string(),
                url: base_url,
                api_key,
                ..CustomConfig::default()
            })),
        })
    }
}

/// Connect to the model *text* names, and return what its provider calls it.
///
/// ```no_run
/// let (provider, model) = kerness::provider::connect("anthropic/claude-opus-5-6")?;
/// assert_eq!(model, "claude-opus-5-6");
/// # Ok::<(), kerness::Error>(())
/// ```
pub fn connect(text: &str) -> Result<(Arc<dyn Provider>, String)> {
    let model = ModelRef::parse(text)?;
    Ok((model.connect()?, model.model))
}

/// The model [`MODEL_VARIABLE`] names, if it is set.
pub fn fallback_model() -> Option<String> {
    environment(MODEL_VARIABLE)
}

/// A variable that is set to something. An empty one is how a shell or a CI
/// file writes "not set".
fn environment(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(text: &str) -> String {
        ModelRef::parse(text)
            .expect_err("not a model that can be found")
            .to_string()
    }

    /// An environment holding exactly *pairs*.
    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn the_first_part_names_the_provider_and_the_rest_is_the_model() {
        for (text, provider, model) in [
            ("anthropic/claude-opus-5-6", "anthropic", "claude-opus-5-6"),
            ("OpenAI/gpt-5", "openai", "gpt-5"),
            (
                "openrouter/anthropic/claude-opus-5.6",
                "openrouter",
                "anthropic/claude-opus-5.6",
            ),
            (
                "openrouter/openrouter/auto",
                "openrouter",
                "openrouter/auto",
            ),
            ("ollama/qwen3:8b", "ollama", "qwen3:8b"),
            // Only one of them could have these.
            ("claude-opus-5-6", "anthropic", "claude-opus-5-6"),
            ("gemini-2.5-pro", "gemini", "gemini-2.5-pro"),
        ] {
            let parsed = ModelRef::parse(text).expect(text);
            assert_eq!((parsed.provider(), parsed.model()), (provider, model));
        }
    }

    #[test]
    fn a_name_that_leads_nowhere_says_how_to_write_one() {
        let bare = refusal("llama3.3");
        assert!(bare.contains("does not say who serves it"), "{bare}");
        assert!(bare.contains("ollama/llama3.3"), "{bare}");

        let slip = refusal("antropic/claude-opus-5-6");
        assert!(
            slip.contains("Did you mean anthropic/claude-opus-5-6?"),
            "{slip}"
        );

        let elsewhere = refusal("meta-llama/llama-4");
        assert!(!elsewhere.contains("Did you mean"), "{elsewhere}");
        assert!(
            elsewhere.contains("openrouter/meta-llama/llama-4"),
            "{elsewhere}"
        );

        assert!(refusal("openai/").contains("no model"));
    }

    #[test]
    fn a_missing_key_is_named_before_anything_is_sent() {
        let claude = ModelRef::parse("anthropic/claude-opus-5-6").unwrap();
        assert_eq!(claude.missing_from(&env(&[])), Some("ANTHROPIC_API_KEY"));
        let error = claude.connect_with(&env(&[])).map(|_| ()).unwrap_err();
        assert!(
            error.to_string().contains("ANTHROPIC_API_KEY is not set"),
            "{error}"
        );

        // The second name a key goes by is as good as the first.
        let gemini = ModelRef::parse("gemini/gemini-2.5-pro").unwrap();
        assert_eq!(gemini.missing_from(&env(&[("GOOGLE_API_KEY", "k")])), None);

        // A server on this machine wants none, and one nobody has placed wants
        // its address first.
        let local = ModelRef::parse("ollama/qwen3").unwrap();
        assert_eq!(local.missing_from(&env(&[])), None);
        let custom = ModelRef::parse("custom/anything").unwrap();
        assert_eq!(custom.missing_from(&env(&[])), Some("KERNESS_BASE_URL"));
        assert_eq!(
            custom.missing_from(&env(&[("KERNESS_BASE_URL", "http://box:8000/v1")])),
            None
        );
    }

    #[test]
    fn every_provider_in_the_table_connects_under_its_own_name() {
        let everything = |_: &str| Some("http://localhost:9".to_string());
        for name in known_providers() {
            let model = ModelRef::parse(&format!("{name}/m")).expect(name);
            let provider = model.connect_with(&everything).expect(name);
            let shown = match name {
                "anthropic" => "ClaudeProvider",
                "openai" => "OpenAiProvider",
                "openrouter" => "OpenRouterProvider",
                other => other,
            };
            assert_eq!(provider.name(), shown);
        }
    }

    /// The official SDKs and most gateways take this address without a version
    /// and add it themselves.
    #[test]
    fn an_anthropic_address_works_with_and_without_its_version() {
        let claude = ModelRef::parse("anthropic/claude-opus-5-6").unwrap();
        for address in [
            "http://gate",
            "http://gate/",
            "http://gate/v1",
            "http://gate/v1/",
        ] {
            let sent_to = claude.address(&|_: &str| Some(address.to_string()));
            assert_eq!(sent_to.trim_end_matches('/'), "http://gate/v1", "{address}");
        }
        assert_eq!(claude.address(&env(&[])), CLAUDE_BASE_URL);

        // Anybody else's is taken as written.
        let local = ModelRef::parse("ollama/qwen3").unwrap();
        assert_eq!(
            local.address(&env(&[("OLLAMA_BASE_URL", "http://box:1/api")])),
            "http://box:1/api"
        );
    }
}
