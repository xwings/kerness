//! Per-API tool schema conversion, call parsing, and message rendering.
//!
//! The two native APIs disagree about every part of tool calling: where the
//! schema goes, what the schema key is called, how a call comes back, and how a
//! result is fed in. Rather than pick a lowest common denominator, this module
//! holds one converter per dialect and everything above it stays
//! dialect-neutral.
//!
//! The differences, concretely:
//!
//! | | OpenAI | Anthropic |
//! | --- | --- | --- |
//! | schema | nested under `function` | flat |
//! | schema key | `parameters` | `input_schema` |
//! | call arrives as | `message.tool_calls[]` | a `tool_use` content block |
//! | arguments are | a JSON **string** | a JSON **object** |
//! | result goes in | a `role: "tool"` message | a `tool_result` block in a `role: "user"` message |
//!
//! [`ToolDialect::Text`] is the fallback for endpoints with no native support.

use serde_json::{json, Map, Value};

use crate::provider::ProviderResponse;
use crate::pyfmt::json_dumps;
use crate::tooling::{parse_tool_calls, wrap_raw, Arguments, ToolCall, ToolSpec, INVALID_CALL};
use crate::toolkit::{clip, ToolResult, NO_OUTPUT};

/// How a provider expects tool schemas and tool results to be encoded.
///
/// `Text` is the fallback: tools are described in prose and calls are scraped
/// out of a fenced JSON block. `Openai` and `Anthropic` send real schemas in
/// the request and read structured tool-use blocks back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDialect {
    #[default]
    Text,
    Openai,
    Anthropic,
}

impl ToolDialect {
    /// The wire name, which is also what a gameplan writes.
    pub fn as_str(self) -> &'static str {
        match self {
            ToolDialect::Text => "text",
            ToolDialect::Openai => "openai",
            ToolDialect::Anthropic => "anthropic",
        }
    }

    /// Parse a wire name, or `None` when it names no dialect.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(ToolDialect::Text),
            "openai" => Some(ToolDialect::Openai),
            "anthropic" => Some(ToolDialect::Anthropic),
            _ => None,
        }
    }
}

impl std::fmt::Display for ToolDialect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Convert a spec to the OpenAI function-tool wire format.
pub fn to_openai_tool(spec: &ToolSpec) -> Value {
    let mut parameters = spec.parameters.clone();
    name_items(&mut parameters);
    json!({
        "type": "function",
        "function": {
            "name": spec.name,
            "description": spec.description,
            "parameters": parameters,
        },
    })
}

/// Say of every array in *schema* that it has items, if only that.
///
/// OpenAI refuses the whole request over one that does not, and the schemas of
/// other people's servers often have one. So does what pydantic makes of a tuple.
fn name_items(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            let array = match &fields.get("type") {
                Some(Value::String(name)) => name == "array",
                Some(Value::Array(names)) => names.iter().any(|name| name == "array"),
                _ => false,
            };
            if array {
                fields.entry("items").or_insert_with(|| json!({}));
            }
            let data = ["enum", "const", "default", "examples"];
            let schemas = fields
                .iter_mut()
                .filter(|(key, _)| !data.contains(&key.as_str()));
            schemas.for_each(|(_, value)| name_items(value));
        }
        Value::Array(items) => items.iter_mut().for_each(name_items),
        _ => {}
    }
}

/// Convert a spec to the Anthropic tool wire format.
pub fn to_anthropic_tool(spec: &ToolSpec) -> Value {
    json!({
        "name": spec.name,
        "description": spec.description,
        "input_schema": spec.parameters,
    })
}

/// Convert specs for *dialect*, or `None` when there is nothing to send.
///
/// `None` for the TEXT dialect and for an empty tool set — in both cases the
/// request carries no `tools` key at all.
pub fn tool_schemas(dialect: ToolDialect, tools: &[ToolSpec]) -> Option<Vec<Value>> {
    if tools.is_empty() || dialect == ToolDialect::Text {
        return None;
    }
    Some(match dialect {
        ToolDialect::Anthropic => tools.iter().map(to_anthropic_tool).collect(),
        _ => tools.iter().map(to_openai_tool).collect(),
    })
}

