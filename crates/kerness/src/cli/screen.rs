//! What a run looks like while it is going on.
//!
//! The answer belongs on standard output. Everything else goes to standard
//! error, so that a harness can stand in a pipeline and still be watched.
//!
//! On a terminal the words of the agent at work appear as they are written, and
//! the last line says what is being waited for. Agents that work at the same
//! time would write over each other, so their replies are shown whole once they
//! are in. Away from a terminal nothing is previewed: a log gets every reply
//! once.
//!
//! What agents write reaches a terminal without its control characters. They
//! are the one part of a text that acts instead of being read.

use std::collections::HashSet;
use std::io::{IsTerminal as _, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::console::{self, Terminal};
use crate::access::{AccessRequest, ApprovePrompt};
use crate::channel::Channel;
use crate::error::Result;
use crate::harness::ResultField;
use crate::logging::{Level, Logger};
use crate::outcome;
use crate::session::{EventSink, RunControl, RunDelta, RunDeltaSink, RunEvent, RunEventKind};
use crate::stream::Delta;
use crate::tooling::ToolCall;
use crate::utils::{lock, visible};

/// How often the last line moves, and Ctrl-C is looked for.
const TICK: Duration = Duration::from_millis(100);

/// How long an agent may be silent in the middle of a line before the screen
/// says that it is still there.
const SILENCE: Duration = Duration::from_millis(800);

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) const BOLD: &str = "1";
pub(super) const DIM: &str = "2";
pub(super) const RED: &str = "31";
pub(super) const GREEN: &str = "32";
pub(super) const YELLOW: &str = "33";

/// One colour to a speaker, so that a page can be read by glancing at it.
const SPEAKERS: [&str; 5] = ["1;36", "1;35", "1;33", "1;32", "1;34"];

/// How much of a run is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Show {
    Everything,
    /// Nothing but what went wrong.
    Errors,
    /// What happens, as it happens, on standard output: one JSON object to the
    /// line, for a program to read.
    Events,
}

/// The view of a run, on the terminal or in a log.
pub(super) struct Screen {
    state: Arc<Mutex<State>>,
    over: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
    /// Who heard the framework's diagnostics before, to give them back.
    logger: Arc<dyn Logger>,
}

impl Screen {
    /// *fields* is the result the harness declares, whose block is not shown as
    /// part of what an agent says.
    pub fn new(show: Show, fields: &[ResultField]) -> Self {
        let state = Arc::new(Mutex::new(State::new(show, fields, Pen::standard())));
        let over = Arc::new(AtomicBool::new(false));
        let ticker = {
            let (state, over) = (Arc::clone(&state), Arc::clone(&over));
            std::thread::spawn(move || {
                while !over.load(Ordering::Acquire) {
                    std::thread::sleep(TICK);
                    let mut state = lock(&state);
                    state.heed_interruption();
                    state.animate();
                }
            })
        };
        let logger = crate::logging::logger();
        crate::logging::set_logger(Arc::new(Diagnostics(Arc::clone(&state))));
        Screen {
            state,
            over,
            ticker: Some(ticker),
            logger,
        }
    }

    /// Say who takes part, and what stops them when Ctrl-C is pressed.
    pub fn introduce(&self, cast: Vec<(String, String)>, control: RunControl) {
        let mut state = lock(&self.state);
        state.cast = cast;
        state.control = Some(control);
    }

    /// Get ready for another stretch of the run.
    pub fn begin(&self) {
        console::forget_interruption();
        lock(&self.state).stopping = false;
    }

    pub fn event_sink(&self) -> Arc<dyn EventSink> {
        let state = Arc::clone(&self.state);
        Arc::new(move |event: &RunEvent| {
            lock(&state).event(event);
            Ok(())
        })
    }

    pub fn delta_sink(&self) -> RunDeltaSink {
        let state = Arc::clone(&self.state);
        Arc::new(move |delta| lock(&state).delta(delta))
    }

    pub fn channel(&self) -> Arc<dyn Channel> {
        Arc::new(Notices(Arc::clone(&self.state)))
    }

    /// Asks whoever sits at *terminal* about commands nobody has allowed.
    pub fn approver(&self, terminal: Arc<Terminal>) -> Arc<dyn ApprovePrompt> {
        Arc::new(Approver {
            state: Arc::clone(&self.state),
            terminal,
            always: Mutex::default(),
        })
    }

    /// Print *lines* about the run itself, a line apart from what came before.
    pub fn report(&self, style: &str, lines: &str) {
        lock(&self.state).report(style, lines);
    }

    /// Like [`Screen::report`], for what has to be seen however little is
    /// shown.
    pub fn complain(&self, message: &str) {
        lock(&self.state).complain(message);
    }

    /// Take away what is not there to stay, for something else to be printed.
    pub fn settle(&self) {
        let mut state = lock(&self.state);
        state.end_reply();
        state.pen.erase();
        state.pen.flush();
    }

