//! Tool dispatch: what an agent may call, and what comes back when it does.
//!
//! Unknown tools, invalid arguments, and errors returned by a handler become a
//! [`ToolResult`] with `is_error` set. The runtime feeds it back to the model
//! so it can correct the call.
//!
//! The handler is the only path: the built-in tools get no branches beside
//! their registered handlers, and argument checking is [`validate_arguments`],
//! which reads the same schema the model was shown.

use std::sync::Arc;

use crate::jsonschema::validate_arguments;
use crate::tooling::{ToolCall, ToolSpec, INVALID_CALL};

/// Characters of one result that reach a model, at most.
///
/// A handler that answers with a megabyte would otherwise push everything else
/// out of the window it is meant to inform.
pub const MAX_RESULT_CHARS: usize = 50_000;

/// What a model reads for a tool that had nothing to say, so that it does not
/// take it for one whose answer was lost.
pub const NO_OUTPUT: &str = "(no output)";

/// How the note ends that stands where part of a result was.
const LEFT_OUT: &str = " characters left out here. Ask for less at a time.]";

/// Cut *text* down to about *limit* characters, saying how much is missing.
///
/// The middle goes, because the ends say the most: the first error a compiler
/// reported, the summary a test run closed with.
pub fn clip(text: String, limit: usize) -> String {
    let total = text.chars().count();
    // The note takes room too, so a little more than *limit* is let through.
    if total <= limit + LEFT_OUT.len() + 10 {
        return text;
    }
    let at = |index: usize| {
        text.char_indices()
            .nth(index)
            .map_or(text.len(), |(at, _)| at)
    };
    // Cut between lines where one ends near by.
    let head = &text[..at(limit / 2)];
    let head = match head.rfind('\n') {
        Some(end) if end > head.len() / 2 => &head[..end],
        _ => head,
    };
    let tail = &text[at(total - limit / 2)..];
    let tail = match tail.find('\n') {
        Some(start) if start < tail.len() / 2 => &tail[start + 1..],
        _ => tail,
    };
    let middle = &text[head.len()..text.len() - tail.len()];
    // What was cut out before is missing as well, and its note goes with this.
    let before = |line: &str| {
        let count = line.strip_prefix('[')?.strip_suffix(LEFT_OUT)?;
        count.parse::<usize>().ok()
    };
    let left_out = middle.chars().count() + middle.lines().filter_map(before).sum::<usize>();
    format!("{head}\n[{left_out}{LEFT_OUT}\n{tail}")
}

/// The outcome of one tool call.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    /// The tool that was called.
    pub name: String,
    /// Rendered output, or the error text when `is_error`.
    pub content: String,
    /// True when the call did not produce a usable result.
    pub is_error: bool,
}

impl ToolResult {
    fn ok(name: &str, content: String) -> Self {
        ToolResult {
            name: name.to_string(),
            content,
            is_error: false,
        }
    }

    fn error(name: &str, content: String) -> Self {
        ToolResult {
            name: name.to_string(),
            content,
            is_error: true,
        }
    }
}

/// Returns the specs currently permitted.
///
/// Read per call rather than captured once, so the harness narrowing resolved
/// during `run()` and the per-turn skill gate are both picked up.
pub type ToolsFor = Arc<dyn Fn() -> Vec<ToolSpec> + Send + Sync>;

/// Executes tool calls against the set of permitted specs.
pub struct ToolDispatcher {
    tools_for: ToolsFor,
}

impl ToolDispatcher {
    pub fn new(tools_for: ToolsFor) -> Self {
        ToolDispatcher { tools_for }
    }

    /// Run one tool call and describe what happened.
    ///
    /// *actor* is the agent making the call, passed to handlers that declare
    /// `takes_actor`. The result is readable by the model whether or not the
    /// call succeeded.
    pub fn execute(&self, call: &ToolCall, actor: &str) -> ToolResult {
        if call.name == INVALID_CALL {
            if let Some(message) = call.arguments.get("message") {
                return ToolResult::error(&call.name, crate::pyfmt::str(message));
            }
            let error = call
                .arguments
                .get("error")
                .map(crate::pyfmt::str)
                .unwrap_or_else(|| "invalid tool_calls".to_string());
            return ToolResult::error(
                &call.name,
                format!(
                    "Your tool_calls JSON is invalid. Respond with ONLY a valid \
                     ```tool_calls``` fenced block. Error: {error}"
                ),
            );
        }

        let tools = (self.tools_for)();
        let Some(spec) = tools.iter().find(|tool| tool.name == call.name) else {
            return ToolResult::error(&call.name, format!("Unknown tool: {}", call.name));
        };

        let errors = validate_arguments(&spec.parameters, &call.arguments);
        if !errors.is_empty() {
            return ToolResult::error(&call.name, format!("{}: {}", call.name, errors.join("; ")));
        }

        let actor = if spec.takes_actor { actor } else { "" };
        let mut result = match spec.handler.call(&call.arguments, actor) {
            Ok(content) => ToolResult::ok(&call.name, content),
            Err(err) => ToolResult::error(&call.name, format!("{}: {err}", call.name)),
        };
        result.content = clip(result.content, MAX_RESULT_CHARS);
        result
    }
}

