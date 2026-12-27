//! What the pages say, held against the code.
//!
//! A page goes stale without a sound: an option gets another name, a file moves,
//! and the page goes on promising the old one. So whatever a page says that the
//! code can be asked about, it is asked here. The programs in the pages are
//! compiled as documentation tests, from the end of `src/lib.rs`, and those in
//! Python are run by `bindings/python/tests/test_docs.py`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

use common::server::Server;
use common::{kerness, refusal, TempDir};
use kerness::gameplan::{list_builtin_gameplans, load_gameplan};
use kerness::provider::known_providers;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Where a link to the repository itself leads.
const HERE: [&str; 3] = [
    "https://github.com/xwings/kerness/blob/main/",
    "https://github.com/xwings/kerness/tree/main/",
    "https://raw.githubusercontent.com/xwings/kerness/main/",
];

/// What is between two fences.
struct Block {
    /// Such as `docs/access.md:12`.
    place: String,
    language: String,
    text: String,
}

struct Page {
    /// From the root of the repository.
    path: String,
    text: String,
    /// The text with every block blanked out, line by line.
    prose: String,
    blocks: Vec<Block>,
}

impl Page {
    fn read(path: &str) -> Page {
        let text = fs::read_to_string(Path::new(ROOT).join(path))
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        let (mut prose, mut blocks) = (String::new(), Vec::new());
        let mut open: Option<Block> = None;
        for (index, line) in text.lines().enumerate() {
            let fence = line.trim_start().strip_prefix("```");
            match (&mut open, fence) {
                (None, None) => prose.push_str(line),
                (None, Some(language)) => {
                    open = Some(Block {
                        place: format!("{path}:{}", index + 1),
                        language: language.to_string(),
                        text: String::new(),
                    });
                }
                (Some(block), None) => block.text.push_str(&format!("{line}\n")),
                (Some(_), Some(_)) => blocks.extend(open.take()),
            }
            prose.push('\n');
        }
        assert!(open.is_none(), "{path} has a block that never ends");
        Page {
            path: path.to_string(),
            text,
            prose,
            blocks,
        }
    }

    fn place(&self, at: usize) -> String {
        format!("{}:{}", self.path, self.prose[..at].lines().count().max(1))
    }

    /// The first cells of every table whose first column is headed *title*, one
    /// for each row, and with them the second ones.
    fn table(&self, title: &str) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let mut inside = false;
        for line in self.prose.lines() {
            let Some(row) = line.strip_prefix('|') else {
                inside = false;
                continue;
            };
            let mut cells = row.split('|').map(|cell| cell.trim().to_string());
            let row = (
                cells.next().unwrap_or_default(),
                cells.next().unwrap_or_default(),
            );
            if inside && !row.0.starts_with("--") {
                rows.push(row);
            } else if !inside {
                inside = row.0 == title;
            }
        }
        assert!(!rows.is_empty(), "{} has no table '{title}'", self.path);
        rows
    }

    /// Everything under *heading*, blocks and all.
    fn section(&self, heading: &str) -> &str {
        let (_, below) = self
            .text
            .split_once(&format!("\n## {heading}\n"))
            .unwrap_or_else(|| panic!("{} has no '{heading}'", self.path));
        below.split("\n## ").next().unwrap_or(below)
    }

    /// What its headings are called in a link.
    fn anchors(&self) -> BTreeSet<String> {
        let headings = self.prose.lines().filter(|line| line.starts_with('#'));
        let names = headings.map(|line| line.trim_start_matches('#').trim().to_lowercase());
        let kept = |letter: &char| letter.is_alphanumeric() || " -_".contains(*letter);
        names
            .map(|name| {
                let name: String = name.chars().filter(kept).collect();
                name.replace(' ', "-")
            })
            .collect()
    }
}

