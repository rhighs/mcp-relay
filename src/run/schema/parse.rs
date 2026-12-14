use clap::ArgMatches;
use clap::error::ErrorKind;
use rmcp::model::JsonObject;
use serde_json::Value;

use super::super::exit::clap_message;
use super::command::{Target, command};
use super::inspect::{coerce, flaggable, properties, repeated, required, scalar, secret};

const RELAY_BODY_LIMIT: u64 = 1024 * 1024;

const ENVELOPE_OVERHEAD: u64 = 16 * 1024;

pub(in crate::run) const MAX_BODY: u64 = RELAY_BODY_LIMIT - ENVELOPE_OVERHEAD;

pub(in crate::run) const OVERSIZED: &str = "request exceeds the relay's 1 MiB limit";

#[derive(Debug)]
pub(in crate::run) enum Body {
    Empty,
    Inline(JsonObject),
    Stdin,
}

#[derive(Debug)]
pub(in crate::run) enum Parsed {
    Help(String),
    Args { flags: JsonObject, body: Body },
}

pub(in crate::run) fn oversized(length: usize) -> bool {
    u64::try_from(length).map_or(true, |length| length > MAX_BODY)
}

pub(in crate::run) fn object(text: &str) -> Result<JsonObject, String> {
    if oversized(text.len()) {
        return Err(OVERSIZED.to_owned());
    }

    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("body must be a JSON object".to_owned()),
        Err(_) => Err("body is not valid JSON".to_owned()),
    }
}

fn secret_error(name: &str) -> String {
    format!("--{name} is secret: pass it in the stdin body (-)")
}

pub(in crate::run) fn parse(target: &Target, mut rest: Vec<String>) -> Result<Parsed, String> {
    let body = match rest.first() {
        Some(token) if token == "-" => Some(Body::Stdin),
        Some(token) if token.starts_with('{') => Some(Body::Inline(object(token)?)),
        _ => None,
    };
    if body.is_some() {
        rest.remove(0);
    }

    let tokens = std::iter::once(target.usage.clone()).chain(rest);
    let matches = match command(target).try_get_matches_from(tokens) {
        Ok(matches) => matches,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            return Ok(Parsed::Help(error.render().to_string()));
        }
        Err(error) => return Err(clap_message(&error)),
    };

    let properties = properties(&target.schema);
    if let Some(Body::Inline(inline)) = &body
        && let Some((name, _)) = properties
            .iter()
            .find(|(name, property)| secret(property) && inline.contains_key(*name))
    {
        return Err(secret_error(name));
    }

    Ok(Parsed::Args {
        flags: flags(&properties, &matches)?,
        body: body.unwrap_or(Body::Empty),
    })
}

fn flags(properties: &[(&str, &Value)], matches: &ArgMatches) -> Result<JsonObject, String> {
    let mut flags = JsonObject::new();

    for (name, property) in properties {
        if !flaggable(name) {
            continue;
        }
        let Some(mut values) = matches.get_many::<String>(name) else {
            continue;
        };
        if secret(property) {
            return Err(secret_error(name));
        }

        let value = match repeated(property) {
            Some(kind) => Value::Array(
                values
                    .map(|raw| coerce(kind, name, raw))
                    .collect::<Result<_, _>>()?,
            ),
            None => {
                let raw = values.next_back().map(String::as_str).unwrap_or_default();
                coerce(scalar(property), name, raw)?
            }
        };

        flags.insert((*name).to_owned(), value);
    }

    Ok(flags)
}

pub(in crate::run) fn merge(
    schema: &JsonObject,
    mut body: JsonObject,
    flags: JsonObject,
) -> Result<JsonObject, String> {
    body.extend(flags);

    if serde_json::to_string(&body).map_or(true, |text| oversized(text.len())) {
        return Err(OVERSIZED.to_owned());
    }

    let missing: Vec<String> = required(schema)
        .into_iter()
        .filter(|name| !body.contains_key(*name))
        .map(|name| {
            if flaggable(name) {
                format!("--{name}")
            } else {
                name.to_owned()
            }
        })
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing required: {}", missing.join(", ")));
    }

    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use proptest::prelude::{any, proptest};
    use serde_json::json;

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
}