    /// Whether what the agents said has been seen by whoever reads standard
    /// output, because both streams end up in one place.
    pub fn said(&self) -> bool {
        lock(&self.state).said && console::one_place()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Release);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        self.settle();
        crate::logging::set_logger(Arc::clone(&self.logger));
    }
}

/// The framework's own notices, which no agent wrote.
struct Notices(Arc<Mutex<State>>);

impl Channel for Notices {
    /// Replies are shown from the events, which say which turn they are from.
    fn send(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    fn send_system(&self, message: &str) -> Result<()> {
        // Every command is shown as the call it is.
        if !message.starts_with("[Command:") {
            lock(&self.0).notice(message);
        }
        Ok(())
    }

    fn type_name(&self) -> String {
        "Screen".to_string()
    }
}

struct Diagnostics(Arc<Mutex<State>>);

impl Logger for Diagnostics {
    fn log(&self, level: Level, message: &str) {
        let mut state = lock(&self.0);
        match level {
            Level::Debug => {}
            Level::Warning => state.warn(message),
            Level::Error => state.complain(message),
        }
    }
}

struct Approver {
    state: Arc<Mutex<State>>,
    terminal: Arc<Terminal>,
    /// The commands each agent may run without being asked about again.
    always: Mutex<HashSet<(String, String)>>,
}

impl ApprovePrompt for Approver {
    fn approve(&self, request: &AccessRequest) -> bool {
        let known = (request.actor.clone(), request.target.clone());
        if lock(&self.always).contains(&known) {
            return true;
        }
        let question = {
            let mut state = lock(&self.state);
            state.make_way(&request.actor);
            state.asking = true;
            let bold = |text: &str| state.pen.painted(BOLD, text);
            // A model wrote the command, and a person decides by what is on the
            // screen.
            format!(
                "  {} wants to run {}\n  Allow it? [y]es, [n]o, [a]lways this one: ",
                visible(&request.actor),
                bold(&visible(&request.target)),
            )
        };
        let mut allowed = false;
        for _ in 0..3 {
            let Some(answer) = self.terminal.ask(&question) else {
                self.terminal.show("\n");
                break;
            };
            match answer.trim().to_lowercase().as_str() {
                "y" | "yes" => allowed = true,
                "a" | "always" => {
                    lock(&self.always).insert(known.clone());
                    allowed = true;
                }
                "n" | "no" => {}
                _ => continue,
            }
            break;
        }
        let mut state = lock(&self.state);
        state.asking = false;
        // Before the next step looks whether it is still wanted.
        state.heed_interruption();
        allowed
    }
}

/// What was printed last, which decides whether a blank line has to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    Nothing,
    Notice,
    Header,
    Words,
    Tool,
}

/// One turn that has not been committed.
struct Turn {
    id: u64,
    actor: String,
    filter: ResultFilter,
    /// Whether the reply being written has been shown as it was written.
    shown: bool,
    /// What the agent is waiting for, in words.
    busy: Option<String>,
}

struct State {
    show: Show,
    pen: Pen,
    fields: Arc<[ResultField]>,
    /// Everybody who takes part, and the model each one runs on.
    cast: Vec<(String, String)>,
    introduced: HashSet<String>,
    control: Option<RunControl>,
    /// The turns under way, in the order they began.
    open: Vec<Turn>,
    /// Whose turn the last header announced.
    speaker: Option<u64>,
    /// Whether a reply is being shown and has not ended.
    begun: bool,
    last: Last,
    running: bool,
    asking: bool,
    stopping: bool,
    said: bool,
    since: Instant,
    frame: usize,
}

impl State {
    fn new(show: Show, fields: &[ResultField], pen: Pen) -> Self {
        State {
            show,
            pen,
            fields: fields.into(),
            cast: Vec::new(),
            introduced: HashSet::new(),
            control: None,
            open: Vec::new(),
            speaker: None,
            begun: false,
            last: Last::Nothing,
            running: false,
            asking: false,
            stopping: false,
            said: false,
            since: Instant::now(),
            frame: 0,
        }
    }

    fn event(&mut self, event: &RunEvent) {
        self.since = Instant::now();
        match self.show {
            Show::Everything => {}
            Show::Errors => return,
            Show::Events => return self.record("event", json!(event)),
        }
        let id = event.turn_id;
        match &event.event {
            RunEventKind::Started => {
                self.open.clear();
                self.running = true;
            }
            RunEventKind::ProviderStarted { actor, .. } => {
                let turn = self.turn(id, actor);
                turn.shown = false;
                turn.busy = Some("is thinking".to_string());
            }
            RunEventKind::ProviderFinished { actor, .. } => {
                let turn = self.turn(id, actor);
                let rest = turn.filter.finish();
                if turn.shown {
                    self.words(id, actor, &rest);
                }
                self.end_reply();
                self.turn(id, actor).busy = None;
            }
            RunEventKind::ToolStarted { identity, call } => {
                let label = label(call);
                self.tool_line(id, identity.actor(), "→", DIM, &label);
                self.turn(id, identity.actor()).busy = Some(format!("runs {label}"));
            }
            RunEventKind::ToolFinished { identity, result } => {
                if result.is_error {
                    let why = result.content.trim().lines().next().unwrap_or_default();
                    // Some say who they are themselves.
                    let named = format!("{}: ", result.name);
                    let why = why.strip_prefix(&named).unwrap_or(why);
                    let line = format!("{named}{}", visible(why));
                    self.tool_line(id, identity.actor(), "✗", RED, &line);
                }
                self.turn(id, identity.actor()).busy = None;
            }
            RunEventKind::ApprovalRequested { .. } => {}
            RunEventKind::TurnCommitted { actor, text } => self.commit(id, actor, text),
            RunEventKind::Terminal { .. } => {
                self.end_reply();
                self.open.clear();
                self.running = false;
            }
        }
        self.pen.flush();
    }

