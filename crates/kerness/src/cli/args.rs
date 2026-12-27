//! Command lines: a table of flags, and reading words against it.

use crate::utils::closest;

/// One option of a command.
pub(super) struct Flag {
    pub long: &'static str,
    pub short: Option<char>,
    /// What stands for its value in the help. A flag without one is a switch.
    pub value: Option<&'static str>,
    pub help: &'static str,
}

/// A flag that takes a value.
pub(super) const fn option(
    long: &'static str,
    short: Option<char>,
    value: &'static str,
    help: &'static str,
) -> Flag {
    Flag {
        long,
        short,
        value: Some(value),
        help,
    }
}

/// A flag that is there or is not.
pub(super) const fn switch(long: &'static str, short: Option<char>, help: &'static str) -> Flag {
    Flag {
        long,
        short,
        value: None,
        help,
    }
}

/// What a command line came to.
#[derive(Debug, Default)]
pub(super) struct Parsed {
    given: Vec<(&'static str, String)>,
    pub words: Vec<String>,
}

impl Parsed {
    pub fn has(&self, long: &str) -> bool {
        self.given.iter().any(|(name, _)| *name == long)
    }

    /// The value given last, which is how a shell alias is overridden.
    pub fn last(&self, long: &'static str) -> Option<&str> {
        self.all(long).next_back()
    }

    pub fn all(&self, long: &'static str) -> impl DoubleEndedIterator<Item = &str> {
        self.given
            .iter()
            .filter(move |(name, _)| *name == long)
            .map(|(_, value)| value.as_str())
    }
}

/// Read *args* against *flags*. Flags and words may come in any order, and
/// everything after `--` is a word.
pub(super) fn parse(
    flags: &[&'static Flag],
    args: impl IntoIterator<Item = String>,
) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.words.extend(args);
            break;
        }
        // A lone dash is a word, as is a number somebody asks about.
        let flagged = arg.len() > 1 && arg.starts_with('-');
        if !flagged || arg.parse::<f64>().is_ok() {
            parsed.words.push(arg);
            continue;
        }
        let (written, mut value, found) = if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            let found = flags.iter().find(|flag| flag.long == name);
            (format!("--{name}"), value, found)
        } else {
            let mut letters = arg[1..].chars();
            let letter = letters.next().unwrap_or_default();
            let rest = letters.as_str();
            let rest = rest.strip_prefix('=').unwrap_or(rest);
            let found = flags.iter().find(|flag| flag.short == Some(letter));
            let value = (!rest.is_empty()).then(|| rest.to_string());
            (format!("-{letter}"), value, found)
        };
        let Some(flag) = found else {
            let known = flags.iter().map(|flag| flag.long);
            let meant = closest(written.trim_start_matches('-'), known)
                .filter(|_| written.starts_with("--"))
                .map(|name| format!(" Did you mean --{name}?"))
                .unwrap_or_default();
            return Err(format!(
                "There is no option {written}.{meant} Put -- before words that start with a dash."
            ));
        };
        match (flag.value, &value) {
            (None, Some(_)) => return Err(format!("{written} takes no value.")),
            (Some(what), None) => {
                value = args.next();
                if value.is_none() {
                    return Err(format!("{written} needs a value: {written} {what}"));
                }
            }
            _ => {}
        }
        parsed.given.push((flag.long, value.unwrap_or_default()));
    }
    Ok(parsed)
}

/// The flags of a command, one line each.
pub(super) fn describe(flags: &[&Flag]) -> String {
    let left = |flag: &Flag| {
        let short = flag
            .short
            .map_or("    ".to_string(), |letter| format!("-{letter}, "));
        let value = flag
            .value
            .map_or(String::new(), |value| format!(" {value}"));
        format!("  {short}--{}{value}", flag.long)
    };
    let width = flags.iter().map(|flag| left(flag).len()).max().unwrap_or(0);
    let lines = flags.iter().map(|flag| {
        let left = left(flag);
        format!("{left:width$}  {}\n", flag.help)
    });
    lines.collect()
}

/// A count, which may be written the way people say large ones: `200k`, `1.5m`.
pub(super) fn count(written: &str, name: &str) -> Result<u64, String> {
    let lowered = written.trim().to_lowercase().replace('_', "");
    let (digits, unit) = match lowered.strip_suffix(['k', 'm']) {
        Some(digits) if lowered.ends_with('k') => (digits, 1_000.0),
        Some(digits) => (digits, 1_000_000.0),
        None => (lowered.as_str(), 1.0),
    };
    match digits.parse::<f64>() {
        Ok(number) if number > 0.0 && number * unit >= 1.0 && number * unit < 1e15 => {
            Ok((number * unit) as u64)
        }
        _ => Err(format!(
            "--{name} takes a number above zero, such as 5, 200k or 1.5m, not '{written}'."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static MODEL: Flag = option("model", Some('m'), "MODEL", "Which model");
    static QUIET: Flag = switch("quiet", Some('q'), "Say less");

    fn read(args: &[&str]) -> Result<Parsed, String> {
        parse(&[&MODEL, &QUIET], args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn flags_and_words_come_in_any_order() {
        let parsed = read(&[
            "a", "--model", "x", "b", "-q", "-1.5", "-", "--", "-m", "--no",
        ]);
        let parsed = parsed.expect("it is well formed");
        assert_eq!(parsed.words, ["a", "b", "-1.5", "-", "-m", "--no"]);
        assert!(parsed.has("quiet"));
        assert_eq!(parsed.last("model"), Some("x"));
    }

    #[test]
    fn a_value_is_taken_from_the_next_word_or_from_the_same_one() {
        for args in [
            &["--model", "o/x=1"][..],
            &["--model=o/x=1"],
            &["-m", "o/x=1"],
            &["-mo/x=1"],
            &["-m=o/x=1"],
        ] {
            assert_eq!(read(args).expect("ok").last("model"), Some("o/x=1"));
        }
        let twice = read(&["-m", "a", "-m", "b"]).expect("ok");
        assert_eq!(twice.all("model").collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(twice.last("model"), Some("b"));
    }

    #[test]
    fn a_mistake_is_answered_with_what_to_write() {
        for (args, expected) in [
            (&["--modle", "x"][..], "Did you mean --model?"),
            (&["--zebra"], "There is no option --zebra. Put -- before"),
            (&["-x"], "There is no option -x."),
            (&["--model"], "--model needs a value: --model MODEL"),
            (&["--quiet=yes"], "--quiet takes no value"),
        ] {
            let error = read(args).expect_err("it is a mistake");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_large_number_can_be_written_the_way_it_is_said() {
        let read = |written| count(written, "budget");
        assert_eq!(read("5"), Ok(5));
        assert_eq!(read("200k"), Ok(200_000));
        assert_eq!(read("1.5M"), Ok(1_500_000));
        assert_eq!(read("1_000"), Ok(1_000));
        for wrong in ["", "0", "-1", "k", "many", "1g", "0.2", "inf", "nan"] {
            assert!(read(wrong).unwrap_err().contains("--budget"), "{wrong}");
        }
    }
}
