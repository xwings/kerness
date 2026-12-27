//! Reading the declared result out of a closing reply, and checking it.
//!
//! Independent of the legacy coercion adapter: what a reply holds is compared
//! with the harness's `result:` as it stands, and nothing is bent to fit.

use std::fmt;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::harness::{ResultField, ResultType};

/// Strict results retain supplied values and report contract errors. Coercion
/// is available explicitly for compatibility with `Session::run`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultValidation {
    #[default]
    Strict,
    LegacyCoercion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResultIssue {
    MissingResult,
    MalformedResult { message: String },
    MissingField { field: String },
    WrongType { field: String, expected: String },
    UnexpectedField { field: String },
}

/// Said to the model that has to put it right as well as to the reader of a
/// failed run, so each names the field and what it should have been.
impl fmt::Display for ResultIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResultIssue::MissingResult => f.write_str("there is no JSON block"),
            ResultIssue::MalformedResult { message } => {
                write!(f, "the JSON block cannot be read: {message}")
            }
            ResultIssue::MissingField { field } => write!(f, "'{field}' is missing"),
            ResultIssue::WrongType { field, expected } => {
                write!(f, "'{field}' must be of type {expected}")
            }
            ResultIssue::UnexpectedField { field } => {
                write!(f, "'{field}' was not asked for")
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultDiagnostics {
    /// Whether every declared field is there and of its type. One too many is an
    /// issue all the same, but no reason to refuse the rest or to ask again: it
    /// is left out of what a model reports.
    pub valid: bool,
    pub issues: Vec<ResultIssue>,
}

impl fmt::Display for ResultDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, issue) in self.issues.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            issue.fmt(f)?;
        }
        Ok(())
    }
}

pub(crate) fn validate(value: &Value, fields: &[ResultField]) -> ResultDiagnostics {
    let mut issues = Vec::new();
    let Some(values) = value.as_object() else {
        return ResultDiagnostics {
            valid: false,
            issues: vec![ResultIssue::MalformedResult {
                message: "Result must be a JSON object.".into(),
            }],
        };
    };
    for field in fields {
        let Some(value) = values.get(&field.name) else {
            issues.push(ResultIssue::MissingField {
                field: field.name.clone(),
            });
            continue;
        };
        let correct = match field.result_type() {
            ResultType::Bool => value.is_boolean(),
            ResultType::Int => value.is_i64() || value.is_u64(),
            ResultType::Float => value.is_number(),
            ResultType::Str => value.is_string(),
            ResultType::List => value.is_array(),
            ResultType::Dict => value.is_object(),
        };
        if !correct {
            issues.push(ResultIssue::WrongType {
                field: field.name.clone(),
                expected: field.type_name.clone(),
            });
        }
    }
    if !fields.is_empty() {
        for name in values.keys() {
            if !fields.iter().any(|field| field.name == *name) {
                issues.push(ResultIssue::UnexpectedField {
                    field: name.clone(),
                });
            }
        }
    }
    let harmless = |issue: &ResultIssue| matches!(issue, ResultIssue::UnexpectedField { .. });
    ResultDiagnostics {
        valid: issues.iter().all(harmless),
        issues,
    }
}

/// Nothing but what was declared.
fn declared(mut object: Map<String, Value>, fields: &[ResultField]) -> Map<String, Value> {
    object.retain(|name, _| fields.iter().any(|field| field.name == *name));
    object
}

/// What a block held: the object, or why it could not be read.
type Block = Result<Map<String, Value>, String>;

/// The last JSON object a reply closes with, and the text it takes up, fence
/// included.
///
/// The last, because an answer may show JSON of its own before the block that
/// reports the result. Each candidate is read as JSON rather than cut at the
/// next fence: a field may hold Markdown with fences in it.
fn last_object(text: &str) -> Option<(Range<usize>, Block)> {
    let mut broken = None;
    let mut opened = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let label = line.trim().to_ascii_lowercase();
        if label == "```json" || label == "```" {
            let body = at + line.len();
            if text[body..].trim_start().starts_with('{') {
                opened.push((at, body));
            }
        }
        at += line.len();
    }
    for (start, body) in opened.into_iter().rev() {
        match read_object(&text[body..]) {
            Ok((object, length)) => {
                let mut end = body + length;
                let rest = &text[end..];
                if rest.trim_start().starts_with("```") {
                    end += rest.len() - rest.trim_start().len() + 3;
                }
                return Some((start..end, Ok(object)));
            }
            Err(message) if broken.is_none() => broken = Some((start..text.len(), Err(message))),
            Err(_) => {}
        }
    }
    if broken.is_some() {
        return broken;
    }
    // Without a fence, only an object the reply ends on counts as its result.
    let mut unread = None;
    for (start, _) in text.match_indices('{') {
        match read_object(&text[start..]) {
            Ok((object, length)) if text[start + length..].trim().is_empty() => {
                return Some((start..text.len(), Ok(object)));
            }
            Ok(_) => {}
            Err(message) if unread.is_none() => {
                unread = Some((start..text.len(), Err(message)));
            }
            Err(_) => {}
        }
    }
    unread
}