    fn delta(&mut self, delta: &RunDelta) {
        self.since = Instant::now();
        match self.show {
            Show::Everything => {}
            Show::Errors => return,
            Show::Events => return self.record("delta", json!(delta)),
        }
        self.turn(delta.turn_id, &delta.actor);
        if !self.pen.live || self.open.len() > 1 {
            return;
        }
        match &delta.delta {
            Delta::Text(text) => {
                let turn = self.turn(delta.turn_id, &delta.actor);
                turn.shown = true;
                let text = turn.filter.push(text);
                self.words(delta.turn_id, &delta.actor, &text);
            }
            Delta::Reasoning(_) => {}
            Delta::Discard => {
                let turn = self.turn(delta.turn_id, &delta.actor);
                turn.shown = false;
                turn.filter.finish();
                if self.begun {
                    self.end_reply();
                    self.notice("That reply broke off.");
                    // What follows it is another one.
                    self.speaker = None;
                }
            }
        }
        self.pen.flush();
    }

    /// The turn *id*, which is new when nobody has heard of it.
    fn turn(&mut self, id: u64, actor: &str) -> &mut Turn {
        let at = self.open.iter().position(|turn| turn.id == id);
        let at = at.unwrap_or_else(|| {
            self.open.push(Turn {
                id,
                actor: actor.to_string(),
                filter: ResultFilter::new(&self.fields),
                shown: false,
                busy: None,
            });
            self.open.len() - 1
        });
        &mut self.open[at]
    }

    /// Show the reply of a finished turn, unless it was seen being written.
    fn commit(&mut self, id: u64, actor: &str, text: &str) {
        self.end_reply();
        let shown = self.open.iter().any(|turn| turn.id == id && turn.shown);
        self.open.retain(|turn| turn.id != id);
        if !shown {
            let rest = outcome::take(text, &self.fields).map(|(_, rest)| rest);
            self.words(id, actor, rest.as_deref().unwrap_or(text));
            self.end_reply();
        }
        // The next thing somebody says is another reply, whoever says it.
        self.speaker = None;
        self.said = true;
    }

    /// Show the next piece of what *actor* says.
    fn words(&mut self, id: u64, actor: &str, text: &str) {
        let text = printable(text);
        let mut text = text.as_str();
        if !self.begun {
            text = text.trim_start();
            if text.is_empty() {
                return;
            }
            self.header(id, actor);
            if self.last == Last::Tool {
                self.pen.put("\n");
            }
            self.begun = true;
        }
        self.pen.write(text);
        self.last = Last::Words;
    }

    fn end_reply(&mut self) {
        if std::mem::take(&mut self.begun) {
            self.pen.end_line();
        }
    }

    /// Say whose turn it is, once.
    fn header(&mut self, id: u64, actor: &str) {
        if self.speaker == Some(id) {
            return;
        }
        self.speaker = Some(id);
        self.pen.end_line();
        if self.last != Last::Nothing {
            self.pen.put("\n");
        }
        let place = self.cast.iter().position(|(name, _)| name == actor);
        let colour = SPEAKERS[place.unwrap_or_default() % SPEAKERS.len()];
        self.pen.paint(colour, &format!("● {}", visible(actor)));
        if let Some(place) = place.filter(|_| self.introduced.insert(actor.to_string())) {
            let model = visible(&self.cast[place].1);
            self.pen.paint(DIM, &format!(" · {model}"));
        }
        self.pen.put("\n");
        self.last = Last::Header;
    }

    /// Get everything that moves out of the way of a question about *actor*.
    fn make_way(&mut self, actor: &str) {
        self.end_reply();
        if let (true, [turn]) = (self.show == Show::Everything, self.open.as_slice()) {
            self.header(turn.id, actor);
        }
        self.pen.end_line();
        self.pen.erase();
        self.pen.flush();
        self.last = Last::Tool;
    }

