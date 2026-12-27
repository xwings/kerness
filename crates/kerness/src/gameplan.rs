//! Gameplan file loading.
//!
//! A gameplan is a Markdown file whose YAML frontmatter *is* the harness
//! definition and whose body is what its agents are told. This module resolves
//! the file, splits it, and hands the frontmatter to [`crate::harness`].

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::agent::Agent;
use crate::assets;
use crate::error::{Error, Result};
use crate::harness::{parse_harness, HarnessSpec, DEFAULT_MAX_ROUNDS};
use crate::utils::closest;
use crate::yaml;

/// A loaded gameplan: the harness contract plus the instruction body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameplanConfig {
    pub name: String,
    pub harness: HarnessSpec,
    /// The Markdown body with frontmatter removed — what the orchestrator reads.
    pub body: String,
    /// The complete file text, frontmatter included.
    pub raw_text: String,
    /// Absolute path the gameplan was read from, or the one a built-in has
    /// under [`assets::root`]. Empty for one that was handed over as text. Kept
    /// so the session can resolve sibling assets — a third-party project ships a
    /// gameplan and its personas in one directory, and the paths inside that
    /// gameplan should mean what they say regardless of where the process was
    /// started.
    pub path: String,
}

impl GameplanConfig {
    /// The directory the gameplan lives in, for resolving its siblings.
    pub fn directory(&self) -> Option<PathBuf> {
        if self.path.is_empty() {
            return None;
        }
        Some(
            Path::new(&self.path)
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf(),
        )
    }

    /// What `${NAME}` stands for in this file: the directory it is in for
    /// `HARNESS_DIR`, and otherwise the environment variable of that name.
    pub(crate) fn variable(&self, name: &str) -> Option<String> {
        if name != "HARNESS_DIR" {
            return std::env::var(name).ok();
        }
        let directory = self.directory()?;
        (!assets::is_compiled_in(&directory)).then(|| directory.display().to_string())
    }

    /// The agents the file declares under `team:`, or one named after the
    /// harness where it asks for nobody in particular. Empty when it leaves a
    /// cast of several to whoever runs it.
    pub fn team(&self) -> Vec<Agent> {
        let wanted = &self.harness.agents;
        let alone = !wanted.orchestrator.required && wanted.participants.min <= 1;
        // A job for one, and naming that one after the harness is what tells two
        // runs apart.
        if self.harness.team.is_empty() && alone {
            return vec![Agent::new(&self.name)];
        }
        self.harness.team.iter().map(Agent::from).collect()
    }

    /// Shorthand for the harness role contract.
    pub fn requires_orchestrator(&self) -> bool {
        self.harness.agents.orchestrator.required
    }

    /// `harness.loop_spec.max_rounds`, or what a harness without it runs.
    pub fn max_rounds(&self) -> i64 {
        self.harness
            .loop_spec
            .max_rounds
            .unwrap_or(DEFAULT_MAX_ROUNDS)
    }
}

/// The built-in gameplan directory.
fn gameplans_dir() -> PathBuf {
    assets::root().join("gameplans")
}

/// Load a gameplan by its built-in name, by the path of its file, or from the
/// text itself.
///
/// If *gameplan* looks like a path — it contains a separator or ends with `.md`
/// — it is resolved as-is first, then relative to the built-in `gameplans/`
/// directory. Otherwise it names a built-in gameplan.
///
/// More than one line is no name and no path, but a harness that is part of a
/// program: written into it, or compiled in with [`include_str!`]. It is beside
/// no other files, so the ones it names are looked for from the directory the
/// program runs in.
///
/// A first line that starts with `#!` belongs to the shell: it is what lets a
/// harness file be a command of its own.
pub fn load_gameplan(gameplan: &str) -> Result<GameplanConfig> {
    if gameplan.contains('\n') {
        return read_gameplan(gameplan.to_string(), "the harness", "harness");
    }
    let path = resolve_gameplan_path(gameplan)?;

    let text = assets::read(&path).map_err(|err| {
        Error::GameplanLoad(format!(
            "Cannot read gameplan file {}: {err}",
            path.display()
        ))
    })?;

    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();

    Ok(GameplanConfig {
        path: absolute(path.clone()).display().to_string(),
        ..read_gameplan(text, &path.display().to_string(), &stem)?
    })
}

