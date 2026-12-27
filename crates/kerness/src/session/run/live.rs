//! A reply while it is being written, for whoever watches the run.
//!
//! [`RunEvent`](super::RunEvent)s say what happened. This says what is
//! happening, which is a different promise: a delta is a preview, it can be
//! taken back, and losing one costs the run nothing. The text that counts is
//! in the [`TurnCommitted`](super::RunEventKind::TurnCommitted) that follows.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::{lock, with_stop, RunControl};
use crate::error::Result;
use crate::stream::{with_sink, CallFilter, Delta};

/// One piece of a reply, and whose it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDelta {
    /// The turn it belongs to, as in the events of the same run.
    pub turn_id: u64,
    pub actor: String,
    /// What the reply is for, such as `turn from Alice` or `final summary`.
    pub purpose: String,
    #[serde(flatten)]
    pub delta: Delta,
}

/// Hears every agent's reply as it arrives.
///
/// Asking for one is what makes a provider stream at all. The agents of a
/// parallel phase write at the same time, each from its own thread, so their
/// pieces arrive interleaved and only `turn_id` tells them apart.
pub type RunDeltaSink = Arc<dyn Fn(&RunDelta) + Send + Sync>;

/// One request being listened to.
struct Live {
    sink: RunDeltaSink,
    about: RunDelta,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    filter: CallFilter,
    /// Whether anything reached the sink that a failure would have to take back.
    shown: bool,
}

impl Live {
    fn hear(&self, delta: Delta) {
        // Let go of the lock before telling anybody: a listener may take its
        // time, or start something that writes on this thread as well.
        let delta = {
            let mut state = lock(&self.state);
            match delta {
                Delta::Text(text) => {
                    let text = state.filter.push(&text);
                    state.showing(Delta::Text(text))
                }
                Delta::Reasoning(text) => state.showing(Delta::Reasoning(text)),
                Delta::Discard => state.taking_back(),
            }
        };
        self.tell(delta);
    }

    /// The reply is over. What the filter still held was no tool call after
    /// all, unless there is no reply.
    fn end(&self, arrived: bool) {
        let delta = {
            let mut state = lock(&self.state);
            let rest = state.filter.finish();
            if arrived {
                state.showing(Delta::Text(rest))
            } else {
                state.taking_back()
            }
        };
        self.tell(delta);
    }

    fn tell(&self, delta: Option<Delta>) {
        if let Some(delta) = delta {
            (self.sink)(&RunDelta {
                delta,
                ..self.about.clone()
            });
        }
    }
}

impl State {
    fn showing(&mut self, delta: Delta) -> Option<Delta> {
        let empty = matches!(&delta, Delta::Text(text) | Delta::Reasoning(text) if text.is_empty());
        self.shown |= !empty;
        (!empty).then_some(delta)
    }

    fn taking_back(&mut self) -> Option<Delta> {
        self.filter = CallFilter::default();
        std::mem::take(&mut self.shown).then_some(Delta::Discard)
    }
}

/// Make one provider request with *sink* hearing the reply as it is written,
/// for as long as *control* wants it.
///
/// What the sink is left with is what the request returned, or nothing when it
/// failed. Tool calls written into the text are kept out of it, whatever the
/// dialect, because the session reads them out of the text whatever the dialect.
pub(super) fn narrate<T>(
    control: &RunControl,
    sink: Option<&RunDeltaSink>,
    turn_id: u64,
    actor: &str,
    purpose: &str,
    request: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let request = || with_stop(control.check(), request);
    let Some(sink) = sink else {
        return request();
    };
    let live = Arc::new(Live {
        sink: Arc::clone(sink),
        about: RunDelta {
            turn_id,
            actor: actor.to_string(),
            purpose: purpose.to_string(),
            delta: Delta::Discard,
        },
        state: Mutex::default(),
    });
    let listener = Arc::clone(&live);
    let answer = with_sink(Some(Arc::new(move |delta| listener.hear(delta))), request);
    live.end(answer.is_ok());
    answer
}
