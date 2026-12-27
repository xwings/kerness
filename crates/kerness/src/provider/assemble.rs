//! Putting a streamed reply back together.
//!
//! Each assembler turns one API's events into the body that API would have
//! sent whole. Everything downstream — text, tool calls, usage, refusals — is
//! then read by the one parser that reads an ordinary reply, so streaming can
//! change when a reply is seen and never what it means.

use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::stream::{emit, Delta};

/// Collects the events of one reply.
pub(super) trait Assemble: Default {
    /// Add to *payload* whatever asks this API for a stream.
    fn request(payload: &mut Map<String, Value>);

    /// Take in one event's data.
    fn event(&mut self, data: &str) -> Result<()>;

    /// The reply as one body, or `None` when the stream stopped short of it.
    fn finish(self) -> Option<Value>;
}

/// Reads an event that has to be JSON.
fn decode(data: &str) -> Result<Value> {
    serde_json::from_str(data)
        .map_err(|err| Error::provider(format!("Invalid JSON in the reply stream: {err}")))
}

/// Append a string fragment to *fields[key]*, creating it on first sight.
fn append(fields: &mut Map<String, Value>, key: &str, fragment: &str) {
    match fields.get_mut(key) {
        Some(Value::String(text)) => text.push_str(fragment),
        _ => {
            fields.insert(key.to_string(), json!(fragment));
        }
    }
}

/// Chunks of an OpenAI-style chat completion.
#[derive(Default)]
pub(super) struct ChatChunks {
    /// Whatever the first chunk said about the reply as a whole.
    envelope: Map<String, Value>,
    message: Map<String, Value>,
    tool_calls: Vec<Value>,
    finish_reason: Option<Value>,
    done: bool,
}

impl ChatChunks {
    /// Fold one fragment of a tool call into the call it belongs to.
    ///
    /// Calls are told apart by `index`. A vendor that leaves it out, or sends
    /// the same one for every call, still gives each call an id of its own, so
    /// an id this call does not have starts a new one.
    fn tool_call(&mut self, fragment: &Value) {
        let Some(fragment) = fragment.as_object() else {
            return;
        };
        let id = fragment
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let index = fragment.get("index");
        let known = self.tool_calls.iter().rposition(|call| {
            let same_place = match index {
                Some(index) => &call["index"] == index,
                None => true,
            };
            same_place && id.is_none_or(|id| call["id"] == id)
        });
        let at = known.unwrap_or_else(|| {
            self.tool_calls.push(json!({"function": {}}));
            self.tool_calls.len() - 1
        });
        let Some(call) = self.tool_calls[at].as_object_mut() else {
            return;
        };
        for (key, value) in fragment {
            if key != "function" {
                call.insert(key.clone(), value.clone());
                continue;
            }
            let (Some(function), Some(Value::Object(known))) =
                (value.as_object(), call.get_mut("function"))
            else {
                continue;
            };
            for (key, value) in function {
                match value.as_str() {
                    // The arguments arrive in pieces and everything else whole.
                    Some(text) if key == "arguments" => append(known, key, text),
                    _ => {
                        known.insert(key.clone(), value.clone());
                    }
                }
            }
        }
    }
}

impl Assemble for ChatChunks {
    fn request(payload: &mut Map<String, Value>) {
        payload.insert("stream".to_string(), json!(true));
        // Without this the counts are left out, and a budget that cannot see
        // what was spent stops the run.
        payload.insert("stream_options".to_string(), json!({"include_usage": true}));
    }

