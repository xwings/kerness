//! The record of what was said, and how to render it for a provider.
//!
//! One structured record, rendered on demand. Holding the conversation
//! provider-shaped — speaker attribution baked into a string — would leave
//! nothing to render a *different* way, which is exactly what a mixed-provider
//! session needs.
//!
//! [`Turn`] therefore keeps the speaker as a field rather than a string
//! prefix, and [`Conversation::render`] puts it back, differently for each
//! agent: to a model, the assistant role means "you said this". The public
//! transcript is kept alongside it here too, so the two cannot fall out of step.

use serde::{Deserialize, Serialize};

/// A message shaped the way a provider's chat API expects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        ChatMessage {
            role: role.into(),
            content: content.into(),
        }
    }
}

/// A single message in the public session transcript.
///
/// Part of the public API — returned in `SessionResult::history`. It lives
/// here rather than in the session because [`Conversation`] builds it and the
/// session depends on the conversation, not the other way around.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub sender: String,
    pub content: String,
    pub round_idx: i64,
    /// Transcript category: `turn`, `orchestrator`, `final_summary`, `result`,
    /// `system` for a notice, or `user` for a follow-up.
    pub msg_type: String,
}

impl Message {
    pub fn new(sender: impl Into<String>, content: impl Into<String>) -> Self {
        Message {
            sender: sender.into(),
            content: content.into(),
            round_idx: 0,
            msg_type: "turn".into(),
        }
    }
}

/// One entry in the conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// `"user"` for a directive addressed to the next speaker, `"assistant"`
    /// for something an agent said.
    pub role: String,
    /// The agent who said it; empty for a directive.
    pub speaker: String,
    /// The text, without any speaker prefix.
    pub content: String,
    /// Turn number at the time it was recorded.
    pub round_idx: i64,
    /// Transcript category; see [`Message`].
    pub msg_type: String,
}

impl Turn {
    pub fn new(
        role: impl Into<String>,
        speaker: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Turn {
            role: role.into(),
            speaker: speaker.into(),
            content: content.into(),
            round_idx: 0,
            msg_type: "turn".into(),
        }
    }

    /// Render this turn as *viewer* is shown it.
    ///
    /// The viewer's own turns come back as it wrote them. What anybody else
    /// said is something the viewer is told, so it arrives in the user role
    /// under a `[Speaker]` prefix: a model shown another agent's words as its
    /// own takes that agent's position for its own as well. What nobody said, a
    /// directive or a tool result, is passed through unchanged. No agent has
    /// the empty name, so rendering for it names every speaker.
    pub fn render(&self, viewer: &str) -> ChatMessage {
        if self.speaker.is_empty() {
            ChatMessage::new(self.role.clone(), self.content.clone())
        } else if self.speaker == viewer {
            ChatMessage::new("assistant", self.content.clone())
        } else {
            ChatMessage::new("user", format!("[{}] {}", self.speaker, self.content))
        }
    }
}

/// The turns of one session, plus the transcript returned to the caller.
///
/// Two records are kept because they are not the same thing. Directives the
/// session injects (the topic, a retry hint, the closing summary request) are
/// part of what the model reads but are not something an agent *said*, so they
/// never reach the transcript. System notices are the mirror image: reported
/// to the caller, never shown to a model.
#[derive(Clone, Debug, Default)]
pub struct Conversation {
    turns: Vec<Turn>,
    transcript: Vec<Message>,
}

impl Conversation {
    pub fn new() -> Self {
        Conversation::default()
    }

    /// Record a user-role instruction that no agent authored.
    pub fn directive(&mut self, content: impl Into<String>) {
        self.raw("user", content);
    }

    /// Record what the person the session works for said in the middle of it.
    ///
    /// The first thing they say is the topic, and a report carries that already.
    /// Whatever comes later has to be in the transcript, or the answer to it
    /// reads as an answer to nothing.
    pub fn ask(&mut self, content: &str) {
        self.directive(content);
        self.transcript.push(Message {
            sender: "user".into(),
            content: content.into(),
            round_idx: 0,
            msg_type: "user".into(),
        });
    }

    /// Record an already-rendered message verbatim, said by nobody.
    pub fn raw(&mut self, role: impl Into<String>, content: impl Into<String>) {
        self.turns.push(Turn::new(role, "", content));
    }

    /// Record one message of the tool exchange *speaker* had, for a session
    /// configured to keep those in the shared conversation.
    ///
    /// The calls are the agent's own words. The results are nobody's: their
    /// `[Tool:name]` prefix is part of the content, not a speaker.
    pub fn exchange(&mut self, speaker: &str, role: &str, content: &str) {
        let speaker = if role == "assistant" { speaker } else { "" };
        self.turns.push(Turn::new(role, speaker, content));
    }