/// Take a gameplan's *text* apart. *source* is what messages call it, and
/// *unnamed* its name when it declares none.
fn read_gameplan(text: String, source: &str, unnamed: &str) -> Result<GameplanConfig> {
    let written = without_shebang(&text);
    let (frontmatter, body) = split_frontmatter(written, source)?;
    let body = body.unwrap_or(written);

    // The declared name is validated as a slug; a name derived from the
    // filename is not, because the user did not choose it as an identifier.
    let mut harness = parse_harness(&frontmatter, source)?;
    if harness.name.is_empty() {
        harness.name = unnamed.to_string();
    }

    Ok(GameplanConfig {
        name: harness.name.clone(),
        harness,
        body: body.trim().to_string(),
        path: String::new(),
        raw_text: text,
    })
}

/// *path* as it reads from anywhere. A compiled-in one already does.
fn absolute(path: PathBuf) -> PathBuf {
    if assets::is_compiled_in(&path) {
        return path;
    }
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// The names of all built-in gameplans.
pub fn list_builtin_gameplans() -> Vec<String> {
    assets::list_markdown_stems(&gameplans_dir())
}

/// *text* from where the author's own words start.
fn without_shebang(text: &str) -> &str {
    // Some editors sign a file with a mark nobody sees, and a contract behind
    // it would be read as prose without a word.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match text.strip_prefix("#!") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, rest)| rest),
        None => text,
    }
}

/// Split YAML frontmatter from the Markdown body.
///
/// The body comes back as `None` when the file has no frontmatter, which loads
/// on harness defaults with the whole file as the instruction body.
fn split_frontmatter<'a>(text: &'a str, source: &str) -> Result<(Value, Option<&'a str>)> {
    static FRONTMATTER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)\A\s*---[ \t]*\r?\n(.*?)\r?\n---[ \t]*(?:\r?\n|\z)")
            .expect("static pattern")
    });

    let Some(captures) = FRONTMATTER_RE.captures(text) else {
        return Ok((Value::Object(Default::default()), None));
    };
    let raw = captures
        .get(1)
        .expect("group 1 always participates")
        .as_str();
    let body = &text[captures.get(0).expect("the whole match").end()..];

    let data = yaml::parse(raw).map_err(|err| {
        Error::GameplanLoad(format!("Invalid YAML frontmatter in {source}: {err}"))
    })?;

    let data = if data.is_null() {
        Value::Object(Default::default())
    } else {
        data
    };
    if !data.is_object() {
        return Err(Error::GameplanLoad(format!(
            "Frontmatter in {source} must be a mapping, got {}.",
            type_name(&data)
        )));
    }
    Ok((data, Some(body)))
}

/// The type name the frontmatter error reports.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        _ => "NoneType",
    }
}

