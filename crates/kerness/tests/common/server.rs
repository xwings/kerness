//! A model API on this machine.
//!
//! What the providers put on the wire is checked by their own tests. This is
//! for the ones that need a whole request to happen: a separate process with
//! nothing to inject a double into, or a connection that behaves badly.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};

/// One request as it arrived. Header names are in lower case.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

impl Request {
    pub fn streams(&self) -> bool {
        self.body["stream"] == json!(true)
    }

    /// The text of every message, joined.
    pub fn text(&self) -> String {
        self.body["messages"].to_string()
    }
}

#[derive(Clone)]
pub enum Answer {
    Json(u16, Value),
    /// Server-sent events, one for each value. A string is sent as it stands.
    Events(Vec<Value>),
    /// The same event over and over, until the other side hangs up.
    Endless(Value),
    /// A whole answer as it goes over the wire, for one that has headers.
    Raw(String),
}

type Handler = dyn Fn(&Request, usize) -> Answer + Send + Sync;

pub struct Server {
    address: String,
    requests: Arc<Mutex<Vec<Request>>>,
    hung_up: Arc<AtomicUsize>,
}

impl Server {
    /// Answer every request with *handler*, which is told how many came before.
    pub fn start(handler: impl Fn(&Request, usize) -> Answer + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("bound").to_string();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let hung_up: Arc<AtomicUsize> = Arc::default();
        let (seen, ended) = (Arc::clone(&requests), Arc::clone(&hung_up));
        let handler: Arc<Handler> = Arc::new(handler);
        // Left running: it ends with the test process, and a test that is done
        // has nobody left who would call.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (handler, seen) = (Arc::clone(&handler), Arc::clone(&seen));
                let ended = Arc::clone(&ended);
                std::thread::spawn(move || {
                    if serve(stream, handler.as_ref(), &seen).is_err() {
                        ended.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        Server {
            address,
            requests,
            hung_up,
        }
    }

    /// Whether the other side has hung up in the middle of an answer, or does
    /// within a few seconds.
    pub fn was_hung_up_on(&self) -> bool {
        (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            self.hung_up.load(Ordering::SeqCst) > 0
        })
    }

    /// Speak the OpenAI protocol, answering in turn from *replies* and holding
    /// on the last.
    pub fn openai(replies: &[&str]) -> Server {
        let replies: Vec<String> = replies.iter().map(|reply| reply.to_string()).collect();
        Server::start(move |request, before| {
            openai_reply(request, &replies[before.min(replies.len() - 1)])
        })
    }

    /// Where it is, with *path* after it.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn requests(&self) -> MutexGuard<'_, Vec<Request>> {
        self.requests.lock().expect("requests lock")
    }
}

fn serve(stream: TcpStream, handler: &Handler, seen: &Mutex<Vec<Request>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut words = line.split(' ').map(str::to_string);
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.insert(name.to_lowercase(), value.trim().to_string());
    }
    let length = headers
        .get("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request = Request {
        method,
        path,
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    let before = {
        let mut seen = seen.lock().expect("requests lock");
        seen.push(request.clone());
        seen.len() - 1
    };
    let mut stream = stream;
    match handler(&request, before) {
        Answer::Json(status, body) => {
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        Answer::Events(events) => {
            open_stream(&mut stream)?;
            events
                .iter()
                .try_for_each(|event| send_event(&mut stream, event))
        }
        Answer::Raw(answer) => stream.write_all(answer.as_bytes()),
        Answer::Endless(event) => {
            open_stream(&mut stream)?;
            loop {
                send_event(&mut stream, &event)?;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn open_stream(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    )
}

fn send_event(stream: &mut TcpStream, event: &Value) -> std::io::Result<()> {
    let data = match event {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let kind = event["type"].as_str().unwrap_or("message");
    write!(stream, "event: {kind}\ndata: {data}\n\n")?;
    stream.flush()
}

/// One piece of an OpenAI reply.
pub fn openai_chunk(text: &str) -> Value {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "mock-1",
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}],
    })
}

/// *text*, the way the OpenAI protocol answers *request*.
pub fn openai_reply(request: &Request, text: &str) -> Answer {
    let usage = json!({"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120});
    if !request.streams() {
        return Answer::Json(
            200,
            json!({
                "id": "chatcmpl-1", "object": "chat.completion", "model": "mock-1",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": text},
                    "finish_reason": "stop",
                }],
                "usage": usage,
            }),
        );
    }
    let mut events: Vec<Value> = pieces(text).iter().map(|text| openai_chunk(text)).collect();
    events.push(json!({
        "id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "mock-1",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
    }));
    events.push(json!({
        "id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "mock-1",
        "choices": [], "usage": usage,
    }));
    events.push(json!("[DONE]"));
    Answer::Events(events)
}

/// A call of one tool, the way the OpenAI protocol asks for it.
pub fn openai_call(request: &Request, name: &str, arguments: Value) -> Answer {
    let call = json!({
        "id": "call_1", "type": "function",
        "function": {"name": name, "arguments": arguments.to_string()},
    });
    if !request.streams() {
        return Answer::Json(
            200,
            json!({
                "id": "chatcmpl-1", "object": "chat.completion", "model": "mock-1",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": null, "tool_calls": [call]},
                    "finish_reason": "tool_calls",
                }],
            }),
        );
    }
    let mut call = call;
    call["index"] = json!(0);
    Answer::Events(vec![
        json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "mock-1",
            "choices": [{"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": null}],
        }),
        json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "mock-1",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        }),
        json!("[DONE]"),
    ])
}

/// *text*, the way the Anthropic protocol answers *request*.
pub fn anthropic_reply(request: &Request, text: &str) -> Answer {
    let message = |content: Value, stop: Value| {
        json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "mock-claude",
            "content": content, "stop_reason": stop, "stop_sequence": null,
            "usage": {"input_tokens": 100, "output_tokens": 20},
        })
    };
    if !request.streams() {
        return Answer::Json(
            200,
            message(json!([{"type": "text", "text": text}]), json!("end_turn")),
        );
    }
    let mut events = vec![
        json!({"type": "message_start", "message": message(json!([]), Value::Null)}),
        json!({"type": "content_block_start", "index": 0,
               "content_block": {"type": "text", "text": ""}}),
    ];
    events.extend(pieces(text).iter().map(|piece| {
        json!({"type": "content_block_delta", "index": 0,
               "delta": {"type": "text_delta", "text": piece}})
    }));
    events.push(json!({"type": "content_block_stop", "index": 0}));
    events.push(json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn", "stop_sequence": null},
        "usage": {"output_tokens": 20},
    }));
    events.push(json!({"type": "message_stop"}));
    Answer::Events(events)
}

fn pieces(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(7)
        .map(|piece| piece.iter().collect())
        .collect()
}
