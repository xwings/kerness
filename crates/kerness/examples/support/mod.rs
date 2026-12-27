//! A provider that reads from a script, shared by the examples that need no key.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kerness::provider::ProviderBase;
use kerness::{Error, Provider, ProviderResponse, ReasoningEffort, Result, ToolSpec};
use serde_json::Value;

/// Exhausting the script is an error, so unexpected provider calls are visible.
pub struct Scripted {
    base: ProviderBase,
    replies: Vec<&'static str>,
    calls: AtomicUsize,
}

impl Scripted {
    pub fn new(replies: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            base: ProviderBase::new(0, 0.0, None),
            replies: replies.to_vec(),
            calls: AtomicUsize::new(0),
        })
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Provider for Scripted {
    fn name(&self) -> &str {
        "offline-script"
    }
    fn base(&self) -> &ProviderBase {
        &self.base
    }

    fn chat(
        &self,
        _model: &str,
        _messages: &[Value],
        _tools: Option<&[ToolSpec]>,
        _effort: ReasoningEffort,
    ) -> Result<ProviderResponse> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.replies
            .get(index)
            .map(|reply| ProviderResponse::text(*reply))
            .ok_or_else(|| Error::provider("Offline script exhausted: unexpected provider request"))
    }
}
