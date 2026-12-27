//! A Model Context Protocol server to test against, of several temperaments.
//!
//! It is the test binary itself, started once more with a word that says how to
//! behave. What libtest prints before it runs anything arrives in front of the
//! first answer, as the greeting of many a real server does.
//!
//! A binary that uses it has a test called `a_server` that calls
//! [`serve_when_asked`].

use std::io::Write as _;
use std::time::Duration;

use serde_json::{json, Value};

use super::TempDir;
use kerness::{McpAddress, McpServer};

pub const MANNER: &str = "KERNESS_TEST_SERVER";
pub const LOG: &str = "KERNESS_TEST_SERVER_LOG";

pub const MODERN: &str = "2026-07-28";

/// The tools of the servers here, on two pages.
fn tools(page: Option<&str>) -> Value {
    let any = json!({"type": "object"});
    let one = |name: &str| json!({"name": name, "description": "", "inputSchema": any});
    match page {
        None => json!({"nextCursor": "2", "tools": [
            {
                "name": "echo",
                "description": "Says it back.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            },
            one("vars"),
            one("fail"),
        ]}),
        Some(_) => json!({"tools": [
            one("refuse"), one("wants"), one("crash"), one("hang"), one("pid"),
        ]}),
    }
}

/// Be a server, and never return, where this process was started as one.
pub fn serve_when_asked() {
    let Ok(manner) = std::env::var(MANNER) else {
        return;
    };
    serve(&manner);
    // libtest would go on to say how it went.
    std::process::exit(0);
}

fn serve(manner: &str) {
    let say = |message: Value| {
        let mut out = std::io::stdout();
        writeln!(out, "{message}").and_then(|()| out.flush())
    };
    let write_down = |line: &str| {
        let mut log = std::fs::OpenOptions::new();
        let log = log.create(true).append(true);
        let mut log = log
            .open(std::env::var(LOG).expect("a place for it"))
            .unwrap();
        writeln!(log, "{line}").unwrap();
    };
    write_down(&json!({"pid": std::process::id()}).to_string());
    println!("\nThis is a server, and it greets you.");
    if manner == "late" {
        std::thread::sleep(Duration::from_millis(2_500));
    }
    if matches!(manner, "broken" | "wordy") {
        if manner == "wordy" {
            eprintln!("{}", "x".repeat(100_000));
        }
        eprintln!("\x1b[31mout of cheese\x1b[0m");
        std::process::exit(7);
    }
    if manner == "boundless" {
        let line = vec![b'x'; 17 << 20];
        let _ = std::io::stdout().write_all(&line);
        std::process::exit(0);
    }
    let modern = matches!(manner, "modern" | "late" | "stubborn");
    let mut greeted = false;
    for line in std::io::stdin().lines() {
        let line = line.expect("it is text");
        write_down(&line);
        let request: Value = serde_json::from_str(&line).expect("it is JSON");
        let (id, method) = (&request["id"], request["method"].as_str());
        let Some(method) = method.filter(|_| !id.is_null()) else {
            continue;
        };
        let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        let refused = |code: i64, message: &str, data: Value| {
            json!({"jsonrpc": "2.0", "id": id,
                   "error": {"code": code, "message": message, "data": data}})
        };
        let answer = match method {
            "server/discover" if modern => result(json!({
                "resultType": "complete", "supportedVersions": [MODERN],
                "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private",
            })),
            "server/discover" if manner == "foreign" => {
                refused(-32022, "Which?", json!({"supported": ["2031-01-01"]}))
            }
            "initialize" if modern => {
                refused(-32022, "No handshakes.", json!({"supported": [MODERN]}))
            }
            "initialize" => {
                greeted = true;
                result(json!({
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "older", "version": "1"},
                }))
            }
            _ if !modern && !greeted => match manner {
                "silent" => continue,
                "fragile" => std::process::exit(3),
                // Whatever it says there, it need not be what the newest say.
                _ => refused(-32602, "Not before the handshake.", json!("handshake")),
            },
            "tools/list" if manner == "empty" => refused(-32601, "No tools.", Value::Null),
            "tools/list" => result(tools(request["params"]["cursor"].as_str())),
            "tools/call" => {
                if !modern {
                    // The older ones may ask back.
                    say(json!({"jsonrpc": "2.0", "id": "p", "method": "ping"})).unwrap();
                    say(json!({"jsonrpc": "2.0", "id": "s", "method": "sampling/createMessage"}))
                        .unwrap();
                }
                say(json!({"jsonrpc": "2.0", "method": "notifications/message"})).unwrap();
                let text = |text: &str| json!({"content": [{"type": "text", "text": text}]});
                match request["params"]["name"].as_str().unwrap() {
                    "echo" => result(text(
                        request["params"]["arguments"]["text"].as_str().unwrap(),
                    )),
                    "vars" => {
                        let vars: Vec<String> = std::env::vars()
                            .map(|(name, value)| format!("{name}={value}"))
                            .collect();
                        result(text(&vars.join("\n")))
                    }
                    "fail" => {
                        let mut failed = text("The disk is full.");
                        failed["isError"] = json!(true);
                        result(failed)
                    }
                    "refuse" => refused(-32602, "Not with these arguments.", Value::Null),
                    "wants" => result(json!({
                        "resultType": "input_required",
                        "inputRequests": {"who": {"method": "elicitation/create"}},
                    })),
                    "crash" => {
                        eprintln!("\x1b[31mout of cheese\x1b[0m");
                        std::process::exit(7);
                    }
                    "pid" => result(text(&std::process::id().to_string())),
                    _ => continue,
                }
            }
            _ => refused(-32601, "Unknown.", Value::Null),
        };
        if say(answer).is_err() {
            break;
        }
    }
    write_down("\"end\"");
    if manner == "stubborn" {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// A server on this machine that behaves in one of the manners above.
pub fn server(temp: &TempDir, name: &str, manner: &str) -> McpServer {
    let program = std::env::current_exe().expect("this binary");
    let words = [
        &*program.to_string_lossy(),
        "--exact",
        "a_server",
        "--nocapture",
    ];
    let address = McpAddress::Command(words.map(str::to_string).to_vec());
    McpServer {
        env: vec![
            (MANNER.to_string(), manner.to_string()),
            (LOG.to_string(), temp.str_join(&format!("{name}.log"))),
        ],
        ..McpServer::at(name, address)
    }
}

/// The same as a command line, for whoever cannot hand it variables.
pub fn command_line(temp: &TempDir, name: &str, manner: &str) -> String {
    let server = server(temp, name, manner);
    let McpAddress::Command(words) = &server.address else {
        unreachable!("it is a program");
    };
    let set = |(name, value): &(String, String)| format!("{name}={value}");
    let vars: Vec<String> = server.env.iter().map(set).collect();
    format!("env {} {}", vars.join(" "), words.join(" "))
}

/// What the server *name* read, and `"end"` when nothing more came.
pub fn heard(temp: &TempDir, name: &str) -> Vec<Value> {
    let log = temp.read(&format!("{name}.log"));
    log.lines()
        .map(|line| serde_json::from_str(line).expect("it is JSON"))
        .collect()
}

pub fn methods(heard: &[Value]) -> Vec<&str> {
    heard
        .iter()
        .filter_map(|one| one["method"].as_str())
        .collect()
}