    /// Record what an agent said, in both the conversation and transcript.
    pub fn say(&mut self, speaker: &str, content: &str, round_idx: i64, msg_type: &str) {
        self.turns.push(Turn {
            role: "assistant".into(),
            speaker: speaker.into(),
            content: content.into(),
            round_idx,
            msg_type: msg_type.into(),
        });
        self.transcript.push(Message {
            sender: speaker.into(),
            content: content.into(),
            round_idx,
            msg_type: msg_type.into(),
        });
    }

    /// Record a system notice for the caller only; models never see it.
    pub fn note(&mut self, content: impl Into<String>) {
        self.transcript.push(Message {
            sender: "system".into(),
            content: content.into(),
            round_idx: 0,
            msg_type: "system".into(),
        });
    }

    /// Render every turn as provider-shaped messages for *viewer*. See
    /// [`Turn::render`].
    pub fn render(&self, viewer: &str) -> Vec<ChatMessage> {
        self.turns.iter().map(|turn| turn.render(viewer)).collect()
    }

    /// The turns themselves, oldest first.
    ///
    /// [`Conversation::render`] folds speaker into content and drops `msg_type`
    /// and `round_idx`, so persistence and compaction need the structured form.
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    /// Swap the conversation for *turns*, leaving the transcript alone.
    ///
    /// This is compaction's write-back. The transcript is deliberately
    /// untouched: it is never sent to a model, so it is not what overflows a
    /// context window, and shrinking it would mean a caller who asked for a
    /// smaller prompt silently got a shorter report.
    pub fn replace_turns(&mut self, turns: Vec<Turn>) {
        self.turns = turns;
    }

    /// Seed both records from a saved run.
    pub fn restore(&mut self, turns: Vec<Turn>, transcript: Vec<Message>) {
        self.turns = turns;
        self.transcript = transcript;
    }

    /// The public transcript.
    pub fn transcript(&self) -> &[Message] {
        &self.transcript
    }

    pub fn len(&self) -> usize {
        self.turns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_agents_own_words_reach_it_as_its_own() {
        let turn = Turn::new("assistant", "Alice", "hello");
        assert_eq!(
            turn.render("Alice"),
            ChatMessage::new("assistant", "hello"),
            "and without the prefix, which it would otherwise learn to write"
        );
        for other in ["Bob", ""] {
            assert_eq!(
                turn.render(other),
                ChatMessage::new("user", "[Alice] hello"),
                "for {other:?}"
            );
        }
    }

    #[test]
    fn a_shared_tool_call_belongs_to_whoever_made_it_and_its_result_to_nobody() {
        let mut conversation = Conversation::new();
        conversation.exchange("Alice", "assistant", "calling");
        conversation.exchange("Alice", "user", "[Tool:x] result");
        let roles = |viewer: &str| {
            let rendered = conversation.render(viewer);
            rendered
                .into_iter()
                .map(|message| (message.role, message.content))
                .collect::<Vec<_>>()
        };
        let result = ("user".to_string(), "[Tool:x] result".to_string());
        assert_eq!(
            roles("Alice"),
            [("assistant".into(), "calling".into()), result.clone()]
        );
        assert_eq!(
            roles("Bob"),
            [("user".into(), "[Alice] calling".into()), result]
        );
    }

    #[test]
    fn a_directive_is_rendered_unchanged() {
        let turn = Turn::new("user", "", "the topic");
        assert_eq!(turn.render("Alice"), ChatMessage::new("user", "the topic"));
    }

    #[test]
    fn directives_never_reach_the_transcript_and_notes_never_reach_the_model() {
        let mut conversation = Conversation::new();
        conversation.directive("discuss this");
        conversation.say("Alice", "my view", 1, "turn");
        conversation.note("Resumed from ./run.json");

        assert_eq!(conversation.len(), 2, "the note is not a turn");
        assert_eq!(
            conversation.transcript().len(),
            2,
            "the directive is not said"
        );
        assert_eq!(conversation.transcript()[0].sender, "Alice");
        assert_eq!(conversation.transcript()[1].msg_type, "system");
    }

    #[test]
    fn replacing_turns_leaves_the_transcript_whole() {
        let mut conversation = Conversation::new();
        conversation.say("Alice", "one", 1, "turn");
        conversation.say("Bob", "two", 2, "turn");
        conversation.replace_turns(vec![Turn::new("user", "", "summary")]);

        assert_eq!(conversation.len(), 1);
        assert_eq!(conversation.transcript().len(), 2);
    }
}
