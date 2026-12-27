//! The terminal as a device: whether somebody sits at one, asking them, and
//! being interrupted by them.

use std::fs::File;
use std::io::{IsTerminal, Write as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// How often Ctrl-C was pressed since somebody last looked into it.
static PRESSED: AtomicUsize = AtomicUsize::new(0);

/// Whether the person at the terminal wants this to stop.
pub(super) fn interrupted() -> bool {
    PRESSED.load(Ordering::SeqCst) > 0
}

/// Take an interruption as dealt with.
pub(super) fn forget_interruption() {
    PRESSED.store(0, Ordering::SeqCst);
}

/// How long to wait between two looks at whether an answer is still wanted.
const LOOK: Duration = Duration::from_millis(100);

/// Lines that follow each other faster than this were not typed.
const PASTE: Duration = Duration::from_millis(30);

/// The terminal somebody sits at.
///
/// Not standard input: a task can be piped in, and the answer to a question is
/// not part of it.
pub(super) struct Terminal {
    device: File,
}

impl Terminal {
    /// `None` where nobody can be asked. Progress has to be on that terminal as
    /// well, because a question makes no sense to a reader who cannot see what
    /// led to it.
    pub fn open() -> Option<Self> {
        if !std::io::stderr().is_terminal() {
            return None;
        }
        let device = sys::terminal()?;
        Some(Terminal { device })
    }

    pub fn show(&self, text: &str) {
        let mut device = &self.device;
        // Whoever cannot be shown a question will not answer it either.
        let _ = device.write_all(text.as_bytes());
        let _ = device.flush();
    }

    /// Show *question* and read one line.
    ///
    /// `None` at the end of input, and when it was interrupted.
    pub fn ask(&self, question: &str) -> Option<String> {
        // What was typed before the question was on the screen is no answer.
        sys::forget_input(&self.device);
        self.show(question);
        let mut answer = Vec::new();
        self.line(&mut answer)?;
        Some(text(&answer))
    }

    /// Read a message: a line, or all of several that were pasted.
    ///
    /// `None` as in [`Terminal::ask`]. What was typed ahead is part of it.
    pub fn listen(&self, sign: &str) -> Option<String> {
        self.show(sign);
        let mut message = Vec::new();
        self.line(&mut message)?;
        if sys::more(&self.device, PASTE) {
            while sys::more(&self.device, PASTE) {
                self.line(&mut message)?;
            }
            // The last line of a paste arrives with the Enter that sends it.
            self.line(&mut message)?;
        }
        Some(text(&message))
    }

    /// Add the next line to *read*, or what there is before the end of input.
    fn line(&self, read: &mut Vec<u8>) -> Option<()> {
        let before = read.len();
        while read.len() == before || !read.ends_with(b"\n") {
            if interrupted() {
                return None;
            }
            if sys::readable(&self.device, LOOK) && !sys::read_some(&self.device, read) {
                break;
            }
        }
        (read.len() > before).then_some(())
    }
}

fn text(read: &[u8]) -> String {
    String::from_utf8_lossy(read).trim_end().to_string()
}

/// Takes Ctrl-C while it lives. Once asks for a stop, twice ends the process.
pub(super) struct Interrupts {
    #[cfg(unix)]
    before: libc::sigaction,
}

/// Where standard input comes from, when it is not from a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Input {
    /// A terminal, which has somebody at it, or `/dev/null`.
    Nothing,
    /// A pipe or a file, which somebody put there to be read.
    Piped,
    /// A socket. No shell pipes through one. It is what a program hands to
    /// whatever it starts, often with nothing to say and without ever closing
    /// its end.
    Inherited,
}

pub(super) use sys::{input, one_place, width};

#[cfg(unix)]
mod sys {
    use super::*;
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    extern "C" fn pressed(_: libc::c_int) {
        // An atomic and _exit are all that is safe in here.
        if PRESSED.fetch_add(1, Ordering::SeqCst) > 0 {
            // SAFETY: _exit may be called from a signal handler.
            unsafe { libc::_exit(super::super::INTERRUPTED) }
        }
    }

