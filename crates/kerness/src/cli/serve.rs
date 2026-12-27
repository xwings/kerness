//! `kerness mcp`: harnesses as tools of somebody else's agent.
//!
//! A Model Context Protocol server on standard input and output. Every harness
//! is one tool, a call of it is a run, and what the run comes to is the result.
//! No run knows of another one, or of the conversation a call was made in.
//!
//! Both generations of the protocol are answered. A request that names its
//! version stands for itself, and one that does not belongs to the handshake
//! before it. For what is offered here that makes no other difference.
//!
//! Standard output is the protocol's alone. Whatever there is to say to a person
//! goes to standard error, where the programs that start this keep it.

use std::collections::HashMap;
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::args::{Flag, Parsed};
use super::run::{self, drive, in_full, settle_trust, Options};
use super::{fetch, inspect, screen, COMPLETED};
use crate::agent::Agent;
use crate::channel::MultiChannel;
use crate::gameplan::GameplanConfig;
use crate::harness::ResultType;
use crate::mcp::{LONGEST, METHOD_NOT_FOUND, OLDER, VERSION};
use crate::session::{
    ApprovalMode, EventSink, RunControl, RunDelta, RunEvent, RunEventKind, RunOptions, RunOutcome,
    RunReason,
};
use crate::tooling::{plain_name, MAX_TOOL_NAME};
use crate::usage::RunBudget;
use crate::utils::{lock, visible};

pub(super) static FLAGS: [&Flag; 13] = [
    &run::MODEL,
    &run::EFFORT,
    &run::CONTEXT,
    &run::WORKSPACE,
    &run::READ,
    &run::WRITE,
    &run::ALLOW,
    &run::MCP,
    &run::TRUST,
    &run::MEMORY,
    &run::ROUNDS,
    &run::BUDGET,
    &run::MINUTES,
];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Runs that go on at once. A client that has lost count of its calls should not
/// find out from the bill.
const AT_ONCE: usize = 8;

/// How long runs are given to stop when nobody is left to hear from them. What
/// takes time is to see off the servers they started themselves.
const PATIENCE: Duration = Duration::from_secs(5);

/// How long a call may go on where the options set no limit of any kind. Nobody
/// watches it.
const LONGEST_CALL: Duration = Duration::from_secs(60 * 60);

/// What is offered does not change for as long as this runs.
const FRESH: u64 = 3_600_000;

/// How much of what somebody said is worth a line of progress.
const GLIMPSE: usize = 200;

/// A harness, and all that was settled about it when the server started.
struct Offer {
    name: String,
    gameplan: GameplanConfig,
    cast: Vec<Agent>,
    trust: bool,
}

struct Server {
    options: Options,
    offers: Vec<Offer>,
    /// What stops each call that is going on, by the id of the request.
    going: Mutex<HashMap<String, RunControl>>,
}

/// `kerness mcp`. An error is one that kept it from starting.
pub(super) fn serve(parsed: &Parsed) -> Result<i32, String> {
    let options = Options::read(parsed)?;
    if parsed.words.is_empty() {
        return Err(
            "Name the harnesses to offer: kerness mcp review ./mine.md. What comes built in is \
             under kerness list."
                .to_string(),
        );
    }
    let mut offers: Vec<Offer> = Vec::new();
    for name in &parsed.words {
        let gameplan = fetch::load(name)?;
        // Nobody can be asked once calls come in, so all of it is settled here.
        let cast = inspect::ready(&options, &gameplan)?;
        let trust = settle_trust(&options, &gameplan, None)?;
        let name = tool_name(&gameplan.name);
        if offers.iter().any(|offer| offer.name == name) {
            return Err(format!(
                "Two harnesses are called {name}, and a tool needs a name of its own. Give one of \
                 the files another 'name'."
            ));
        }
        offers.push(Offer {
            name,
            gameplan,
            cast,
            trust,
        });
    }
    let mut input = std::io::stdin().lock();
    if input.is_terminal() {
        let _ = writeln!(
            std::io::stderr(),
            "This is a server for another program to start. For Claude Code:\n  claude mcp add {} \
             -- kerness mcp {}\nIt waits for the Model Context Protocol on standard input. Ctrl-D \
             ends it.",
            offers[0].name,
            parsed.words.join(" ")
        );
    }
    let server = Arc::new(Server {
        options,
        offers,
        going: Mutex::default(),
    });
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut input).take(LONGEST).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) if line.trim_ascii().is_empty() => continue,
            Ok(_) => {}
        }
        let messages = match serde_json::from_slice(&line) {
            // One of the older versions sends several at a time.
            Ok(Value::Array(messages)) => messages,
            Ok(message) => vec![message],
            Err(error) => {
                say(&refused(&Value::Null, PARSE_ERROR, &error.to_string()));
                continue;
            }
        };
        for message in &messages {
            if let Some(answer) = server.hear(message) {
                say(&answer);
            }
        }
    }
    server.leave();
    Ok(COMPLETED)
}

