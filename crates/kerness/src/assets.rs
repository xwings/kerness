//! The bundled gameplans, roles, personas, and skills, and the reading every
//! asset family shares.
//!
//! The files are compiled in, so the command, a wheel and a dependent's own
//! binary all carry them, whatever machine they were built on. They keep their
//! paths all the same, because everything that loads an asset is given one: the
//! compiled-in tree hangs under a root that is no directory, and [`read`],
//! [`exists`] and [`list_markdown_stems`] know where to look for it.
//!
//! What this rules out is a built-in skill with files beside its `SKILL.md`.
//! Loading a skill can open the directory it came in, and here there is none.
//!
//! An embedder with assets of its own replaces the whole tree, by [`set_root`]
//! or by `$KERNESS_ASSETS`. The first of the two that is set wins.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::pyfmt;
use crate::yaml;

/// The root the compiled-in files hang under. Shown in messages, and chosen to
/// be recognised there as nothing on disk.
const COMPILED_IN: &str = "<kerness>";

macro_rules! compiled_in {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../assets/", $path)))),*]
    };
}

/// Every bundled file. A test holds the list against the directory, so an asset
/// that is not named here cannot ship as one nobody can load.
static BUNDLE: &[(&str, &str)] = compiled_in![
    "gameplans/build.md",
    "gameplans/debate.md",
    "gameplans/discussion.md",
    "gameplans/research.md",
    "gameplans/review.md",
    "gameplans/solo.md",
    "personas/devils_advocate.md",
    "personas/pragmatic_engineer.md",
    "roles/orchestrator.md",
    "roles/participant.md",
    "skills/agent-browser/SKILL.md",
    "skills/challenge/SKILL.md",
    "skills/fact-check/SKILL.md",
    "skills/summarize/SKILL.md",
];

fn slot() -> &'static RwLock<Option<PathBuf>> {
    static SLOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Resolve the bundled assets from the directory *path* instead of the ones
/// compiled in.
pub fn set_root(path: impl Into<PathBuf>) {
    *slot().write().expect("assets lock poisoned") = Some(path.into());
}

/// What holds `gameplans/`, `roles/`, `personas/`, and `skills/`: a directory
/// somebody chose, or the root the compiled-in files hang under.
pub fn root() -> PathBuf {
    if let Some(path) = slot().read().expect("assets lock poisoned").clone() {
        return path;
    }
    if let Some(path) = std::env::var_os("KERNESS_ASSETS") {
        return PathBuf::from(path);
    }
    PathBuf::from(COMPILED_IN)
}

/// Whether *path* names something compiled in, whether or not it is there.
///
/// Such a path never touches the disk, so a directory that somebody gave the
/// same name cannot stand in for the bundle.
pub fn is_compiled_in(path: &Path) -> bool {
    path.starts_with(COMPILED_IN)
}

/// The text of a compiled-in file, by the path it has under [`root`].
fn compiled_in(path: &Path) -> Option<&'static str> {
    let name = path.strip_prefix(COMPILED_IN).ok()?;
    BUNDLE
        .iter()
        .find(|(known, _)| Path::new(known) == name)
        .map(|(_, text)| *text)
}

/// `std::fs::read_to_string`, for a path that may be compiled in.
pub fn read(path: &Path) -> io::Result<String> {
    if is_compiled_in(path) {
        return compiled_in(path)
            .map(str::to_string)
            .ok_or_else(|| io::ErrorKind::NotFound.into());
    }
    std::fs::read_to_string(path)
}

/// `Path::exists`, for a path that may be compiled in.
pub fn exists(path: &Path) -> bool {
    if is_compiled_in(path) {
        return compiled_in(path).is_some();
    }
    path.exists()
}

/// `Path::is_file`, for a path that may be compiled in.
pub fn is_file(path: &Path) -> bool {
    if is_compiled_in(path) {
        return compiled_in(path).is_some();
    }
    path.is_file()
}

