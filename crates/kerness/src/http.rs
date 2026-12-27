//! JSON-over-HTTP transport for the built-in providers.
//!
//! The transport is a process-global indirection rather than a field on each
//! provider. That is what makes it swappable from outside the crate: the
//! Python bindings install a transport that routes through the module-level
//! `http_post_json`, so a test that patches that name intercepts every
//! built-in provider without any of them knowing.

use std::io::{BufRead, BufReader};
use std::net::IpAddr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use serde_json::Value;

use crate::error::{Error, Result};
use crate::logging::{log, Level};
use crate::stream::{given_up, stopped, GLANCE};
use crate::utils::lock;

/// An ordered list of request headers.
///
/// Ordered because the bindings hand these to Python as a `dict`, and a caller
/// reading a captured request should see the headers the provider wrote in the
/// order it wrote them.
pub type Headers = Vec<(String, String)>;

/// Called with the data of each server-sent event, in order. An error ends the
/// request and is what the caller of the request receives.
pub type OnEvent<'a> = &'a mut dyn FnMut(&str) -> Result<()>;

/// Sends a JSON payload and returns the parsed JSON response.
pub trait HttpTransport: Send + Sync {
    /// *timeout_sec* bounds the whole exchange.
    fn post_json(
        &self,
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
    ) -> Result<Value>;

    /// Whether [`HttpTransport::post_events`] works on this transport.
    ///
    /// Asked before the payload is built, because a request for a stream is a
    /// different request. The default is no, so a transport written to capture
    /// requests keeps seeing the ones it was written for.
    fn streams(&self) -> bool {
        false
    }

    /// Send a payload whose answer arrives as server-sent events.
    ///
    /// Returns `None` once the stream has ended, or the body when the service
    /// ignored the request to stream and answered in one piece. *timeout_sec*
    /// bounds the silence between two reads rather than the whole exchange: a
    /// long answer that keeps arriving is working, and one that has gone quiet
    /// is not.
    fn post_events(
        &self,
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
        on_event: OnEvent<'_>,
    ) -> Result<Option<Value>> {
        let _ = (payload, headers, timeout_sec, on_event);
        Err(Error::session(format!(
            "This HTTP transport cannot stream a reply from {url}."
        )))
    }
}

/// How long to wait for a connection, as opposed to an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The default transport: `ureq`, on a thread of its own.
pub struct UreqTransport;

impl HttpTransport for UreqTransport {
    fn post_json(
        &self,
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
    ) -> Result<Value> {
        let exchange = Exchange::for_json(url, payload, headers, timeout_sec)?;
        let body = exchange.follow(Exchange::next, &mut |_| Ok(()))?;
        Ok(body.expect("an answer in one piece has a body"))
    }

    fn streams(&self) -> bool {
        true
    }

    fn post_events(
        &self,
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
        on_event: OnEvent<'_>,
    ) -> Result<Option<Value>> {
        Exchange::for_events(url, payload, headers, timeout_sec)?.follow(Exchange::next, on_event)
    }
}

/// What a request under way has to say.
#[derive(Debug)]
pub enum News {
    /// The data of one server-sent event.
    Event(String),
    /// Nothing more will come. The body, where the answer was in one piece.
    Over(Result<Option<Value>>),
}

/// A request under way on a thread of its own.
///
/// A blocked read cannot be interrupted, and a model may think for minutes
/// before its first word. So whoever may want to stop waiting must not be the one
/// who reads. The connection of a request that nobody waits for any more is
/// closed as soon as something comes through it, or its time is up.
pub struct Exchange(Mutex<Receiver<News>>);

impl Exchange {
    /// Send *payload* for an answer in one piece, all within *timeout_sec*.
    pub fn for_json(
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
    ) -> Result<Self> {
        let request = agent(url).build().post(url);
        let request = request.timeout(Duration::from_secs(timeout_sec));
        Self::start(request, url, payload, headers, |url, response, _| {
            read_json(url, response).map(Some)
        })
    }

