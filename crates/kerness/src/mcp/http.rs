//! A server that is a service, spoken to over HTTP.
//!
//! One POST to the message. The answer is JSON, or the last event of a stream.
//! The request runs on a thread of its own, because a blocked read cannot be
//! interrupted and whoever cancels a run should not have to wait for it.

use std::io::{self, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde_json::{Map, Value};

use super::{answer_in, refusal, reply_to, Answer, Failure, Wait, LONGEST, VERSION};
use crate::error::Error;
use crate::http::{agent, cause, read_events, unsendable};
use crate::tooling::Arguments;
use crate::utils::{lock, visible};

/// How long a message is given that nobody waits for an answer to.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(2);

/// The header that names the session an older server opened.
const SESSION: &str = "Mcp-Session-Id";

pub(super) struct Service {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    session: Mutex<Session>,
}

/// What an older server knows this client by.
#[derive(Clone, Default)]
struct Session {
    id: Option<String>,
    forgotten: bool,
}

impl Service {
    pub fn new(url: &str, headers: &[(String, String)]) -> Self {
        Service {
            // What is in the headers was meant for this address.
            agent: agent(url).redirects(0).build(),
            url: url.to_string(),
            headers: headers.to_vec(),
            session: Mutex::default(),
        }
    }

    pub fn is_forgotten(&self) -> bool {
        lock(&self.session).forgotten
    }

    pub fn ask(
        &self,
        id: u64,
        message: &Value,
        version: &str,
        mirrored: &[(String, String)],
        wait: &Wait<'_>,
    ) -> Answer {
        let gone = Arc::new(AtomicBool::new(false));
        // A little longer than anybody waits, who then says why it was given up.
        let mut exchange = self.exchange(message, version, wait.left() + NOTICE_TIMEOUT);
        exchange.headers.extend_from_slice(mirrored);
        exchange.gone = Arc::clone(&gone);
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(exchange.run(id));
        });
        match wait.for_one(&receive) {
            Ok(Some((session, answer))) => {
                let mut held = lock(&self.session);
                if session.is_some() {
                    held.id = session;
                }
                held.forgotten |= matches!(answer, Err(Failure::Forgotten));
                answer
            }
            Ok(None) => Err(Failure::Broken("could not be asked".to_string())),
            Err(failure) => {
                // The connection is closed as soon as something comes through.
                gone.store(true, Ordering::Release);
                Err(failure)
            }
        }
    }

    /// Say something that has no answer.
    pub fn tell(&self, message: &Value, version: &str) {
        let _ = self.exchange(message, version, NOTICE_TIMEOUT).send();
    }

    fn exchange(&self, message: &Value, version: &str, limit: Duration) -> Exchange {
        let method = message["method"].as_str().unwrap_or_default();
        let session = lock(&self.session).id.clone();
        let mut headers = self.headers.clone();
        let mut add = |name: &str, value: &str| headers.push((name.to_string(), encoded(value)));
        add("Accept", "application/json, text/event-stream");
        // Which version it is, is what the handshake is about.
        if method != "initialize" {
            add("MCP-Protocol-Version", version);
        }
        if version == VERSION {
            add("Mcp-Method", method);
            if let Some(name) = message["params"]["name"].as_str() {
                add("Mcp-Name", name);
            }
        }
        if let Some(session) = &session {
            add(SESSION, session);
        }
        Exchange {
            agent: self.agent.clone(),
            url: self.url.clone(),
            headers,
            in_session: session.is_some(),
            message: message.clone(),
            limit,
            gone: Arc::default(),
        }
    }
}

impl Drop for Service {
    /// Let an older server forget what it kept for this client.
    fn drop(&mut self) {
        let session = lock(&self.session).clone();
        let Some(id) = session.id.filter(|_| !session.forgotten) else {
            return;
        };
        let request = self.agent.delete(&self.url).timeout(NOTICE_TIMEOUT);
        let request = self
            .headers
            .iter()
            .fold(request, |request, (name, value)| request.set(name, value));
        let _ = request.set(SESSION, &id).call();
    }
}

/// One message on its way, with all a thread needs to send it.
struct Exchange {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    in_session: bool,
    message: Value,
    limit: Duration,
    /// Whether nobody waits for this any more.
    gone: Arc<AtomicBool>,
}