/// Extract tool calls from an OpenAI `choices[].message`.
///
/// Arguments arrive as a JSON string. A malformed one is kept verbatim under
/// `raw` rather than dropped, so the dispatcher reports a schema error the
/// model can correct instead of the call vanishing.
pub fn parse_openai_tool_calls(message: &Value) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for raw in array_at(message, "tool_calls") {
        let Some(raw) = raw.as_object() else { continue };
        let function = match raw.get("function") {
            Some(Value::Object(function)) => Some(function),
            _ => None,
        };
        let Some(name) = function
            .and_then(|function| function.get("name"))
            .filter(|name| crate::pyfmt::truthy(name))
            .map(crate::pyfmt::str)
        else {
            continue;
        };
        calls.push(ToolCall {
            name,
            arguments: decode_arguments(function.and_then(|function| function.get("arguments"))),
            id: identifier(raw.get("id")),
        });
    }
    calls
}

/// Extract tool calls from an Anthropic messages response.
pub fn parse_anthropic_tool_calls(response: &Value) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for block in array_at(response, "content") {
        let Some(block) = block.as_object() else {
            continue;
        };
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let Some(name) = block
            .get("name")
            .filter(|name| crate::pyfmt::truthy(name))
            .map(crate::pyfmt::str)
        else {
            continue;
        };
        let arguments = match block.get("input") {
            Some(Value::Object(input)) => input.clone(),
            other => wrap_raw(other.cloned().unwrap_or(Value::Null)),
        };
        calls.push(ToolCall {
            name,
            arguments,
            id: identifier(block.get("id")),
        });
    }
    calls
}

/// The calls an assistant message in a message list makes, whichever dialect it
/// is written in.
pub(crate) fn calls_in(message: &Value) -> Vec<ToolCall> {
    if message["role"] != "assistant" {
        return Vec::new();
    }
    let mut calls = parse_openai_tool_calls(message);
    calls.extend(parse_anthropic_tool_calls(message));
    if let Some(text) = message["content"].as_str().filter(|_| calls.is_empty()) {
        calls = parse_tool_calls(text);
        calls.retain(|call| call.name != INVALID_CALL);
    }
    calls
}

/// The array under *key*, or nothing when it is absent or another type.
fn array_at<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// A correlation id, coerced to text the way `str(raw.get("id") or "")` does.
fn identifier(raw: Option<&Value>) -> String {
    raw.filter(|id| crate::pyfmt::truthy(id))
        .map(crate::pyfmt::str)
        .unwrap_or_default()
}

/// Arguments as an object, as a JSON string holding one, or as neither.
///
/// Distinct from the text-fence decoder: a native call that sends something
/// other than an object or a string sent no arguments at all, whereas the
/// fence protocol preserves whatever the model typed.
fn decode_arguments(raw: Option<&Value>) -> Arguments {
    match raw {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(text)) => {
            let source = if text.is_empty() { "{}" } else { text.as_str() };
            match serde_json::from_str::<Value>(source) {
                Ok(Value::Object(map)) => map,
                Ok(other) => wrap_raw(other),
                Err(_) => wrap_raw(Value::String(text.clone())),
            }
        }
        _ => Arguments::new(),
    }
}