    /// Send *payload* for an answer in events, with *timeout_sec* as the longest
    /// silence between two of them.
    pub fn for_events(
        url: &str,
        payload: &Value,
        headers: &Headers,
        timeout_sec: u64,
    ) -> Result<Self> {
        let agent = agent(url)
            .timeout_read(Duration::from_secs(timeout_sec))
            .build();
        Self::start(
            agent.post(url),
            url,
            payload,
            headers,
            |url, response, on_event| {
                // By the header and not by the request: a gateway that does not
                // stream drops the flag and sends the whole reply.
                if response.content_type() != "text/event-stream" {
                    return read_json(url, response).map(Some);
                }
                let stream = BufReader::new(response.into_reader());
                read_events(stream, on_event, |err| network(url, &err)).map(|()| None)
            },
        )
    }

    fn start(
        request: ureq::Request,
        url: &str,
        payload: &Value,
        headers: &Headers,
        read: fn(&str, ureq::Response, OnEvent<'_>) -> Result<Option<Value>>,
    ) -> Result<Self> {
        if let Some(name) = unsendable(headers) {
            return Err(Error::session(format!(
                "Nothing was sent to {url}: the header {name} holds a character that no header \
                 can, such as a line break."
            )));
        }
        let request = headers
            .iter()
            .fold(request, |request, (name, value)| request.set(name, value));
        let (url, payload) = (url.to_string(), payload.clone());
        let (sender, news) = mpsc::channel();
        let work = move || {
            let answer = send(request, &url, &payload).and_then(|response| {
                read(&url, response, &mut |data| {
                    let told = sender.send(News::Event(data.to_string()));
                    told.map_err(|_| given_up())
                })
            });
            let _ = sender.send(News::Over(answer));
        };
        match std::thread::Builder::new().spawn(work) {
            Ok(_) => Ok(Exchange(Mutex::new(news))),
            Err(error) => Err(Error::session(format!(
                "There is no thread left to send a request on: {error}"
            ))),
        }
    }

    /// What comes next, if it does within *patience*.
    pub fn next(&self, patience: Duration) -> Option<News> {
        match lock(&self.0).recv_timeout(patience) {
            Ok(news) => Some(news),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(News::Over(Err(Error::session(
                "The request ended without an answer.",
            )))),
        }
    }

    /// Hand every event to *on_event* until the answer is complete, which is
    /// returned, or no longer wanted. See [`crate::stream::stopped`].
    ///
    /// *next* is [`Exchange::next`] or something around it, for a caller that
    /// holds what others need and has to let go of it while it waits.
    pub fn follow(
        &self,
        next: impl Fn(&Self, Duration) -> Option<News>,
        on_event: OnEvent<'_>,
    ) -> Result<Option<Value>> {
        loop {
            let news = next(self, GLANCE);
            // An answer that is complete has been paid for.
            if let Some(News::Over(answer)) = news {
                return answer;
            }
            if stopped() {
                return Err(given_up());
            }
            if let Some(News::Event(data)) = news {
                on_event(&data)?;
            }
        }
    }
}

/// What every request to *url* starts from.
pub(crate) fn agent(url: &str) -> ureq::AgentBuilder {
    let agent = ureq::AgentBuilder::new().timeout_connect(CONNECT_TIMEOUT);
    match proxy(url, |name| std::env::var(name).ok()) {
        Some(proxy) => agent.proxy(proxy),
        None => agent,
    }
}

/// The proxy the environment names for *url*, in the variables other programs
/// read too, in small letters or capitals. A service on this machine is never
/// asked for through one.
fn proxy(url: &str, variable: impl Fn(&str) -> Option<String>) -> Option<ureq::Proxy> {
    let url = ureq::get(url).request_url().ok()?;
    let host = url.host().trim_matches(['[', ']']).to_lowercase();
    let set = |name: &str| {
        let names = [name.to_string(), name.to_uppercase()];
        names
            .iter()
            .filter_map(|name| variable(name))
            .find(|value| !value.trim().is_empty())
    };
    let direct = set("no_proxy").is_some_and(|hosts| {
        hosts.split(',').any(|domain| {
            let domain = domain.trim().trim_start_matches('.').to_lowercase();
            let within = || {
                host.strip_suffix(&domain)
                    .is_some_and(|sub| sub.ends_with('.'))
            };
            domain == "*" || host == domain || !domain.is_empty() && within()
        })
    });
    let address = host.parse::<IpAddr>();
    if direct || host == "localhost" || address.is_ok_and(|address| address.is_loopback()) {
        return None;
    }
    let name = format!("{}_proxy", url.scheme());
    let proxy = ureq::Proxy::new(set(&name).or_else(|| set("all_proxy"))?);
    if proxy.is_err() {
        // Without what it says, which may hold a password.
        let message = format!(
            "The proxy in {name} or all_proxy is not used: it has to look like \
             http://host:port."
        );
        log(Level::Warning, &message);
    }
    proxy.ok()
}

/// Send *payload*, turning a refusal or a dead connection into its error.
fn send(request: ureq::Request, url: &str, payload: &Value) -> Result<ureq::Response> {
    request.send_json(payload).map_err(|err| match err {
        ureq::Error::Status(status, response) => rejection(status, url, response),
        ureq::Error::Transport(transport) => network(url, &cause(&transport)),
    })
}

/// The name of a header that cannot be sent as it is. Asked before `ureq` finds
/// out, which quotes the value, and the value is as good as always a key.
pub(crate) fn unsendable(headers: &Headers) -> Option<&str> {
    let plain = |value: &str| value.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~'));
    let mut names = headers.iter().filter(|(_, value)| !plain(value));
    names.next().map(|(name, _)| name.as_str())
}

/// Why there was no answer, without the address, which can hold a secret too.
pub(crate) fn cause(error: &ureq::Transport) -> String {
    let mut parts = vec![error.kind().to_string()];
    parts.extend(error.message().map(str::to_string));
    parts.extend(std::error::Error::source(error).map(ToString::to_string));
    parts.join(": ")
}

fn network(url: &str, cause: &dyn std::fmt::Display) -> Error {
    Error::ProviderNetwork {
        url: url.to_string(),
        cause: cause.to_string(),
    }
}

fn read_json(url: &str, response: ureq::Response) -> Result<Value> {
    serde_json::from_reader(response.into_reader()).map_err(|err| {
        if err.is_io() {
            network(url, &err)
        } else {
            Error::provider(format!("Invalid JSON response from {url}: {err}"))
        }
    })
}

/// Split an event stream into the data of each event.
///
/// Only `data` lines are read. Both vendors repeat the event's name inside the
/// data, and a comment — a line opening with a colon — is a keep-alive whose
/// whole job was done by arriving.
pub(crate) fn read_events(
    mut stream: impl BufRead,
    on_event: OnEvent<'_>,
    broken: impl Fn(std::io::Error) -> Error,
) -> Result<()> {
    let mut data = String::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let ended = stream.read_until(b'\n', &mut line).map_err(&broken)? == 0;
        // Bytes until the newline and not `read_line`, so that a character cut
        // in half by a bad proxy costs one character and not the reply.
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            if !data.is_empty() {
                on_event(&std::mem::take(&mut data))?;
            }
            if ended {
                return Ok(());
            }
        } else if let Some(value) = text.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
}

