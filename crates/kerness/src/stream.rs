//! Live output: what a model is writing, while it writes it.
//!
//! Built the way [`crate::usage`] is. A listener is installed for the current
//! thread around one provider call, and a backend that can stream looks for one
//! before it decides how to send the request. Nobody listening means an
//! ordinary request, so a run that only wants the answer never pays for a
//! connection held open to narrate it.
//!
//! A delta is a preview and never a record. The reply a session commits is the
//! one the provider returned whole, which is why [`Delta::Discard`] exists: a
//! request that dies half-way is sent again, and whoever printed the first half
//! has to know that it no longer counts.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::tooling::contains_tool_calls_key;

/// One piece of a reply in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum Delta {
    /// Text of the answer, to be appended to what came before it.
    Text(String),
    /// Reasoning the model chose to show ahead of its answer.
    Reasoning(String),
    /// Everything shown for this reply so far is void, and a fresh attempt
    /// follows.
    Discard,
}

/// Receives deltas as they arrive.
///
/// `Send + Sync` because the agents of a concurrent batch write at the same
/// time, each on its own thread.
pub type DeltaSink = Arc<dyn Fn(Delta) + Send + Sync>;

/// Answers whether what is being waited for is no longer wanted.
pub type StopCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// How often whoever waits looks up to ask that.
pub(crate) const GLANCE: Duration = Duration::from_millis(50);

thread_local! {
    static SINK: RefCell<Option<DeltaSink>> = const { RefCell::new(None) };
    static SHOWN: Cell<bool> = const { Cell::new(false) };
    static STOP: RefCell<Option<StopCheck>> = const { RefCell::new(None) };
}

/// Puts the previous listener back, on unwind as well as on return.
struct SinkGuard {
    previous: Option<DeltaSink>,
    shown: bool,
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        SINK.with(|sink| sink.replace(self.previous.take()));
        SHOWN.with(|shown| shown.set(self.shown));
    }
}

/// Run *operation* with *sink* hearing every delta produced on this thread.
///
/// `None` silences whatever was listening before, which is what a call nobody
/// should watch wants — a compaction summary written in the middle of a turn is
/// not part of that turn's answer.
pub fn with_sink<T>(sink: Option<DeltaSink>, operation: impl FnOnce() -> T) -> T {
    let _guard = SinkGuard {
        previous: SINK.with(|slot| slot.replace(sink)),
        shown: SHOWN.with(|shown| shown.replace(false)),
    };
    operation()
}

/// Run *operation*, giving up what it waits for on this thread once *stop*
/// says so, or whoever could say so before.
///
/// A host that is told to stop in a way of its own, such as the signals of an
/// interpreter or a client that hangs up, starts its session in here. The run
/// goes on asking for as long as it lives, on every thread it uses.
pub fn with_stop<T>(stop: StopCheck, operation: impl FnOnce() -> T) -> T {
    struct StopGuard(Option<StopCheck>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            STOP.with(|slot| slot.replace(self.0.take()));
        }
    }
    let before = stop_check();
    let either: StopCheck = match before.clone() {
        Some(before) => Arc::new(move || stop() || before()),
        None => stop,
    };
    STOP.with(|slot| slot.replace(Some(either)));
    let _guard = StopGuard(before);
    operation()
}

/// Whether whoever asked for this has given up on it.
///
/// Asked while an answer is waited for, between the events of a stream, and
/// before a request is repeated. A provider or handler of the host that takes its
/// time does well to ask it too.
pub fn stopped() -> bool {
    stop_check().is_some_and(|stop| stop())
}

/// What [`stopped`] asks on this thread, for whoever wants to ask it on another.
pub(crate) fn stop_check() -> Option<StopCheck> {
    STOP.with(|slot| slot.borrow().clone())
}

/// What a request comes to that was given up.
pub(crate) fn given_up() -> Error {
    Error::session("Cancelled before the reply was complete.")
}

/// Sleep for *duration*, or until nobody wants what comes after it.
pub(crate) fn pause(duration: Duration) {
    let started = Instant::now();
    while !stopped() {
        let left = duration.saturating_sub(started.elapsed());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(GLANCE));
    }
}

/// Whether anybody on this thread is watching.
pub fn listening() -> bool {
    SINK.with(|sink| sink.borrow().is_some())
}