    impl Interrupts {
        pub fn take() -> Self {
            forget_interruption();
            // SAFETY: both structures live through the call, an all-zero
            // sigaction is a valid one, and the handler does nothing that a
            // signal handler may not do.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut before: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = pressed as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(libc::SIGINT, &action, &mut before);
                Interrupts { before }
            }
        }
    }

    impl Drop for Interrupts {
        fn drop(&mut self) {
            // SAFETY: *before* is what sigaction itself filled in.
            unsafe {
                libc::sigaction(libc::SIGINT, &self.before, std::ptr::null_mut());
            }
        }
    }

    pub fn terminal() -> Option<File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).open("/dev/tty").ok()
    }

    pub fn forget_input(device: &File) {
        // SAFETY: the descriptor is open for as long as *device* is borrowed.
        unsafe {
            libc::tcflush(device.as_raw_fd(), libc::TCIFLUSH);
        }
    }

    pub fn readable(device: &File, wait: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: device.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live pollfd, and a count that says one.
        unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int) > 0 }
    }

    /// Whether another line is there already.
    pub fn more(device: &File, wait: Duration) -> bool {
        readable(device, wait)
    }

    /// Add what is there to *line*. False at the end of input.
    pub fn read_some(mut device: &File, line: &mut Vec<u8>) -> bool {
        let mut buffer = [0; 4096];
        match device.read(&mut buffer) {
            Ok(0) => false,
            Ok(read) => {
                line.extend_from_slice(&buffer[..read]);
                true
            }
            Err(error) => error.kind() == std::io::ErrorKind::Interrupted,
        }
    }

    pub fn input() -> Input {
        match about(0).map(|about| about.st_mode & libc::S_IFMT) {
            Some(libc::S_IFIFO | libc::S_IFREG) => Input::Piped,
            Some(libc::S_IFSOCK) => Input::Inherited,
            _ => Input::Nothing,
        }
    }

    /// Whether standard output and standard error end up in the same place.
    pub fn one_place() -> bool {
        let place = |about: libc::stat| (about.st_dev, about.st_ino);
        let (out, err) = (about(1).map(place), about(2).map(place));
        out.is_some() && out == err
    }

    fn about(descriptor: libc::c_int) -> Option<libc::stat> {
        // SAFETY: fstat fills in the structure it is given, which is only read
        // when it says it did.
        unsafe {
            let mut about: libc::stat = std::mem::zeroed();
            (libc::fstat(descriptor, &mut about) == 0).then_some(about)
        }
    }

    /// Columns of the terminal progress is shown on.
    pub fn width() -> usize {
        // SAFETY: TIOCGWINSZ fills in the winsize it is given.
        let columns = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            match libc::ioctl(2, libc::TIOCGWINSZ, &mut size) {
                0 => size.ws_col,
                _ => 0,
            }
        };
        if columns == 0 {
            80
        } else {
            usize::from(columns)
        }
    }
}

/// Elsewhere the console is standard input, a line at a time, and Ctrl-C does
/// what it does to any process.
#[cfg(not(unix))]
mod sys {
    use super::*;
    use std::io::BufRead as _;

    impl Interrupts {
        pub fn take() -> Self {
            Interrupts {}
        }
    }

    pub fn terminal() -> Option<File> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).open("CONOUT$").ok()
    }

    pub fn forget_input(_: &File) {}

    pub fn readable(_: &File, _: Duration) -> bool {
        true
    }

    pub fn more(_: &File, _: Duration) -> bool {
        false
    }

    pub fn read_some(_: &File, line: &mut Vec<u8>) -> bool {
        let read = std::io::stdin().lock().read_until(b'\n', line);
        read.is_ok_and(|read| read > 0)
    }

    pub fn input() -> Input {
        if std::io::stdin().is_terminal() {
            Input::Nothing
        } else {
            Input::Piped
        }
    }

    pub fn one_place() -> bool {
        std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
    }

    pub fn width() -> usize {
        80
    }
}
