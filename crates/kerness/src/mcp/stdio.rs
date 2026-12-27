//! A server that is a program on this machine.
//!
//! One message to the line, into its standard input and out of its standard
//! output. Three threads move the bytes, so that neither a program that has
//! stopped reading nor one that has stopped writing holds up whoever waits for an
//! answer.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{answer_in, reply_to, Answer, Failure, Wait, LONGEST};
use crate::exec::{ask_to_end, ending, stop_group};
use crate::utils::{lock, visible};

/// What a program is told of the environment here, besides what it is handed.
/// Everything else may be a key, and none of its business.
const KEPT: [&str; 10] = [
    "HOME", "LANG", "LC_ALL", "LOGNAME", "PATH", "SHELL", "TERM", "TMPDIR", "TZ", "USER",
];

/// How much is kept of what it last wrote to its standard error.
const LAST_WORDS: usize = 2_000;

/// How long it is given to end by itself, and then to heed a signal.
const PATIENCE: Duration = Duration::from_secs(1);

/// A server program, for as long as it runs.
pub(super) struct Program {
    /// Lines for it to read. `None` is the end of them.
    lines: Sender<Option<String>>,
    replies: Arc<Replies>,
    last_words: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
    process: Mutex<Process>,
}

enum Process {
    Running(Child),
    Ended(Option<ExitStatus>),
}

/// Who waits for which answer.
struct Replies(Mutex<Waiting>);

enum Waiting {
    For(HashMap<u64, Sender<Answer>>),
    /// There will be none, and why where the program did not simply end.
    Over(Option<&'static str>),
}

impl Program {
    /// Start *words* in *directory* with *env* on top of the little it gets
    /// anyway. An error goes on from the server's name.
    pub fn start(
        words: &[String],
        env: &[(String, String)],
        directory: &Path,
    ) -> Result<Self, String> {
        let (program, args) = words.split_first().ok_or("names no program to start")?;
        let kept = KEPT
            .iter()
            .filter_map(|name| Some((name, std::env::var_os(name)?)));
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(directory)
            .env_clear()
            .envs(kept)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Ctrl-C is for whoever runs the session to deal with.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|err| match err.kind() {
            ErrorKind::NotFound => format!("cannot be started: there is no program {program} here"),
            _ => format!("cannot be started: {program}: {err}"),
        })?;

        let (lines, to_write) = mpsc::channel();
        let replies = Arc::new(Replies(Mutex::new(Waiting::For(HashMap::new()))));
        let last_words = Arc::new(Mutex::new(Vec::new()));
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        std::thread::spawn(move || write(stdin, &to_write));
        let reader = std::thread::spawn({
            let (replies, lines) = (Arc::clone(&replies), lines.clone());
            move || read(stdout, &replies, &lines)
        });
        std::thread::spawn({
            let last_words = Arc::clone(&last_words);
            move || listen(stderr, &last_words)
        });
        Ok(Program {
            lines,
            replies,
            last_words,
            reader,
            process: Mutex::new(Process::Running(child)),
        })
    }

    pub fn ask(&self, id: u64, message: &Value, wait: &Wait<'_>) -> Answer {
        if let Some(answer) = self.replies.expect(id) {
            self.tell(message);
            match wait.for_one(&answer) {
                Ok(Some(answer)) => return answer,
                Ok(None) => {}
                Err(failure) => {
                    self.replies.forget(id);
                    return Err(failure);
                }
            }
        }
        Err(self.end())
    }

    pub fn tell(&self, message: &Value) {
        // Whoever cannot be told will not answer, and that is noticed.
        let _ = self.lines.send(Some(message.to_string()));
    }

    pub fn runs(&self) -> bool {
        matches!(*lock(&self.replies.0), Waiting::For(_))
    }

    /// What became of a program that has nothing more to say.
    fn end(&self) -> Failure {
        let status = self.stop();
        let fault = match *lock(&self.replies.0) {
            Waiting::Over(fault) => fault,
            Waiting::For(_) => None,
        };
        let how = match (fault, status) {
            (Some(fault), _) => fault.to_string(),
            (None, Some(status)) => format!("ended ({})", ending(status)),
            (None, None) => "ended".to_string(),
        };
        let words = String::from_utf8_lossy(&lock(&self.last_words)).into_owned();
        let words: Vec<String> = words.trim().lines().map(visible).collect();
        Failure::Ended {
            how,
            last_words: words.join("\n"),
        }
    }