/// Hand *delta* to whoever is watching.
///
/// Empty text is dropped here so that no producer has to: vendors send empty
/// chunks as keep-alives, and a listener has nothing to do with one.
pub fn emit(delta: Delta) {
    match &delta {
        Delta::Text(text) | Delta::Reasoning(text) if text.is_empty() => return,
        Delta::Text(_) | Delta::Reasoning(_) => SHOWN.with(|shown| shown.set(true)),
        Delta::Discard => SHOWN.with(|shown| shown.set(false)),
    }
    // Cloned out so the slot is not borrowed while the listener runs: one that
    // makes a provider call of its own would otherwise panic on the borrow.
    if let Some(sink) = SINK.with(|sink| sink.borrow().clone()) {
        sink(delta);
    }
}

/// Take back what the last attempt showed, if it showed anything.
///
/// For a provider that is about to send its request again.
pub fn discard() {
    if SHOWN.with(Cell::get) {
        emit(Delta::Discard);
    }
}

/// Keeps a tool call written as text out of a listener's sight.
///
/// Under the text protocol the model asks for a tool by writing JSON into its
/// answer. The session reads that JSON and acts on it, so printing it would
/// show a person the machinery instead of the reply.
///
/// What counts as a call here is what [`crate::tooling::parse_tool_calls`]
/// counts: a `tool_calls` fence, a `json` fence whose body has the key, or a
/// reply that is nothing but such an object. The first is known by its label.
/// The other two are known only once they are complete, so they are held until
/// then and shown late when they turn out to be ordinary JSON.
#[derive(Debug, Default)]
pub struct CallFilter {
    /// Text not shown yet because of what it might turn into.
    held: String,
    state: FilterState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FilterState {
    /// Nothing but whitespace so far.
    #[default]
    Start,
    Prose,
    /// Inside a fence, waiting for the line that closes it.
    Block {
        calls: bool,
    },
    /// The whole reply is an object.
    Object,
}

impl CallFilter {
    /// Feed the next piece of text; what comes back is safe to show.
    pub fn push(&mut self, text: &str) -> String {
        let mut shown = String::new();
        for ch in text.chars() {
            self.held.push(ch);
            match self.state {
                FilterState::Object => {}
                FilterState::Block { calls } => {
                    if ch == '\n' && closes_a_fence(&self.held) {
                        self.state = FilterState::Prose;
                        let block = std::mem::take(&mut self.held);
                        if !calls && !contains_tool_calls_key(&block) {
                            shown.push_str(&block);
                        }
                    }
                }
                FilterState::Start | FilterState::Prose => {
                    if self.state == FilterState::Start {
                        if ch.is_whitespace() {
                            continue;
                        }
                        if ch == '{' {
                            self.state = FilterState::Object;
                            continue;
                        }
                        self.state = FilterState::Prose;
                    }
                    if ch == '\n' {
                        if let Some(calls) = opens_a_fence(&self.held) {
                            self.state = FilterState::Block { calls };
                            continue;
                        }
                    }
                    // Let go of everything that can no longer be a fence, from
                    // the front, so prose reaches the listener as it is written.
                    let keep = self
                        .held
                        .char_indices()
                        .map(|(at, _)| at)
                        .find(|at| may_open_a_fence(&self.held[*at..]))
                        .unwrap_or(self.held.len());
                    shown.extend(self.held.drain(..keep));
                }
            }
        }
        shown
    }

    /// What was still held when the reply ended.
    pub fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        let hide = match std::mem::take(&mut self.state) {
            FilterState::Block { calls } => calls || contains_tool_calls_key(&held),
            FilterState::Object => contains_tool_calls_key(&held),
            FilterState::Start | FilterState::Prose => opens_a_fence(&held) == Some(true),
        };
        if hide {
            String::new()
        } else {
            held
        }
    }
}

/// The two labels a block of calls arrives under.
const LABELS: [&str; 2] = ["tool_calls", "json"];

/// The label *text* ends its line with, when the line opens one of the fences
/// that can hold calls: `true` for the one that always does.
fn opens_a_fence(text: &str) -> Option<bool> {
    let (_, label) = text.trim_end().rsplit_once("```")?;
    LABELS
        .iter()
        .find(|known| label.eq_ignore_ascii_case(known))
        .map(|known| *known == "tool_calls")
}

/// Whether *text*, starting at its first character, could still grow into the
/// opening of such a fence.
fn may_open_a_fence(text: &str) -> bool {
    LABELS.iter().any(|label| {
        let opening = format!("```{label}");
        let line = text.to_ascii_lowercase();
        opening.starts_with(&line) || (line.trim_end() == opening && !line.contains('\n'))
    })
}

