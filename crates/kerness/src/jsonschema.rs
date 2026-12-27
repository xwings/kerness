//! JSON Schema strictness and argument validation.
//!
//! Two jobs that look related and are not. [`ensure_strict`] rewrites a schema
//! so a provider's strict mode will accept it. [`validate_arguments`] checks
//! what a model actually sent. The second catches the mistakes models make, and
//! is not a conforming JSON Schema validator.

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::pyfmt::{repr as py_repr, repr_str as py_repr_str};

/// Rewrite *schema* in place to satisfy strict-mode requirements.
///
/// Sets `additionalProperties: false` on every object, promotes every declared
/// property to `required`, inlines single-element `allOf` and `$ref` siblings,
/// and drops null defaults.
pub fn ensure_strict(schema: &mut Value) -> Result<()> {
    let root = schema.clone();
    strict(schema, &[], &root)
}

/// `path` is a breadcrumb used in error messages; `root` is the original
/// document that `$ref`s resolve against.
fn strict(schema: &mut Value, path: &[String], root: &Value) -> Result<()> {
    if !schema.is_object() {
        return Err(Error::session(format!(
            "Expected {} to be a dictionary; path={}",
            py_repr(schema),
            render_path(path)
        )));
    }
    let object = schema.as_object_mut().expect("checked a statement ago");

    for container in ["$defs", "definitions"] {
        if let Some(Value::Object(entries)) = object.get_mut(container) {
            let names: Vec<String> = entries.keys().cloned().collect();
            for name in names {
                let child = entries.get_mut(&name).expect("key just enumerated");
                strict(child, &extend(path, &[container, &name]), root)?;
            }
        }
    }

    if object.get("type") == Some(&Value::String("object".into()))
        && !object.contains_key("additionalProperties")
    {
        object.insert("additionalProperties".into(), Value::Bool(false));
    }

    if let Some(Value::Object(properties)) = object.get("properties") {
        let names: Vec<String> = properties.keys().cloned().collect();
        object.insert(
            "required".into(),
            Value::Array(names.iter().cloned().map(Value::String).collect()),
        );
        let Some(Value::Object(properties)) = object.get_mut("properties") else {
            unreachable!("properties was an object a statement ago");
        };
        for name in names {
            let child = properties.get_mut(&name).expect("key just enumerated");
            strict(child, &extend(path, &["properties", &name]), root)?;
        }
    }

    if matches!(object.get("items"), Some(Value::Object(_))) {
        let items = object.get_mut("items").expect("just matched");
        strict(items, &extend(path, &["items"]), root)?;
    }

    if matches!(object.get("anyOf"), Some(Value::Array(_))) {
        let Some(Value::Array(variants)) = object.get_mut("anyOf") else {
            unreachable!("anyOf was an array a statement ago");
        };
        let mut variants = std::mem::take(variants);
        for (index, variant) in variants.iter_mut().enumerate() {
            strict(variant, &extend(path, &["anyOf", &index.to_string()]), root)?;
        }
        object.insert("anyOf".into(), Value::Array(variants));
    }

    if matches!(object.get("allOf"), Some(Value::Array(_))) {
        let Some(Value::Array(entries)) = object.get_mut("allOf") else {
            unreachable!("allOf was an array a statement ago");
        };
        let mut entries = std::mem::take(entries);
        for (index, entry) in entries.iter_mut().enumerate() {
            strict(entry, &extend(path, &["allOf", &index.to_string()]), root)?;
        }
        if entries.len() == 1 {
            // A single-element allOf says nothing a merge does not say, and
            // strict mode rejects the wrapper.
            let Some(Value::Object(only)) = entries.into_iter().next() else {
                return Err(Error::session(format!(
                    "Expected allOf entry to be a dictionary; path={}",
                    render_path(&extend(path, &["allOf", "0"]))
                )));
            };
            for (key, value) in only {
                object.insert(key, value);
            }
            object.remove("allOf");
        } else {
            object.insert("allOf".into(), Value::Array(entries));
        }
    }

    if object.get("default") == Some(&Value::Null) {
        object.remove("default");
    }

    // A `$ref` with siblings is not legal strict mode: the siblings are
    // silently ignored by some validators and rejected by others. Inline the
    // target and let the siblings win, then re-run over the merged result.
    let inline = match object.get("$ref") {
        Some(Value::String(reference)) if !reference.is_empty() && object.len() > 1 => {
            Some(reference.clone())
        }
        _ => None,
    };
    if let Some(reference) = inline {
        let resolved = resolve_ref(root, &reference)?;
        let Value::Object(resolved) = resolved else {
            return Err(Error::session(format!(
                "Expected `$ref: {reference}` to resolved to a dictionary but got {resolved}"
            )));
        };
        for (key, value) in resolved {
            object.entry(key).or_insert(value);
        }
        object.remove("$ref");
        return strict(schema, path, root);
    }

    Ok(())
}