    fn event(&mut self, data: &str) -> Result<()> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let Value::Object(chunk) = decode(data)? else {
            return Ok(());
        };
        for (key, value) in chunk {
            if key != "choices" && !value.is_null() {
                self.envelope.insert(key, value);
                continue;
            }
            let Some(choice) = value.get(0) else { continue };
            if let Some(reason) = choice
                .get("finish_reason")
                .filter(|reason| !reason.is_null())
            {
                self.finish_reason = Some(reason.clone());
            }
            let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
                continue;
            };
            for (key, value) in delta {
                match (key.as_str(), value) {
                    ("tool_calls", Value::Array(calls)) => {
                        for call in calls {
                            self.tool_call(call);
                        }
                    }
                    ("content", Value::String(text)) => {
                        append(&mut self.message, key, text);
                        emit(Delta::Text(text.clone()));
                    }
                    // Vendors that show the reasoning disagree about its name.
                    ("reasoning_content" | "reasoning", Value::String(text)) => {
                        append(&mut self.message, key, text);
                        emit(Delta::Reasoning(text.clone()));
                    }
                    ("refusal", Value::String(text)) => append(&mut self.message, key, text),
                    ("reasoning_details", Value::Array(parts)) => {
                        let slot = self.message.entry(key.clone()).or_insert_with(|| json!([]));
                        if let Some(details) = slot.as_array_mut() {
                            merge_details(details, parts);
                        }
                    }
                    (_, Value::Null) => {}
                    _ => {
                        self.message.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Option<Value> {
        // An error envelope is a complete answer, just not a reply.
        if self.envelope.contains_key("error") {
            return Some(Value::Object(self.envelope));
        }
        // Some servers close the connection instead of saying `[DONE]`, but
        // every one of them says why the model stopped.
        if !self.done && self.finish_reason.is_none() {
            return None;
        }
        let mut message = self.message;
        if !self.tool_calls.is_empty() {
            message.insert("tool_calls".to_string(), Value::Array(self.tool_calls));
        }
        message
            .entry("content".to_string())
            .or_insert(Value::String(String::new()));
        let mut body = self.envelope;
        body.insert(
            "choices".to_string(),
            json!([{"message": message, "finish_reason": self.finish_reason}]),
        );
        Some(Value::Object(body))
    }
}

/// Fold streamed `reasoning_details` into the entries they continue.
///
/// They have to be handed back in the next request of a tool loop, and handing
/// back a hundred fragments where the vendor signed one block is refused.
fn merge_details(known: &mut Vec<Value>, parts: &[Value]) {
    for part in parts {
        let continues = known.last_mut().filter(|last| {
            part.get("index").is_some()
                && last["index"] == part["index"]
                && last["type"] == part["type"]
        });
        let (Some(Value::Object(last)), Some(part_fields)) = (continues, part.as_object()) else {
            known.push(part.clone());
            continue;
        };
        for (key, value) in part_fields {
            match value {
                Value::String(text) if matches!(key.as_str(), "text" | "summary" | "data") => {
                    append(last, key, text);
                }
                Value::Null => {}
                _ => {
                    last.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// Events of a Claude message.
#[derive(Default)]
pub(super) struct ClaudeEvents {
    message: Map<String, Value>,
    blocks: Vec<Map<String, Value>>,
    /// The JSON of each `tool_use` input as far as it has arrived.
    inputs: Vec<String>,
    error: Option<Value>,
    done: bool,
}

impl ClaudeEvents {
    /// The block an event is about, if the stream has opened it.
    fn block(&mut self, event: &Value) -> Option<(usize, &mut Map<String, Value>)> {
        let index = usize::try_from(event["index"].as_u64()?).ok()?;
        Some((index, self.blocks.get_mut(index)?))
    }

    fn delta(&mut self, event: &Value) {
        let delta = &event["delta"];
        let kind = delta["type"].as_str().unwrap_or_default();
        let Some((index, block)) = self.block(event) else {
            return;
        };
        let text = |key: &str| delta[key].as_str().unwrap_or_default().to_string();
        match kind {
            "text_delta" => {
                append(block, "text", &text("text"));
                emit(Delta::Text(text("text")));
            }
            "thinking_delta" => {
                append(block, "thinking", &text("thinking"));
                emit(Delta::Reasoning(text("thinking")));
            }
            "signature_delta" => append(block, "signature", &text("signature")),
            "input_json_delta" => self.inputs[index].push_str(&text("partial_json")),
            // A citation, or something newer than this code. Text it belongs to
            // has its own event.
            _ => {}
        }
    }
}

impl Assemble for ClaudeEvents {
    fn request(payload: &mut Map<String, Value>) {
        payload.insert("stream".to_string(), json!(true));
    }

    fn event(&mut self, data: &str) -> Result<()> {
        let event = decode(data)?;
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                if let Value::Object(message) = &event["message"] {
                    self.message = message.clone();
                }
            }
            "content_block_start" => {
                self.blocks.push(
                    event["content_block"]
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                self.inputs.push(String::new());
            }
            "content_block_delta" => self.delta(&event),
            "content_block_stop" => {
                let Some((index, _)) = self.block(&event) else {
                    return Ok(());
                };
                let input = std::mem::take(&mut self.inputs[index]);
                if !input.is_empty() {
                    // One that was cut off stays as text: the parser reports it
                    // to the model as arguments it could not read.
                    let input = serde_json::from_str(&input).unwrap_or(Value::String(input));
                    self.blocks[index].insert("input".to_string(), input);
                }
            }
            "message_delta" => {
                if let Some(delta) = event["delta"].as_object() {
                    for (key, value) in delta {
                        self.message.insert(key.clone(), value.clone());
                    }
                }
                // The opening event counts the input and this one the output,
                // so the two are read together.
                if let Some(counts) = event["usage"].as_object() {
                    let usage = self
                        .message
                        .entry("usage".to_string())
                        .or_insert_with(|| json!({}));
                    if let Some(usage) = usage.as_object_mut() {
                        for (key, value) in counts.iter().filter(|(_, value)| !value.is_null()) {
                            usage.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            "message_stop" => self.done = true,
            "error" => self.error = Some(event["error"].clone()),
            // `ping`, and whatever is added after this was written.
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Option<Value> {
        if let Some(error) = self.error {
            return Some(json!({"type": "error", "error": error}));
        }
        if !self.done {
            return None;
        }
        let mut message = self.message;
        message.insert(
            "content".to_string(),
            Value::Array(self.blocks.into_iter().map(Value::Object).collect()),
        );
        Some(Value::Object(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::with_sink;
    use std::sync::{Arc, Mutex};

    /// Feed *events* through an assembler and return the body and what a
    /// listener would have seen.
    fn assemble<A: Assemble>(events: &[Value]) -> (Option<Value>, Vec<Delta>) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&heard);
        let body = with_sink(
            Some(Arc::new(move |delta| sink.lock().unwrap().push(delta))),
            || {
                let mut assembler = A::default();
                for event in events {
                    let data = event
                        .as_str()
                        .map_or_else(|| event.to_string(), str::to_string);
                    assembler.event(&data).expect("readable");
                }
                assembler.finish()
            },
        );
        let heard = heard.lock().unwrap().clone();
        (body, heard)
    }

    fn chunk(delta: Value) -> Value {
        json!({"id": "x", "model": "m-1", "choices": [{"index": 0, "delta": delta}]})
    }

    fn last_chunk(reason: &str) -> Value {
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
    }

    #[test]
    fn chat_chunks_become_the_body_the_api_would_have_sent_whole() {
        let (body, heard) = assemble::<ChatChunks>(&[
            chunk(json!({"role": "assistant", "content": ""})),
            chunk(json!({"reasoning_content": "hmm"})),
            chunk(json!({"content": "Hel"})),
            chunk(json!({"content": "lo"})),
            last_chunk("stop"),
            json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 2}}),
            json!("[DONE]"),
        ]);
        let body = body.expect("complete");
        assert_eq!(body["model"], json!("m-1"));
        assert_eq!(
            body["usage"],
            json!({"prompt_tokens": 3, "completion_tokens": 2})
        );
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["content"], json!("Hello"));
        assert_eq!(choice["message"]["reasoning_content"], json!("hmm"));
        assert_eq!(choice["finish_reason"], json!("stop"));
        assert_eq!(
            heard,
            [
                Delta::Reasoning("hmm".into()),
                Delta::Text("Hel".into()),
                Delta::Text("lo".into()),
            ]
        );
    }

    /// Three vendors, three habits: an index per call, no index at all, and
    /// the same index for every call.
    #[test]
    fn fragments_of_a_call_find_the_call_they_belong_to() {
        let call = |index: Option<u64>, id: Option<&str>, name: Option<&str>, arguments: &str| {
            let mut call = json!({"function": {"arguments": arguments}});
            if let Some(index) = index {
                call["index"] = json!(index);
            }
            if let Some(id) = id {
                call["id"] = json!(id);
            }
            if let Some(name) = name {
                call["function"]["name"] = json!(name);
            }
            chunk(json!({"tool_calls": [call]}))
        };
        for (first, second) in [(Some(0), Some(1)), (None, None), (Some(0), Some(0))] {
            let (body, _) = assemble::<ChatChunks>(&[
                call(first, Some("a"), Some("read"), ""),
                call(first, None, None, "{\"path\":"),
                call(first, None, None, "\"x\"}"),
                call(second, Some("b"), Some("list"), "{}"),
                last_chunk("tool_calls"),
            ]);
            let body = body.expect("a finish reason ends the stream");
            let calls = crate::toolschema::parse_openai_tool_calls(&body["choices"][0]["message"]);
            assert_eq!(calls.len(), 2, "{first:?}/{second:?}: {body}");
            assert_eq!(
                (calls[0].id.as_str(), calls[0].name.as_str()),
                ("a", "read")
            );
            assert_eq!(calls[0].arguments["path"], json!("x"));
            assert_eq!(
                (calls[1].id.as_str(), calls[1].name.as_str()),
                ("b", "list")
            );
        }
    }

    #[test]
    fn what_a_vendor_attached_to_a_call_survives_to_be_sent_back() {
        let (body, _) = assemble::<ChatChunks>(&[
            chunk(json!({"tool_calls": [{
                "index": 0, "id": "a", "type": "function",
                "function": {"name": "read", "arguments": "{}"},
                "extra_content": {"google": {"thought_signature": "sig"}},
            }]})),
            chunk(json!({"reasoning_details": [
                {"type": "reasoning.text", "index": 0, "text": "one "}]})),
            chunk(json!({"reasoning_details": [
                {"type": "reasoning.text", "index": 0, "text": "two", "signature": "s"}]})),
            last_chunk("tool_calls"),
        ]);
        let message = body.expect("complete")["choices"][0]["message"].clone();
        assert_eq!(
            message["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            json!("sig")
        );
        assert_eq!(
            message["reasoning_details"],
            json!([{"type": "reasoning.text", "index": 0, "text": "one two", "signature": "s"}])
        );
    }

    #[test]
    fn a_stream_that_stops_short_is_not_a_reply() {
        let (body, _) = assemble::<ChatChunks>(&[chunk(json!({"content": "Hel"}))]);
        assert_eq!(body, None);
        let (body, _) = assemble::<ClaudeEvents>(&[
            json!({"type": "message_start", "message": {"model": "m"}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
        ]);
        assert_eq!(body, None);
    }

    #[test]
    fn an_error_inside_the_stream_reads_as_the_error_envelope() {
        let (body, _) = assemble::<ChatChunks>(&[
            chunk(json!({"content": "Hel"})),
            json!({"error": {"message": "overloaded"}}),
        ]);
        assert_eq!(body.expect("an answer")["error"]["message"], "overloaded");
        let (body, _) = assemble::<ClaudeEvents>(&[
            json!({"type": "message_start", "message": {"model": "m"}}),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        ]);
        assert_eq!(body.expect("an answer")["error"]["message"], "busy");
    }

    #[test]
    fn claude_events_become_the_message_the_api_would_have_sent_whole() {
        let (body, heard) = assemble::<ClaudeEvents>(&[
            json!({"type": "message_start", "message": {
                "id": "msg", "role": "assistant", "model": "claude-x", "content": [],
                "stop_reason": null, "usage": {"input_tokens": 7, "output_tokens": 1}}}),
            json!({"type": "ping"}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Let me see"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "Reading."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "tool_use", "id": "tu", "name": "read", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\": "}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "\"x\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 20}}),
            json!({"type": "message_stop"}),
        ]);
        let body = body.expect("complete");
        assert_eq!(body["model"], json!("claude-x"));
        assert_eq!(body["stop_reason"], json!("tool_use"));
        assert_eq!(
            body["usage"],
            json!({"input_tokens": 7, "output_tokens": 20})
        );
        assert_eq!(
            body["content"],
            json!([
                {"type": "thinking", "thinking": "Let me see", "signature": "sig"},
                {"type": "text", "text": "Reading."},
                {"type": "tool_use", "id": "tu", "name": "read", "input": {"path": "x"}},
            ])
        );
        assert_eq!(
            heard,
            [
                Delta::Reasoning("Let me see".into()),
                Delta::Text("Reading.".into()),
            ]
        );
    }

    #[test]
    fn a_tool_input_that_was_cut_off_is_kept_as_the_text_it_was() {
        let (body, _) = assemble::<ClaudeEvents>(&[
            json!({"type": "message_start", "message": {"model": "m"}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "a", "name": "write", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"text\": \"half"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}),
            json!({"type": "message_stop"}),
        ]);
        assert_eq!(
            body.expect("complete")["content"][0]["input"],
            json!("{\"text\": \"half")
        );
    }
}
