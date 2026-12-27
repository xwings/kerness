//! Shaping a conversation into a message list an API accepts.
//!
//! The session hands every backend the same list: a system message, then what
//! was said, in order. A room of agents is not a dialogue, so that list holds
//! runs of one role — three colleagues who spoke in turn are three `user`
//! messages to the fourth. The hosted APIs mostly tolerate that. The chat
//! templates local models ship with mostly do not.

use serde_json::{json, Value};

/// Merge neighbours that share a role and hold nothing but text.
///
/// Messages carrying tool calls, results, or content blocks are left exactly as
/// they are: each of those answers to an id, and folding two together would
/// lose which was which.
pub(super) fn merged(messages: &[Value]) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        let joined = merged
            .last()
            .filter(|previous| previous["role"] == message["role"])
            .and_then(|previous| {
                Some(format!(
                    "{}\n\n{}",
                    plain_text(previous)?,
                    plain_text(message)?
                ))
            });
        match (joined, merged.last_mut()) {
            (Some(text), Some(previous)) => previous["content"] = Value::String(text),
            _ => merged.push(message.clone()),
        }
    }
    merged
}

/// A message's text, when text is the whole of it.
fn plain_text(message: &Value) -> Option<&str> {
    let fields = message.as_object()?;
    fields
        .keys()
        .all(|key| key == "role" || key == "content")
        .then(|| fields.get("content")?.as_str())
        .flatten()
}

/// The same for Claude, whose tool results live inside `user` messages.
///
/// Every result of one assistant turn belongs in a single message, ahead of any
/// text that follows it. Split across several, the API still reads them, and
/// the model learns from its own history that calls are answered one at a time
/// and stops asking for two at once.
pub(super) fn merged_for_claude(messages: &[Value]) -> Vec<Value> {
    let mut shaped: Vec<Value> = Vec::with_capacity(messages.len());
    for message in merged(messages) {
        let previous = shaped
            .last_mut()
            .filter(|previous| previous["role"] == "user" && message["role"] == "user");
        let Some(previous) = previous else {
            shaped.push(message);
            continue;
        };
        let mut blocks = content_blocks(previous);
        blocks.extend(content_blocks(&message));
        // Stable, so results keep the order of the calls they answer.
        blocks.sort_by_key(|block| block["type"] != "tool_result");
        previous["content"] = Value::Array(blocks);
    }
    shaped
}

/// A message's content as blocks, whichever of the two forms it came in.
fn content_blocks(message: &Value) -> Vec<Value> {
    match &message["content"] {
        Value::Array(blocks) => blocks.clone(),
        // An empty text block is a 400.
        Value::String(text) if !text.trim().is_empty() => {
            vec![json!({"type": "text", "text": text})]
        }
        _ => Vec::new(),
    }
}

/// Lift the system prompt out of *messages* for the Claude API.
///
/// Anthropic takes it as a top-level field; leaving it in the messages list is
/// a 400. Every system message is taken, not just the first — dropping a
/// second one would silently lose half the instructions.
pub fn convert_messages_for_claude(messages: &[Value]) -> (String, Vec<Value>) {
    let mut system_parts: Vec<&str> = Vec::new();
    let mut filtered: Vec<Value> = Vec::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("system") {
            system_parts.push(message.get("content").and_then(Value::as_str).unwrap_or(""));
        } else {
            filtered.push(message.clone());
        }
    }
    (system_parts.join("\n"), filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(role: &str, text: &str) -> Value {
        json!({"role": role, "content": text})
    }

    fn result(id: &str) -> Value {
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": "ok", "is_error": false},
        ]})
    }

    #[test]
    fn a_run_of_one_role_becomes_one_message() {
        assert_eq!(
            merged(&[
                says("system", "rules"),
                says("user", "topic"),
                says("user", "[Alice] yes"),
                says("assistant", "mine"),
                says("user", "[Bob] no"),
            ]),
            [
                says("system", "rules"),
                says("user", "topic\n\n[Alice] yes"),
                says("assistant", "mine"),
                says("user", "[Bob] no"),
            ]
        );
        assert!(merged(&[]).is_empty());
    }

    #[test]
    fn a_message_that_answers_to_an_id_is_never_folded_into_another() {
        let exchange = [
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "a"}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "one"}),
            json!({"role": "tool", "tool_call_id": "b", "content": "two"}),
        ];
        assert_eq!(merged(&exchange), exchange);
    }

    #[test]
    fn claude_reads_every_result_of_a_turn_in_one_message_ahead_of_any_text() {
        let assistant = json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "a", "name": "x", "input": {}},
            {"type": "tool_use", "id": "b", "name": "x", "input": {}},
        ]});
        let shaped = merged_for_claude(&[
            says("user", "go"),
            assistant.clone(),
            result("a"),
            says("user", "one more thing"),
            result("b"),
        ]);
        assert_eq!(shaped.len(), 3);
        assert_eq!(shaped[1], assistant, "the calling turn is untouched");
        let blocks = shaped[2]["content"].as_array().expect("blocks");
        assert_eq!(blocks[0]["tool_use_id"], json!("a"));
        assert_eq!(blocks[1]["tool_use_id"], json!("b"));
        assert_eq!(blocks[2], json!({"type": "text", "text": "one more thing"}));
    }

    #[test]
    fn text_on_its_own_stays_a_plain_string_for_claude() {
        assert_eq!(
            merged_for_claude(&[says("user", "hi")]),
            [says("user", "hi")]
        );
    }

    #[test]
    fn every_system_message_is_lifted_out_and_none_is_lost() {
        let (system, filtered) = convert_messages_for_claude(&[
            says("system", "Be helpful."),
            says("user", "hi"),
            says("assistant", "hello"),
        ]);
        assert_eq!(system, "Be helpful.");
        assert_eq!(filtered.len(), 2);

        let (system, filtered) = convert_messages_for_claude(&[
            says("system", "First."),
            says("system", "Second."),
            says("user", "hi"),
        ]);
        assert_eq!(system, "First.\nSecond.");
        assert_eq!(filtered.len(), 1);

        let (system, filtered) = convert_messages_for_claude(&[says("user", "hi")]);
        assert_eq!(system, "");
        assert_eq!(filtered.len(), 1);
    }
}