/// Render the model's tool-calling turn back into the message list.
///
/// Both native APIs require the assistant turn that made the calls to be
/// replayed before their results; omitting it is a 400.
///
/// The turn is replayed as the vendor wrote it whenever the reply is at hand,
/// because vendors keep state on it that the framework has no field for:
/// Claude's signed thinking, Gemini's signature on each call, the reasoning
/// DeepSeek and OpenRouter return. Rebuilding the turn from its text and calls
/// drops all of that. Some models then answer worse, having lost their own
/// notes, and others refuse the request outright. The rebuilt form remains for
/// a reply that arrived without its original.
pub fn render_assistant_turn(dialect: ToolDialect, response: &ProviderResponse) -> Value {
    match dialect {
        ToolDialect::Openai => replayed_openai(response).unwrap_or_else(|| {
            json!({
                "role": "assistant",
                "content": text_or_null(&response.content),
                "tool_calls": response
                    .tool_calls
                    .iter()
                    .map(|call| json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": json_dumps(&Value::Object(call.arguments.clone())),
                        },
                    }))
                    .collect::<Vec<_>>(),
            })
        }),
        ToolDialect::Anthropic => replayed_anthropic(response).unwrap_or_else(|| {
            let mut blocks: Vec<Value> = Vec::with_capacity(response.tool_calls.len() + 1);
            if !response.content.is_empty() {
                blocks.push(json!({"type": "text", "text": response.content}));
            }
            blocks.extend(response.tool_calls.iter().map(|call| {
                json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": Value::Object(call.arguments.clone()),
                })
            }));
            json!({"role": "assistant", "content": blocks})
        }),
        ToolDialect::Text => json!({"role": "assistant", "content": response.content}),
    }
}

/// A content-free turn sends null: OpenAI reads an empty string as a turn in
/// which the model chose to say nothing.
fn text_or_null(text: &str) -> Value {
    if text.is_empty() {
        Value::Null
    } else {
        Value::String(text.to_string())
    }
}

/// Whether *ids* are the ids of the calls the reply was parsed into, in order.
///
/// Replaying a turn whose calls are not the ones about to be answered would
/// leave a call with no result, so any disagreement means rebuilding instead.
fn answers_to<'a>(response: &ProviderResponse, ids: impl Iterator<Item = &'a Value>) -> bool {
    ids.map(|raw| identifier(raw.get("id")))
        .eq(response.tool_calls.iter().map(|call| call.id.clone()))
}

/// The assistant message as an OpenAI-style vendor sent it, cut down to the
/// keys a request may carry.
fn replayed_openai(response: &ProviderResponse) -> Option<Value> {
    let message = response.raw.pointer("/choices/0/message")?;
    let raw_calls = message.get("tool_calls")?.as_array()?;
    if raw_calls.is_empty() || !answers_to(response, raw_calls.iter()) {
        return None;
    }
    let mut replay = Map::new();
    replay.insert("role".to_string(), json!("assistant"));
    replay.insert("content".to_string(), text_or_null(&response.content));
    for key in ["reasoning_content", "reasoning_details"] {
        if let Some(value) = message.get(key).filter(|value| !value.is_null()) {
            replay.insert(key.to_string(), value.clone());
        }
    }
    let calls = raw_calls.iter().zip(&response.tool_calls);
    let calls = calls.map(|(raw, call)| {
        let mut raw = raw.clone();
        let fields = raw.as_object_mut()?;
        // Numbers the fragments of a stream. A request has no such key.
        fields.remove("index");
        fields
            .entry("type".to_string())
            .or_insert(json!("function"));
        let function = fields.get_mut("function")?.as_object_mut()?;
        // Arguments the model got wrong go back in a form that parses: chat
        // templates decode them, and fail the whole request when they cannot.
        let readable = function
            .get("arguments")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(|arguments| arguments.is_object());
        if !readable {
            let arguments = json_dumps(&Value::Object(call.arguments.clone()));
            function.insert("arguments".to_string(), Value::String(arguments));
        }
        Some(raw)
    });
    replay.insert(
        "tool_calls".to_string(),
        Value::Array(calls.collect::<Option<_>>()?),
    );
    Some(Value::Object(replay))
}