/// Whether the last complete line of *text* closes a fence. Its first line is
/// the one that opened it, and carries a label, so it can never be mistaken.
fn closes_a_fence(text: &str) -> bool {
    text.lines()
        .next_back()
        .is_some_and(|line| line.trim() == "```")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn recorder() -> (DeltaSink, Arc<Mutex<Vec<Delta>>>) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&heard);
        (
            Arc::new(move |delta| kept.lock().unwrap().push(delta)),
            heard,
        )
    }

    #[test]
    fn a_listener_hears_only_what_happens_inside_its_own_call() {
        let (sink, heard) = recorder();
        assert!(!listening());
        emit(Delta::Text("nobody".into()));
        with_sink(Some(sink), || {
            assert!(listening());
            emit(Delta::Text("a".into()));
            emit(Delta::Text(String::new()));
            with_sink(None, || emit(Delta::Text("a private call".into())));
            emit(Delta::Reasoning("b".into()));
        });
        assert!(!listening());
        assert_eq!(
            *heard.lock().unwrap(),
            [Delta::Text("a".into()), Delta::Reasoning("b".into())]
        );
    }

    #[test]
    fn a_discard_is_sent_only_when_there_is_something_to_take_back() {
        let (sink, heard) = recorder();
        with_sink(Some(sink), || {
            discard();
            emit(Delta::Text("half an ans".into()));
            discard();
            discard();
        });
        assert_eq!(
            *heard.lock().unwrap(),
            [Delta::Text("half an ans".into()), Delta::Discard]
        );
    }

    #[test]
    fn a_pause_ends_early_when_the_reply_is_no_longer_wanted() {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let started = Instant::now();
        let stop = move || count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2;
        with_stop(Arc::new(stop), || pause(Duration::from_secs(60)));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(!stopped(), "the question ends with the call it was about");
        // Something inside of what was given up is given up too.
        let inner = || with_stop(Arc::new(|| false), stopped);
        assert!(with_stop(Arc::new(|| true), inner));

        let started = Instant::now();
        pause(Duration::from_millis(5));
        assert!(started.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn a_listener_may_itself_run_something_that_emits() {
        let (inner, heard) = recorder();
        let sink: DeltaSink = Arc::new(move |_| {
            with_sink(Some(Arc::clone(&inner)), || {
                emit(Delta::Text("nested".into()))
            });
        });
        with_sink(Some(sink), || emit(Delta::Text("outer".into())));
        assert_eq!(*heard.lock().unwrap(), [Delta::Text("nested".into())]);
    }

    /// Where a vendor cuts a reply into chunks is not the listener's business,
    /// so every way of cutting it has to read the same.
    #[test]
    fn a_call_written_as_text_is_hidden_however_the_reply_is_cut_up() {
        for (reply, expected) in [
            (
                "Let me look.\n```tool_calls\n{\"tool_calls\": []}\n```\nDone.",
                "Let me look.\nDone.",
            ),
            ("```tool_calls\n{\"tool_calls\": []}\n```", ""),
            ("```TOOL_CALLS  \n{}\n  ```  \nafter", "after"),
            ("Sure: ```tool_calls\n{}\n```\n", "Sure: "),
            ("```tool_calls", ""),
            ("```tool_calls\n{\"tool_ca", ""),
            // Mislabelled, which models do often enough that the parser copes.
            ("```json\n{\"tool_calls\": [1]}\n```\nok", "ok"),
            (
                "Result:\n```json\n{\"verdict\": \"yes\"}\n```\n",
                "Result:\n```json\n{\"verdict\": \"yes\"}\n```\n",
            ),
            ("```json\n{\"verdict\":", "```json\n{\"verdict\":"),
            ("```json", "```json"),
            (" {\"tool_calls\": [1]}", ""),
            ("{\"verdict\": 1}", "{\"verdict\": 1}"),
            (
                "```rust\nfn main() {}\n```\n",
                "```rust\nfn main() {}\n```\n",
            ),
            (
                "inline ```tool_calls``` is prose, `json` too\n",
                "inline ```tool_calls``` is prose, `json` too\n",
            ),
            ("``", "``"),
            ("  \n", "  \n"),
            ("", ""),
        ] {
            let chars: Vec<char> = reply.chars().collect();
            for size in 1..=chars.len().max(1) {
                let mut filter = CallFilter::default();
                let mut shown = String::new();
                for chunk in chars.chunks(size) {
                    shown.push_str(&filter.push(&chunk.iter().collect::<String>()));
                }
                shown.push_str(&filter.finish());
                assert_eq!(shown, expected, "{reply:?} in chunks of {size}");
            }
        }
    }

    #[test]
    fn ordinary_text_is_shown_at_once_rather_than_a_line_at_a_time() {
        let mut filter = CallFilter::default();
        assert_eq!(filter.push("The ans"), "The ans");
        assert_eq!(filter.push("wer"), "wer");
    }
}