/// The pages for people who use Kerness or work on it.
fn pages() -> Vec<Page> {
    let mut paths: Vec<String> = [
        "README.md",
        "CHANGELOG.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "examples/README.md",
    ]
    .map(String::from)
    .to_vec();
    paths.extend(files("docs"));
    paths.iter().map(|path| Page::read(path)).collect()
}

/// The Markdown files of a directory, from the root of the repository.
fn files(directory: &str) -> Vec<String> {
    let entries = fs::read_dir(Path::new(ROOT).join(directory)).expect("the directory");
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".md"))
        .map(|name| format!("{directory}/{name}"))
        .collect();
    names.sort();
    names
}

/// The blocks of all pages in *language*. There have to be some, or a test that
/// goes through them says nothing.
fn blocks(language: &str) -> Vec<Block> {
    let found: Vec<Block> = pages()
        .into_iter()
        .flat_map(|page| page.blocks)
        .filter(|block| block.language == language)
        .collect();
    assert!(!found.is_empty(), "no page has a block in {language}");
    found
}

/// Everything in *text* that is set as code.
fn code(text: &str) -> Vec<String> {
    let span = Regex::new("`([^`]+)`").expect("a pattern");
    let spans = span.captures_iter(text);
    spans.map(|span| span[1].to_string()).collect()
}

/// The first word of everything that the first column of a table sets as code.
fn named(rows: &[(String, String)]) -> BTreeSet<String> {
    let spans = rows.iter().flat_map(|(first, _)| code(first));
    spans
        .filter_map(|span| Some(span.split_whitespace().next()?.to_string()))
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// What the program says to something that needs no model.
fn said(args: &[&str]) -> String {
    let (temp, server) = (TempDir::new("docs"), Server::openai(&["Never asked."]));
    let done = kerness(&temp, &server, args).output().expect("it starts");
    assert!(done.status.success(), "{args:?}: {done:?}");
    String::from_utf8(done.stdout).expect("text")
}

/// Every command there is, with its options.
fn commands() -> BTreeMap<String, BTreeSet<String>> {
    let listed = Regex::new(r"(?m)^  ([a-z]+) ").expect("a pattern");
    let option = Regex::new(r"(?m)^ +(?:(-\w), )?(--[a-z-]+)").expect("a pattern");
    let overview = said(&["help"]);
    listed
        .captures_iter(&overview)
        .map(|command| {
            let command = command[1].to_string();
            let manual = said(&["help", &command]);
            let options = option
                .captures_iter(&manual)
                .flat_map(|found| [found.get(1), found.get(2)])
                .flatten()
                .map(|name| name.as_str().to_string())
                .collect();
            (command, options)
        })
        .collect()
}

#[test]
fn every_harness_in_the_pages_would_run() {
    for block in blocks("yaml") {
        let text = if block.text.starts_with("---") {
            block.text.clone()
        } else {
            format!("---\n{}---\n\nDo it.\n", block.text)
        };
        let harness = load_gameplan(&text).unwrap_or_else(|e| panic!("{}: {e}", block.place));
        if harness.harness.agents.participants.min > 1 && harness.harness.team.is_empty() {
            // The one whose team comes from a program.
            continue;
        }
        let (temp, server) = (TempDir::new("docs"), Server::openai(&["Never asked."]));
        temp.write("harness.md", &text);
        let mut command = kerness(&temp, &server, &["check", "harness.md"]);
        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "TRACKER_TOKEN"] {
            command.env(name, "set");
        }
        let done = command.output().expect("it starts");
        let errors = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.status.code(), Some(0), "{}: {errors}", block.place);
    }
}

