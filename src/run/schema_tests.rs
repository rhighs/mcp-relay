use super::*;
use crate::run::ops::prompt_schema;
use proptest::prelude::{any, proptest};
use rmcp::model::PromptArgument;
use serde_json::json;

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
fn booleans_accept_bare_equals_and_separate_forms() {
    for (values, expected) in [
        (vec!["--flag"], true),
        (vec!["--flag=false"], false),
        (vec!["--flag", "false"], false),
        (vec!["--flag", "true"], true),
    ] {
        let flags = flags_of(typed(), &values).unwrap();
        assert_eq!(flags["flag"], Value::Bool(expected), "{values:?}");
    }
    assert!(flags_of(typed(), &["--flag", "maybe"]).is_err());
}

#[test]
fn enums_and_unknown_flags_are_rejected() {
    assert!(flags_of(typed(), &["--mode", "medium"]).is_err());
    assert!(
        flags_of(typed(), &["--nope", "1"])
            .unwrap_err()
            .contains("--nope")
    );
}

#[test]
fn bodies_are_detected_and_must_be_objects() {
    let schema = typed();
    let parsed = parse(
        &target(schema.clone()),
        tokens(&["{\"text\":\"a\"}", "--count", "1"]),
    );
    assert!(matches!(
        parsed,
        Ok(Parsed::Args {
            body: Body::Inline(_),
            ..
        })
    ));
    let parsed = parse(&target(schema.clone()), tokens(&["-"]));
    assert!(matches!(
        parsed,
        Ok(Parsed::Args {
            body: Body::Stdin,
            ..
        })
    ));
    let parsed = parse(&target(schema.clone()), tokens(&["--count", "1"]));
    assert!(matches!(
        parsed,
        Ok(Parsed::Args {
            body: Body::Empty,
            ..
        })
    ));
    assert_eq!(object("[1]").unwrap_err(), "body must be a JSON object");
    assert_eq!(object("{x").unwrap_err(), "body is not valid JSON");
    let oversized = format!("{{\"text\":\"{}\"}}", "x".repeat(1024 * 1024));
    assert_eq!(object(&oversized).unwrap_err(), OVERSIZED);
    assert!(parse(&target(schema), tokens(&["{1}"])).is_err());
}

#[test]
fn flags_override_body_keys_and_required_is_checked_after_merge() {
    let schema = json!({"type": "object", "required": ["owner", "repo", "two words"],
        "properties": {"owner": {"type": "string"}, "repo": {"type": "string"}}});
    let Value::Object(schema) = schema else {
        panic!("object");
    };
    let mut body = JsonObject::new();
    body.insert("owner".into(), json!("body"));
    body.insert("two words".into(), json!(1));
    let mut flags = JsonObject::new();
    flags.insert("owner".into(), json!("flag"));
    flags.insert("repo".into(), json!("r"));
    let merged = merge(&schema, body, flags).unwrap();
    assert_eq!(merged["owner"], "flag");
    assert_eq!(
        merge(&schema, JsonObject::new(), JsonObject::new()).unwrap_err(),
        "missing required: --owner, --repo, two words"
    );
}

#[test]
fn names_that_cannot_be_flags_are_json_only() {
    let schema = json!({"type": "object", "properties": {
        "help": {"type": "string"}, "a=b": {"type": "string"}, "two words": {"type": "string"},
        "-x": {"type": "string"}, "": {"type": "string"}
    }});
    let Parsed::Help(help) = parse(&target(schema.clone()), tokens(&["--help"])).unwrap() else {
        panic!("expected help");
    };
    assert!(
        help.contains("JSON only: , -x, a=b, help, two words"),
        "{help}"
    );
    assert!(flags_of(schema, &["--a=b", "x"]).is_err());
}