/// Read one JSON object off the front of *text*, and how many bytes it took.
fn read_object(text: &str) -> Result<(Map<String, Value>, usize), String> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Map<String, Value>>();
    match values.next() {
        Some(Ok(object)) => Ok((object, values.byte_offset())),
        Some(Err(error)) => Err(error.to_string()),
        None => Err("it is empty".to_string()),
    }
}

/// Take the declared result out of *text*: its fields, and the text without the
/// block that held them. `None` when none was declared, there is none, or it
/// does not fit.
pub(crate) fn take(text: &str, fields: &[ResultField]) -> Option<(Map<String, Value>, String)> {
    if fields.is_empty() {
        return None;
    }
    let (range, object) = last_object(text)?;
    let object = Value::Object(object.ok()?);
    if !validate(&object, fields).valid {
        return None;
    }
    let rest = format!("{}{}", &text[..range.start], &text[range.end..]);
    let Value::Object(object) = object else {
        unreachable!("built as an object just above")
    };
    Some((declared(object, fields), rest.trim().to_string()))
}

pub(crate) fn parse(text: &str, fields: &[ResultField]) -> (Map<String, Value>, ResultDiagnostics) {
    if fields.is_empty() {
        return (
            Map::new(),
            ResultDiagnostics {
                valid: true,
                issues: Vec::new(),
            },
        );
    }
    let issue = match last_object(text) {
        Some((_, Ok(object))) => {
            let diagnostics = validate(&Value::Object(object.clone()), fields);
            return (declared(object, fields), diagnostics);
        }
        Some((_, Err(message))) => ResultIssue::MalformedResult { message },
        None => ResultIssue::MissingResult,
    };
    (
        Map::new(),
        ResultDiagnostics {
            valid: false,
            issues: vec![issue],
        },
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn field(name: &str, type_name: &str) -> ResultField {
        ResultField {
            name: name.to_string(),
            type_name: type_name.to_string(),
            description: String::new(),
        }
    }

    #[test]
    fn the_result_is_the_last_block_and_not_the_first() {
        let text = "Set it like this:\n\n```json\n{\"port\": 80}\n```\n\nDone.\n\n\
                    ```json\n{\"ok\": true}\n```\n";
        let (fields, rest) = take(text, &[field("ok", "bool")]).expect("the last block fits");
        assert_eq!(Value::Object(fields), json!({"ok": true}));
        // The example is part of the answer, so it stays where it was.
        assert!(rest.contains("{\"port\": 80}"), "{rest}");
        assert!(rest.ends_with("Done."), "{rest}");
    }

    #[test]
    fn a_field_may_hold_fenced_markdown() {
        let block = json!({"patch": "Use:\n```rust\nfn main() {}\n```\nThen stop."});
        let text = format!("Here.\n```json\n{block}\n```\nThat is all.");
        let (fields, rest) = take(&text, &[field("patch", "str")]).expect("one value, read whole");
        assert_eq!(Value::Object(fields), block);
        assert_eq!(rest, "Here.\n\nThat is all.");
    }

    #[test]
    fn a_bare_object_counts_only_where_the_reply_ends_on_it() {
        let shape = [field("ok", "bool")];
        assert!(take("All good. {\"ok\": true}", &shape).is_some());
        assert!(take("{\"ok\": true}", &shape).is_some());
        assert!(take("I set {\"ok\": true} in the file.", &shape).is_none());
        assert!(take("I moved {braces} around.", &shape).is_none());
    }

    #[test]
    fn every_issue_names_what_would_put_it_right() {
        let shape = [field("ok", "bool"), field("notes", "list")];
        let said = |text: &str| parse(text, &shape).1.to_string();
        assert_eq!(said("Nothing."), "there is no JSON block");
        assert!(said("```json\n{bad}\n```").starts_with("the JSON block cannot be read: "));
        assert_eq!(
            said("```json\n{\"ok\": \"yes\", \"extra\": 1}\n```"),
            "'ok' must be of type bool; 'notes' is missing; 'extra' was not asked for"
        );
        assert!(
            parse("```json\n{\"ok\": true, \"notes\": []}\n```", &shape)
                .1
                .valid
        );
    }

    #[test]
    fn a_field_too_many_is_mentioned_and_costs_nothing() {
        let shape = [field("ok", "bool")];
        let text = "Done.\n```json\n{\"ok\": true, \"mood\": \"good\"}\n```";
        let (fields, diagnostics) = parse(text, &shape);
        assert_eq!(Value::Object(fields), json!({"ok": true}));
        assert!(diagnostics.valid);
        assert_eq!(diagnostics.to_string(), "'mood' was not asked for");
        let (fields, rest) = take(text, &shape).expect("it fits");
        assert_eq!(Value::Object(fields), json!({"ok": true}));
        assert_eq!(rest, "Done.");
    }
}