/// Read a non-2xx answer into the error it stands for.
fn rejection(status: u16, url: &str, response: ureq::Response) -> Error {
    // Seconds only. The header may also carry a date, which would take a
    // calendar to read and which no model API sends.
    let retry_after_sec = response
        .header("retry-after")
        .and_then(|value| value.trim().parse().ok());
    Error::ProviderHttp {
        status_code: status,
        url: url.to_string(),
        body: response
            .into_string()
            .unwrap_or_else(|err| format!("Could not read error response body: {err}")),
        retry_after_sec,
    }
}

fn slot() -> &'static RwLock<Arc<dyn HttpTransport>> {
    static SLOT: OnceLock<RwLock<Arc<dyn HttpTransport>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(Arc::new(UreqTransport)))
}

/// Replace the transport every built-in provider uses.
pub fn set_transport(transport: Arc<dyn HttpTransport>) {
    *slot().write().expect("transport lock poisoned") = transport;
}

fn transport() -> Arc<dyn HttpTransport> {
    Arc::clone(&*slot().read().expect("transport lock poisoned"))
}

/// Send a JSON POST through the current transport and return the parsed body.
pub fn post_json(url: &str, payload: &Value, headers: &Headers, timeout_sec: u64) -> Result<Value> {
    transport().post_json(url, payload, headers, timeout_sec)
}

/// Whether the current transport can stream.
pub fn streams() -> bool {
    transport().streams()
}

