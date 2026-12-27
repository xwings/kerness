//! Tools that come from Model Context Protocol servers.
//!
//! A server is a program on this machine, spoken to through its standard input
//! and output, or a service spoken to over HTTP. What it offers becomes tools of
//! the session under its name and their own: `search` of a server called `docs`
//! is `docs_search`.
//!
//! The protocol comes in two generations. Since 2026-07-28 every request stands
//! for itself, and before that a connection opened with a handshake. A server is
//! asked the new way first, and the old way where it does not know what that was
//! about. Tools are all that is used of either, and a server is told so.
//!
//! What a server says is text that somebody else wrote. It reaches a model as the
//! result of a call and nothing here acts on it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::tooling::{plain_name, Arguments, MAX_TOOL_NAME};
use crate::toolkit::NO_OUTPUT;
use crate::utils::{closest, fingerprint, lock, visible};

mod http;
mod stdio;

use http::{Mirrored, Service};
use stdio::Program;

/// The version that is spoken with every server that knows it.
pub(crate) const VERSION: &str = "2026-07-28";

/// The versions that begin with a handshake, newest first.
pub(crate) const OLDER: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// How long one call may take where [`McpServer::timeout_sec`] does not say.
pub const DEFAULT_TIMEOUT_SEC: u64 = 600;

/// How long a server may take to be ready. One that comes as a package is
/// downloaded when it is first started.
const START: Duration = Duration::from_secs(60);

/// How long the new way of asking is given before the old one is tried as well.
const PROBE: Duration = Duration::from_secs(2);

/// How often somebody who waits looks whether there is still a reason to.
const LOOK: Duration = Duration::from_millis(50);

/// The longest message that is read. A server that goes on past it is not
/// speaking the protocol.
pub(crate) const LONGEST: u64 = 16 << 20;

/// Pages of a list of tools that are read, for a server that never ends one.
const PAGES: usize = 100;

/// Values of structured data that are looked for in the text next to it. Beyond
/// that it is more than an envelope around the text.
const SMALL: usize = 32;

/// Tools beyond which it is worth saying what they cost.
const MANY: usize = 40;

static NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,32}$").expect("static pattern"));

/// `${NAME}`, and `${NAME:-what to take without it}`.
static VARIABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("static pattern")
});

/// Where an [`McpServer`] is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpAddress {
    /// A program and its arguments. It is started in the session's workspace
    /// when a run begins, and stopped with the session.
    Command(Vec<String>),
    /// The URL of a service that speaks the protocol over HTTP.
    Url(String),
}

/// A Model Context Protocol server to take tools from.
///
/// `${NAME}` in its address, its variables and its headers stands for that
/// environment variable, and `${NAME:-text}` for *text* where there is none. A
/// secret has no need to be written down that way, and whoever is asked about
/// the server reads which ones it is handed.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServer {
    /// What its tools are called after: `search` of `docs` is `docs_search`. In a
    /// list of tools the name alone stands for all of them.
    pub name: String,
    pub address: McpAddress,
    /// Environment variables for a program. It gets these and the few that every
    /// program needs. The rest stays here, keys for models among it.
    pub env: Vec<(String, String)>,
    /// Headers for a service, such as `Authorization`.
    pub headers: Vec<(String, String)>,
    /// The tools to take, by the server's own names for them. `None` takes all it
    /// has, and every request to a model describes each of them.
    pub tools: Option<Vec<String>>,
    /// Seconds one call may take. `None` is [`DEFAULT_TIMEOUT_SEC`].
    pub timeout_sec: Option<u64>,
}

/// What is in a header is somebody's password, and this ends up in logs.
impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = |pairs: &[(String, String)]| -> Vec<String> {
            pairs.iter().map(|(name, _)| name.clone()).collect()
        };
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("env", &names(&self.env))
            .field("headers", &names(&self.headers))
            .field("tools", &self.tools)
            .field("timeout_sec", &self.timeout_sec)
            .finish()
    }
}

impl McpServer {
    /// The server called *name* at *address*: the URL of a service, or else the
    /// command line that starts a program. It is split the way a shell would, and
    /// no shell sees it.
    pub fn new(name: impl Into<String>, address: &str) -> Result<Self> {
        let address = address.trim();
        let address = if is_url(address) {
            McpAddress::Url(address.to_string())
        } else {
            let words = shell_words::split(address)
                .map_err(|err| Error::session(format!("Invalid command '{address}': {err}")))?;
            McpAddress::Command(words)
        };
        let server = Self::at(name, address);
        server.check()?;
        Ok(server)
    }

    /// The server called *name* at an *address* that is taken apart already.
    pub fn at(name: impl Into<String>, address: McpAddress) -> Self {
        McpServer {
            name: name.into(),
            address,
            env: Vec::new(),
            headers: Vec::new(),
            tools: None,
            timeout_sec: None,
        }
    }