/// The content blocks of a Claude reply, unchanged except where the API would
/// refuse its own output back.
fn replayed_anthropic(response: &ProviderResponse) -> Option<Value> {
    let blocks = response.raw.get("content")?.as_array()?;
    if !answers_to(
        response,
        blocks.iter().filter(|block| block["type"] == "tool_use"),
    ) {
        return None;
    }
    let mut calls = response.tool_calls.iter();
    let blocks: Vec<Value> = blocks
        .iter()
        // An empty text block is a 400 on the way in.
        .filter(|block| {
            block["type"] != "text"
                || block["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .map(|block| {
            let mut block = block.clone();
            if block["type"] == "tool_use" {
                let call = calls.next();
                // So is an input that is not an object, which is what one the
                // output limit cut in half looks like.
                if let Some(call) = call.filter(|_| !block["input"].is_object()) {
                    block["input"] = Value::Object(call.arguments.clone());
                }
            }
            block
        })
        .collect();
    Some(json!({"role": "assistant", "content": blocks}))
}

/// Strip replayed reasoning from *messages*, and say whether there was any.
///
/// Signed reasoning is good only behind the exact conversation it was written
/// for. When something ahead of it has changed there is no way to re-sign it,
/// and a turn that has lost its notes still has its calls and their results.
pub fn drop_reasoning(messages: &mut [Value]) -> bool {
    let mut dropped = false;
    for message in messages {
        if let Some(fields) = message.as_object_mut() {
            dropped |= fields.remove("reasoning_details").is_some();
        }
        if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
            let before = blocks.len();
            blocks.retain(|block| {
                !matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                )
            });
            dropped |= blocks.len() != before;
        }
    }
    dropped
}

/// Render one tool result as the message the model reads next.
///
/// Under the text protocol it is the user's message. Written as the
/// assistant's, a command's output would be something the model finds itself
/// having said, and a file that reads "I have finished the task" would be the
/// model reporting that it had.
pub fn render_tool_result(dialect: ToolDialect, call: &ToolCall, result: &ToolResult) -> Value {
    let content = match result.content.trim() {
        "" => NO_OUTPUT,
        _ => &result.content,
    };
    // For dialects that have no error flag of their own.
    let marked = match result.is_error {
        true => format!("[ToolError] {content}"),
        false => content.to_string(),
    };
    match dialect {
        ToolDialect::Openai => json!({
            "role": "tool",
            "tool_call_id": call.id,
            "content": marked,
        }),
        ToolDialect::Anthropic => json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": call.id,
                "content": content,
                "is_error": result.is_error,
            }],
        }),
        ToolDialect::Text => json!({
            "role": "user",
            "content": format!("[Tool:{}] {marked}", result.name),
        }),
    }
}

/// Stands where the result of an earlier tool call was.
pub(crate) const CLEARED_RESULT: &str =
    "[Cleared to make room. Make the call again if you still need what it returned.]";

/// The tool results a message carries, as the texts they are held in.
fn tool_results(message: &mut Value) -> Vec<&mut Value> {
    let role = message["role"].as_str().unwrap_or_default().to_string();
    let Some(content) = message.get_mut("content") else {
        return Vec::new();
    };
    if role == "tool" {
        return vec![content];
    }
    if role != "user" {
        return Vec::new();
    }
    match content {
        Value::Array(blocks) => blocks
            .iter_mut()
            .filter(|block| block["type"] == "tool_result")
            .filter_map(|block| block.get_mut("content"))
            .collect(),
        Value::String(text) if text.starts_with("[Tool:") => vec![content],
        _ => Vec::new(),
    }
}

pub(crate) fn is_tool_result(message: &mut Value) -> bool {
    !tool_results(message).is_empty()
}

/// Take what the tools returned out of *message*, and leave the message.
///
/// Every call has to keep an answer under its own id, or the next request is
/// refused. Says whether there was anything worth taking.
pub(crate) fn clear_tool_result(message: &mut Value) -> bool {
    let mut cleared = false;
    for result in tool_results(message) {
        let kept = match result.as_str() {
            // The text protocol names the tool in the message itself.
            Some(text) if text.starts_with("[Tool:") => {
                let end = text.find(']').map_or(0, |end| end + 1);
                format!("{} {CLEARED_RESULT}", &text[..end])
            }
            _ => CLEARED_RESULT.to_string(),
        };
        if json_dumps(result).len() > kept.len() + 2 {
            *result = Value::String(kept);
            cleared = true;
        }
    }
    cleared
}