/// Send a JSON POST through the current transport and hand over each event of
/// the answer. See [`HttpTransport::post_events`].
pub fn post_events(
    url: &str,
    payload: &Value,
    headers: &Headers,
    timeout_sec: u64,
    on_event: OnEvent<'_>,
) -> Result<Option<Value>> {
    transport().post_events(url, payload, headers, timeout_sec, on_event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A key that was read from a file often has the end of its line on it.
    #[test]
    fn a_header_that_cannot_be_sent_is_named_and_its_value_is_not() {
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("x-api-key".to_string(), "s3cret\n".to_string()),
        ];
        let result = UreqTransport.post_json(
            "http://service.invalid",
            &serde_json::json!({}),
            &headers,
            5,
        );
        let error = result.expect_err("nothing was sent").to_string();
        assert!(error.contains("the header x-api-key holds"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
        assert_eq!(unsendable(&headers[..1].to_vec()), None);
    }

    #[test]
    fn a_proxy_is_used_for_everything_that_is_not_kept_from_it() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |name: &str| {
                let mut named = pairs.iter().filter(|(known, _)| *known == name);
                named.next().map(|(_, value)| value.to_string())
            }
        };
        let to = |address: &str| ureq::Proxy::new(address).ok();
        let model = "https://api.model.invalid/v1";
        let both = env(&[
            ("HTTPS_PROXY", "http://one.invalid:1"),
            ("all_proxy", "http://two.invalid:2"),
            ("NO_PROXY", "other.invalid, .in-house.invalid"),
        ]);
        assert_eq!(proxy(model, both), to("http://one.invalid:1"));
        assert_eq!(
            proxy("http://model.invalid", both),
            to("http://two.invalid:2")
        );
        for direct in [
            "https://in-house.invalid/v1",
            "https://api.IN-HOUSE.invalid/v1",
            "http://localhost:11434/v1",
            "http://127.0.0.1:1/v1",
            "http://[::1]:1/v1",
        ] {
            assert_eq!(proxy(direct, both), None, "{direct}");
        }
        // A name that merely ends the same way is another one.
        assert!(proxy("https://not-in-house.invalid", both).is_some());
        assert_eq!(proxy(model, env(&[])), None);
        assert_eq!(proxy(model, env(&[("https_proxy", "")])), None);
        assert_eq!(proxy(model, env(&[("https_proxy", "odd://x")])), None);
        let all = env(&[("https_proxy", "one.invalid"), ("no_proxy", "*")]);
        assert_eq!(proxy(model, all), None);
    }

    #[test]
    fn response_errors_are_distinct_from_network_failures() {
        for (status, body, declared_length) in [
            (200, b"{\"ok\":true}".as_slice(), None),
            (200, b"not json", None),
            (200, b"{\"text\":\"\xff\"}", None),
            (200, b"{", Some(100)),
            (429, b"{\"error\":\"rate limited\"}", None),
            (403, b"blocked", Some(100)),
            (0, b"", None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = BufReader::new(&mut socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                request.read_exact(&mut vec![0; length]).unwrap();
                if status != 0 {
                    let length = declared_length.unwrap_or(body.len());
                    let wait = if status == 429 {
                        "Retry-After: 7\r\n"
                    } else {
                        ""
                    };
                    write!(socket, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n{wait}Content-Length: {length}\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(body).unwrap();
                }
            });
            let result = UreqTransport.post_json(&url, &serde_json::json!({}), &vec![], 5);
            server.join().unwrap();
            match (status, declared_length) {
                (200, None) if body != b"{\"ok\":true}" => {
                    assert!(matches!(result, Err(Error::Provider(_))), "{result:?}");
                    let message = result.unwrap_err().to_string();
                    assert!(message.contains("Invalid JSON response"), "{message}");
                    assert!(message.contains(&url), "{message}");
                }
                (200, None) => assert_eq!(result.unwrap(), serde_json::json!({"ok": true})),
                (200, Some(_)) | (0, _) => {
                    assert!(matches!(result, Err(Error::ProviderNetwork { .. })))
                }
                _ => {
                    let Error::ProviderHttp {
                        status_code,
                        url: actual_url,
                        body: actual_body,
                        retry_after_sec,
                    } = result.unwrap_err()
                    else {
                        panic!("expected HTTP error");
                    };
                    assert_eq!(retry_after_sec, (status == 429).then_some(7));
                    assert_eq!(status_code, status);
                    assert_eq!(actual_url, url);
                    if status == 403 {
                        assert!(
                            actual_body.contains("Could not read error response body"),
                            "{actual_body}"
                        );
                    } else {
                        assert_eq!(actual_body.as_bytes(), body);
                    }
                }
            }
        }
    }

    #[test]
    fn events_are_split_on_blank_lines_and_only_their_data_is_read() {
        let stream = concat!(
            ": keep-alive\n",
            "event: message_start\n",
            "data: {\"a\": 1}\n",
            "\n",
            "data:first\r\n",
            "data: second\r\n",
            "\r\n",
            "id: 7\n",
            "\n",
            "data: [DONE]",
        );
        let mut events = Vec::new();
        read_events(
            stream.as_bytes(),
            &mut |data| {
                events.push(data.to_string());
                Ok(())
            },
            |err| network("https://x", &err),
        )
        .expect("the stream reads");
        // The last event has no blank line after it, which is how a server that
        // simply closes the connection ends one.
        assert_eq!(events, ["{\"a\": 1}", "first\nsecond", "[DONE]"]);
    }

    #[test]
    fn an_answer_that_is_complete_is_taken_even_when_nobody_wants_it_any_more() {
        let exchange = Exchange(Mutex::new(mpsc::channel().1));
        let event = |_: &Exchange, _| Some(News::Event("{}".to_string()));
        let whole = |_: &Exchange, _| Some(News::Over(Ok(Some(serde_json::json!(1)))));
        crate::stream::with_stop(Arc::new(|| true), || {
            let taken = exchange.follow(whole, &mut |_| unreachable!("it has no events"));
            assert_eq!(taken.unwrap(), Some(serde_json::json!(1)));
            let refused = exchange.follow(event, &mut |_| unreachable!("it was given up"));
            assert_eq!(refused.unwrap_err(), given_up());
        });
        // A thread that is gone says so, rather than nothing for ever.
        let gone = exchange
            .follow(Exchange::next, &mut |_| Ok(()))
            .unwrap_err();
        assert!(
            gone.to_string().contains("ended without an answer"),
            "{gone}"
        );
    }

    /// A model that writes on after nobody reads costs whoever runs it.
    #[test]
    fn a_stream_that_nobody_reads_is_hung_up_on() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (hung_up, notice) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            socket.write_all(head.as_bytes()).unwrap();
            while socket.write_all(b"data: {}\n\n").is_ok() {
                std::thread::sleep(Duration::from_millis(2));
            }
            hung_up.send(()).unwrap();
        });
        let read = UreqTransport.post_events(&url, &Value::Null, &vec![], 30, &mut |_| {
            Err(Error::session("That was enough."))
        });
        assert_eq!(read.unwrap_err().to_string(), "That was enough.");
        notice
            .recv_timeout(Duration::from_secs(10))
            .expect("the connection was closed");
    }

    /// Serve one canned answer and return the address it is served from.
    fn serve(answer: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            request.read_exact(&mut vec![0; length]).unwrap();
            socket.write_all(answer.as_bytes()).unwrap();
        });
        (url, server)
    }

    #[test]
    fn a_stream_is_read_as_events_and_a_plain_answer_as_the_body_it_is() {
        let ask = |answer: &str| {
            let (url, server) = serve(answer.to_string());
            let mut events = Vec::new();
            let result = UreqTransport.post_events(
                &url,
                &serde_json::json!({"stream": true}),
                &vec![],
                5,
                &mut |data| {
                    events.push(data.to_string());
                    Ok(())
                },
            );
            server.join().unwrap();
            (result, events)
        };

        let (result, events) = ask(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
             Connection: close\r\n\r\ndata: one\n\ndata: two\n\n",
        );
        assert_eq!(result.unwrap(), None);
        assert_eq!(events, ["one", "two"]);

        let (result, events) = ask("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}");
        assert_eq!(result.unwrap(), Some(serde_json::json!({"ok": true})));
        assert!(events.is_empty());

        let (result, _) = ask(
            "HTTP/1.1 529 Overloaded\r\nRetry-After: 3\r\nContent-Length: 4\r\n\
             Connection: close\r\n\r\nbusy",
        );
        assert!(
            matches!(
                result,
                Err(Error::ProviderHttp {
                    status_code: 529,
                    retry_after_sec: Some(3),
                    ..
                })
            ),
            "{result:?}"
        );
    }
}