    /// Whether the parts of it go together.
    pub(crate) fn check(&self) -> Result<()> {
        let name = &self.name;
        let problem = if !NAME_RE.is_match(name) {
            "needs a name of up to 32 letters, digits, '-' and '_', because its tools are \
             called after it"
        } else {
            match &self.address {
                McpAddress::Command(words) if words.is_empty() => "names no program to start",
                McpAddress::Command(_) if !self.headers.is_empty() => {
                    "is a program, and headers are for one with a URL. Hand it what it needs \
                     under env"
                }
                McpAddress::Url(url) if !is_url(url) && !url.starts_with("${") => {
                    "needs a URL that begins with http:// or https://"
                }
                McpAddress::Url(_) if !self.env.is_empty() => {
                    "is a service, and variables are for a program. Hand it what it needs \
                     under headers"
                }
                _ => return Ok(()),
            }
        };
        Err(Error::session(format!(
            "The MCP server '{}' {problem}.",
            visible(name)
        )))
    }

    /// What taking tools from it means, for whoever has to say yes. Variables are
    /// named and not looked up.
    pub fn request(&self) -> String {
        let (verb, address) = match &self.address {
            McpAddress::Command(words) => ("start", shell_words::join(words)),
            McpAddress::Url(url) => ("use", url.clone()),
        };
        let extras: Vec<String> = self
            .env
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .chain(
                self.headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}")),
            )
            .collect();
        let extras = match extras.as_slice() {
            [] => String::new(),
            extras => format!(" (with {})", extras.join(", ")),
        };
        visible(&format!(
            "{verb} the MCP server {}: {address}{extras}",
            self.name
        ))
    }

    /// The same server with every variable replaced by what *lookup* has for it.
    pub(crate) fn filled(&self, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        let mut missing: Vec<String> = Vec::new();
        let mut fill = |text: &str| {
            let value = |found: &Captures<'_>| {
                let fallback = found.get(2).map(|text| text.as_str().to_string());
                let set = lookup(&found[1]);
                set.filter(|value| !value.is_empty() || fallback.is_none())
                    .or(fallback)
                    .unwrap_or_else(|| {
                        let name = format!("${}", &found[1]);
                        if !missing.contains(&name) {
                            missing.push(name);
                        }
                        String::new()
                    })
            };
            VARIABLE_RE.replace_all(text, value).into_owned()
        };
        let mut pairs = |pairs: &[(String, String)]| -> Vec<(String, String)> {
            let filled = pairs
                .iter()
                .map(|(name, value)| (name.clone(), fill(value)));
            filled.collect()
        };
        let (env, headers) = (pairs(&self.env), pairs(&self.headers));
        let address = match &self.address {
            McpAddress::Command(words) => {
                McpAddress::Command(words.iter().map(|word| fill(word)).collect())
            }
            McpAddress::Url(url) => McpAddress::Url(fill(url)),
        };
        if !missing.is_empty() {
            return Err(Error::session(format!(
                "The MCP server '{}' needs {} to be set.",
                self.name,
                missing.join(" and ")
            )));
        }
        let filled = McpServer {
            address,
            env,
            headers,
            ..self.clone()
        };
        filled.check()?;
        Ok(filled)
    }

    /// Whether *tool* is what one of its tools would be called here.
    pub(crate) fn may_have(&self, tool: &str) -> bool {
        let rest = tool.strip_prefix(self.name.as_str());
        rest.is_some_and(|rest| rest.len() > 1 && rest.starts_with(['_', '-']))
    }

    /// What the session calls the tool that the server calls *own*. *taken* holds
    /// the names that are gone.
    pub(crate) fn tool_name(&self, own: &str, taken: &[String]) -> String {
        let plain = plain_name(own);
        // One that carries the server's name already does not need it twice.
        let mut name = if self.may_have(&plain) {
            plain
        } else {
            format!("{}_{plain}", self.name)
        };
        if name.len() > MAX_TOOL_NAME || taken.contains(&name) {
            // The same on every run, because a saved one refers to it.
            let mark = fingerprint(&[own]) & 0xffff_ffff;
            name.truncate(MAX_TOOL_NAME - 9);
            name.push_str(&format!("_{mark:08x}"));
        }
        name
    }
}

fn is_url(text: &str) -> bool {
    ["http://", "https://"]
        .iter()
        .any(|scheme| text.starts_with(scheme))
}

/// Whether whatever is being waited for is still wanted.
pub(crate) type Cancelled<'a> = &'a (dyn Fn() -> bool + Sync);

/// How long something is waited for, and what ends the waiting early.
#[derive(Clone, Copy)]
struct Wait<'a> {
    limit: Duration,
    until: Instant,
    cancelled: Cancelled<'a>,
}