/// The loader lists what it knows to whoever writes a key that it does not.
#[test]
fn the_harness_page_has_every_key_there_is_and_no_other() {
    let page = Page::read("docs/harness-file.md");
    let known = |header: &str| -> BTreeSet<String> {
        let error = refusal(load_gameplan(&format!("---\n{header}\n---\n\nDo it.\n")));
        let list = error
            .split_once("Known here: ")
            .and_then(|(_, rest)| rest.split_once(". "));
        let (list, _) = list.unwrap_or_else(|| panic!("{header}: {error}"));
        set(&list.split(", ").collect::<Vec<_>>())
    };
    for (header, title) in [
        ("nonsense: 1", "Key"),
        ("team: {ann: {nonsense: 1}}", "Key of an agent"),
        ("loop: {nonsense: 1}", "Key of `loop`"),
        ("loop: {phases: [{name: a, nonsense: 1}]}", "Key of a phase"),
        ("access: {nonsense: 1}", "Key of `access`"),
        ("mcp: {web: {nonsense: 1}}", "Key of a server"),
    ] {
        assert_eq!(named(&page.table(title)), known(header), "{title}");
    }
    for (header, section) in [
        ("result: {a: {nonsense: 1}}", "result"),
        ("agents: {nonsense: 1}", "agents"),
        ("agents: {orchestrator: {nonsense: 1}}", "agents"),
        ("agents: {participants: {nonsense: 1}}", "agents"),
    ] {
        for key in known(header) {
            let shown = page.section(section).contains(&format!("{key}:"));
            assert!(shown, "'{key}' is not shown under '{section}'");
        }
    }
}

#[test]
fn the_command_line_page_has_every_option_there_is_and_no_other() {
    let page = Page::read("docs/command-line.md");
    let commands = commands();
    let shown: BTreeSet<String> = page
        .table("Command")
        .iter()
        .flat_map(|(first, _)| code(first))
        .filter_map(|call| Some(call.split_whitespace().nth(1)?.to_string()))
        .collect();
    assert_eq!(shown, commands.keys().cloned().collect());

    let every: BTreeSet<String> = commands.into_values().flatten().collect();
    let described = named(&page.table("Option"));
    // The one is said in a sentence, and the other is what prints the options.
    let elsewhere = set(&["--from", "-h", "--help"]);
    assert_eq!(described, &every - &elsewhere);
    assert!(page.text.contains("--from "));
}

/// What a line of a shell would hand to `kerness`, however deep in it.
fn calls(line: &str) -> Vec<Vec<String>> {
    let line = line.split(" # ").next().unwrap_or_default();
    let Ok(words) = shell_words::split(line) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (at, word) in words.iter().enumerate() {
        if word.contains(char::is_whitespace) {
            found.extend(calls(word));
        }
        let package = at > 0 && ["-p", "install"].contains(&words[at - 1].as_str());
        if word != "kerness" || package {
            continue;
        }
        let ends = |word: &&String| !["|", "&&", ">", ">>", "<", ";"].contains(&word.as_str());
        found.push(words[at + 1..].iter().take_while(ends).cloned().collect());
    }
    found
}

#[test]
fn every_command_in_the_pages_is_one_that_there_is() {
    let commands = commands();
    let every: BTreeSet<String> = commands.values().flatten().cloned().collect();
    let mut seen = 0;
    let mut check = |place: &str, line: &str| {
        for call in calls(line) {
            let Some((command, rest)) = call.split_first() else {
                continue;
            };
            if command == "help" {
                continue;
            }
            let known = commands
                .get(command)
                .unwrap_or_else(|| panic!("{place}: there is no command '{command}'"));
            for word in rest.iter().filter(|word| word.starts_with('-')) {
                let option = word.split('=').next().unwrap_or_default();
                assert!(known.contains(option), "{place}: {command} has no {option}");
            }
            seen += 1;
        }
    };
    for language in ["sh", "yml"] {
        for block in blocks(language) {
            for line in block.text.replace("\\\n", " ").lines() {
                check(&block.place, line);
            }
        }
    }
    for page in pages() {
        for span in code(&page.prose) {
            check(&page.path, &span);
            let word = span.split([' ', '=']).next().unwrap_or_default();
            if word.starts_with("--") && word != "---" {
                assert!(every.contains(word), "{}: there is no {word}", page.path);
            }
        }
    }
    assert!(seen > 30, "{seen}");
}