fn resolve_ref(root: &Value, reference: &str) -> Result<Value> {
    let Some(rest) = reference.strip_prefix("#/") else {
        return Err(Error::session(format!(
            "Unexpected $ref format '{reference}'; Does not start with #/"
        )));
    };
    let mut resolved = root;
    for key in rest.split('/') {
        let next = resolved.get(key).ok_or_else(|| {
            Error::session(format!("unresolvable $ref {reference}: no key '{key}'"))
        })?;
        if !next.is_object() {
            return Err(Error::session(format!(
                "encountered non-dictionary entry while resolving {reference} - {resolved}"
            )));
        }
        resolved = next;
    }
    Ok(resolved.clone())
}

fn extend(path: &[String], parts: &[&str]) -> Vec<String> {
    let mut out = path.to_vec();
    out.extend(parts.iter().map(|p| (*p).to_string()));
    out
}

/// The breadcrumb as a tuple literal, which is how the message carrying it
/// reads.
fn render_path(path: &[String]) -> String {
    let parts: Vec<String> = path.iter().map(|p| py_repr_str(p)).collect();
    match parts.len() {
        0 => "()".into(),
        1 => format!("({},)", parts[0]),
        _ => format!("({})", parts.join(", ")),
    }
}

/// Validate tool-call *arguments* against a `parameters` schema.
///
/// Checks what is required, what is not expected where `additionalProperties`
/// is `false`, types, and `enum` membership, in lists and objects within the
/// arguments as well. Returns human-readable messages, empty when valid: the
/// dispatcher hands these straight back to the model, so they read as
/// instructions rather than as validator output.
///
/// A keyword it does not know is one it says nothing about. The tool has the
/// last word, and refusing what it would have taken is the worse mistake.
pub fn validate_arguments(schema: &Value, arguments: &Map<String, Value>) -> Vec<String> {
    let mut errors = Vec::new();
    let mut check = Check {
        root: schema,
        left: MAX_CHECKS,
        errors: &mut errors,
    };
    check.members(schema, arguments, None, 0);
    errors
}

/// Values that are looked at for one call. A schema can come from a server
/// somebody else runs, and refer to itself in ways that never come to an end.
const MAX_CHECKS: usize = 20_000;
/// How far down it goes, for the same reason.
const MAX_DEPTH: usize = 64;
/// Mistakes that are pointed out at a time. A list of a thousand wrong items is
/// one mistake, and a few of them are enough to see it.
const MAX_ERRORS: usize = 10;

struct Check<'a> {
    /// What a `$ref` is looked up in.
    root: &'a Value,
    left: usize,
    errors: &'a mut Vec<String>,
}