impl<'a> Wait<'a> {
    fn new(limit: Duration, cancelled: Cancelled<'a>) -> Self {
        Wait {
            limit,
            until: Instant::now() + limit,
            cancelled,
        }
    }

    fn at_most(&self, limit: Duration) -> Self {
        if self.left() <= limit {
            return *self;
        }
        Wait::new(limit, self.cancelled)
    }

    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// What arrives at *from*, or `None` once nothing can.
    fn for_one<T>(&self, from: &Receiver<T>) -> std::result::Result<Option<T>, Failure> {
        loop {
            match from.recv_timeout(self.left().min(LOOK)) {
                Ok(arrived) => return Ok(Some(arrived)),
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) if (self.cancelled)() => {
                    return Err(Failure::Cancelled)
                }
                Err(RecvTimeoutError::Timeout) if self.left().is_zero() => {
                    return Err(Failure::TimedOut(self.limit))
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Why there is no result.
#[derive(Debug)]
enum Failure {
    /// The server answered, and this was the answer.
    Refused {
        code: i64,
        message: String,
        data: Value,
    },
    /// Something answered, and not in the protocol.
    Strange(String),
    /// There was no answer. The text goes on from the server's name.
    Broken(String),
    /// Like [`Failure::Broken`], for a program that is gone.
    Ended {
        how: String,
        last_words: String,
    },
    /// The server no longer knows the session this belonged to, and did nothing.
    Forgotten,
    TimedOut(Duration),
    Cancelled,
}

impl Failure {
    /// What *server* did, *and* what follows from that.
    fn of(&self, server: &str, and: &str) -> Error {
        let mut last_words = "";
        let what = match self {
            Failure::Refused { message, .. } => {
                format!("answered: {}", message.trim_end_matches('.'))
            }
            Failure::Strange(what) => format!("answered: {what}"),
            Failure::Broken(why) => why.clone(),
            Failure::Ended {
                how,
                last_words: said,
            } => {
                last_words = said;
                how.clone()
            }
            Failure::Forgotten => "ended the session".to_string(),
            Failure::TimedOut(limit) => {
                format!("did not answer within {} seconds", limit.as_secs())
            }
            Failure::Cancelled => "was not waited for: the run was cancelled".to_string(),
        };
        let gap = if last_words.is_empty() {
            ""
        } else {
            "\nThe last it wrote was:\n"
        };
        Error::session(format!(
            "The MCP server '{server}' {what}.{and}{gap}{last_words}"
        ))
    }
}

type Answer = std::result::Result<Value, Failure>;

/// The answer in *message*, and the request it belongs to. `None` for anything
/// that is not one.
fn answer_in(message: &mut Value) -> Option<(u64, Answer)> {
    let id = message.get("id")?.as_u64()?;
    if let Some(error) = message.get("error") {
        return Some((id, Err(refusal(error))));
    }
    Some((id, Ok(message.get_mut("result")?.take())))
}

fn refusal(error: &Value) -> Failure {
    let message = error.get("message").and_then(Value::as_str);
    Failure::Refused {
        code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: visible(message.unwrap_or("it cannot do that")),
        data: error.get("data").cloned().unwrap_or(Value::Null),
    }
}

/// What to say to a server that asks for something itself. The older ones may:
/// whether anybody is there, and for things nobody here offered.
fn reply_to(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method")?.as_str()?;
    Some(if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": METHOD_NOT_FOUND,
            "message": format!("This client has no {method}."),
        }})
    })
}

/// Who is asking, for a server that has no handshake to remember it by.
fn introduction() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": client_info(),
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn client_info() -> Value {
    json!({"name": "kerness", "version": crate::VERSION})
}

/// One way of getting messages to a server and answers back.
enum Link {
    Program(Program),
    Service(Service),
}

/// A server that has said which version it speaks.
struct Connection {
    link: Link,
    version: &'static str,
}

impl Connection {
    fn open(
        server: &McpServer,
        directory: &Path,
        wait: &Wait<'_>,
    ) -> std::result::Result<Self, Failure> {
        let words = match &server.address {
            McpAddress::Url(url) => {
                let service = Service::new(url, &server.headers);
                return Self::settle(Link::Service(service), true, wait);
            }
            McpAddress::Command(words) => words,
        };
        let start = || {
            let program = Program::start(words, &server.env, directory);
            program.map(Link::Program).map_err(Failure::Broken)
        };
        match Self::settle(start()?, true, wait) {
            // Some of the older ones do not survive a question they do not know.
            Err(Failure::Ended { .. }) => Self::settle(start()?, false, wait),
            settled => settled,
        }
    }