/// What is directly under *directory*, sorted. One that cannot be read holds
/// nothing, which is what a caller asking "what is bundled?" needs to hear.
pub(crate) fn children(directory: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = if is_compiled_in(directory) {
        BUNDLE
            .iter()
            .filter_map(|(known, _)| {
                let path = Path::new(COMPILED_IN).join(known);
                let below = path.strip_prefix(directory).ok()?.components().next()?;
                Some(directory.join(below))
            })
            .collect()
    } else {
        std::fs::read_dir(directory)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    found.sort();
    found.dedup();
    found
}

/// Names of the `.md` files directly under *directory*, sorted.
pub fn list_markdown_stems(directory: &Path) -> Vec<String> {
    let mut stems: Vec<String> = children(directory)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .filter_map(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .collect();
    stems.sort();
    stems
}

/// Every location an asset path could mean, in resolution order: the path as
/// written, then relative to each *search* directory, then relative to
/// *builtin*.
///
/// An absolute path means one place. Joining it onto a search directory already
/// discards that directory, so leaving this branch out would still resolve
/// correctly — it would just report the same path three times in the not-found
/// message, which reads as a bug in the search rather than a missing file.
pub fn candidates(path: &str, search: &[PathBuf], builtin: &Path) -> Vec<PathBuf> {
    let given = PathBuf::from(path);
    if given.is_absolute() {
        return vec![given];
    }
    let mut candidates = Vec::with_capacity(search.len() + 2);
    candidates.push(given);
    candidates.extend(search.iter().map(|directory| directory.join(path)));
    candidates.push(builtin.join(path));
    candidates
}

/// Resolve an asset path to a file that exists, or say where it was looked for.
///
/// *kind* is the capitalised family name the failure reports — "Role",
/// "Persona". The error names every directory tried, because "file not found"
/// without the search path sends the reader hunting for a resolution order they
/// cannot see.
///
/// Two families re-export a resolver of their own — [`crate::role`] and
/// [`crate::persona`] — and two keep theirs private. The rule is *search*: a
/// loader that takes a list of directories is one whose caller chose them, and
/// that caller needs to ask where a name would land before committing to it. A
/// gameplan and a skill resolve from fixed places, so there is nothing to ask.
pub fn resolve_path(kind: &str, path: &str, search: &[PathBuf], builtin: &Path) -> Result<PathBuf> {
    let mut tried: Vec<String> = Vec::new();
    for candidate in candidates(path, search, builtin) {
        if exists(&candidate) {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }
    Err(Error::NotFound(format!(
        "{kind} file not found: {path}. Tried: {}.",
        tried.join(", ")
    )))
}

/// `str(meta.get(key, "")).strip()`, over a parsed frontmatter mapping.
pub fn text_field(meta: &Map<String, Value>, key: &str) -> String {
    meta.get(key)
        .map(pyfmt::str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Split an asset file into its frontmatter mapping and its body.
///
/// Line-based rather than the pattern [`crate::gameplan`] uses: the closing
/// delimiter is an exact `---` line, so a body containing `---` at the start of
/// a line with trailing spaces does not end the frontmatter early.
///
/// A file with no frontmatter at all is a body and nothing else — a participant
/// role written as one paragraph in a file, which is the smallest useful asset
/// there is and should not need three lines of ceremony to say so.
///
/// *kind* is the capitalised family name the failures report, as in
/// [`resolve_path`]; *source* is the file they name, because a mapping error
/// with no filename is unactionable in a session that loaded a dozen of these.
pub fn split_frontmatter(
    text: &str,
    kind: &str,
    source: &str,
) -> Result<(Map<String, Value>, String)> {
    if !text.starts_with("---") {
        return Ok((Map::new(), text.to_string()));
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(offset) = lines
        .get(1..)
        .and_then(|rest| rest.iter().position(|line| *line == "---"))
    else {
        return Ok((Map::new(), text.to_string()));
    };
    let end = offset + 1;
    let body = lines[end + 1..]
        .join("\n")
        .trim_start_matches('\n')
        .to_string();

    match yaml::parse(&lines[1..end].join("\n")).map_err(|err| {
        Error::Value(format!(
            "Invalid YAML in {kind} frontmatter: {source}: {err}"
        ))
    })? {
        Value::Null => Ok((Map::new(), body)),
        Value::Object(map) => Ok((map, body)),
        _ => Err(Error::Value(format!(
            "{kind} frontmatter must be a mapping: {source}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file under *directory*, as a path below it with `/` in it.
    fn files(directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut left = vec![directory.to_path_buf()];
        while let Some(next) = left.pop() {
            for path in children(&next) {
                if path.is_dir() {
                    left.push(path);
                } else {
                    let below = path.strip_prefix(directory).expect("found below it");
                    found.push(below.display().to_string());
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn every_file_in_the_asset_tree_is_compiled_in() {
        let tree = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mut named: Vec<&str> = BUNDLE.iter().map(|(path, _)| *path).collect();
        named.sort();
        assert_eq!(files(&tree), named);
        for name in named {
            assert!(
                // A bundle a skill cannot open is a promise it cannot keep.
                !name.starts_with("skills/") || name.ends_with("/SKILL.md"),
                "a compiled-in skill has no directory to open: {name}"
            );
        }
    }

    #[test]
    fn a_compiled_in_path_reads_like_any_other_and_never_from_disk() {
        let path = root().join("personas/pragmatic_engineer.md");
        assert!(is_compiled_in(&path) && exists(&path));
        assert!(read(&path).expect("bundled").contains("# Persona"));

        for missing in [
            "personas/nobody.md",
            "personas",
            "personas/../../Cargo.toml",
        ] {
            let path = root().join(missing);
            assert!(!exists(&path), "{missing}");
            let error = read(&path).expect_err(missing);
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn stems_are_listed_and_sorted() {
        assert_eq!(
            list_markdown_stems(&root().join("gameplans")),
            vec![
                "build",
                "debate",
                "discussion",
                "research",
                "review",
                "solo"
            ]
        );
    }

    #[test]
    fn a_directory_that_is_not_there_lists_as_empty() {
        assert!(list_markdown_stems(&root().join("nothing-here")).is_empty());
    }
}
