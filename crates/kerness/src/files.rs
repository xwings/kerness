//! What an agent can do to files: read a page, list, find, search, write, edit.
//!
//! Every function asks [`AccessManager`] first and opens the path it answered
//! with, not the one it was given.
//!
//! The results are text for a model rather than data for a program. They name
//! paths the way the agent would type them, carry line numbers it can cite, and
//! say so whenever something was left out and how to get at the rest. A result
//! that is silently short is worse than an error: the model reports on a file
//! it saw half of. [`crate::exec`] has the plain forms for host programs.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;

use crate::access::AccessManager;
use crate::error::{Error, Result};

/// Lines a read returns unless it asks for another number.
pub const DEFAULT_PAGE_LINES: usize = 2_000;

/// Characters a read returns at most, however many lines were asked for.
pub const MAX_PAGE_CHARS: usize = 40_000;

/// Characters shown of a single line. A minified file is one line long.
const MAX_LINE_CHARS: usize = 2_000;

/// Characters shown of a line that a search matched.
const MAX_MATCH_CHARS: usize = 240;

/// Bytes of a line that are held in memory; whatever follows is skipped.
const MAX_LINE_BYTES: u64 = 64 * 1024;

const MAX_ENTRIES: usize = 1_000;
const MAX_FOUND: usize = 500;
const MAX_MATCHES: usize = 100;

/// Files larger than this are data, and a search leaves them out.
const MAX_SEARCHED_BYTES: u64 = 4 * 1024 * 1024;

/// How long a walk may take before it reports what it has.
const WALK_LIMIT: Duration = Duration::from_secs(20);

/// Read *limit* lines of a text file, starting at line *offset*, numbered.
pub fn read_page(
    access: &AccessManager,
    path: &str,
    offset: usize,
    limit: usize,
    actor: &str,
) -> Result<String> {
    let resolved = access.check_path("read", path, actor)?;
    let mut reader = open_text(&resolved, path)?;
    let first = offset.max(1);
    let limit = limit.max(1);

    let mut page = String::new();
    let (mut number, mut taken, mut full) = (0, 0, false);
    while let Some((line, cut)) = next_line(&mut reader).map_err(|err| failed(path, &err))? {
        number += 1;
        if number < first || full {
            continue;
        }
        let mut text = clip(&line, MAX_LINE_CHARS);
        if cut {
            text.push_str(" …");
        }
        let rendered = format!("{number}\t{text}\n");
        if taken == limit || (taken > 0 && page.len() + rendered.len() > MAX_PAGE_CHARS) {
            full = true;
            continue;
        }
        page.push_str(&rendered);
        taken += 1;
    }

    if number == 0 {
        return Ok("(empty file)".to_string());
    }
    if taken == 0 {
        return Ok(format!(
            "({path} has {number} line{}, so nothing starts at line {first}.)",
            plural(number)
        ));
    }
    let last = first + taken - 1;
    if last < number {
        page.push_str(&format!(
            "[Lines {first}-{last} of {number}. Read on with offset {}.]\n",
            last + 1
        ));
    }
    Ok(page)
}

/// List a directory, one entry to a line, directories ending in `/`.
pub fn list(access: &AccessManager, path: &str, actor: &str) -> Result<String> {
    let resolved = access.check_path("list", path, actor)?;
    if resolved.is_file() {
        return Err(Error::session(format!("{path} is a file, not a directory")));
    }
    let mut names: Vec<String> = fs::read_dir(&resolved)
        .map_err(|err| failed(path, &err))?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Some(if entry.path().is_dir() {
                format!("{name}/")
            } else {
                name
            })
        })
        .collect();
    if names.is_empty() {
        return Ok("(empty directory)".to_string());
    }
    names.sort();
    let total = names.len();
    names.truncate(MAX_ENTRIES);
    if total > MAX_ENTRIES {
        names.push(format!("[{MAX_ENTRIES} of {total} entries shown.]"));
    }
    Ok(names.join("\n"))
}