    /// Find out which version is spoken at the other end. *probe* is whether to
    /// ask for the newest first.
    fn settle(link: Link, probe: bool, wait: &Wait<'_>) -> std::result::Result<Self, Failure> {
        let mut connection = Connection {
            link,
            version: VERSION,
        };
        let mut slow = false;
        if probe {
            let about = connection.ask("server/discover", Map::new(), &[], &wait.at_most(PROBE));
            let theirs = match about {
                Ok(about) => about.get("supportedVersions").cloned(),
                Err(Failure::Refused { data, .. }) => data.get("supported").cloned(),
                Err(Failure::Strange(_)) => None,
                Err(Failure::TimedOut(_)) => {
                    slow = true;
                    None
                }
                Err(failure) => return Err(failure),
            };
            let theirs = theirs.unwrap_or_default();
            if lists(&theirs, &[VERSION]) {
                return Ok(connection);
            }
            // One that does not know the question names no versions either.
            if theirs.is_array() && !lists(&theirs, &OLDER) {
                return Err(no_common_version(&theirs));
            }
        }
        connection.version = OLDER[0];
        let mut hello = Map::new();
        hello.insert("protocolVersion".into(), OLDER[0].into());
        hello.insert("capabilities".into(), json!({}));
        hello.insert("clientInfo".into(), client_info());
        match connection.ask("initialize", hello, &[], wait) {
            Ok(about) => {
                let spoken = &about["protocolVersion"];
                let known = OLDER.iter().find(|known| spoken == **known);
                connection.version = known.ok_or_else(|| no_common_version(spoken))?;
                connection.tell(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized",
                }));
                Ok(connection)
            }
            // It only took its time, and knows nothing of a handshake.
            Err(Failure::Refused { .. }) if slow => {
                connection.version = VERSION;
                let about = connection.ask("server/discover", Map::new(), &[], wait)?;
                let theirs = &about["supportedVersions"];
                if lists(theirs, &[VERSION]) {
                    Ok(connection)
                } else {
                    Err(no_common_version(theirs))
                }
            }
            Err(failure) => Err(failure),
        }
    }

    fn is_older(&self) -> bool {
        self.version != VERSION
    }

    fn lives(&self) -> bool {
        match &self.link {
            Link::Program(program) => program.runs(),
            Link::Service(service) => !service.is_forgotten(),
        }
    }

    /// Ask for something and wait for the result.
    fn ask(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        mirrored: &[(String, String)],
        wait: &Wait<'_>,
    ) -> Answer {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if !self.is_older() {
            params.insert("_meta".into(), introduction());
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let answer = match &self.link {
            Link::Program(program) => program.ask(id, &message, wait),
            Link::Service(service) => service.ask(id, &message, self.version, mirrored, wait),
        };
        let given_up = matches!(answer, Err(Failure::TimedOut(_) | Failure::Cancelled));
        // The newer services take a closed connection for it.
        let told = self.is_older() || matches!(self.link, Link::Program(_));
        if given_up && told && method == "tools/call" {
            self.tell(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": "Nobody waits for the answer any more."},
            }));
        }
        let result = answer?;
        let problem = match result.get("resultType").and_then(Value::as_str) {
            None | Some("complete") => return Ok(result),
            Some("input_required") => {
                "it wants something in return that only a person or a model at this end could \
                 give, and nobody here offered that"
                    .to_string()
            }
            Some(other) => format!(
                "a result of a kind that is not known here, {}",
                visible(other)
            ),
        };
        Err(Failure::Refused {
            code: 0,
            message: problem,
            data: Value::Null,
        })
    }

    fn tell(&self, message: &Value) {
        match &self.link {
            Link::Program(program) => program.tell(message),
            Link::Service(service) => service.tell(message, self.version),
        }
    }

    /// Everything the server offers, as it describes it.
    fn offered(&self, wait: &Wait<'_>) -> std::result::Result<Vec<Value>, Failure> {
        let mut offered = Vec::new();
        let mut params = Map::new();
        for _ in 0..PAGES {
            let mut page = match self.ask("tools/list", params.clone(), &[], wait) {
                // What a server says that has other things to offer.
                Err(Failure::Refused { code, .. }) if code == METHOD_NOT_FOUND => break,
                page => page?,
            };
            if let Some(Value::Array(tools)) = page.get_mut("tools").map(Value::take) {
                offered.extend(tools);
            }
            match page.get("nextCursor").filter(|cursor| cursor.is_string()) {
                Some(cursor) => params.insert("cursor".into(), cursor.clone()),
                None => break,
            };
        }
        Ok(offered)
    }
}

/// Whether *theirs* has one of *versions* in it.
fn lists(theirs: &Value, versions: &[&str]) -> bool {
    let mut theirs = theirs.as_array().into_iter().flatten();
    theirs.any(|version| versions.iter().any(|known| version == known))
}

fn no_common_version(theirs: &Value) -> Failure {
    Failure::Broken(format!(
        "speaks version {} of the protocol, and Kerness speaks {VERSION} and those from {} to {}",
        visible(&theirs.to_string()),
        OLDER[OLDER.len() - 1],
        OLDER[0],
    ))
}

