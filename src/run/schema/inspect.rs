use rmcp::model::{JsonObject, PromptArgument};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    String,
    Integer,
    Number,
    Boolean,
    Json { permits_string: bool },
}

impl Kind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Kind::String => "string",
            Kind::Integer => "integer",
            Kind::Number => "number",
            Kind::Boolean => "boolean",
            Kind::Json { .. } => "json",
        }
    }
}

fn primary(schema: &Value) -> Option<&str> {
    match schema.get("type") {
        Some(Value::String(kind)) => Some(kind),
        Some(Value::Array(kinds)) => {
            let mut non_null = kinds
                .iter()
                .filter_map(Value::as_str)
                .filter(|kind| *kind != "null");
            let first = non_null.next()?;
            non_null.next().is_none().then_some(first)
        }
        _ => None,
    }
}

fn union(schema: &Value) -> Vec<&Value> {
    ["anyOf", "oneOf"]
        .into_iter()
        .filter_map(|key| schema.get(key).and_then(Value::as_array))
        .flatten()
        .collect()
}

fn permits_string(schema: &Value) -> bool {
    let branches = union(schema);
    if !branches.is_empty() {
        return branches.into_iter().any(permits_string);
    }

    match schema.get("type") {
        None => true,
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "string"),
        Some(kind) => kind == "string",
    }
}

fn nullable(schema: &Value) -> Option<&Value> {
    if schema.get("allOf").is_some() || schema.get("$ref").is_some() {
        return None;
    }

    let mut branches = union(schema)
        .into_iter()
        .filter(|branch| branch.get("type").and_then(Value::as_str) != Some("null"));
    let only = branches.next()?;

    branches.next().is_none().then_some(only)
}

fn composite(schema: &Value) -> bool {
    ["anyOf", "oneOf", "allOf", "$ref"]
        .into_iter()
        .any(|key| schema.get(key).is_some())
}

pub(super) fn scalar(schema: &Value) -> Kind {
    if let Some(inner) = nullable(schema) {
        return scalar(inner);
    }

    let json = Kind::Json {
        permits_string: permits_string(schema),
    };
    if composite(schema) {
        return json;
    }

    match primary(schema) {
        Some("string") => Kind::String,
        Some("integer") => Kind::Integer,
        Some("number") => Kind::Number,
        Some("boolean") => Kind::Boolean,
        _ => json,
    }
}

pub(super) fn repeated(schema: &Value) -> Option<Kind> {
    if let Some(inner) = nullable(schema) {
        return repeated(inner);
    }

    if composite(schema) || primary(schema) != Some("array") {
        return None;
    }

    Some(schema.get("items").map_or(
        Kind::Json {
            permits_string: true,
        },
        scalar,
    ))
}

pub(super) fn flaggable(name: &str) -> bool {
    !(name.is_empty()
        || name == "help"
        || name.starts_with('-')
        || name.contains('=')
        || name
            .chars()
            .any(|character| character.is_whitespace() || character.is_control()))
}

pub(super) fn secret(schema: &Value) -> bool {
    if schema.get("writeOnly") == Some(&Value::Bool(true))
        || schema.get("format").and_then(Value::as_str) == Some("password")
    {
        return true;
    }

    nullable(schema).is_some_and(secret)
}

pub(super) fn properties(schema: &JsonObject) -> Vec<(&str, &Value)> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .iter()
                .map(|(name, value)| (name.as_str(), value))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn required(schema: &JsonObject) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

pub(super) fn coerce(kind: Kind, flag: &str, raw: &str) -> Result<Value, String> {
    let parsed = serde_json::from_str::<Value>(raw);

    match (kind, parsed) {
        (Kind::String, _) => Ok(Value::String(raw.to_owned())),
        (Kind::Boolean, _) => Ok(Value::Bool(raw == "true")),
        (Kind::Integer, Ok(Value::Number(number))) if number.is_i64() || number.is_u64() => {
            Ok(Value::Number(number))
        }
        (Kind::Integer, _) => Err(format!("--{flag} expects an integer")),
        (Kind::Number, Ok(Value::Number(number))) => Ok(Value::Number(number)),
        (Kind::Number, _) => Err(format!("--{flag} expects a number")),
        (Kind::Json { .. }, Ok(value)) => Ok(value),
        (Kind::Json { permits_string }, Err(_)) if permits_string => {
            Ok(Value::String(raw.to_owned()))
        }
        (Kind::Json { .. }, Err(_)) => Err(format!("--{flag} expects JSON")),
    }
}

pub(in crate::run) fn signature(schema: &JsonObject) -> String {
    let required = required(schema);
    let optional = properties(schema)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !required.contains(name))
        .map(|name| format!("[{name}]"));

    let mut parts: Vec<String> = required.iter().map(|name| (*name).to_owned()).collect();
    parts.extend(optional);
    parts.join(" ")
}