/// Find files under *path* whose name or path matches the glob *pattern*.
///
/// A pattern without a `/` is about names and matches at any depth; one with a
/// `/` is about the whole path below *path*.
pub fn find(access: &AccessManager, pattern: &str, path: &str, actor: &str) -> Result<String> {
    let root = access.check_path("find", path, actor)?;
    let wanted = Glob::new(pattern)?;
    let mut found = Vec::new();
    let mut total = 0;
    let mut walk = Walk::new(&root, path)?;
    for file in walk.by_ref() {
        if wanted.matches(&root, &file) {
            total += 1;
            if found.len() < MAX_FOUND {
                found.push(shown(access, &file, actor));
            }
        }
    }
    let mut lines = found;
    if total > MAX_FOUND {
        lines.push(format!(
            "[{MAX_FOUND} of {total} files shown. Use a narrower pattern or path.]"
        ));
    }
    if total == 0 {
        lines.push(format!("(no file under {path} matches {pattern})"));
    }
    lines.extend(walk.cut_short());
    Ok(lines.join("\n"))
}

/// Search the files under *path* for the regular expression *pattern*, line by
/// line, reporting each match as `path:line: text`.
pub fn search(
    access: &AccessManager,
    pattern: &str,
    path: &str,
    glob: Option<&str>,
    ignore_case: bool,
    actor: &str,
) -> Result<String> {
    let root = access.check_path("search", path, actor)?;
    let wanted = glob.map(Glob::new).transpose()?;
    // This engine matches in linear time, so a pattern a model made up can be
    // wrong but cannot hang the session.
    let pattern_ = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|err| Error::session(format!("Invalid regular expression: {err}")))?;

    let mut lines = Vec::new();
    let mut oversized = 0;
    let mut stopped = false;
    let mut walk = Walk::new(&root, path)?;
    'files: for file in walk.by_ref() {
        if wanted
            .as_ref()
            .is_some_and(|glob| !glob.matches(&root, &file))
        {
            continue;
        }
        if file
            .metadata()
            .is_ok_and(|meta| meta.len() > MAX_SEARCHED_BYTES)
        {
            oversized += 1;
            continue;
        }
        // Binary and unreadable files are skipped as any search tool does it.
        let Ok(mut reader) = open_text(&file, path) else {
            continue;
        };
        let mut number = 0;
        while let Ok(Some((line, _))) = next_line(&mut reader) {
            number += 1;
            if !pattern_.is_match(&line) {
                continue;
            }
            if lines.len() == MAX_MATCHES {
                stopped = true;
                break 'files;
            }
            let text = clip(line.trim(), MAX_MATCH_CHARS);
            lines.push(format!("{}:{number}: {text}", shown(access, &file, actor)));
        }
    }
    if lines.is_empty() {
        lines.push(format!("(no match for {pattern} under {path})"));
    }
    if stopped {
        lines.push(format!(
            "[Stopped after {MAX_MATCHES} matches. Use a narrower pattern, path or glob.]"
        ));
    }
    if oversized > 0 {
        lines.push(format!(
            "[{oversized} file{} over {} MB not searched.]",
            plural(oversized),
            MAX_SEARCHED_BYTES / (1024 * 1024)
        ));
    }
    lines.extend(walk.cut_short());
    Ok(lines.join("\n"))
}

/// Create a file, or replace one whole, making the directories it needs.
pub fn write(access: &AccessManager, path: &str, content: &str, actor: &str) -> Result<String> {
    let resolved = access.check_write(path, actor)?;
    if resolved.is_dir() {
        return Err(Error::session(format!("{path} is a directory")));
    }
    let existed = resolved.exists();
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|err| failed(path, &err))?;
    }
    fs::write(&resolved, content).map_err(|err| failed(path, &err))?;
    let lines = content.lines().count();
    Ok(format!(
        "{} {} ({lines} line{}).",
        if existed { "Replaced" } else { "Created" },
        shown(access, &resolved, actor),
        plural(lines)
    ))
}