/// One tool of a server.
#[derive(Clone, Debug)]
pub(crate) struct Tool {
    /// What the session calls it.
    pub name: String,
    /// What the server calls it.
    own: String,
    pub description: String,
    pub parameters: Value,
    /// Arguments a service wants to find in the headers of the request too.
    mirrored: Vec<Mirrored>,
}

/// A server that is ready to be called.
pub(crate) struct Client {
    /// With every variable filled in.
    server: McpServer,
    directory: PathBuf,
    connection: Mutex<Arc<Connection>>,
    pub tools: Vec<Tool>,
    /// What is worth telling whoever set it up.
    pub remarks: Vec<String>,
}

impl Client {
    /// Start or reach *server*, whose variables are filled in, and ask what it
    /// has to offer. A program works in *directory*.
    pub fn connect(server: McpServer, directory: &Path, cancelled: Cancelled<'_>) -> Result<Self> {
        let wait = Wait::new(START, cancelled);
        let connected = Connection::open(&server, directory, &wait)
            .and_then(|connection| Ok((connection.offered(&wait)?, connection)));
        let (offered, connection) = connected.map_err(|failure| {
            let hint = match (&failure, &server.address) {
                (Failure::TimedOut(_), McpAddress::Command(_)) => {
                    " One that has to be downloaded first may take longer than that: run the \
                     command by hand once."
                }
                (Failure::Strange(_), _) => {
                    " Is that the address it speaks the protocol at? There is often one for \
                     that alone, such as https://host/mcp."
                }
                _ => "",
            };
            failure.of(&server.name, hint)
        })?;
        let mut remarks = Vec::new();
        let service = matches!(connection.link, Link::Service(_));
        let tools = take(&server, offered, service, &mut remarks)?;
        Ok(Client {
            server,
            directory: directory.to_path_buf(),
            connection: Mutex::new(Arc::new(connection)),
            tools,
            remarks,
        })
    }

    pub fn name(&self) -> &str {
        &self.server.name
    }

    /// Call *tool* and return what it says, as text for a model.
    pub fn call(
        &self,
        tool: &Tool,
        arguments: &Arguments,
        cancelled: Cancelled<'_>,
    ) -> Result<String> {
        let limit = self.server.timeout_sec.unwrap_or(DEFAULT_TIMEOUT_SEC);
        let wait = Wait::new(Duration::from_secs(limit), cancelled);
        let mirrored: Vec<(String, String)> = tool
            .mirrored
            .iter()
            .filter_map(|mirrored| mirrored.header(arguments))
            .collect();
        let mut params = Map::new();
        params.insert("name".into(), tool.own.clone().into());
        params.insert("arguments".into(), Value::Object(arguments.clone()));
        let ask = || {
            let connection = self.connection(&wait)?;
            connection.ask("tools/call", params.clone(), &mirrored, &wait)
        };
        let answer = match ask() {
            // Nothing was done, so nothing is done twice.
            Err(Failure::Forgotten) => ask(),
            answer => answer,
        };
        let failure = match answer {
            Ok(result) => return said(&result).map_err(Error::Session),
            Err(failure) => failure,
        };
        Err(failure.of(
            &self.server.name,
            match &failure {
                Failure::Ended { .. } => {
                    " Whether the call had an effect is not known. The next call finds the \
                     server started afresh."
                }
                Failure::Strange(_) | Failure::Broken(_) | Failure::TimedOut(_) => {
                    " Whether the call had an effect is not known."
                }
                _ => "",
            },
        ))
    }

    /// The connection, made anew where the last one has ended.
    fn connection(&self, wait: &Wait<'_>) -> std::result::Result<Arc<Connection>, Failure> {
        let mut held = lock(&self.connection);
        if !held.lives() {
            let wait = wait.at_most(START);
            *held = Arc::new(Connection::open(&self.server, &self.directory, &wait)?);
        }
        Ok(Arc::clone(&held))
    }
}