impl Check<'_> {
    /// Check the members of an object that is called *name*, or of the arguments
    /// themselves.
    fn members(
        &mut self,
        schema: &Value,
        object: &Map<String, Value>,
        name: Option<&str>,
        depth: usize,
    ) {
        let called = |key: &str| match name {
            Some(name) => format!("{name}.{key}"),
            None => key.to_string(),
        };
        for key in schema["required"].as_array().into_iter().flatten() {
            if let Some(key) = key.as_str().filter(|key| !object.contains_key(*key)) {
                let missing = format!("missing required argument '{}'", called(key));
                self.errors.push(missing);
            }
        }
        let others = &schema["additionalProperties"];
        for (key, value) in object {
            if let Some(property) = schema["properties"].get(key) {
                self.value(property, value, &called(key), depth + 1);
            } else if schema.get("patternProperties").is_some() {
                continue;
            } else if others == &Value::Bool(false) {
                let unexpected = format!("unexpected argument '{}'", called(key));
                self.errors.push(unexpected);
            } else {
                self.value(others, value, &called(key), depth + 1);
            }
        }
    }

    fn value(&mut self, schema: &Value, value: &Value, name: &str, depth: usize) {
        if depth > MAX_DEPTH || self.left == 0 || self.errors.len() >= MAX_ERRORS {
            return;
        }
        self.left -= 1;
        let root = self.root;
        if let Some(target) = target(root, schema) {
            self.value(target, value, name, depth + 1);
        }
        let types = types(schema);
        if !types.is_empty() && !types.iter().any(|expected| type_matches(value, expected)) {
            self.errors.push(format!(
                "argument '{name}' must be {}, got {}",
                types.join(" or "),
                type_name(value)
            ));
            // Whatever else is wrong with it follows from that.
            return;
        }
        if let Some(only) = schema.get("const").filter(|only| !equal(only, value)) {
            self.errors.push(format!(
                "argument '{name}' must be {}, got {}",
                py_repr(only),
                py_repr(value)
            ));
        }
        if let Some(choices) = schema["enum"].as_array().filter(|list| !list.is_empty()) {
            if !choices.iter().any(|choice| equal(choice, value)) {
                self.errors.push(format!(
                    "argument '{name}' must be one of {}, got {}",
                    py_repr(&schema["enum"]),
                    py_repr(value)
                ));
            }
        }
        for part in schema["allOf"].as_array().into_iter().flatten() {
            self.value(part, value, name, depth + 1);
        }
        for either in ["anyOf", "oneOf"] {
            if let Some(kinds) = schema[either].as_array().filter(|list| !list.is_empty()) {
                self.either(kinds, value, name, depth + 1);
            }
        }
        match value {
            Value::Object(object) => self.members(schema, object, Some(name), depth),
            Value::Array(items) => {
                let first = schema["prefixItems"].as_array();
                let first = first.map_or(&[][..], Vec::as_slice);
                let length = items.len() as u64;
                let least = schema["minItems"].as_u64().unwrap_or(0);
                let most = schema["maxItems"].as_u64().unwrap_or(u64::MAX);
                if !(least..=most).contains(&length) {
                    let wanted = match (least, most) {
                        (least, most) if least == most => format!("{least}"),
                        (least, _) if length < least => format!("at least {least}"),
                        (_, most) => format!("at most {most}"),
                    };
                    self.errors.push(format!(
                        "argument '{name}' must have {wanted} items, got {length}"
                    ));
                }
                for (index, item) in items.iter().enumerate() {
                    let schema = first.get(index).unwrap_or(&schema["items"]);
                    self.value(schema, item, &format!("{name}[{index}]"), depth + 1);
                }
            }
            _ => {}
        }
    }

    /// Check a value that may be any of *kinds*. When it is none of them, what
    /// is wrong with it is said for the one it comes closest to.
    fn either(&mut self, kinds: &[Value], value: &Value, name: &str, depth: usize) {
        let mut closest: Option<Vec<String>> = None;
        for kind in kinds {
            let mut errors = Vec::new();
            let mut check = Check {
                root: self.root,
                left: self.left,
                errors: &mut errors,
            };
            check.value(kind, value, name, depth);
            self.left = check.left;
            if errors.is_empty() {
                return;
            }
            let types = types(target(self.root, kind).unwrap_or(kind));
            let meant = types.iter().any(|expected| type_matches(value, expected));
            let known = closest.as_ref().map_or(usize::MAX, Vec::len);
            if meant && errors.len() < known {
                closest = Some(errors);
            }
        }
        let wanted = || {
            let mut wanted = Vec::new();
            for kind in kinds {
                let kind = target(self.root, kind).unwrap_or(kind);
                match types(kind).as_slice() {
                    [] => return None,
                    types => wanted.extend(types.iter().map(|name| name.to_string())),
                }
            }
            wanted.dedup();
            Some(wanted.join(" or "))
        };
        let errors = closest.unwrap_or_else(|| {
            vec![match wanted() {
                Some(wanted) => {
                    let got = type_name(value);
                    format!("argument '{name}' must be {wanted}, got {got}")
                }
                None => format!("argument '{name}' is none of the kinds it can be"),
            }]
        });
        self.errors.extend(errors);
    }
}

/// What *schema* refers to, where that is within the same document.
fn target<'a>(root: &'a Value, schema: &Value) -> Option<&'a Value> {
    root.pointer(schema["$ref"].as_str()?.strip_prefix('#')?)
}

/// The types *schema* names, of which there can be several.
fn types(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(name) => vec![name],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        // JSON has no boolean-as-number, whatever the host language thinks.
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        // Unknown type keyword — do not reject.
        _ => true,
    }
}