/// Replace *old* with *new* in a file.
///
/// *old* has to occur exactly once unless *all* is set. A model that meant one
/// of two places and changed the other has done damage it will not notice.
pub fn edit(
    access: &AccessManager,
    path: &str,
    old: &str,
    new: &str,
    all: bool,
    actor: &str,
) -> Result<String> {
    let resolved = access.check_write(path, actor)?;
    if old.is_empty() {
        return Err(Error::session(
            "old_text is empty. Give the text to replace, or write the whole file.",
        ));
    }
    if old == new {
        return Err(Error::session(
            "old_text and new_text are the same, so nothing would change.",
        ));
    }
    let mut bytes = Vec::new();
    open_text(&resolved, path)?
        .read_to_end(&mut bytes)
        .map_err(|err| failed(path, &err))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        Error::session(format!(
            "{path} is not UTF-8 text, and editing it would damage it"
        ))
    })?;

    // Models write bare newlines. In a file that uses CRLF, so does this edit.
    let crlf = !text.contains(old) && text.contains("\r\n");
    let (old, new) = if crlf {
        let widen = |text: &str| text.replace("\r\n", "\n").replace('\n', "\r\n");
        (widen(old), widen(new))
    } else {
        (old.to_string(), new.to_string())
    };
    let count = text.matches(&old).count();
    if count == 0 {
        return Err(Error::session(format!(
            "old_text is not in {path}. {}",
            near_miss(&text, &old)
        )));
    }
    if count > 1 && !all {
        return Err(Error::session(format!(
            "old_text occurs {count} times in {path}. Include more of the lines around the \
             one you mean, or set replace_all to change them all."
        )));
    }
    let at = text.find(&old).expect("counted above");
    let line = text[..at].matches('\n').count() + 1;
    fs::write(&resolved, text.replace(&old, &new)).map_err(|err| failed(path, &err))?;
    let shown = shown(access, &resolved, actor);
    Ok(if count == 1 {
        format!("Edited {shown} at line {line}.")
    } else {
        format!("Edited {shown} in {count} places, the first at line {line}.")
    })
}

/// Why an edit did not find its text, when that can be told.
fn near_miss(text: &str, old: &str) -> String {
    let bare: Vec<&str> = old
        .lines()
        .map(|line| match line.split_once('\t') {
            Some((number, rest)) if !number.is_empty() && is_number(number) => rest,
            _ => line,
        })
        .collect();
    if bare.iter().copied().ne(old.lines()) && text.contains(&bare.join("\n")) {
        return "It is there without the line numbers, which are not part of the file: leave \
                them out."
            .to_string();
    }
    let wanted: Vec<&str> = old.lines().map(str::trim).collect();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    if let Some(at) = lines
        .windows(wanted.len().max(1))
        .position(|window| window == wanted)
    {
        return format!(
            "Line {} on differs from it only in spacing: copy the indentation exactly.",
            at + 1
        );
    }
    "Read the file again and copy the text exactly.".to_string()
}

fn is_number(text: &str) -> bool {
    text.trim_start().bytes().all(|byte| byte.is_ascii_digit())
}

/// Open a file for reading as text, or say what it is instead.
fn open_text(resolved: &Path, path: &str) -> Result<BufReader<File>> {
    let meta = fs::metadata(resolved).map_err(|err| failed(path, &err))?;
    if meta.is_dir() {
        return Err(Error::session(format!("{path} is a directory, not a file")));
    }
    // A pipe or a device can block for ever, or never end.
    if !meta.is_file() {
        return Err(Error::session(format!("{path} is not a regular file")));
    }
    let mut reader = BufReader::new(File::open(resolved).map_err(|err| failed(path, &err))?);
    if reader
        .fill_buf()
        .map_err(|err| failed(path, &err))?
        .contains(&0)
    {
        return Err(Error::session(format!("{path} is a binary file")));
    }
    Ok(reader)
}