/// The tools the session takes out of what *server* offers.
fn take(
    server: &McpServer,
    offered: Vec<Value>,
    service: bool,
    remarks: &mut Vec<String>,
) -> Result<Vec<Tool>> {
    let own = |tool: &Value| tool["name"].as_str().unwrap_or_default().to_string();
    let names: Vec<String> = offered.iter().map(own).collect();
    let who = format!("The MCP server '{}'", server.name);
    for wanted in server.tools.iter().flatten() {
        if !names.contains(wanted) {
            let guess = closest(wanted, names.iter().map(String::as_str))
                .map(|near| format!(" Did you mean '{near}'?"))
                .unwrap_or_default();
            return Err(Error::session(format!(
                "{who} has no tool '{wanted}'.{guess} It has: {}.",
                visible(&names.join(", "))
            )));
        }
    }
    let mut tools: Vec<Tool> = Vec::new();
    let mut taken = Vec::new();
    for (own, tool) in names.into_iter().zip(offered) {
        let wanted = server.tools.as_ref();
        if own.is_empty() || wanted.is_some_and(|wanted| !wanted.contains(&own)) {
            continue;
        }
        let schema = &tool["inputSchema"];
        let mirrored = match service.then(|| http::mirrored(schema)).transpose() {
            Ok(mirrored) => mirrored.unwrap_or_default(),
            Err(why) => {
                remarks.push(format!(
                    "{who} describes its tool '{}' in a way that cannot be followed, so it is \
                     left out: {why}.",
                    visible(&own)
                ));
                continue;
            }
        };
        let (parameters, unsaid) = parameters(schema);
        let mut description = ["description", "title"]
            .iter()
            .find_map(|key| tool[key].as_str().filter(|text| !text.trim().is_empty()))
            .map_or_else(|| format!("{own}, of {}.", server.name), str::to_string);
        if let Some(unsaid) = unsaid {
            description.push_str(&format!("\nIts arguments also have to match {unsaid}"));
        }
        let name = server.tool_name(&own, &taken);
        taken.push(name.clone());
        tools.push(Tool {
            name,
            own,
            description,
            parameters,
            mirrored,
        });
    }
    if tools.is_empty() {
        return Err(Error::session(format!("{who} has no tools to offer.")));
    }
    if tools.len() > MANY && server.tools.is_none() {
        remarks.push(format!(
            "{who} brings {} tools, and every request describes each of them to the model. Name \
             those that are needed under its 'tools'.",
            tools.len()
        ));
    }
    Ok(tools)
}

/// *schema* the way providers take one, and what had to be left out of it.
///
/// They want an object that names its properties. Over a choice between shapes at
/// the top they refuse the whole request, and everybody else's tools with it.
fn parameters(schema: &Value) -> (Value, Option<Value>) {
    let mut schema = schema.as_object().cloned().unwrap_or_default();
    schema.insert("type".into(), "object".into());
    // It says nothing to a model, and some of the providers do not know it.
    schema.shift_remove("$schema");
    schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    let mut unsaid = Map::new();
    for key in [
        "allOf", "anyOf", "oneOf", "not", "enum", "if", "then", "else",
    ] {
        if let Some(value) = schema.shift_remove(key) {
            unsaid.insert(key.into(), value);
        }
    }
    let unsaid = (!unsaid.is_empty()).then_some(Value::Object(unsaid));
    (Value::Object(schema), unsaid)
}