    /// One line about a tool. Only an agent that has the screen to itself gets
    /// a header for it: with several at work the line says whose it is.
    fn tool_line(&mut self, id: u64, actor: &str, mark: &str, style: &str, line: &str) {
        self.end_reply();
        self.turn(id, actor);
        let mut start = "  ".to_string();
        if self.pen.live && self.open.len() == 1 {
            self.header(id, actor);
        } else {
            self.pen.end_line();
            if self.last == Last::Words {
                self.pen.put("\n");
            }
            start.push_str(&format!("{} ", visible(actor)));
        }
        let line = format!("{start}{mark} {line}");
        let width = if self.pen.live {
            (self.pen.width)().saturating_sub(1)
        } else {
            200
        };
        self.pen.paint(style, &clip(&line, width));
        self.pen.put("\n");
        self.last = Last::Tool;
    }

    fn notice(&mut self, message: &str) {
        if self.show == Show::Events {
            return self.record("notice", json!(message));
        }
        self.aside(DIM, message);
    }

    fn warn(&mut self, message: &str) {
        if self.show == Show::Events {
            return self.record("warning", json!(message));
        }
        self.aside(YELLOW, &format!("! {message}"));
    }

    fn aside(&mut self, style: &str, message: &str) {
        if self.show != Show::Everything {
            return;
        }
        let gap = !matches!(self.last, Last::Nothing | Last::Notice);
        self.paragraph(style, message, gap);
        self.last = Last::Notice;
    }

    fn report(&mut self, style: &str, message: &str) {
        if self.show == Show::Everything {
            self.paragraph(style, message, self.last != Last::Nothing);
            self.last = Last::Notice;
        }
    }

    fn complain(&mut self, message: &str) {
        self.paragraph(RED, &format!("✗ {message}"), self.last != Last::Nothing);
        self.last = Last::Notice;
    }

    fn paragraph(&mut self, style: &str, message: &str, gap: bool) {
        self.pen.end_line();
        if gap {
            self.pen.put("\n");
        }
        for line in printable(message).trim_end().lines() {
            self.pen.paint(style, line);
            self.pen.put("\n");
        }
        self.pen.flush();
    }

    /// One line of the machine-readable account.
    fn record(&mut self, kind: &str, value: Value) {
        let mut line = Map::new();
        line.insert(kind.to_string(), value);
        let written = writeln!(std::io::stdout(), "{}", Value::Object(line));
        // Nobody reads on, so nobody should have to pay for the rest.
        if let (Err(_), Some(control)) = (written, &self.control) {
            control.cancel();
        }
    }

    /// Pass Ctrl-C on to the run, once.
    fn heed_interruption(&mut self) {
        if self.stopping || !console::interrupted() {
            return;
        }
        if let Some(control) = &self.control {
            control.cancel();
            self.stopping = true;
            if self.running {
                self.notice("Stopping. Press Ctrl-C again to quit at once.");
            }
        }
    }

    /// Say what is being waited for, on a line that the next one takes back.
    fn animate(&mut self) {
        if !self.pen.live || self.asking || self.show != Show::Everything {
            return;
        }
        if !self.running {
            self.pen.erase();
            return self.pen.flush();
        }
        self.frame = (self.frame + 1) % FRAMES.len();
        let frame = FRAMES[self.frame];
        let waited = self.since.elapsed();
        if self.begun || self.pen.column > 0 {
            if waited > SILENCE {
                self.pen.mark(frame);
            }
        } else {
            let mut status = format!("{frame} {}", self.doing());
            if waited.as_secs() >= 2 {
                status.push_str(&format!(" · {}", duration(waited)));
            }
            self.pen.status(&status);
        }
        self.pen.flush();
    }

    fn doing(&self) -> String {
        let busy = self.open.iter().filter_map(|turn| {
            let busy = turn.busy.as_deref()?;
            Some((visible(&turn.actor), busy))
        });
        match busy.collect::<Vec<_>>().as_slice() {
            [] => "Working".to_string(),
            [(actor, busy)] => format!("{actor} {busy}"),
            [before @ .., (last, _)] => {
                let before: Vec<&str> = before.iter().map(|(actor, _)| actor.as_str()).collect();
                format!("{} and {last} are at work", before.join(", "))
            }
        }
    }
}

/// Keeps the block an agent reports its result in off the screen: its fields
/// are shown by themselves at the end.
///
/// A block is known for what it is only once it is complete, so a line that may
/// begin one is held until then, and shown late when it was something else.
struct ResultFilter {
    fields: Arc<[ResultField]>,
    held: String,
    line: Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    /// So far it may still become the first one of a block.
    Open,
    Words,
    /// It belongs to what may be one.
    Block,
}

impl ResultFilter {
    fn new(fields: &Arc<[ResultField]>) -> Self {
        ResultFilter {
            fields: Arc::clone(fields),
            held: String::new(),
            line: Line::Open,
        }
    }