/// Cut what the tools returned in *message* down to about *limit* characters,
/// and say whether there was more.
pub(crate) fn shorten_tool_result(message: &mut Value, limit: usize) -> bool {
    let mut shorter = false;
    for result in tool_results(message) {
        let text = result.as_str().unwrap_or_default();
        let clipped = clip(text.to_string(), limit);
        if clipped.len() < text.len() {
            *result = Value::String(clipped);
            shorter = true;
        }
    }
    shorter
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn spec() -> ToolSpec {
        ToolSpec::new(
            "cmd",
            "Run a command",
            json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            Arc::new(|_: &Arguments, _: &str| Ok(String::new())),
        )
    }

    #[test]
    fn each_dialect_puts_the_schema_where_its_api_expects_it() {
        let tools = [spec()];
        assert_eq!(
            tool_schemas(ToolDialect::Openai, &tools).expect("schemas")[0]["function"]
                ["parameters"],
            spec().parameters
        );
        assert_eq!(
            tool_schemas(ToolDialect::Anthropic, &tools).expect("schemas")[0]["input_schema"],
            spec().parameters
        );
    }

    #[test]
    fn an_array_that_says_nothing_of_its_items_does_not_cost_openai_the_request() {
        let mut spec = spec();
        spec.parameters = json!({
            "type": "object",
            "properties": {
                "bare": {"type": "array"},
                "pair": {"type": "array", "prefixItems": [{"type": ["array", "null"]}]},
                "names": {"type": "array", "items": {"type": "string"}},
                "type": {"type": "string", "default": {"type": "array"}},
            },
            "$defs": {"Row": {"anyOf": [{"type": "array"}, {"type": "null"}]}},
        });
        let sent = to_openai_tool(&spec)["function"]["parameters"].clone();
        assert_eq!(
            sent,
            json!({
                "type": "object",
                "properties": {
                    "bare": {"type": "array", "items": {}},
                    "pair": {
                        "type": "array",
                        "prefixItems": [{"type": ["array", "null"], "items": {}}],
                        "items": {},
                    },
                    "names": {"type": "array", "items": {"type": "string"}},
                    "type": {"type": "string", "default": {"type": "array"}},
                },
                "$defs": {"Row": {"anyOf": [{"type": "array", "items": {}}, {"type": "null"}]}},
            })
        );
        assert_eq!(to_anthropic_tool(&spec)["input_schema"], spec.parameters);
    }

    #[test]
    fn a_request_with_no_tools_to_send_carries_no_tools_key() {
        assert!(tool_schemas(ToolDialect::Text, &[spec()]).is_none());
        assert!(tool_schemas(ToolDialect::Openai, &[]).is_none());
    }

    #[test]
    fn openai_arguments_arrive_as_a_json_string() {
        let message = json!({
            "tool_calls": [{
                "id": "call_1",
                "function": {"name": "cmd", "arguments": "{\"command\": \"ls\"}"},
            }],
        });
        let calls = parse_openai_tool_calls(&message);
        assert_eq!(calls[0].name, "cmd");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments["command"], json!("ls"));
    }

    #[test]
    fn malformed_openai_arguments_are_preserved_rather_than_dropped() {
        let message = json!({
            "tool_calls": [{"function": {"name": "cmd", "arguments": "not json"}}],
        });
        let calls = parse_openai_tool_calls(&message);
        assert_eq!(calls[0].arguments["raw"], json!("not json"));
        assert_eq!(calls[0].id, "", "an id the API omitted stays empty");
    }

    #[test]
    fn anthropic_arguments_arrive_as_an_object_and_other_blocks_are_ignored() {
        let response = json!({
            "content": [
                {"type": "text", "text": "thinking"},
                {"type": "tool_use", "id": "tu_1", "name": "cmd", "input": {"command": "ls"}},
            ],
        });
        let calls = parse_anthropic_tool_calls(&response);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "tu_1");
        assert_eq!(calls[0].arguments["command"], json!("ls"));
    }

    #[test]
    fn the_assistant_turn_is_replayed_in_each_apis_own_shape() {
        let response = ProviderResponse {
            content: "checking".into(),
            tool_calls: vec![ToolCall::new(
                "cmd",
                json!({"command": "ls"})
                    .as_object()
                    .cloned()
                    .expect("object"),
            )
            .with_id("call_1")],
            ..ProviderResponse::default()
        };

        let openai = render_assistant_turn(ToolDialect::Openai, &response);
        assert_eq!(
            openai["tool_calls"][0]["function"]["arguments"],
            json!("{\"command\": \"ls\"}"),
            "OpenAI wants the arguments back as a string"
        );

        let anthropic = render_assistant_turn(ToolDialect::Anthropic, &response);
        assert_eq!(anthropic["content"][0]["type"], json!("text"));
        assert_eq!(anthropic["content"][1]["input"], json!({"command": "ls"}));

        let text = render_assistant_turn(ToolDialect::Text, &response);
        assert_eq!(text, json!({"role": "assistant", "content": "checking"}));
    }

    #[test]
    fn a_content_free_tool_turn_sends_null_rather_than_an_empty_string() {
        let response = ProviderResponse {
            tool_calls: vec![ToolCall::new("cmd", Arguments::new())],
            ..ProviderResponse::default()
        };
        assert_eq!(
            render_assistant_turn(ToolDialect::Openai, &response)["content"],
            Value::Null
        );
        assert!(
            render_assistant_turn(ToolDialect::Anthropic, &response)["content"]
                .as_array()
                .expect("blocks")
                .iter()
                .all(|block| block["type"] != json!("text")),
            "an empty text block is a 400"
        );
    }

    #[test]
    fn only_the_dialects_without_an_error_flag_mark_failures_inline() {
        let call = ToolCall::new("cmd", Arguments::new()).with_id("call_1");
        let failed = ToolResult {
            name: "cmd".into(),
            content: "denied".into(),
            is_error: true,
        };

        assert_eq!(
            render_tool_result(ToolDialect::Openai, &call, &failed)["content"],
            json!("[ToolError] denied")
        );
        assert_eq!(
            render_tool_result(ToolDialect::Text, &call, &failed)["content"],
            json!("[Tool:cmd] [ToolError] denied")
        );

        let anthropic = render_tool_result(ToolDialect::Anthropic, &call, &failed);
        assert_eq!(anthropic["content"][0]["is_error"], json!(true));
        assert_eq!(
            anthropic["content"][0]["content"],
            json!("denied"),
            "Anthropic has its own flag, so the text stays clean"
        );
    }

    #[test]
    fn a_tool_that_had_nothing_to_say_does_not_leave_a_gap() {
        let call = ToolCall::new("cmd", Arguments::new()).with_id("call_1");
        for silence in ["", " \n"] {
            let result = ToolResult {
                name: "cmd".into(),
                content: silence.into(),
                is_error: false,
            };
            let read = |dialect| render_tool_result(dialect, &call, &result)["content"].clone();
            assert_eq!(read(ToolDialect::Openai), json!(NO_OUTPUT));
            assert_eq!(read(ToolDialect::Text), json!("[Tool:cmd] (no output)"));
            assert_eq!(read(ToolDialect::Anthropic)[0]["content"], json!(NO_OUTPUT));
        }
    }

    fn called(raw: Value, calls: &[(&str, Value)]) -> ProviderResponse {
        ProviderResponse {
            content: "checking".into(),
            tool_calls: calls
                .iter()
                .map(|(id, arguments)| {
                    ToolCall::new("cmd", arguments.as_object().cloned().expect("object"))
                        .with_id(*id)
                })
                .collect(),
            raw,
            ..ProviderResponse::default()
        }
    }

    /// The reply is the only place this state exists. A rebuilt turn loses it.
    #[test]
    fn what_the_vendor_keeps_on_a_turn_goes_back_with_it() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig"});
        let claude = called(
            json!({"content": [
                thinking,
                {"type": "text", "text": "  "},
                {"type": "tool_use", "id": "tu", "name": "cmd", "input": {"command": "ls"}},
            ]}),
            &[("tu", json!({"command": "ls"}))],
        );
        assert_eq!(
            render_assistant_turn(ToolDialect::Anthropic, &claude)["content"],
            json!([
                thinking,
                {"type": "tool_use", "id": "tu", "name": "cmd", "input": {"command": "ls"}},
            ]),
            "the thinking stays, empty as it is, and the empty text goes"
        );

        let gemini = called(
            json!({"choices": [{"message": {
                "content": "checking", "refusal": null, "annotations": [],
                "reasoning_content": "hmm",
                "tool_calls": [{
                    "index": 0, "id": "c1",
                    "function": {"name": "cmd", "arguments": "{\"command\":\"ls\"}"},
                    "extra_content": {"google": {"thought_signature": "sig"}},
                }],
            }}]}),
            &[("c1", json!({"command": "ls"}))],
        );
        assert_eq!(
            render_assistant_turn(ToolDialect::Openai, &gemini),
            json!({
                "role": "assistant",
                "content": "checking",
                "reasoning_content": "hmm",
                "tool_calls": [{
                    "id": "c1", "type": "function",
                    "function": {"name": "cmd", "arguments": "{\"command\":\"ls\"}"},
                    "extra_content": {"google": {"thought_signature": "sig"}},
                }],
            })
        );
    }

    #[test]
    fn arguments_the_model_got_wrong_go_back_in_a_form_that_parses() {
        let openai = called(
            json!({"choices": [{"message": {"tool_calls": [{
                "id": "c1", "function": {"name": "cmd", "arguments": "{\"command\": \"l"},
            }]}}]}),
            &[("c1", json!({"raw": "{\"command\": \"l"}))],
        );
        let replayed = render_assistant_turn(ToolDialect::Openai, &openai);
        let arguments = replayed["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .expect("a string");
        assert!(
            serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object()),
            "{arguments}"
        );

        let claude = called(
            json!({"content": [
                {"type": "tool_use", "id": "tu", "name": "cmd", "input": "{\"command\": \"l"},
            ]}),
            &[("tu", json!({"raw": "{\"command\": \"l"}))],
        );
        assert!(
            render_assistant_turn(ToolDialect::Anthropic, &claude)["content"][0]["input"]
                .is_object()
        );
    }

    #[test]
    fn a_reply_that_disagrees_with_its_own_calls_is_rebuilt() {
        let response = called(
            json!({"content": [
                {"type": "tool_use", "id": "one", "name": "cmd", "input": {}},
                {"type": "tool_use", "id": "two", "name": "cmd", "input": {}},
            ]}),
            &[("one", json!({}))],
        );
        let rendered = render_assistant_turn(ToolDialect::Anthropic, &response);
        let ids: Vec<&Value> = rendered["content"]
            .as_array()
            .expect("blocks")
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| &block["id"])
            .collect();
        assert_eq!(ids, [&json!("one")], "no call may be left without a result");
    }

    #[test]
    fn dropping_reasoning_leaves_the_work() {
        let call = json!({"type": "tool_use", "id": "tu", "name": "cmd", "input": {}});
        let mut messages = [
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "a", "signature": "s"},
                {"type": "redacted_thinking", "data": "b"},
                call,
            ]}),
            json!({"role": "assistant", "content": null, "reasoning_details": [{"text": "x"}],
                "tool_calls": [{"id": "c"}]}),
        ];
        assert!(drop_reasoning(&mut messages));
        assert_eq!(messages[1]["content"], json!([call]));
        assert_eq!(messages[2].get("reasoning_details"), None);
        assert_eq!(messages[2]["tool_calls"], json!([{"id": "c"}]));
        assert!(!drop_reasoning(&mut messages), "there is nothing left");
    }
}