impl Exchange {
    fn send(&self) -> Result<ureq::Response, Failure> {
        if let Some(name) = unsendable(&self.headers) {
            return Err(Failure::Broken(format!(
                "was not asked: the header {name} holds a character that no header can, such \
                 as a line break"
            )));
        }
        let request = self.agent.post(&self.url).timeout(self.limit);
        let request = self
            .headers
            .iter()
            .fold(request, |request, (name, value)| request.set(name, value));
        match request.send_json(&self.message) {
            Ok(response) if response.status() >= 300 => Err(Failure::Broken(format!(
                "has moved to {}. Use that address",
                visible(response.header("location").unwrap_or("another address"))
            ))),
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(status, response)) => Err(self.rejection(status, response)),
            Err(ureq::Error::Transport(error)) => Err(Failure::Broken(format!(
                "cannot be reached: {}",
                cause(&error)
            ))),
        }
    }

    /// The session the answer opened, if it did, and the answer to *id*.
    fn run(&self, id: u64) -> (Option<String>, Answer) {
        let response = match self.send() {
            Ok(response) => response,
            Err(failure) => return (None, Err(failure)),
        };
        let session = response.header(SESSION).map(str::to_string);
        (session, self.answer(id, response))
    }

    fn answer(&self, id: u64, response: ureq::Response) -> Answer {
        let broken = |error: &dyn std::fmt::Display| {
            Failure::Broken(format!("broke off its answer: {error}"))
        };
        if response.content_type() != "text/event-stream" {
            let mut message: Value = serde_json::from_reader(response.into_reader().take(LONGEST))
                .map_err(|_| Failure::Strange("something that is not JSON".into()))?;
            return match answer_in(&mut message) {
                Some((_, answer)) => answer,
                None => Err(Failure::Broken(
                    "gave no answer to what it was asked".into(),
                )),
            };
        }
        let mut answer = None;
        let stream = Abandonable {
            stream: response.into_reader().take(LONGEST),
            gone: &self.gone,
        };
        let read = read_events(
            BufReader::new(stream),
            &mut |data| {
                let Ok(mut message) = serde_json::from_str::<Value>(data) else {
                    return Ok(());
                };
                if let Some(reply) = reply_to(&message) {
                    self.reply(reply);
                } else if let Some((found, given)) = answer_in(&mut message) {
                    if found == id {
                        answer = Some(given);
                        // There is nothing after it worth waiting for.
                        return Err(Error::session("answered"));
                    }
                }
                Ok(())
            },
            |error| Error::session(error.to_string()),
        );
        answer.unwrap_or_else(|| {
            Err(match read {
                Err(error) => broken(&error),
                Ok(()) => broken(&"the connection was closed"),
            })
        })
    }

    /// Answer something the server asked while it was being asked itself.
    fn reply(&self, message: Value) {
        let reply = Exchange {
            agent: self.agent.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            in_session: self.in_session,
            message,
            limit: NOTICE_TIMEOUT,
            gone: Arc::default(),
        };
        let _ = reply.send();
    }

    /// What a status other than success stands for.
    fn rejection(&self, status: u16, response: ureq::Response) -> Failure {
        let body = response.into_string().unwrap_or_default();
        let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if matches!(status, 401 | 403) {
            let given = |(name, _): &(String, String)| name.eq_ignore_ascii_case("authorization");
            return Failure::Broken(if self.headers.iter().any(given) {
                format!("did not accept the credentials it was given (HTTP {status})")
            } else {
                format!(
                    "wants to know who is asking (HTTP {status}). Give it a token under \
                     'headers', such as Authorization: Bearer ${{TOKEN}}"
                )
            });
        }
        if status == 404 && self.in_session {
            return Failure::Forgotten;
        }
        if let Some(error) = message.get("error").filter(|error| error.is_object()) {
            return refusal(error);
        }
        let start: String = body.trim().chars().take(200).collect();
        // A page for a browser says no more than the number does.
        let start = if start.is_empty() || start.starts_with('<') {
            String::new()
        } else {
            format!(": {}", visible(&start))
        };
        Failure::Strange(format!("HTTP {status}{start}"))
    }
}

/// A stream that ends once nobody waits for what comes through it.
struct Abandonable<'a, R> {
    stream: R,
    gone: &'a AtomicBool,
}

impl<R: Read> Read for Abandonable<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.gone.load(Ordering::Acquire) {
            return Err(io::Error::other("nobody waits for it"));
        }
        self.stream.read(buffer)
    }
}

/// An argument that a service wants to find in the headers as well, for whatever
/// stands between it and here and does not read bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mirrored {
    /// The keys that lead to it.
    path: Vec<String>,
    header: String,
}

impl Mirrored {
    /// The header, where the call has the argument.
    pub fn header(&self, arguments: &Arguments) -> Option<(String, String)> {
        let (first, rest) = self.path.split_first()?;
        let mut value = arguments.get(first)?;
        for key in rest {
            value = value.get(key)?;
        }
        let value = match value {
            Value::String(text) => text.clone(),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => return None,
        };
        Some((format!("Mcp-Param-{}", self.header), encoded(&value)))
    }
}