/// Send *message*. Whoever cannot be told has gone, and its silence on standard
/// input says so too.
fn say(message: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}").and_then(|()| out.flush());
}

fn refused(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn answered(id: &Value, mut result: Value) -> Value {
    result["resultType"] = "complete".into();
    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": about()});
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn about() -> Value {
    json!({"name": "kerness", "version": crate::VERSION})
}

/// Every version that is answered, newest first.
fn versions() -> Vec<&'static str> {
    [VERSION].into_iter().chain(OLDER).collect()
}

/// *name* as a tool can be called it.
fn tool_name(name: &str) -> String {
    let mut name = plain_name(name);
    name.truncate(MAX_TOOL_NAME);
    name
}

/// The result of a call that did not come to one. It is the model that reads it.
fn failed(why: &str) -> Value {
    json!({"content": [{"type": "text", "text": why}], "isError": true})
}

impl Server {
    /// The answer to *message*, unless there is none, or it takes a while.
    fn hear(self: &Arc<Self>, message: &Value) -> Option<Value> {
        let id = message.get("id").unwrap_or(&Value::Null);
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // Nothing was asked of the client, so this is no answer either.
            let answer = message.get("result").or_else(|| message.get("error"));
            return answer
                .is_none()
                .then(|| refused(id, INVALID_REQUEST, "This names no method."));
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        if id.is_null() {
            if method == "notifications/cancelled" {
                self.cancel(&params["requestId"]);
            }
            return None;
        }
        let version = &params["_meta"]["io.modelcontextprotocol/protocolVersion"];
        let known = version
            .as_str()
            .is_none_or(|text| versions().contains(&text));
        if !known {
            let mut answer = refused(id, UNSUPPORTED_VERSION, "Unsupported protocol version");
            answer["error"]["data"] = json!({"supported": versions(), "requested": version});
            return Some(answer);
        }
        let capabilities = json!({"tools": {}});
        let result = match method {
            "initialize" => {
                let wanted = params["protocolVersion"].as_str().unwrap_or_default();
                let spoken = OLDER.into_iter().find(|known| *known == wanted);
                json!({
                    "protocolVersion": spoken.unwrap_or(OLDER[0]),
                    "capabilities": capabilities,
                    "serverInfo": about(),
                })
            }
            "server/discover" => json!({
                "supportedVersions": versions(),
                "capabilities": capabilities,
                "ttlMs": FRESH,
                "cacheScope": "private",
            }),
            "ping" => json!({}),
            "tools/list" => json!({
                "tools": self.offers.iter().map(|offer| self.tool(offer)).collect::<Vec<_>>(),
                "ttlMs": FRESH,
                "cacheScope": "private",
            }),
            "tools/call" => return self.call(id, params),
            _ => {
                let why = format!("There is no method {method} here.");
                return Some(refused(id, METHOD_NOT_FOUND, &why));
            }
        };
        Some(answered(id, result))
    }

    /// *offer* as the model on the other side reads about it.
    fn tool(&self, offer: &Offer) -> Value {
        let harness = &offer.gameplan.harness;
        let mut task = "What to work on. Say everything they need to know, or name the files that \
                        do."
        .to_string();
        if let Some(topic) = &harness.topic {
            task.push_str(&format!(" Without it they work on this: {topic}"));
        }
        let required: &[&str] = if harness.topic.is_some() {
            &[]
        } else {
            &["task"]
        };
        let (reach, powers) = self.options.powers(&offer.gameplan, offer.trust);
        let mut tool = json!({
            "name": offer.name,
            "description": description(offer, &reach, &powers),
            "inputSchema": {
                "type": "object",
                "properties": {"task": {"type": "string", "description": task}},
                "required": required,
            },
            "annotations": {"readOnlyHint": powers.is_empty()},
        });
        if !harness.result.is_empty() {
            let mut fields = Map::new();
            fields.insert(
                "answer".into(),
                json!({"type": "string", "description": "What they say in closing."}),
            );
            for field in &harness.result {
                let kind = match field.result_type() {
                    ResultType::Str => "string",
                    ResultType::Int => "integer",
                    ResultType::Float => "number",
                    ResultType::Bool => "boolean",
                    ResultType::List => "array",
                    ResultType::Dict => "object",
                };
                let mut schema = json!({"type": kind});
                if !field.description.is_empty() {
                    schema["description"] = field.description.clone().into();
                }
                fields.insert(field.name.clone(), schema);
            }
            let names: Vec<String> = fields.keys().cloned().collect();
            tool["outputSchema"] = json!({
                "type": "object",
                "properties": fields,
                "required": names,
            });
        }
        tool
    }

    /// Begin a call. It answers by itself when it is through.
    fn call(self: &Arc<Self>, id: &Value, params: &Value) -> Option<Value> {
        let name = params["name"].as_str().unwrap_or_default();
        let Some(index) = self.offers.iter().position(|offer| offer.name == name) else {
            let names: Vec<&str> = self.offers.iter().map(|offer| &*offer.name).collect();
            let why = format!("Unknown tool: {name}. There are {}.", names.join(", "));
            return Some(refused(id, INVALID_PARAMS, &why));
        };
        let topic = self.offers[index].gameplan.harness.topic.is_some();
        let task = match &params["arguments"]["task"] {
            Value::String(task) if !task.trim().is_empty() => task.clone(),
            Value::String(_) | Value::Null if topic => String::new(),
            _ => {
                let why = "Say in 'task' what they are to work on, as text.";
                return Some(answered(id, failed(why)));
            }
        };
        let control = RunControl::default();
        {
            let mut going = lock(&self.going);
            if going.len() >= AT_ONCE {
                let why = format!("{AT_ONCE} calls are going on already. Wait for one to end.");
                return Some(answered(id, failed(&why)));
            }
            going.insert(id.to_string(), control.clone());
        }
        let (server, id) = (Arc::clone(self), id.clone());
        let token = params["_meta"].get("progressToken").cloned();
        std::thread::spawn(move || {
            let offer = &server.offers[index];
            let run = || server.run(offer, &task, token, control.clone());
            // Without an answer the other side would wait for ever.
            let result = catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
                failed("The run broke off. That is a mistake in Kerness and none of yours.")
            });
            // Whoever cancelled a call wants to hear no more of it.
            if !control.is_cancelled() {
                say(&answered(&id, result));
            }
            lock(&server.going).remove(&id.to_string());
        });
        None
    }

    /// Put *offer* to work on *task*, and return what it comes to.
    fn run(&self, offer: &Offer, task: &str, token: Option<Value>, control: RunControl) -> Value {
        let mut config = self.options.config(&offer.gameplan, task);
        config.channel = Some(Arc::new(MultiChannel::new(Vec::new())));
        config.trust_harness = offer.trust;
        let servers = self.options.servers(&offer.gameplan);
        let outcome = run::seat(config, offer.cast.clone(), servers).and_then(|session| {
            let started = session.start(RunOptions {
                control: Some(control),
                approvals: ApprovalMode::Callback,
                budget: limited(self.options.budget()),
                event_sink: token.map(progress),
                // Nobody reads along. But a model stops writing a reply that is
                // streamed when it is given up, and a long one does not look like
                // a dead line.
                delta_sink: Some(Arc::new(|_: &RunDelta| ())),
                ..RunOptions::default()
            });
            drive(&mut started.map_err(|error| error.to_string())?)
        });
        match outcome {
            Ok(outcome) => report(offer, &outcome),
            Err(error) => failed(&error),
        }
    }

    fn cancel(&self, id: &Value) {
        if let Some(control) = lock(&self.going).get(&id.to_string()) {
            control.cancel();
        }
    }

    /// Stop everything that is going on, and see it off.
    fn leave(&self) {
        for control in lock(&self.going).values() {
            control.cancel();
        }
        let until = Instant::now() + PATIENCE;
        while !lock(&self.going).is_empty() {
            if Instant::now() >= until {
                // Nothing here should take this long, and whoever closed the
                // input is not to pay for a mistake with a process that stays.
                std::process::exit(COMPLETED);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// *budget* with a limit in it, where it has none.
fn limited(mut budget: RunBudget) -> RunBudget {
    if budget.max_tokens.is_none() && budget.max_elapsed_ms.is_none() {
        budget.max_elapsed_ms = Some(LONGEST_CALL.as_secs() * 1000);
    }
    budget
}

/// What a call of *offer* does, for a model that decides whether to make one.
fn description(offer: &Offer, reach: &[String], powers: &[String]) -> String {
    let harness = &offer.gameplan.harness;
    let about = match harness.description.trim() {
        "" => format!("Runs the harness {}.", offer.name),
        about => about.to_string(),
    };
    let names: Vec<&str> = offer.cast.iter().map(|agent| &*agent.name).collect();
    let who = match names.as_slice() {
        [_] => "an agent".to_string(),
        names => format!("{} agents ({})", names.len(), names.join(", ")),
    };
    let powers = if powers.is_empty() {
        "They change nothing.".to_string()
    } else {
        format!("They may also {}.", powers.join(", "))
    };
    format!(
        "{about}\n\nThis puts {who} to work on a task and returns what they come to, which can \
         take minutes. They see nothing of this conversation. They can read files under {}. \
         {powers}",
        reach.join(", ")
    )
}

/// Tells whoever waits for a call what goes on in it, under the *token* that
/// came with it.
fn progress(token: Value) -> Arc<dyn EventSink> {
    let steps = AtomicU64::new(0);
    Arc::new(move |event: &RunEvent| {
        let message = match &event.event {
            RunEventKind::ProviderStarted { actor, .. } => format!("{actor} is thinking"),
            RunEventKind::ToolStarted { identity, call } => {
                format!("{} → {}", identity.actor(), screen::label(call))
            }
            RunEventKind::TurnCommitted { actor, text } => {
                let line = text.trim().lines().next().unwrap_or_default();
                let glimpse: String = line.chars().take(GLIMPSE).collect();
                format!("{actor}: {}", visible(&glimpse))
            }
            _ => return Ok(()),
        };
        say(
            &json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {
                "progressToken": token,
                "progress": steps.fetch_add(1, Ordering::Relaxed) + 1,
                "message": message,
            }}),
        );
        Ok(())
    })
}

/// What a run of *offer* came to, as the result of a call.
fn report(offer: &Offer, outcome: &RunOutcome) -> Value {
    let result = &outcome.result;
    let text = in_full(result, false);
    let why = match &outcome.reason {
        RunReason::Completed => {
            let mut answer = json!({"content": [{"type": "text", "text": text.trim_end()}]});
            if !offer.gameplan.harness.result.is_empty() {
                let mut fields = Map::new();
                fields.insert("answer".into(), result.final_summary.trim().into());
                fields.extend(result.fields.clone());
                answer["structuredContent"] = Value::Object(fields);
            }
            return answer;
        }
        RunReason::InvalidResult => format!(
            "The answer is not what the harness declares: {}.",
            outcome.diagnostics
        ),
        RunReason::BudgetExceeded { budget } => format!("Stopped before the end: {budget}."),
        RunReason::Cancelled => "The run was cancelled.".to_string(),
        RunReason::Failed => match &outcome.error {
            Some(error) => format!("The run failed: {error}"),
            None => "The run failed.".to_string(),
        },
    };
    // It was paid for, and may be all that somebody needs.
    let last = match text.trim() {
        "" => result
            .history
            .iter()
            .rev()
            .find(|message| offer.cast.iter().any(|agent| agent.name == message.sender))
            .map(|message| format!("{}: {}", message.sender, message.content.trim())),
        text => Some(text.to_string()),
    };
    failed(&match last {
        Some(last) => format!("{why}\nThe last that was said:\n\n{last}"),
        None => why,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_nobody_set_a_limit_to_has_one() {
        let hour = Some(3_600_000);
        assert_eq!(limited(RunBudget::default()).max_elapsed_ms, hour);
        let tokens = RunBudget {
            max_tokens: Some(9),
            ..RunBudget::default()
        };
        assert_eq!(limited(tokens).max_elapsed_ms, None);
        let time = RunBudget {
            max_elapsed_ms: Some(7),
            ..RunBudget::default()
        };
        assert_eq!(limited(time).max_elapsed_ms, Some(7));
    }

    #[test]
    fn a_tool_is_called_what_every_client_takes() {
        assert_eq!(tool_name("review-2_b"), "review-2_b");
        assert_eq!(tool_name("My Notes.é"), "My_Notes__");
        assert_eq!(tool_name(&"x".repeat(99)).len(), 64);
    }
}