/// Narrow registered tools to the names a harness permits.
///
/// `None` means the harness has not been resolved yet, which is every tool; an
/// empty list means the harness asked for none. Order is registration order,
/// not allow-list order, so the prompt's tool block does not depend on how the
/// caller typed it.
pub fn resolve(tools: &[ToolSpec], allowed: Option<&[String]>) -> Vec<ToolSpec> {
    match allowed {
        None => tools.to_vec(),
        Some(allowed) => tools
            .iter()
            .filter(|tool| allowed.iter().any(|name| name == &tool.name))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::tooling::Arguments;
    use serde_json::json;

    fn spec_named(name: &str) -> ToolSpec {
        ToolSpec::new(
            name,
            format!("{name} tool"),
            json!({"type": "object", "properties": {}}),
            Arc::new(|_: &Arguments, _: &str| Ok("pong".to_string())),
        )
    }

    fn dispatcher(tools: Vec<ToolSpec>) -> ToolDispatcher {
        ToolDispatcher::new(Arc::new(move || tools.clone()))
    }

    #[test]
    fn a_successful_call_returns_the_handler_text() {
        let result = dispatcher(vec![spec_named("ping")])
            .execute(&ToolCall::new("ping", Arguments::new()), "");
        assert_eq!(result, ToolResult::ok("ping", "pong".into()));
    }

    #[test]
    fn a_long_result_keeps_its_two_ends_and_says_what_it_lost() {
        let lines: Vec<String> = (0..5_000).map(|n| format!("line {n}")).collect();
        let clipped = clip(lines.join("\n"), 1_000);
        assert!(clipped.len() < 1_100, "{} bytes", clipped.len());
        assert!(clipped.starts_with("line 0\nline 1\n"));
        assert!(clipped.ends_with("\nline 4998\nline 4999"));
        assert!(clipped.contains("characters left out here"));
        assert!(
            clipped.lines().all(|line| line.starts_with(['l', '['])),
            "no line is cut in two"
        );
        // One long line has nowhere better to be cut, and multi-byte text has
        // places where it cannot be.
        let clipped = clip("ä".repeat(5_000), 100);
        assert_eq!(clipped.matches('ä').count(), 100);
        assert_eq!(clip("short".to_string(), 100), "short");
        let clipped = clip("x".repeat(500), 100);
        assert_eq!(clip(clipped.clone(), 100), clipped, "nothing to be gained");

        // Cut a second time, it still says how much of the whole is missing.
        let twice = clip(clip("x".repeat(9_000), 2_000), 200);
        assert_eq!(twice.matches("left out here").count(), 1, "{twice}");
        let missing = twice.split(['[', ' ']).find_map(|word| word.parse().ok());
        let missing: usize = missing.expect("a number");
        assert!((8_800..8_900).contains(&missing), "{missing}");
    }

    #[test]
    fn the_actor_reaches_only_handlers_that_asked_for_it() {
        let echo = ToolSpec::new(
            "who",
            "who tool",
            json!({"type": "object", "properties": {}}),
            Arc::new(|_: &Arguments, actor: &str| Ok(actor.to_string())),
        );
        let asking = echo.clone().with_actor();
        assert_eq!(
            dispatcher(vec![asking])
                .execute(&ToolCall::new("who", Arguments::new()), "Alice")
                .content,
            "Alice"
        );
        assert_eq!(
            dispatcher(vec![echo])
                .execute(&ToolCall::new("who", Arguments::new()), "Alice")
                .content,
            ""
        );
    }

    #[test]
    fn every_failure_is_a_result_the_model_can_read() {
        let unknown = dispatcher(vec![spec_named("ping")])
            .execute(&ToolCall::new("teleport", Arguments::new()), "");
        assert!(unknown.is_error);
        assert!(unknown.content.contains("Unknown tool: teleport"));

        let unparseable = dispatcher(vec![spec_named("ping")])
            .execute(&ToolCall::invalid("unclosed tool_calls fence"), "");
        assert!(unparseable.is_error);
        assert!(unparseable.content.contains("unclosed tool_calls fence"));

        let boom = ToolSpec::new(
            "ping",
            "ping tool",
            json!({"type": "object", "properties": {}}),
            Arc::new(|_: &Arguments, _: &str| Err(Error::session("kaboom"))),
        );
        let raised = dispatcher(vec![boom]).execute(&ToolCall::new("ping", Arguments::new()), "");
        assert!(raised.is_error);
        assert_eq!(raised.content, "ping: kaboom");
    }

    #[test]
    fn arguments_are_checked_against_the_schema() {
        let cmd = ToolSpec::new(
            "cmd",
            "cmd tool",
            json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            }),
            Arc::new(|_: &Arguments, _: &str| Ok(String::new())),
        );
        let missing = dispatcher(vec![cmd]).execute(&ToolCall::new("cmd", Arguments::new()), "");
        assert!(missing.is_error);
        assert!(missing
            .content
            .contains("missing required argument 'command'"));
    }

    #[test]
    fn absent_is_everything_empty_is_nothing_and_order_is_registration() {
        let tools = vec![spec_named("a"), spec_named("b"), spec_named("c")];
        assert_eq!(resolve(&tools, None), tools);
        assert_eq!(resolve(&tools, Some(&[])), Vec::new());
        let picked = resolve(&tools, Some(&["c".to_string(), "a".to_string()]));
        assert_eq!(
            picked.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "c"]
        );
    }
}