    /// Feed the next piece of text; what comes back is safe to show.
    fn push(&mut self, text: &str) -> String {
        if self.fields.is_empty() {
            return text.to_string();
        }
        let mut shown = String::new();
        for c in text.chars() {
            let ends = c == '\n';
            if self.line == Line::Words {
                shown.push(c);
                if ends {
                    self.line = Line::Open;
                }
                continue;
            }
            self.held.push(c);
            if self.line == Line::Open {
                let line = self.held.trim().to_ascii_lowercase();
                let fence = line == "```json" || line == "```";
                let still = !ends && (line.is_empty() || "```json".starts_with(&line));
                if line.starts_with('{') || (ends && fence) {
                    self.line = Line::Block;
                } else if !still {
                    shown.push_str(&std::mem::take(&mut self.held));
                    self.line = if ends { Line::Open } else { Line::Words };
                    continue;
                }
            }
            if self.line == Line::Block && ends && !self.incomplete() {
                shown.push_str(&self.finish());
            }
        }
        shown
    }

    /// Whether what is held is the beginning of a block that has yet to end.
    fn incomplete(&self) -> bool {
        let held = self.held.trim_start();
        let (fenced, body) = match held.strip_prefix("```") {
            Some(rest) => (true, rest.split_once('\n').map_or("", |(_, body)| body)),
            None => (false, held),
        };
        let mut objects =
            serde_json::Deserializer::from_str(body).into_iter::<Map<String, Value>>();
        match objects.next() {
            // Only the fence is missing.
            Some(Ok(_)) => fenced && body[objects.byte_offset()..].trim().is_empty(),
            Some(Err(error)) => error.is_eof(),
            None => true,
        }
    }

    /// What was held, or what is left of it without the result.
    fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        let block = std::mem::replace(&mut self.line, Line::Open) == Line::Block;
        let taken = block.then(|| outcome::take(&held, &self.fields)).flatten();
        taken.map_or(held, |(_, rest)| rest)
    }
}

/// What the last line of the terminal holds that is not there to stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawn {
    Nothing,
    /// A line of its own.
    Status,
    /// One character behind the text.
    Mark,
}

/// Writes to the terminal, and knows where the cursor is.
struct Pen {
    out: Box<dyn Write + Send>,
    /// Whether what was written can be taken back, and is worth previewing.
    live: bool,
    colour: bool,
    width: fn() -> usize,
    /// Sent in one piece: a terminal shows half of what arrives in two.
    pending: String,
    column: usize,
    /// Line breaks that are written once something follows them.
    owed: usize,
    drawn: Drawn,
}

impl Pen {
    fn standard() -> Self {
        let set = |name: &str| std::env::var_os(name).unwrap_or_default();
        let live = std::io::stderr().is_terminal() && set("TERM") != "dumb";
        Pen {
            out: Box::new(std::io::stderr()),
            live,
            colour: live && set("NO_COLOR").is_empty(),
            width: console::width,
            pending: String::new(),
            column: 0,
            owed: 0,
            drawn: Drawn::Nothing,
        }
    }

    /// Continue the text, keeping the line breaks at its end back until there is
    /// something to put behind them.
    fn write(&mut self, text: &str) {
        let body = text.trim_end_matches('\n');
        if !body.is_empty() {
            let breaks = "\n".repeat(std::mem::take(&mut self.owed));
            self.put(&breaks);
            self.put(body);
        }
        self.owed += text.len() - body.len();
    }

    /// Go to the beginning of a line, unless that is where the cursor is.
    fn end_line(&mut self) {
        self.owed = 0;
        if self.column > 0 {
            self.put("\n");
        }
    }

    fn put(&mut self, text: &str) {
        self.erase();
        self.pending.push_str(text);
        for c in text.chars() {
            self.column = match c {
                '\n' => 0,
                '\t' => (self.column / 8 + 1) * 8,
                c => self.column + columns(c),
            };
        }
    }

    fn paint(&mut self, style: &str, text: &str) {
        self.erase();
        let column = self.column;
        let painted = self.painted(style, text);
        self.pending.push_str(&painted);
        self.column = column + text.chars().map(columns).sum::<usize>();
    }