pub(in crate::run) fn prompt_schema(arguments: &[PromptArgument]) -> JsonObject {
    let properties: JsonObject = arguments
        .iter()
        .map(|argument| {
            let property =
                serde_json::json!({"type": "string", "description": argument.description});
            (argument.name.clone(), property)
        })
        .collect();

    let required: Vec<&str> = arguments
        .iter()
        .filter(|argument| argument.required == Some(true))
        .map(|argument| argument.name.as_str())
        .collect();

    let mut schema = JsonObject::new();
    schema.insert("type".into(), "object".into());
    schema.insert("properties".into(), Value::Object(properties));
    schema.insert("required".into(), serde_json::json!(required));
    schema
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::super::command::Target;
    use super::super::parse::{Parsed, parse};
    use super::*;

    fn target(schema: Value) -> Target {
        let Value::Object(schema) = schema else {
            panic!("schema fixtures are objects");
        };
        Target {
            usage: "mcp-relay run fx call tool".into(),
            about: "tool".into(),
            long_about: String::new(),
            output: vec!["result".into()],
            schema: Arc::new(schema),
        }
    }

    fn tokens(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn flags_of(schema: Value, values: &[&str]) -> Result<JsonObject, String> {
        match parse(&target(schema), tokens(values))? {
            Parsed::Args { flags, .. } => Ok(flags),
            Parsed::Help(_) => Err("help".into()),
        }
    }

    fn typed() -> Value {
        json!({"type": "object", "properties": {
            "text": {"type": "string"},
            "count": {"type": "integer"},
            "ratio": {"type": "number"},
            "flag": {"type": "boolean"},
            "tags": {"type": "array", "items": {"type": "integer"}},
            "config": {"type": "object"},
            "label": {"type": ["string", "null"]},
            "any": {},
            "mode": {"type": "string", "enum": ["fast", "slow"]},
            "repo_name": {"type": "string"}
        }})
    }

    #[test]
    fn prompt_arguments_become_a_string_schema() {
        let arguments: Vec<PromptArgument> = serde_json::from_value(json!([
            {"name": "name", "description": "Who", "required": true},
            {"name": "tone"}
        ]))
        .unwrap();

        let schema = prompt_schema(&arguments);
        assert_eq!(schema["required"], json!(["name"]));
        assert_eq!(schema["properties"]["name"]["type"], "string");
        assert_eq!(signature(&schema), "name [tone]");
    }

    #[test]
    fn values_are_coerced_by_schema_type() {
        let flags = flags_of(
            typed(),
            &[
                "--text",
                "42",
                "--count",
                "7",
                "--ratio",
                "1.5",
                "--tags",
                "1",
                "--tags",
                "2",
                "--config",
                "{\"a\":1}",
                "--label",
                "null",
                "--any",
                "plain",
                "--mode",
                "fast",
                "--repo-name",
                "x",
            ],
        )
        .unwrap();

        assert_eq!(
            Value::Object(flags),
            json!({"text": "42", "count": 7, "ratio": 1.5, "tags": [1, 2], "config": {"a": 1},
                   "label": "null", "any": "plain", "mode": "fast", "repo_name": "x"})
        );
    }

    #[test]
    fn malformed_numbers_are_rejected_naming_the_flag_only() {
        for (values, flag) in [
            (["--count", "1.5"], "--count"),
            (["--count", "secret-ish"], "--count"),
            (["--ratio", "zz9"], "--ratio"),
            (["--config", "{bad"], "--config"),
        ] {
            let error = flags_of(typed(), &values).unwrap_err();
            assert!(error.starts_with(flag), "{error}");
            assert!(!error.contains(values[1]), "{error}");
        }
    }

    #[test]
    fn nullable_unions_keep_the_inner_kind() {
        let schema = json!({"type": "object", "properties": {
            "label": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            "tags": {"oneOf": [{"type": "array", "items": {"type": "string"}}, {"type": "null"}]},
            "either": {"anyOf": [{"type": "string"}, {"type": "integer"}]}
        }});

        let flags = flags_of(
            schema,
            &[
                "--label", "12345", "--tags", "a", "--tags", "b", "--either", "7",
            ],
        )
        .unwrap();

        assert_eq!(
            Value::Object(flags),
            json!({"label": "12345", "tags": ["a", "b"], "either": 7})
        );

        let multi = json!({"type": "object", "properties": {
            "id": {"type": ["integer", "string"]},
            "token": {"anyOf": [{"type": "string", "writeOnly": true}, {"type": "null"}]}
        }});
        assert_eq!(
            flags_of(multi.clone(), &["--id", "ABC-123"]).unwrap()["id"],
            json!("ABC-123")
        );
        assert!(flags_of(multi, &["--token", "hunter2"]).is_err());
    }
}