    /// Let the program end, or make it. Its input is closed first, which is how a
    /// server is told that nobody needs it any more.
    fn stop(&self) -> Option<ExitStatus> {
        let mut process = lock(&self.process);
        let child = match &mut *process {
            Process::Ended(status) => return *status,
            Process::Running(child) => child,
        };
        let _ = self.lines.send(None);
        let mut status = self.gone(child);
        if status.is_none() {
            ask_to_end(child);
            status = self.gone(child);
        }
        if status.is_none() {
            let _ = stop_group(child);
            status = child.wait().ok();
        }
        *process = Process::Ended(status);
        status
    }

    /// How *child* ended, if it does within [`PATIENCE`].
    ///
    /// It is not asked before its output has closed. The answer frees the number
    /// that a signal to it and to whatever it started goes by.
    fn gone(&self, child: &mut Child) -> Option<ExitStatus> {
        let until = Instant::now() + PATIENCE;
        loop {
            if self.reader.is_finished() {
                if let Ok(Some(status)) = child.try_wait() {
                    return Some(status);
                }
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Replies {
    /// Where the answer to *id* will arrive, unless there is none to come.
    fn expect(&self, id: u64) -> Option<Receiver<Answer>> {
        match &mut *lock(&self.0) {
            Waiting::For(waiting) => {
                let (send, receive) = mpsc::channel();
                waiting.insert(id, send);
                Some(receive)
            }
            Waiting::Over(_) => None,
        }
    }

    fn forget(&self, id: u64) {
        if let Waiting::For(waiting) = &mut *lock(&self.0) {
            waiting.remove(&id);
        }
    }

    fn deliver(&self, id: u64, answer: Answer) {
        let waiting = match &mut *lock(&self.0) {
            Waiting::For(waiting) => waiting.remove(&id),
            Waiting::Over(_) => None,
        };
        // An answer that came too late has nobody to go to.
        if let Some(waiting) = waiting {
            let _ = waiting.send(answer);
        }
    }

    /// Nothing more will come. Everybody who waits is let go.
    fn close(&self, fault: Option<&'static str>) {
        *lock(&self.0) = Waiting::Over(fault);
    }
}

/// Hand *lines* to the program until they end or it does.
fn write(mut stdin: ChildStdin, lines: &Receiver<Option<String>>) {
    while let Ok(Some(mut line)) = lines.recv() {
        line.push('\n');
        if stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return;
        }
    }
}

/// Pass on what the program answers, until it has nothing more to say.
fn read(stdout: ChildStdout, replies: &Replies, lines: &Sender<Option<String>>) {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    let fault = loop {
        line.clear();
        let mut limited = (&mut stdout).take(LONGEST);
        match limited.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break None,
            Ok(_) if line.len() as u64 == LONGEST && !line.ends_with(b"\n") => {
                break Some("wrote a line of more than 16 MB");
            }
            Ok(_) => {}
        }
        // Some greet whoever starts them, or log where the answers go.
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let messages = match message {
            Value::Array(messages) => messages,
            message => vec![message],
        };
        for mut message in messages {
            if let Some(reply) = reply_to(&message) {
                let _ = lines.send(Some(reply.to_string()));
            } else if let Some((id, answer)) = answer_in(&mut message) {
                replies.deliver(id, answer);
            }
        }
    };
    replies.close(fault);
}

/// Keep the end of what the program writes to its standard error.
fn listen(mut stderr: ChildStderr, last_words: &Mutex<Vec<u8>>) {
    let mut buffer = [0; 1024];
    while let Ok(read) = stderr.read(&mut buffer) {
        if read == 0 {
            return;
        }
        let mut kept = lock(last_words);
        kept.extend_from_slice(&buffer[..read]);
        let surplus = kept.len().saturating_sub(LAST_WORDS);
        kept.drain(..surplus);
    }
}