    fn painted(&self, style: &str, text: &str) -> String {
        if self.colour && !text.is_empty() {
            format!("\x1b[{style}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn status(&mut self, text: &str) {
        let text = clip(text, (self.width)().saturating_sub(1));
        self.erase();
        let painted = self.painted(DIM, &text);
        self.pending.push_str(&painted);
        self.drawn = Drawn::Status;
    }

    /// Show *mark* where the text goes on, without moving on.
    fn mark(&mut self, mark: &str) {
        self.erase();
        let width = (self.width)().max(1);
        if self.column % width + 2 < width {
            let painted = self.painted(DIM, &format!(" {mark}"));
            self.pending.push_str(&painted);
            self.pending.push_str("\x1b[2D");
            self.drawn = Drawn::Mark;
        }
    }

    fn erase(&mut self) {
        match std::mem::replace(&mut self.drawn, Drawn::Nothing) {
            Drawn::Nothing => {}
            Drawn::Status => self.pending.push_str("\r\x1b[K"),
            Drawn::Mark => self.pending.push_str("\x1b[K"),
        }
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            // With standard error gone there is nobody left to tell.
            let _ = self.out.write_all(self.pending.as_bytes());
            let _ = self.out.flush();
            self.pending.clear();
        }
    }
}

/// *text* without anything that acts on a terminal.
pub(super) fn printable(text: &str) -> String {
    let kept = |c: &char| matches!(c, '\n' | '\t') || !c.is_control();
    text.chars().filter(kept).collect()
}

/// The start of *text*, in no more than *width* columns.
fn clip(text: &str, width: usize) -> String {
    if text.chars().map(columns).sum::<usize>() <= width {
        return text.to_string();
    }
    let mut left = width.saturating_sub(1);
    let fits = |c: &char| {
        let fits = columns(*c) <= left;
        left = left.saturating_sub(columns(*c));
        fits
    };
    let mut kept: String = text.chars().take_while(fits).collect();
    kept.push('…');
    kept
}

/// How many columns a character takes: near enough to know where a line ends.
fn columns(c: char) -> usize {
    match c {
        '\u{300}'..='\u{36f}' | '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}' => 0,
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{1f300}'..='\u{1faff}' => 2,
        _ => 1,
    }
}

/// The arguments that say what a call is about, most telling first.
const TELLING: [&str; 7] = [
    "command", "path", "pattern", "query", "url", "name", "skill",
];

/// A call on one line: the tool, and what it is used on.
pub(super) fn label(call: &ToolCall) -> String {
    let text = |name: &&str| call.arguments.get(*name).and_then(Value::as_str);
    let only = || match call.arguments.values().collect::<Vec<_>>().as_slice() {
        [Value::String(text)] => Some(text.as_str()),
        _ => None,
    };
    let about = match TELLING.iter().find_map(text).or_else(only) {
        Some(about) => about.to_string(),
        None if call.arguments.is_empty() => String::new(),
        None => json!(call.arguments).to_string(),
    };
    visible(format!("{} {about}", call.name).trim_end())
}

/// *spent* the way a person says it: `8 s`, `2 min 5 s`.
pub(super) fn duration(spent: Duration) -> String {
    let seconds = spent.as_secs();
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds} s"),
        (0, minutes, seconds) => format!("{minutes} min {seconds} s"),
        (hours, minutes, _) => format!("{hours} h {minutes} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{RunReason, ToolIdentity};
    use crate::toolkit::ToolResult;

    /// What a terminal of its own would have received.
    #[derive(Clone, Default)]
    struct Paper(Arc<Mutex<Vec<u8>>>);

    impl Write for Paper {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Watch {
        state: State,
        paper: Paper,
        sequence: u64,
    }

    impl Watch {
        fn new(live: bool, fields: &[&str]) -> Self {
            let fields: Vec<ResultField> = fields
                .iter()
                .map(|name| ResultField {
                    name: name.to_string(),
                    ..ResultField::default()
                })
                .collect();
            let paper = Paper::default();
            let pen = Pen {
                out: Box::new(paper.clone()),
                live,
                colour: false,
                width: || 40,
                pending: String::new(),
                column: 0,
                owed: 0,
                drawn: Drawn::Nothing,
            };
            let mut state = State::new(Show::Everything, &fields, pen);
            state.cast = vec![("Ann".into(), "m-1".into()), ("Bo".into(), "m-2".into())];
            Watch {
                state,
                paper,
                sequence: 0,
            }
        }

        fn event(&mut self, turn_id: u64, event: RunEventKind) {
            self.sequence += 1;
            self.state.event(&RunEvent {
                sequence: self.sequence,
                run_id: "run".into(),
                turn_id,
                event,
            });
        }

        fn asks(&mut self, turn: u64, actor: &str) {
            let (actor, purpose) = (actor.to_string(), String::new());
            self.event(turn, RunEventKind::ProviderStarted { actor, purpose });
        }

        fn answered(&mut self, turn: u64, actor: &str) {
            let (actor, purpose) = (actor.to_string(), String::new());
            self.event(turn, RunEventKind::ProviderFinished { actor, purpose });
        }

        fn hears(&mut self, turn_id: u64, actor: &str, delta: Delta) {
            self.state.delta(&RunDelta {
                turn_id,
                actor: actor.to_string(),
                purpose: String::new(),
                delta,
            });
        }

        fn writes(&mut self, turn: u64, actor: &str, pieces: &[&str]) {
            self.asks(turn, actor);
            for piece in pieces {
                self.hears(turn, actor, Delta::Text(piece.to_string()));
            }
            self.answered(turn, actor);
        }

        fn calls(&mut self, turn: u64, actor: &str, path: &str, failure: Option<&str>) {
            let identity: ToolIdentity = serde_json::from_value(json!({
                "actor": actor, "run_id": "run", "turn_id": turn, "call_id": "c",
            }))
            .expect("an identity");
            let mut call = ToolCall::new("read_file", Map::new());
            call.arguments.insert("path".into(), json!(path));
            let started = RunEventKind::ToolStarted {
                identity: identity.clone(),
                call,
            };
            self.event(turn, started);
            let result = ToolResult {
                name: "read_file".into(),
                content: failure.unwrap_or("text").into(),
                is_error: failure.is_some(),
            };
            self.event(turn, RunEventKind::ToolFinished { identity, result });
        }

        fn commits(&mut self, turn: u64, actor: &str, text: &str) {
            let (actor, text) = (actor.to_string(), text.to_string());
            self.event(turn, RunEventKind::TurnCommitted { actor, text });
        }

        fn seen(&self) -> String {
            String::from_utf8(lock(&self.paper.0).clone()).expect("it is text")
        }
    }

    #[test]
    fn one_agent_at_work_is_read_as_it_writes() {
        let mut watch = Watch::new(true, &[]);
        watch.event(0, RunEventKind::Started);
        watch.writes(1, "Ann", &["\n\nLet me ", "look.\n\n"]);
        watch.calls(1, "Ann", "a.rs", None);
        watch.calls(1, "Ann", "b.rs", Some("read_file: no such file\nat all"));
        watch.writes(1, "Ann", &["It is ", "fine.\n", "\nReally."]);
        watch.commits(1, "Ann", "It is fine.\n\nReally.");
        watch.writes(2, "Bo", &["Agreed."]);
        watch.commits(2, "Bo", "Agreed.");
        assert_eq!(
            watch.seen(),
            "● Ann · m-1\nLet me look.\n  → read_file a.rs\n  → read_file b.rs\n  \
             ✗ read_file: no such file\n\nIt is fine.\n\nReally.\n\n● Bo · m-2\nAgreed.\n"
        );
    }

    #[test]
    fn agents_at_work_together_are_shown_one_after_the_other() {
        let mut watch = Watch::new(true, &[]);
        watch.asks(1, "Ann");
        watch.asks(2, "Bo");
        assert_eq!(watch.state.doing(), "Ann and Bo are at work");
        watch.hears(2, "Bo", Delta::Text("Bo's ".into()));
        watch.hears(1, "Ann", Delta::Text("Ann's ".into()));
        watch.answered(1, "Ann");
        assert_eq!(watch.state.doing(), "Bo is thinking");
        watch.calls(2, "Bo", "b.rs", None);
        watch.commits(1, "Ann", "Ann's view.");
        watch.commits(2, "Bo", "Bo's view.");
        assert_eq!(
            watch.seen(),
            "  Bo → read_file b.rs\n\n● Ann · m-1\nAnn's view.\n\n● Bo · m-2\nBo's view.\n"
        );
    }

    #[test]
    fn a_log_gets_every_reply_once_and_whole() {
        let mut watch = Watch::new(false, &[]);
        watch.writes(1, "Ann", &["Let me look."]);
        watch.calls(1, "Ann", "a.rs", None);
        watch.writes(1, "Ann", &["Fine", "."]);
        watch.commits(1, "Ann", "Fine.");
        watch.state.animate();
        assert_eq!(
            watch.seen(),
            "  Ann → read_file a.rs\n\n● Ann · m-1\nFine.\n"
        );
    }

    #[test]
    fn a_reply_that_broke_off_is_marked_before_the_next_attempt() {
        let mut watch = Watch::new(true, &[]);
        watch.asks(1, "Ann");
        watch.hears(1, "Ann", Delta::Text("Half an ans".into()));
        watch.hears(1, "Ann", Delta::Discard);
        watch.hears(1, "Ann", Delta::Text("An answer.".into()));
        watch.answered(1, "Ann");
        watch.commits(1, "Ann", "An answer.");
        assert_eq!(
            watch.seen(),
            "● Ann · m-1\nHalf an ans\n\nThat reply broke off.\n\n● Ann\nAn answer.\n"
        );
    }

    #[test]
    fn what_an_agent_writes_cannot_act_on_the_terminal() {
        let mut watch = Watch::new(true, &[]);
        watch.writes(1, "Ann", &["a\x1b[2J\x1b]0;x\x07b\r\n\tc\u{9b}31m"]);
        watch.calls(1, "Ann", "\x1b[1A\nx", Some("\x1b[1Agone"));
        watch.commits(1, "Ann", "");
        watch.state.notice("Phase \x1b[1A");
        watch.state.warn("late\x1b[1A");
        watch.state.complain("bad\x1b[1A");
        let seen = watch.seen();
        assert!(!seen.contains(['\x1b', '\x07', '\r', '\u{9b}']), "{seen:?}");
        assert!(seen.contains("a[2J]0;xb\n\tc31m"), "{seen:?}");
    }

    #[test]
    fn the_result_block_is_not_part_of_what_is_said() {
        let block = "```json\n{\n  \"verdict\": \"go\"\n}\n```";
        for (pieces, expected) in [
            (vec!["It holds.\n\n", block], "It holds.\n"),
            (vec!["It holds.\n\n{\"verdict\": \"go\"}"], "It holds.\n"),
            // Something that looks like it and is not.
            (
                vec!["Say:\n```json\n{\"other\": 1}\n```\nso."],
                "Say:\n```json\n{\"other\": 1}\n```\nso.\n",
            ),
            (vec!["```\nlet x;\n```\nok"], "```\nlet x;\n```\nok\n"),
            (vec!["```rust\n{}\n```"], "```rust\n{}\n```\n"),
            // Cut off in the middle, there is no result to take out.
            (
                vec!["```json\n{\"verdict\": \"g"],
                "```json\n{\"verdict\": \"g\n",
            ),
        ] {
            let whole = pieces.concat();
            let single: Vec<String> = whole.chars().map(String::from).collect();
            let single: Vec<&str> = single.iter().map(String::as_str).collect();
            for pieces in [&pieces, &single] {
                let mut watch = Watch::new(true, &["verdict"]);
                watch.writes(1, "Ann", pieces);
                watch.commits(1, "Ann", &whole);
                assert_eq!(watch.seen(), format!("● Ann · m-1\n{expected}"));
            }
            let mut log = Watch::new(false, &["verdict"]);
            log.commits(1, "Ann", &whole);
            assert_eq!(log.seen(), format!("● Ann · m-1\n{expected}"));
        }
        // A turn that was only there to report it has nothing to show.
        let mut watch = Watch::new(true, &["verdict"]);
        watch.writes(1, "Ann", &[block]);
        watch.commits(1, "Ann", block);
        assert_eq!(watch.seen(), "");
    }

    #[test]
    fn text_is_let_go_of_as_soon_as_it_cannot_be_the_result() {
        let mut watch = Watch::new(true, &["verdict"]);
        watch.asks(1, "Ann");
        watch.hears(1, "Ann", Delta::Text("One".into()));
        assert!(watch.seen().ends_with("One"));
        watch.hears(1, "Ann", Delta::Text("\n```ru".into()));
        assert!(watch.seen().ends_with("One\n```ru"));
        watch.hears(1, "Ann", Delta::Text("st\n{\n```\n{\"other\": [\n".into()));
        assert!(watch.seen().ends_with("{\n```"), "{:?}", watch.seen());
        watch.hears(1, "Ann", Delta::Text("]}\nso".into()));
        assert!(watch.seen().ends_with("{\"other\": [\n]}\nso"));
    }

    #[test]
    fn the_last_line_says_what_is_waited_for_and_leaves_nothing_behind() {
        let mut watch = Watch::new(true, &[]);
        watch.event(0, RunEventKind::Started);
        watch.asks(1, "Ann");
        watch.state.animate();
        assert_eq!(watch.seen(), "⠙ Ann is thinking");
        watch.state.since -= Duration::from_secs(65);
        watch.state.animate();
        assert!(watch
            .seen()
            .ends_with("\r\x1b[K⠹ Ann is thinking · 1 min 5 s"));
        watch.hears(1, "Ann", Delta::Text("Well".into()));
        assert!(watch.seen().ends_with("\r\x1b[K● Ann · m-1\nWell"));
        // Not in the middle of a line that is still moving.
        watch.state.animate();
        assert!(watch.seen().ends_with("Well"));
        watch.state.since -= Duration::from_secs(1);
        watch.state.animate();
        assert!(watch.seen().ends_with("Well ⠼\x1b[2D"));
        watch.hears(1, "Ann", Delta::Text(", yes.".into()));
        assert!(watch.seen().ends_with("\x1b[K, yes."));
        watch.answered(1, "Ann");
        watch.commits(1, "Ann", "Well, yes.");
        let reason = RunReason::Completed;
        watch.event(1, RunEventKind::Terminal { reason });
        let seen = watch.seen();
        watch.state.animate();
        assert_eq!(watch.seen(), seen, "nothing is waited for any more");
    }

    #[test]
    fn a_line_that_has_to_fit_is_cut_and_says_so() {
        assert_eq!(clip("abcdef", 6), "abcdef");
        assert_eq!(clip("abcdefg", 6), "abcde…");
        assert_eq!(clip("日本語", 6), "日本語");
        assert_eq!(clip("日本語x", 6), "日本…");
        assert_eq!(clip("abc", 0), "…");
        let mut watch = Watch::new(true, &[]);
        watch.calls(1, "Ann", &"long/".repeat(20), None);
        let widest = watch.seen().lines().map(|line| line.chars().count()).max();
        assert_eq!(widest, Some(39));
    }

    #[test]
    fn a_call_is_named_by_what_it_is_about() {
        let call = |arguments: Value| {
            let arguments = arguments.as_object().cloned().unwrap_or_default();
            label(&ToolCall::new("t", arguments))
        };
        assert_eq!(call(json!({"content": "x", "path": "a.md"})), "t a.md");
        assert_eq!(call(json!({"command": "a\nb"})), "t a\\nb");
        assert_eq!(call(json!({"text": "a b"})), "t a b");
        assert_eq!(call(json!({"n": 1})), "t {\"n\":1}");
        assert_eq!(call(json!({})), "t");
    }
}