/// The type name the validation message promises.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Equality over JSON values, as `enum` membership needs it: `1` and `1.0`
/// are the same number, and `true` matches `1`.
fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => a == b,
        },
        (Value::Bool(a), Value::Number(b)) | (Value::Number(b), Value::Bool(a)) => {
            b.as_f64() == Some(if *a { 1.0 } else { 0.0 })
        }
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value
            .as_object()
            .cloned()
            .expect("test arguments are objects")
    }

    #[test]
    fn a_closed_empty_object_rejects_every_argument() {
        let schema = json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        });
        assert_eq!(
            validate_arguments(&schema, &args(json!({"surprise": 1}))),
            vec!["unexpected argument 'surprise'".to_string()]
        );
    }

    #[test]
    fn required_and_type_failures_read_as_instructions() {
        let schema = json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"],
        });
        assert_eq!(
            validate_arguments(&schema, &args(json!({}))),
            vec!["missing required argument 'command'".to_string()]
        );
        assert_eq!(
            validate_arguments(&schema, &args(json!({"command": 7}))),
            vec!["argument 'command' must be string, got int".to_string()]
        );
    }

    #[test]
    fn a_boolean_is_not_a_number() {
        let schema = json!({"properties": {"n": {"type": "integer"}}});
        assert_eq!(
            validate_arguments(&schema, &args(json!({"n": true}))),
            vec!["argument 'n' must be integer, got bool".to_string()]
        );
    }

    #[test]
    fn enum_failures_quote_the_choices_the_way_python_would() {
        let schema = json!({"properties": {"mode": {"enum": ["fast", "slow"]}}});
        assert_eq!(
            validate_arguments(&schema, &args(json!({"mode": "medium"}))),
            vec!["argument 'mode' must be one of ['fast', 'slow'], got 'medium'".to_string()]
        );
    }

    #[test]
    fn what_is_inside_of_an_argument_is_checked_as_well() {
        let schema = json!({
            "$defs": {"Point": {
                "type": "object",
                "properties": {"x": {"type": "number"}, "tag": {"enum": ["a", "b"]}},
                "required": ["x"],
                "additionalProperties": false,
            }},
            "properties": {
                "points": {"type": "array", "items": {"$ref": "#/$defs/Point"}, "maxItems": 3},
                "pair": {
                    "type": "array",
                    "prefixItems": [{"type": "string"}, {"type": "integer"}],
                    "minItems": 2,
                    "maxItems": 2,
                },
                "counts": {"type": "object", "additionalProperties": {"type": "integer"}},
                "note": {"type": ["string", "null"]},
                "where": {"anyOf": [{"$ref": "#/$defs/Point"}, {"type": "string"}]},
                "both": {"allOf": [{"type": "string"}, {"enum": ["yes", "no"]}]},
                "pet": {"oneOf": [
                    {"type": "object", "required": ["kind", "lives"], "properties": {
                        "kind": {"const": "cat"}, "lives": {"type": "integer"},
                    }},
                    {"type": "object", "required": ["kind", "barks"], "properties": {
                        "kind": {"const": "dog"}, "barks": {"type": "boolean"},
                    }},
                ]},
            },
        });
        let wrong = |arguments: Value| validate_arguments(&schema, &args(arguments));
        for fine in [
            json!({"points": [{"x": 1}, {"x": 1.5, "tag": "a"}], "pair": ["a", 1]}),
            json!({"counts": {"a": 1, "b": 2}, "note": null, "both": "yes"}),
            json!({"note": "here", "where": "there"}),
            json!({"where": {"x": 3}, "pet": {"kind": "dog", "barks": true}}),
        ] {
            assert_eq!(wrong(fine.clone()), Vec::<String>::new(), "{fine}");
        }
        for (arguments, said) in [
            (
                json!({"points": [{"x": 1}, {"x": "one"}]}),
                "argument 'points[1].x' must be number, got str",
            ),
            (
                json!({"points": [{"tag": "a"}]}),
                "missing required argument 'points[0].x'",
            ),
            (
                json!({"points": [{"x": 1, "y": 2}]}),
                "unexpected argument 'points[0].y'",
            ),
            (
                json!({"points": [{"x": 1, "tag": "c"}]}),
                "argument 'points[0].tag' must be one of ['a', 'b'], got 'c'",
            ),
            (
                json!({"points": [{"x": 1}, {"x": 1}, {"x": 1}, {"x": 1}]}),
                "argument 'points' must have at most 3 items, got 4",
            ),
            (
                json!({"pair": ["a", "b"]}),
                "argument 'pair[1]' must be integer, got str",
            ),
            (
                json!({"pair": ["a"]}),
                "argument 'pair' must have 2 items, got 1",
            ),
            (
                json!({"counts": {"a": "many"}}),
                "argument 'counts.a' must be integer, got str",
            ),
            (
                json!({"note": 3}),
                "argument 'note' must be string or null, got int",
            ),
            // It was meant to be the one that is an object.
            (
                json!({"where": {"x": "one"}}),
                "argument 'where.x' must be number, got str",
            ),
            (
                json!({"where": 3}),
                "argument 'where' must be object or string, got int",
            ),
            (
                json!({"both": "maybe"}),
                "argument 'both' must be one of ['yes', 'no'], got 'maybe'",
            ),
            // Two are, and this is no cat.
            (
                json!({"pet": {"kind": "dog", "barks": "loud"}}),
                "argument 'pet.barks' must be boolean, got str",
            ),
        ] {
            assert_eq!(wrong(arguments.clone()), [said], "{arguments}");
        }
        assert_eq!(
            wrong(json!({"pet": {"kind": "cow"}}))[0],
            "missing required argument 'pet.lives'"
        );
        let many: Vec<Value> = (0..1_000).map(|_| json!("no point")).collect();
        let schema = json!({"properties": {"points": {"items": {"type": "integer"}}}});
        let said = validate_arguments(&schema, &args(json!({"points": many})));
        assert_eq!(said.len(), MAX_ERRORS);
    }

    #[test]
    fn what_a_schema_says_in_words_not_known_here_is_left_to_the_tool() {
        let schema = json!({
            "properties": {
                "a": {"$ref": "https://example.com/a.json"},
                "b": {"type": "quaternion", "multipleOf": 7},
                "c": {"$ref": "#/nowhere"},
                "d": {"items": [{"type": "string"}]},
                "e": {"type": "object", "patternProperties": {"^x-": {}},
                      "additionalProperties": false},
            },
        });
        let arguments = json!({"a": 1, "b": 2, "c": 3, "d": [4], "e": {"x-y": 5}, "f": 6});
        assert_eq!(
            validate_arguments(&schema, &args(arguments)),
            Vec::<String>::new()
        );
        for nonsense in [
            json!(null),
            json!([]),
            json!({"properties": [], "required": "a"}),
        ] {
            let arguments = args(json!({"a": 1}));
            assert_eq!(
                validate_arguments(&nonsense, &arguments),
                Vec::<String>::new()
            );
        }
    }

    /// It takes no more than one hostile server to send one.
    #[test]
    fn a_schema_that_goes_round_in_circles_comes_to_an_end() {
        let schema = json!({
            "properties": {
                "a": {"$ref": "#/properties/a"},
                "b": {"anyOf": [{"$ref": "#/properties/b"}, {"$ref": "#/properties/b"}]},
                "c": {"allOf": [{"$ref": "#/properties/c"}, {"$ref": "#/properties/c"}]},
            },
        });
        validate_arguments(&schema, &args(json!({"a": 1, "b": 1, "c": 1})));

        // One that a value brings to an end is an ordinary tree.
        let tree = json!({
            "$defs": {"Node": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                },
            }},
            "properties": {"root": {"$ref": "#/$defs/Node"}},
        });
        let arguments =
            json!({"root": {"name": "a", "children": [{"name": "b", "children": [{"name": 1}]}]}});
        assert_eq!(
            validate_arguments(&tree, &args(arguments)),
            ["argument 'root.children[0].children[0].name' must be string, got int"]
        );
    }

    #[test]
    fn strict_closes_objects_and_requires_every_property() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "default": null},
                "b": {"type": "object", "properties": {"c": {"type": "integer"}}},
            },
        });
        ensure_strict(&mut schema).expect("valid schema");
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["a", "b"]));
        assert!(schema["properties"]["a"].get("default").is_none());
        assert_eq!(
            schema["properties"]["b"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(schema["properties"]["b"]["required"], json!(["c"]));
    }

    #[test]
    fn a_single_element_all_of_is_inlined() {
        let mut schema = json!({
            "allOf": [{"type": "object", "properties": {"x": {"type": "string"}}}],
        });
        ensure_strict(&mut schema).expect("valid schema");
        assert!(schema.get("allOf").is_none());
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["required"], json!(["x"]));
    }

    #[test]
    fn a_ref_with_siblings_is_inlined_and_the_siblings_win() {
        let mut schema = json!({
            "$defs": {"Inner": {"type": "object", "properties": {"x": {"type": "string"}}}},
            "$ref": "#/$defs/Inner",
            "description": "mine",
        });
        ensure_strict(&mut schema).expect("valid schema");
        assert!(schema.get("$ref").is_none());
        assert_eq!(schema["description"], json!("mine"));
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["additionalProperties"], json!(false));
    }

    #[test]
    fn a_non_object_schema_is_refused() {
        let mut schema = json!([1, 2, 3]);
        assert!(ensure_strict(&mut schema).is_err());
    }
}