#[test]
fn secrets_are_refused_in_flags_and_inline_bodies_but_not_stdin() {
    let schema = json!({"type": "object", "properties": {
        "token": {"type": "string", "writeOnly": true},
        "password": {"type": "string", "format": "password"}
    }});
    for name in ["token", "password"] {
        let flag = format!("--{name}");
        let message = format!("--{name} is secret: pass it in the stdin body (-)");
        assert_eq!(
            flags_of(schema.clone(), &[&flag, "hunter2"]).unwrap_err(),
            message
        );
        let inline = format!("{{\"{name}\":\"hunter2\"}}");
        let error = parse(&target(schema.clone()), tokens(&[&inline])).unwrap_err();
        assert_eq!(error, message);
    }
    let parsed = parse(&target(schema), tokens(&["-"]));
    assert!(matches!(
        parsed,
        Ok(Parsed::Args {
            body: Body::Stdin,
            ..
        })
    ));
}

#[test]
fn help_is_generated_from_the_schema() {
    let schema = json!({"type": "object", "required": ["text"], "properties": {
        "text": {"type": "string", "description": "Text to echo"},
        "count": {"type": "integer", "default": 3},
        "token": {"type": "string", "writeOnly": true}
    }});
    let Parsed::Help(help) = parse(&target(schema), tokens(&["--help"])).unwrap() else {
        panic!("expected help");
    };
    for expected in [
        "--text <string>",
        "Text to echo [required]",
        "--count <integer>",
        "[default: 3]",
        "[secret: stdin body only]",
        "Example: mcp-relay run fx call tool --text <string>",
        "Body: '<json object>' or - (stdin); flags override body keys",
        "Output schema: result",
    ] {
        assert!(help.contains(expected), "missing {expected} in {help}");
    }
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

proptest! {
    #[test]
    fn arbitrary_schemas_and_tokens_never_panic(
        names in proptest::collection::vec(".{0,12}", 0..6),
        kinds in proptest::collection::vec(0_usize..9, 0..6),
        values in proptest::collection::vec(".{0,16}", 0..8),
        flagged in any::<bool>(),
    ) {
        let types = [json!("string"), json!("integer"), json!("number"), json!("boolean"),
            json!("array"), json!("object"), json!(["string", "null"]), json!(null), json!(7)];
        let properties: serde_json::Map<String, Value> = names
            .iter()
            .zip(kinds.iter().cycle())
            .map(|(name, kind)| (name.clone(), json!({"type": types[*kind], "enum": [name, ""], "writeOnly": *kind == 3})))
            .collect();
        let schema = json!({"type": "object", "properties": properties, "required": names});
        let mut tokens: Vec<String> = Vec::new();
        for (index, value) in values.iter().enumerate() {
            if flagged && let Some(name) = names.get(index) {
                tokens.push(format!("--{name}"));
            }
            tokens.push(value.clone());
        }
        let _ = parse(&target(schema), tokens);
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
}

#[test]
fn hyphen_leading_values_are_accepted() {
    let flags = flags_of(
        typed(),
        &["--count", "-5", "--ratio", "-1.5", "--text", "-label:bug"],
    )
    .unwrap();
    assert_eq!(
        Value::Object(flags),
        json!({"count": -5, "ratio": -1.5, "text": "-label:bug"})
    );
}

#[test]
fn clap_errors_never_echo_values() {
    for values in [
        vec!["--text", "x", "stray-secret"],
        vec!["--mode", "stray-secret"],
        vec!["--nope=stray-secret"],
        vec!["--flag=stray-secret"],
    ] {
        let error = flags_of(typed(), &values).unwrap_err();
        assert!(!error.contains("stray-secret"), "{error}");
    }
    let error = flags_of(typed(), &["--mode", "medium"]).unwrap_err();
    assert!(
        error.contains("--mode") && error.contains("fast, slow"),
        "{error}"
    );
}

#[test]
fn merged_requests_that_would_overflow_the_relay_are_rejected() {
    let Value::Object(schema) = json!({"type": "object"}) else {
        panic!("object");
    };
    let mut body = JsonObject::new();
    body.insert("text".into(), json!("x".repeat(1024 * 1024 - 100)));
    assert_eq!(
        merge(&schema, body, JsonObject::new()).unwrap_err(),
        OVERSIZED
    );
}