/// What the *result* of a call says, for a model to read. An error is one that
/// the tool reported.
fn said(result: &Value) -> std::result::Result<String, String> {
    let blocks = result.get("content").and_then(Value::as_array);
    let mut parts: Vec<String> = blocks.into_iter().flatten().map(in_words).collect();
    if let Some(data) = result.get("structuredContent") {
        // Most repeat it as text, for whoever reads nothing else.
        let repeated = |part: &String| {
            serde_json::from_str::<Value>(part).is_ok_and(|written| written == *data)
                || in_text(data, part, &mut { SMALL })
        };
        if !data.is_null() && !parts.iter().any(repeated) {
            parts.push(data.to_string());
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    let text = parts.join("\n\n");
    let failed = result.get("isError").and_then(Value::as_bool) == Some(true);
    match (failed, text.is_empty()) {
        (true, true) => Err("It failed, and did not say why.".to_string()),
        (true, false) => Err(text),
        (false, true) => Ok(NO_OUTPUT.to_string()),
        (false, false) => Ok(text),
    }
}

/// Whether *text* has every value in it that *data* has. *looks* is how many of
/// them may be looked for, and running out is a no.
fn in_text(data: &Value, text: &str, looks: &mut usize) -> bool {
    match data {
        Value::Array(items) => items.iter().all(|item| in_text(item, text, looks)),
        Value::Object(fields) => fields.values().all(|field| in_text(field, text, looks)),
        Value::Null => true,
        value => {
            let Some(left) = looks.checked_sub(1) else {
                return false;
            };
            *looks = left;
            match value {
                Value::String(words) => text.contains(words.trim()),
                other => text.contains(&other.to_string()),
            }
        }
    }
}

/// One block of a result. What cannot be put into words is named, so that nobody
/// takes a picture for an empty answer.
fn in_words(block: &Value) -> String {
    let text = |key: &str| block.get(key).and_then(Value::as_str).unwrap_or_default();
    match text("type") {
        "text" => text("text").to_string(),
        kind @ ("image" | "audio") => {
            unreadable(kind, block.get("mimeType"), text("data"), "it was returned")
        }
        "resource_link" => {
            let title = [text("title"), text("name")]
                .into_iter()
                .find(|name| !name.is_empty());
            let about = match text("description") {
                "" => String::new(),
                about => format!(" ({about})"),
            };
            format!("{}: {}{about}", title.unwrap_or("resource"), text("uri"))
        }
        "resource" => {
            let held = &block["resource"];
            let uri = held["uri"].as_str().unwrap_or_default();
            match held["text"].as_str() {
                Some(text) => format!("{uri}\n{text}"),
                None => {
                    let data = held["blob"].as_str().unwrap_or_default();
                    unreadable(
                        "file",
                        held.get("mimeType"),
                        data,
                        &format!("it is at {uri}"),
                    )
                }
            }
        }
        _ => block.to_string(),
    }
}

/// Stands for *data*, which is base64 and nothing a model could read as text.
fn unreadable(kind: &str, mime: Option<&Value>, data: &str, place: &str) -> String {
    let mime = mime.and_then(Value::as_str).unwrap_or("unknown type");
    let size = (data.len() / 4 * 3).div_ceil(1000);
    format!("[{kind}, {mime}, {size} kB: {place}, and only text can be shown here]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(address: &str) -> McpServer {
        McpServer::new("docs", address).expect("a server")
    }

    #[test]
    fn an_address_is_a_url_or_a_command_line() {
        assert_eq!(
            server("https://docs.example.com/mcp").address,
            McpAddress::Url("https://docs.example.com/mcp".to_string())
        );
        assert_eq!(
            server("npx -y 'a server' ${HARNESS_DIR}").address,
            McpAddress::Command(
                ["npx", "-y", "a server", "${HARNESS_DIR}"]
                    .map(str::to_string)
                    .to_vec()
            )
        );
    }

    #[test]
    fn what_cannot_be_a_server_is_refused_with_the_reason() {
        for (name, address, expected) in [
            ("my docs", "npx x", "letters, digits, '-' and '_'"),
            ("", "npx x", "letters, digits, '-' and '_'"),
            ("docs", "  ", "names no program"),
            ("docs", "npx 'x", "Invalid command 'npx 'x'"),
        ] {
            let error = McpServer::new(name, address).expect_err(address);
            assert!(error.to_string().contains(expected), "{error}");
        }
        let mixed = McpServer {
            headers: vec![("Authorization".into(), "x".into())],
            ..server("npx x")
        };
        let error = mixed.check().expect_err("a program reads no headers");
        assert!(error.to_string().contains("under env"), "{error}");
        let mixed = McpServer {
            env: vec![("TOKEN".into(), "x".into())],
            ..server("https://x")
        };
        let error = mixed.check().expect_err("a service has no environment");
        assert!(error.to_string().contains("under headers"), "{error}");
    }

    #[test]
    fn variables_are_filled_in_wherever_they_stand() {
        let lookup = |name: &str| match name {
            "TOKEN" => Some("s3cret".to_string()),
            "DIR" => Some("/a b".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let program = McpServer {
            env: vec![("KEY".into(), "${TOKEN}".into())],
            ..server("run ${DIR}/x ${PORT:-3000} ${EMPTY:-none} $TOKEN ${1}")
        };
        let filled = program.filled(&lookup).expect("nothing is missing");
        assert_eq!(
            filled.address,
            McpAddress::Command(
                ["run", "/a b/x", "3000", "none", "$TOKEN", "${1}"]
                    .map(str::to_string)
                    .to_vec()
            ),
            "a value is one word however it is written"
        );
        assert_eq!(filled.env, [("KEY".to_string(), "s3cret".to_string())]);

        let service = McpServer {
            headers: vec![("Authorization".into(), "Bearer ${NONE}".into())],
            ..server("https://x/${ALSO_NONE}")
        };
        let error = service.filled(&lookup).expect_err("both are missing");
        assert!(
            error.to_string().contains("needs $NONE and $ALSO_NONE"),
            "{error}"
        );
    }

    #[test]
    fn a_request_names_a_secret_and_does_not_look_it_up() {
        let program = McpServer {
            env: vec![("KEY".into(), "${TOKEN}".into())],
            ..server("npx -y 'a server'")
        };
        assert_eq!(
            program.request(),
            "start the MCP server docs: npx -y 'a server' (with KEY=${TOKEN})"
        );
        let service = McpServer {
            headers: vec![("Authorization".into(), "Bearer ${TOKEN}".into())],
            ..server("https://x")
        };
        assert_eq!(
            service.request(),
            "use the MCP server docs: https://x (with Authorization: Bearer ${TOKEN})"
        );
        let sly = McpServer::at("docs", McpAddress::Command(vec!["a\u{1b}[2K\rb".into()]));
        assert!(sly.request().contains("\\u{1b}[2K\\r"), "{}", sly.request());
    }

    #[test]
    fn a_header_does_not_show_up_in_a_log() {
        let service = McpServer {
            headers: vec![("Authorization".into(), "Bearer s3cret".into())],
            ..server("https://x")
        };
        let shown = format!("{service:?}");
        assert!(shown.contains("Authorization"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    #[test]
    fn a_tool_gets_a_name_that_every_provider_takes() {
        let docs = server("x");
        let name = |own: &str, taken: &[&str]| {
            let taken: Vec<String> = taken.iter().map(|name| name.to_string()).collect();
            docs.tool_name(own, &taken)
        };
        assert_eq!(name("search", &[]), "docs_search");
        assert_eq!(name("docs_search", &[]), "docs_search", "not twice");
        assert_eq!(name("docs-search", &[]), "docs-search");
        assert_eq!(name("docsearch", &[]), "docs_docsearch");
        assert_eq!(name("page.get/é", &[]), "docs_page_get__");
        let long = "x".repeat(80);
        let cut = name(&long, &[]);
        assert_eq!(cut.len(), 64);
        assert_eq!(cut, name(&long, &[]), "it is the same every time");
        let second = name("page_get", &["docs_page_get"]);
        assert!(second.starts_with("docs_page_get_"), "{second}");
        for name in [&cut, &second] {
            assert!(docs.may_have(name));
        }
        assert!(!docs.may_have("docs_") && !docs.may_have("docsearch"));
    }

    fn taken(offered: Value) -> Tool {
        let offered = offered.as_array().expect("a list").clone();
        let tools = take(&server("x"), offered, false, &mut Vec::new());
        tools.expect("one tool").remove(0)
    }

    #[test]
    fn a_schema_is_made_one_that_every_provider_takes() {
        let bare = json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "object"});
        let tool = taken(json!([{"name": "bare", "inputSchema": bare}]));
        assert_eq!(
            tool.parameters,
            json!({"type": "object", "properties": {}}),
            "properties are named even where there are none"
        );
        assert_eq!(tool.description, "bare, of docs.");

        let tool = taken(json!([{
            "name": "either",
            "description": "Looks it up.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}, "url": {"type": "string"}},
                "oneOf": [{"required": ["id"]}, {"required": ["url"]}],
            },
        }]));
        assert_eq!(tool.parameters.get("oneOf"), None);
        assert_eq!(
            tool.description,
            "Looks it up.\nIts arguments also have to match \
             {\"oneOf\":[{\"required\":[\"id\"]},{\"required\":[\"url\"]}]}"
        );
    }

    #[test]
    fn a_result_reaches_the_model_as_text_and_leaves_nothing_unsaid() {
        let read = |result: Value| said(&result);
        assert_eq!(
            read(json!({"content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"},
            ]})),
            Ok("one\n\ntwo".to_string())
        );
        let data = json!({"found": 3});
        assert_eq!(
            read(
                json!({"content": [{"type": "text", "text": "{ \"found\": 3 }"}],
                        "structuredContent": data})
            ),
            Ok("{ \"found\": 3 }".to_string()),
            "what is there twice is read once"
        );
        assert_eq!(
            read(json!({"content": [{"type": "text", "text": "Found some."}],
                        "structuredContent": data})),
            Ok("Found some.\n\n{\"found\":3}".to_string()),
            "what only the data says is not lost"
        );
        let file = "one\n\"two\"\n";
        assert_eq!(
            read(json!({"content": [{"type": "text", "text": file}],
                        "structuredContent": {"content": file, "lines": null}})),
            Ok(file.to_string()),
            "nor is an envelope around it of any use"
        );
        let many = json!(vec!["a"; SMALL + 1]);
        assert_eq!(
            read(json!({"content": [{"type": "text", "text": "a"}], "structuredContent": many})),
            Ok(format!("a\n\n{many}")),
            "it is not searched for for ever"
        );
        let words = read(json!({"content": [
            {"type": "image", "mimeType": "image/png", "data": "A".repeat(40_000)},
            {"type": "resource_link", "uri": "file:///a", "name": "a", "description": "An a"},
            {"type": "resource", "resource": {"uri": "file:///b", "text": "bee"}},
            {"type": "resource", "resource": {"uri": "file:///c", "blob": "AAAA"}},
            {"type": "hologram", "x": 1},
        ]}))
        .expect("it is a result");
        for expected in [
            "[image, image/png, 30 kB: it was returned",
            "a: file:///a (An a)",
            "file:///b\nbee",
            "[file, unknown type, 1 kB: it is at file:///c",
            "{\"type\":\"hologram\",\"x\":1}",
        ] {
            assert!(words.contains(expected), "{expected} is not in {words}");
        }
        assert_eq!(read(json!({})), Ok("(no output)".to_string()));
        assert_eq!(
            read(json!({"isError": true, "content": [{"type": "text", "text": "No."}]})),
            Err("No.".to_string())
        );
        assert!(read(json!({"isError": true})).is_err());
    }
}