/// *value* as a header can carry it. What is not plain text goes as base64, and
/// so does what would be taken for that.
fn encoded(value: &str) -> String {
    let plain = value.chars().all(|c| matches!(c, ' '..='~'))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        return value.to_string();
    }
    format!("=?base64?{}?=", BASE64_STANDARD.encode(value))
}

const ANNOTATION: &str = "x-mcp-header";

/// The arguments that *schema* wants repeated in headers. An error says why a
/// tool that asks for it like this has to be left alone.
pub(super) fn mirrored(schema: &Value) -> Result<Vec<Mirrored>, String> {
    let mut found = Vec::new();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        gather(properties, &mut Vec::new(), &mut found)?;
    }
    if annotations(schema) != found.len() {
        return Err(format!(
            "{ANNOTATION} stands where it is not known which argument it is about"
        ));
    }
    for (index, one) in found.iter().enumerate() {
        let same = |other: &Mirrored| other.header.eq_ignore_ascii_case(&one.header);
        if found[..index].iter().any(same) {
            return Err(format!("two arguments share the header {}", one.header));
        }
    }
    Ok(found)
}

fn gather(
    properties: &Map<String, Value>,
    path: &mut Vec<String>,
    found: &mut Vec<Mirrored>,
) -> Result<(), String> {
    for (name, property) in properties {
        path.push(name.clone());
        if let Some(header) = property.get(ANNOTATION) {
            let header = header.as_str().unwrap_or_default();
            let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
            if header.is_empty() || !header.chars().all(token) {
                return Err(format!(
                    "the {ANNOTATION} of {name} is no name for a header"
                ));
            }
            let kind = property.get("type").and_then(Value::as_str);
            if !matches!(kind, Some("string" | "integer" | "boolean")) {
                return Err(format!("{name} is of a type that does not fit in a header"));
            }
            found.push(Mirrored {
                path: path.clone(),
                header: header.to_string(),
            });
        }
        if let Some(inner) = property.get("properties").and_then(Value::as_object) {
            gather(inner, path, found)?;
        }
        path.pop();
    }
    Ok(())
}

/// How often the annotation occurs, wherever that is.
fn annotations(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            usize::from(map.contains_key(ANNOTATION)) + map.values().map(annotations).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(annotations).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_header_carries_any_value() {
        // The specification's own examples.
        for (value, expected) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encoded(value), expected);
        }
    }

    #[test]
    fn annotated_arguments_are_repeated_in_headers() {
        let schema = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "page": {"type": "object", "properties": {
                "size": {"type": "integer", "x-mcp-header": "Page-Size"},
            }},
            "dry": {"type": "boolean", "x-mcp-header": "Dry"},
            "query": {"type": "string"},
        }});
        let mirrored = mirrored(&schema).expect("it is all in order");
        let headers = |arguments: Value| -> Vec<(String, String)> {
            let arguments = arguments.as_object().expect("an object").clone();
            let headers = mirrored.iter().filter_map(|one| one.header(&arguments));
            headers.collect()
        };
        let given = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(
            headers(json!({"region": "é", "page": {"size": 20}, "dry": false, "query": "x"})),
            [
                given("Mcp-Param-Region", "=?base64?w6k=?="),
                given("Mcp-Param-Page-Size", "20"),
                given("Mcp-Param-Dry", "false"),
            ]
        );
        assert_eq!(headers(json!({"region": null, "page": 3})), []);
    }

    #[test]
    fn a_tool_that_asks_for_headers_in_a_way_nobody_can_follow_is_left_out() {
        let one = |property: Value| json!({"properties": {"a": property}});
        for (schema, expected) in [
            (
                one(json!({"type": "string", "x-mcp-header": ""})),
                "is no name",
            ),
            (
                one(json!({"type": "string", "x-mcp-header": "a\r\nb"})),
                "is no name",
            ),
            (
                one(json!({"type": "number", "x-mcp-header": "A"})),
                "does not fit",
            ),
            (
                one(json!({"type": "array", "items": {"type": "string", "x-mcp-header": "A"}})),
                "not known which",
            ),
            (
                json!({"anyOf": [one(json!({"type": "string", "x-mcp-header": "A"}))]}),
                "not known which",
            ),
            (
                json!({"properties": {
                    "a": {"type": "string", "x-mcp-header": "Same"},
                    "b": {"type": "string", "x-mcp-header": "same"},
                }}),
                "two arguments share",
            ),
        ] {
            let error = mirrored(&schema).expect_err("it cannot be followed");
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(mirrored(&json!(null)), Ok(Vec::new()));
    }
}