fn failed(path: &str, err: &io::Error) -> Error {
    if err.kind() == io::ErrorKind::NotFound {
        return Error::NotFound(format!("There is no {path}"));
    }
    Error::Io(format!("{path}: {err}"))
}

/// The next line without its ending, and whether it was too long to hold.
fn next_line(reader: &mut impl BufRead) -> io::Result<Option<(String, bool)>> {
    let mut bytes = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE_BYTES)
        .read_until(b'\n', &mut bytes)?;
    if read == 0 {
        return Ok(None);
    }
    let cut = read as u64 == MAX_LINE_BYTES && bytes.last() != Some(&b'\n');
    if cut {
        reader.skip_until(b'\n')?;
    }
    let line = String::from_utf8_lossy(&bytes);
    let line = line.strip_suffix('\n').unwrap_or(&line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    Ok(Some((line.to_string(), cut)))
}

/// The first *limit* characters of one line, marked when that is not all of it.
fn clip(line: &str, limit: usize) -> String {
    match line.char_indices().nth(limit) {
        Some((at, _)) => format!("{} …", &line[..at]),
        None => line.to_string(),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// *path* as *actor* would type it.
fn shown(access: &AccessManager, path: &Path, actor: &str) -> String {
    path.strip_prefix(access.workspace_for(actor))
        .ok()
        .filter(|inner| !inner.as_os_str().is_empty())
        .unwrap_or(path)
        .display()
        .to_string()
}

/// A glob over the files below a directory.
struct Glob {
    matcher: GlobMatcher,
    by_name: bool,
}

impl Glob {
    fn new(pattern: &str) -> Result<Self> {
        let pattern = pattern.trim_start_matches("./");
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|err| Error::session(format!("Invalid glob: {err}")))?;
        Ok(Glob {
            matcher: glob.compile_matcher(),
            by_name: !pattern.contains('/'),
        })
    }

    fn matches(&self, root: &Path, file: &Path) -> bool {
        if self.by_name {
            return file
                .file_name()
                .is_some_and(|name| self.matcher.is_match(name));
        }
        file.strip_prefix(root)
            .is_ok_and(|inner| self.matcher.is_match(inner))
    }
}

/// The regular files under a directory, in order of path.
///
/// What `.gitignore` excludes is left out, which is what keeps `node_modules`
/// and `target` out of every answer. Hidden files are not: `.github` is as much
/// a part of a project as `src`. Links are not followed, so nothing outside the
/// directory that was checked can turn up.
struct Walk {
    entries: ignore::Walk,
    started: Instant,
    stopped: bool,
}

impl Walk {
    fn new(root: &Path, path: &str) -> Result<Self> {
        if !root.exists() {
            return Err(Error::NotFound(format!("There is no {path}")));
        }
        let entries = WalkBuilder::new(root)
            .hidden(false)
            .require_git(false)
            .git_global(false)
            .follow_links(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .sort_by_file_name(|left, right| left.cmp(right))
            .build();
        Ok(Walk {
            entries,
            started: Instant::now(),
            stopped: false,
        })
    }

    /// The note a walk that ran out of time leaves behind it.
    fn cut_short(&self) -> Option<String> {
        self.stopped.then(|| {
            format!(
                "[Stopped after {} seconds with files left to look at. Use a narrower path.]",
                WALK_LIMIT.as_secs()
            )
        })
    }
}

impl Iterator for Walk {
    type Item = PathBuf;

    fn next(&mut self) -> Option<PathBuf> {
        loop {
            if self.started.elapsed() > WALK_LIMIT {
                self.stopped = true;
                return None;
            }
            // An unreadable directory costs its own contents and nothing else.
            let Ok(entry) = self.entries.next()? else {
                continue;
            };
            if entry.file_type().is_some_and(|kind| kind.is_file()) {
                return Some(entry.into_path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AccessPolicy;
    use crate::testing::TempDir;

    /// A session working in *dir*, writing only under *writes*.
    fn working_in(dir: &TempDir, writes: &[&str]) -> AccessManager {
        let mut policy = AccessPolicy::new();
        policy.workspace = Some(dir.text());
        policy.allowed_writes = writes.iter().map(|path| path.to_string()).collect();
        AccessManager::new(policy)
    }

    fn put(dir: &TempDir, path: &str, content: impl AsRef<[u8]>) {
        let path = dir.0.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, content).expect("write");
    }

    fn get(dir: &TempDir, path: &str) -> String {
        fs::read_to_string(dir.0.join(path)).expect("read")
    }

    #[test]
    fn a_read_numbers_its_lines_and_says_how_to_go_on() {
        let dir = TempDir::resolved("page");
        put(&dir, "a.txt", "one\ntwo\r\nthree\nfour");
        let access = working_in(&dir, &[]);

        let whole = read_page(&access, "a.txt", 1, 100, "").expect("read");
        assert_eq!(whole, "1\tone\n2\ttwo\n3\tthree\n4\tfour\n");

        let page = read_page(&access, "a.txt", 2, 2, "").expect("read");
        assert_eq!(
            page,
            "2\ttwo\n3\tthree\n[Lines 2-3 of 4. Read on with offset 4.]\n"
        );
        let rest = read_page(&access, "a.txt", 4, 2, "").expect("read");
        assert_eq!(rest, "4\tfour\n", "the last page announces nothing further");
    }

    #[test]
    fn a_read_never_returns_nothing_without_saying_why() {
        let dir = TempDir::resolved("page-empty");
        put(&dir, "empty.txt", "");
        put(&dir, "short.txt", "one\n");
        let access = working_in(&dir, &[]);

        let empty = read_page(&access, "empty.txt", 1, 10, "").expect("read");
        assert_eq!(empty, "(empty file)");
        let past = read_page(&access, "short.txt", 9, 10, "").expect("read");
        assert!(past.contains("has 1 line,"), "{past}");
    }

    #[test]
    fn a_page_is_bounded_however_long_the_lines_are() {
        let dir = TempDir::resolved("page-bounds");
        put(
            &dir,
            "wide.txt",
            "x".repeat(3 * MAX_LINE_BYTES as usize) + "\nlast\n",
        );
        put(&dir, "tall.txt", "0123456789\n".repeat(20_000));
        let access = working_in(&dir, &[]);

        let wide = read_page(&access, "wide.txt", 1, 10, "").expect("read");
        assert!(wide.len() < MAX_LINE_CHARS + 100, "{} bytes", wide.len());
        assert!(
            wide.ends_with("2\tlast\n"),
            "the next line keeps its number"
        );

        let tall = read_page(&access, "tall.txt", 1, usize::MAX, "").expect("read");
        assert!(tall.len() < MAX_PAGE_CHARS + 100, "{} bytes", tall.len());
        assert!(tall.contains("of 20000. Read on with offset"), "no way on");
    }

    #[test]
    fn what_is_not_a_text_file_is_named_for_what_it_is() {
        let dir = TempDir::resolved("page-kinds");
        put(&dir, "image.bin", [0x89, b'P', 0, 0, 1]);
        put(&dir, "sub/a.txt", "x");
        let access = working_in(&dir, &[]);

        for (path, why) in [
            ("image.bin", "is a binary file"),
            ("sub", "is a directory"),
            ("absent.txt", "There is no absent.txt"),
        ] {
            let error = read_page(&access, path, 1, 10, "").expect_err(path);
            assert!(error.to_string().contains(why), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_refused_rather_than_waited_for() {
        let dir = TempDir::resolved("page-pipe");
        let pipe = dir.0.join("pipe");
        let name = std::ffi::CString::new(pipe.display().to_string()).expect("path");
        // SAFETY: the name is a live, terminated string, and mkfifo keeps none of it.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let error = read_page(&working_in(&dir, &[]), "pipe", 1, 10, "").expect_err("a pipe");
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_listing_marks_directories_and_admits_to_being_empty() {
        let dir = TempDir::resolved("list");
        put(&dir, "b.txt", "x");
        put(&dir, "a/inner.txt", "x");
        fs::create_dir(dir.0.join("void")).expect("mkdir");
        let access = working_in(&dir, &[]);

        assert_eq!(list(&access, ".", "").expect("list"), "a/\nb.txt\nvoid/");
        assert_eq!(
            list(&access, "void", "").expect("list"),
            "(empty directory)"
        );
        assert!(list(&access, "b.txt", "").is_err());
    }

    #[test]
    fn finding_matches_names_at_any_depth_and_paths_as_written() {
        let dir = TempDir::resolved("find");
        for path in ["a.rs", "src/b.rs", "src/deep/c.rs", "src/d.txt"] {
            put(&dir, path, "x");
        }
        let access = working_in(&dir, &[]);

        let named = find(&access, "*.rs", ".", "").expect("find");
        assert_eq!(named, "a.rs\nsrc/b.rs\nsrc/deep/c.rs");
        let direct = find(&access, "src/*.rs", ".", "").expect("find");
        assert_eq!(direct, "src/b.rs", "* does not cross a directory");
        let below = find(&access, "*.rs", "src", "").expect("find");
        assert_eq!(
            below, "src/b.rs\nsrc/deep/c.rs",
            "paths stay relative to the workspace, so they can be read as they are"
        );
        let none = find(&access, "*.py", ".", "").expect("find");
        assert_eq!(none, "(no file under . matches *.py)");
    }

    #[test]
    fn a_search_reports_where_and_leaves_out_what_the_project_ignores() {
        let dir = TempDir::resolved("search");
        put(&dir, ".gitignore", "target/\n");
        put(&dir, "src/main.rs", "fn main() {\n    let Needle = 1;\n}\n");
        put(&dir, ".github/ci.yml", "run: needle\n");
        put(&dir, "target/out.rs", "needle\n");
        put(&dir, ".git/HEAD", "needle\n");
        put(&dir, "blob.bin", b"\0needle\n");
        let access = working_in(&dir, &[]);

        let exact = search(&access, "needle", ".", None, false, "").expect("search");
        assert_eq!(exact, ".github/ci.yml:1: run: needle");
        let loose = search(&access, "needle", ".", None, true, "").expect("search");
        assert_eq!(
            loose,
            ".github/ci.yml:1: run: needle\nsrc/main.rs:2: let Needle = 1;"
        );
        let narrowed = search(&access, "needle", ".", Some("*.rs"), true, "").expect("search");
        assert_eq!(narrowed, "src/main.rs:2: let Needle = 1;");
        let none = search(&access, "absent", ".", None, false, "").expect("search");
        assert_eq!(none, "(no match for absent under .)");
        let error = search(&access, "(", ".", None, false, "").expect_err("bad pattern");
        assert!(error.to_string().contains("Invalid regular expression"));
    }

    #[test]
    fn a_search_that_finds_too_much_stops_and_says_so() {
        let dir = TempDir::resolved("search-many");
        put(&dir, "a.txt", "hit\n".repeat(MAX_MATCHES + 5));
        let found = search(&working_in(&dir, &[]), "hit", ".", None, false, "").expect("search");
        assert_eq!(found.lines().count(), MAX_MATCHES + 1);
        assert!(found.contains("Stopped after 100 matches"), "{found}");
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_does_not_follow_a_link_out_of_the_directory_it_was_given() {
        let outside = TempDir::resolved("walk-outside");
        put(&outside, "secret.txt", "needle");
        let dir = TempDir::resolved("walk-inside");
        std::os::unix::fs::symlink(&outside.0, dir.0.join("door")).expect("link");
        std::os::unix::fs::symlink(outside.0.join("secret.txt"), dir.0.join("key.txt"))
            .expect("link");
        let access = working_in(&dir, &[]);

        let found = search(&access, "needle", ".", None, false, "").expect("search");
        assert_eq!(found, "(no match for needle under .)");
        let found = find(&access, "*.txt", ".", "").expect("find");
        assert_eq!(found, "(no file under . matches *.txt)");
        assert!(search(&access, "needle", "door", None, false, "").is_err());
        assert!(read_page(&access, "key.txt", 1, 10, "").is_err());
    }

    #[test]
    fn writing_creates_what_is_missing_and_replaces_what_is_there() {
        let dir = TempDir::resolved("write");
        let access = working_in(&dir, &["."]);
        let created = write(&access, "docs/new/a.md", "one\ntwo\n", "").expect("write");
        assert_eq!(created, "Created docs/new/a.md (2 lines).");
        let replaced = write(&access, "docs/new/a.md", "three", "").expect("write");
        assert_eq!(replaced, "Replaced docs/new/a.md (1 line).");
        assert_eq!(get(&dir, "docs/new/a.md"), "three");
    }

    #[test]
    fn a_refused_write_leaves_the_disk_as_it_was() {
        let dir = TempDir::resolved("write-refused");
        put(&dir, "a.txt", "before");
        let read_only = working_in(&dir, &[]);
        assert!(write(&read_only, "a.txt", "after", "").is_err());
        assert!(write(&read_only, "new/b.txt", "after", "").is_err());
        assert!(edit(&read_only, "a.txt", "before", "after", false, "").is_err());
        assert_eq!(get(&dir, "a.txt"), "before");
        assert!(!dir.0.join("new").exists(), "not even the directory");
    }

    #[test]
    fn an_edit_changes_the_one_place_it_names() {
        let dir = TempDir::resolved("edit");
        put(&dir, "a.py", "x = 1\ny = 1\nx = 1\n");
        let access = working_in(&dir, &["."]);

        let done = edit(&access, "a.py", "y = 1", "y = 2", false, "").expect("edit");
        assert_eq!(done, "Edited a.py at line 2.");
        let twice = edit(&access, "a.py", "x = 1", "x = 3", false, "").expect_err("ambiguous");
        assert!(twice.to_string().contains("occurs 2 times"), "{twice}");
        assert_eq!(get(&dir, "a.py"), "x = 1\ny = 2\nx = 1\n");
        let all = edit(&access, "a.py", "x = 1", "x = 3", true, "").expect("edit");
        assert_eq!(all, "Edited a.py in 2 places, the first at line 1.");
        assert_eq!(get(&dir, "a.py"), "x = 3\ny = 2\nx = 3\n");
    }

    #[test]
    fn an_edit_that_misses_says_what_was_different() {
        let dir = TempDir::resolved("edit-miss");
        let source = "def f():\n    if x:\n        return 1\n";
        put(&dir, "a.py", source);
        let access = working_in(&dir, &["."]);

        for (old, why) in [
            (
                "if x:\nreturn 1",
                "Line 2 on differs from it only in spacing",
            ),
            ("2\t    if x:\n3\t        return 1", "leave them out"),
            ("nothing like it", "Read the file again"),
            ("", "old_text is empty"),
        ] {
            let error = edit(&access, "a.py", old, "new", false, "").expect_err(old);
            assert!(error.to_string().contains(why), "{old:?}: {error}");
        }
        assert_eq!(get(&dir, "a.py"), source);
    }

    #[test]
    fn an_edit_keeps_the_line_endings_a_file_uses() {
        let dir = TempDir::resolved("edit-crlf");
        put(&dir, "a.txt", "one\r\ntwo\r\nthree\r\n");
        let access = working_in(&dir, &["."]);
        edit(&access, "a.txt", "one\ntwo", "1\n2", false, "").expect("edit");
        assert_eq!(get(&dir, "a.txt"), "1\r\n2\r\nthree\r\n");
    }
}