#[test]
fn the_models_page_has_every_provider_and_the_name_of_its_key() {
    let rows = Page::read("docs/models.md").table("Provider");
    assert_eq!(named(&rows), set(&known_providers()));
    for (provider, keys) in rows {
        let model = format!("{}/any", provider.trim_matches('`'));
        let said = said(&["check", "solo", "-m", &model]);
        match said.split_once(&format!("{model} needs ")) {
            Some((_, needed)) => assert!(needed.starts_with(&code(&keys)[0]), "{said}"),
            None => assert!(keys.contains("need"), "{provider} answers without: {keys}"),
        }
    }
}

/// Which harnesses there are is the first thing anybody wants to know.
#[test]
fn the_built_in_harnesses_and_the_examples_are_all_listed() {
    let readme = Page::read("README.md").table("Built in");
    let built_in = list_builtin_gameplans();
    assert_eq!(
        named(&readme),
        set(&built_in.iter().map(String::as_str).collect::<Vec<_>>())
    );
    let listed: BTreeSet<String> = Page::read("examples/README.md")
        .table("Harness")
        .iter()
        .flat_map(|(first, _)| code(first))
        .map(|name| format!("examples/{name}"))
        .collect();
    let mut there = files("examples");
    there.retain(|path| path != "examples/README.md");
    assert_eq!(listed, there.into_iter().collect());
}

#[test]
fn what_is_meant_for_other_programs_can_be_read_by_them() {
    for block in blocks("json") {
        let parsed = serde_json::from_str::<serde_json::Value>(&block.text);
        parsed.unwrap_or_else(|error| panic!("{}: {error}", block.place));
    }
    for block in blocks("yml") {
        let parsed = yaml_rust2::YamlLoader::load_from_str(&block.text);
        parsed.unwrap_or_else(|error| panic!("{}: {error}", block.place));
    }
}

#[test]
fn every_link_within_the_repository_leads_somewhere() {
    let link = Regex::new(r#"\]\(([^)\s]+)\)|(?:src|srcset|href)="([^"]+)""#).expect("a pattern");
    let mut architecture = vec!["ARCHITECTURE.md".to_string()];
    for directory in [
        "ARCHITECTURE",
        "ARCHITECTURE/modules",
        "ARCHITECTURE/topics",
    ] {
        architecture.extend(files(directory));
    }
    let internal = architecture.iter().map(|path| Page::read(path));
    let mut seen = 0;
    for page in pages().into_iter().chain(internal) {
        for found in link.captures_iter(&page.prose) {
            let place = page.place(found.get(0).map_or(0, |all| all.start()));
            let target = found.get(1).or(found.get(2)).map_or("", |t| t.as_str());
            let inside = HERE.iter().find_map(|here| target.strip_prefix(here));
            if inside.is_none() && target.contains("://") {
                continue;
            }
            seen += 1;
            // It is also the page on PyPI, where nothing else of this is.
            let portable = page.path != "README.md" || inside.is_some() || target.starts_with('#');
            assert!(portable, "{place}: {target} has to be a whole address");
            let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
            let file = match inside {
                Some(inside) => PathBuf::from(inside.split('#').next().unwrap_or_default()),
                None if file.is_empty() => PathBuf::from(&page.path),
                None => Path::new(&page.path).with_file_name(file),
            };
            let there = Path::new(ROOT).join(&file);
            assert!(there.exists(), "{place}: {target} is not there");
            if !anchor.is_empty() && file.extension().is_some_and(|kind| kind == "md") {
                let anchors = Page::read(&file.to_string_lossy()).anchors();
                assert!(anchors.contains(anchor), "{place}: no heading for {target}");
            }
        }
    }
    assert!(seen > 50, "{seen}");
}