/// Resolve a gameplan name or path to an existing file.
///
/// A name that looks like a path is tried verbatim, then under the built-in
/// directory; anything else is a built-in name.
fn resolve_gameplan_path(name_or_path: &str) -> Result<PathBuf> {
    let is_path =
        name_or_path.contains('/') || name_or_path.contains('\\') || name_or_path.ends_with(".md");

    if is_path {
        let candidate = PathBuf::from(name_or_path);
        if assets::exists(&candidate) {
            return Ok(candidate);
        }
        let candidate = gameplans_dir().join(name_or_path);
        if assets::exists(&candidate) {
            return Ok(candidate);
        }
        return Err(Error::GameplanLoad(format!(
            "Gameplan file not found: {name_or_path}"
        )));
    }

    let path = gameplans_dir().join(format!("{name_or_path}.md"));
    if !assets::exists(&path) {
        let known = list_builtin_gameplans();
        let meant = closest(name_or_path, known.iter().map(String::as_str))
            .map(|name| format!(" Did you mean '{name}'?"))
            .unwrap_or_default();
        return Err(Error::GameplanLoad(format!(
            "Gameplan not found: none is built in under the name '{name_or_path}'.{meant} \
             There are {}. A file is named by its path, for example ./{name_or_path}.md.",
            known.join(", ")
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::ResultType;
    use crate::testing::ROUTED;

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(tag: &str, text: &str) -> Self {
            let path = std::env::temp_dir().join(format!("kerness-gameplan-{tag}.md"));
            std::fs::write(&path, text).expect("write gameplan");
            TempFile(path)
        }

        fn name(&self) -> String {
            self.0.display().to_string()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn the_body_is_the_prose_and_raw_text_is_the_whole_file() {
        // The body is what the orchestrator reads; YAML must not leak in.
        let config = load_gameplan("debate").expect("built-in loads");

        assert_eq!(config.name, "debate");
        assert!(config.requires_orchestrator());
        assert_eq!(config.max_rounds(), 3);

        assert!(config.body.contains("# Debate"));
        assert!(!config.body.lines().next().expect("a body").contains("---"));
        assert!(!config.body.contains("terminate_on"));

        assert!(config.raw_text.starts_with("---"));
        assert!(config.raw_text.contains("name: debate"));
    }

    #[test]
    fn a_missing_gameplan_is_named_in_the_error() {
        for missing in ["nonexistent_gameplan", "/nonexistent/custom.md"] {
            let error = load_gameplan(missing).expect_err("no such gameplan");
            assert!(error.to_string().contains("not found"), "{error}");
        }
    }

    #[test]
    fn a_name_nothing_goes_by_is_answered_with_the_ones_there_are() {
        let error = load_gameplan("debat").expect_err("no such gameplan");
        let error = error.to_string();
        assert!(error.contains("Did you mean 'debate'?"), "{error}");
        assert!(error.contains("discussion, research"), "{error}");
        assert!(error.contains("./debat.md"), "{error}");
    }

    #[test]
    fn a_harness_file_can_be_a_command_and_can_start_with_blank_lines() {
        for (tag, before) in [
            ("shebang", "#!/usr/bin/env -S kerness run\n"),
            ("shebang-crlf", "#!/usr/bin/env kerness\r\n\r\n"),
            ("signed", "\u{feff}"),
            ("blank", "\n  \n"),
        ] {
            let text = format!("{before}---\nname: runs\n---\n\n# Runs\n");
            let file = TempFile::new(tag, &text);
            let config = load_gameplan(&file.name()).expect("loads");
            assert_eq!(config.name, "runs", "{tag}");
            assert_eq!(config.body, "# Runs", "{tag}");
            assert_eq!(config.raw_text, text, "the whole file, whatever it is");
        }
        let file = TempFile::new("shebang-plain", "#!/usr/bin/env kerness\nJust do it.\n");
        assert_eq!(
            load_gameplan(&file.name()).expect("loads").body,
            "Just do it."
        );
    }

    #[test]
    fn every_discovered_gameplan_loads_under_its_own_name() {
        // Enumerated rather than listed, so one more bundled gameplan cannot
        // ship without this check applying to it.
        let names = list_builtin_gameplans();
        for expected in ["debate", "discussion", "research"] {
            assert!(names.iter().any(|name| name == expected), "{names:?}");
        }
        for name in &names {
            let config = load_gameplan(name).expect("built-in loads");
            assert_eq!(&config.name, name);
            assert!(!config.team().is_empty(), "{name} leaves its cast open");
            // One line in a list of all of them.
            let about = &config.harness.description;
            assert!((1..=80).contains(&about.len()), "{name}: {about}");
        }
    }

    #[test]
    fn debates_bounds_terminators_and_result_shape_are_read() {
        let harness = load_gameplan(ROUTED).expect("it loads").harness;

        assert_eq!(harness.agents.participants.min, 2);
        assert_eq!(harness.agents.participants.max, Some(6));
        assert_eq!(
            harness.loop_spec.terminate_on,
            ["END_SESSION", "CONSENSUS_REACHED"]
        );
        assert_eq!(
            harness.loop_spec.consensus_keyword(),
            Some("CONSENSUS_REACHED")
        );

        let field = |name: &str| {
            harness
                .result
                .iter()
                .find(|field| field.name == name)
                .expect("declared field")
                .result_type()
        };
        assert_eq!(field("consensus"), ResultType::Bool);
        assert_eq!(field("summary"), ResultType::Str);
    }

    #[test]
    fn discussion_has_no_consensus_terminator() {
        let harness = load_gameplan("discussion").expect("built-in loads").harness;
        assert_eq!(harness.loop_spec.terminate_on, ["END_SESSION"]);
        assert_eq!(harness.loop_spec.consensus_keyword(), None);
    }

    #[test]
    fn every_conversation_has_think_and_rethink() {
        // The think/rethink principle is structural, not prose. The others make
        // or check something, and have a phase for that instead.
        let names = list_builtin_gameplans();
        let work = ["build", "review", "solo"];
        for name in names.iter().filter(|name| !work.contains(&name.as_str())) {
            let phases = load_gameplan(name)
                .expect("built-in loads")
                .harness
                .loop_spec
                .phases;
            assert!(!phases.is_empty(), "{name} declares no phases");
            assert_eq!(phases[0].name, "think");
            assert!(!phases[0].rethink);

            let rethinks: Vec<&_> = phases.iter().filter(|phase| phase.rethink).collect();
            assert_eq!(
                rethinks.len(),
                1,
                "{name} must have exactly one rethink phase"
            );
            assert_eq!(
                rethinks[0],
                phases.last().expect("non-empty"),
                "rethink must come last"
            );
        }
    }

    #[test]
    fn every_phase_says_what_it_is_for() {
        for name in list_builtin_gameplans() {
            let harness = load_gameplan(&name).expect("built-in loads").harness;
            for phase in &harness.loop_spec.phases {
                assert!(
                    !phase.instruction.is_empty(),
                    "{name}.{} has no instruction",
                    phase.name
                );
            }
        }
    }

    #[test]
    fn a_custom_gameplan_loads_from_an_absolute_path() {
        let file = TempFile::new(
            "custom",
            "---\nname: custom\nagents:\n  orchestrator: false\nloop:\n  max_rounds: 7\n---\n\n# Custom\n",
        );
        let config = load_gameplan(&file.name()).expect("custom loads");

        assert_eq!(config.name, "custom");
        assert!(!config.requires_orchestrator());
        assert_eq!(config.max_rounds(), 7);
        assert_eq!(config.body, "# Custom");
    }

    #[test]
    fn an_undeclared_name_falls_back_to_the_filename() {
        // A filename with underscores must not fail slug validation, because
        // the user did not choose it as an identifier.
        let file = TempFile::new(
            "no_name_here",
            "---\nloop:\n  max_rounds: 2\n---\n\n# Relative\n",
        );
        let config = load_gameplan(&file.name()).expect("custom loads");
        assert_eq!(config.name, "kerness-gameplan-no_name_here");
    }

    #[test]
    fn invalid_yaml_reports_the_file() {
        let file = TempFile::new("broken", "---\nname: [unclosed\n---\n\n# Bad\n");
        let error = load_gameplan(&file.name()).expect_err("broken frontmatter");
        assert!(error.to_string().contains("Invalid YAML"), "{error}");
    }

    /// A program that brings its own harness has nowhere to put a file, and
    /// nobody to blame a file name on.
    #[test]
    fn a_harness_can_be_handed_over_as_its_text() {
        let text = "---\nname: tide\nteam:\n  pilot: Read the tables.\n---\n\nAnswer.\n";
        let config = load_gameplan(text).expect("it is a whole harness");
        assert_eq!(
            (config.name.as_str(), config.body.as_str()),
            ("tide", "Answer.")
        );
        assert_eq!(config.raw_text, text);
        assert_eq!(config.path, "");
        assert_eq!(config.directory(), None, "it is beside nothing");

        let plain = load_gameplan("Answer.\nBriefly.\n").expect("prose will do");
        assert_eq!(plain.name, "harness");

        let error = load_gameplan("---\nname: tide\ntaem: {}\n---\nAnswer.\n")
            .expect_err("no such key")
            .to_string();
        assert!(
            error.contains("the harness") && error.contains("team"),
            "{error}"
        );
    }

    #[test]
    fn a_file_with_no_frontmatter_loads_on_harness_defaults() {
        // The whole file becomes the instruction body, quietly. This is what
        // keeps a one-paragraph custom gameplan viable.
        let file = TempFile::new("plain", "# Plain\n\nJust instructions, no contract.\n");
        let config = load_gameplan(&file.name()).expect("plain markdown loads");

        assert_eq!(config.harness.loop_spec.terminate_on, ["END_SESSION"]);
        assert!(config.body.contains("Just instructions"));
    }
}
