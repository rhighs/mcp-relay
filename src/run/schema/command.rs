use std::collections::BTreeSet;
use std::fmt::Write;
use std::sync::Arc;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, ColorChoice, Command};
use rmcp::model::JsonObject;
use serde_json::Value;

use super::inspect::{Kind, flaggable, properties, repeated, required, scalar, secret};

#[derive(Debug)]
pub(in crate::run) struct Target {
    pub(in crate::run) usage: String,
    pub(in crate::run) about: String,
    pub(in crate::run) long_about: String,
    pub(in crate::run) output: Vec<String>,
    pub(in crate::run) schema: Arc<JsonObject>,
}

fn describe(name: &str, property: &Value, required: &[&str]) -> String {
    let mut help = property
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    if required.contains(&name) {
        help.push_str(" [required]");
    }
    if let Some(default) = property.get("default") {
        let _ = write!(&mut help, " [default: {default}]");
    }
    if secret(property) {
        help.push_str(" [secret: stdin body only]");
    }

    help.trim().to_owned()
}

fn arg(name: &str, property: &Value, help: String, alias: Option<String>) -> Arg {
    let (kind, action) = match repeated(property) {
        Some(kind) => (kind, ArgAction::Append),
        None => (scalar(property), ArgAction::Set),
    };

    let mut arg = Arg::new(name.to_owned())
        .long(name.to_owned())
        .value_name(kind.label())
        .help(help)
        .action(action);

    if let Some(alias) = alias {
        arg = arg.alias(alias);
    }

    let choices: Option<Vec<String>> =
        property
            .get("enum")
            .and_then(Value::as_array)
            .and_then(|values| {
                values
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned))
                    .collect()
            });

    match (kind, choices) {
        (Kind::Boolean, _) => arg
            .num_args(0..=1)
            .default_missing_value("true")
            .value_parser(["true", "false"]),
        (Kind::String, Some(choices)) if !choices.is_empty() => arg
            .allow_hyphen_values(true)
            .value_parser(PossibleValuesParser::new(
                choices.into_iter().map(PossibleValue::new),
            )),
        _ => arg
            .allow_hyphen_values(true)
            .value_parser(clap::value_parser!(String)),
    }
}

pub(super) fn command(target: &Target) -> Command {
    let schema = target.schema.as_ref();
    let properties = properties(schema);
    let required = required(schema);
    let names: BTreeSet<&str> = properties.iter().map(|(name, _)| *name).collect();
    let mut longs: BTreeSet<String> = BTreeSet::new();
    let mut args = Vec::new();
    let mut json_only = Vec::new();

    for (name, property) in &properties {
        if !flaggable(name) {
            json_only.push(*name);
            continue;
        }

        let kebab = name.replace('_', "-");
        let unique = kebab != *name && flaggable(&kebab) && !names.contains(kebab.as_str());
        let alias = (unique && longs.insert(kebab.clone())).then_some(kebab);

        args.push(arg(
            name,
            property,
            describe(name, property, &required),
            alias,
        ));
    }

    Command::new(target.usage.clone())
        .bin_name(target.usage.clone())
        .about(target.about.clone())
        .long_about(target.long_about.clone())
        .after_help(after_help(target, &properties, &required, &json_only))
        .color(ColorChoice::Never)
        .disable_version_flag(true)
        .args(args)
}

fn after_help(
    target: &Target,
    properties: &[(&str, &Value)],
    required: &[&str],
    json_only: &[&str],
) -> String {
    let mut lines = Vec::new();

    if !json_only.is_empty() {
        lines.push(format!("JSON only: {}", json_only.join(", ")));
    }

    let example: String = properties
        .iter()
        .filter(|(name, property)| required.contains(name) && flaggable(name) && !secret(property))
        .map(|(name, property)| {
            let kind = repeated(property).unwrap_or_else(|| scalar(property));
            format!(" --{name} <{}>", kind.label())
        })
        .collect();
    lines.push(format!("Example: {}{example}", target.usage));
    lines.push("Body: '<json object>' or - (stdin); flags override body keys".to_owned());

    if !target.output.is_empty() {
        lines.push(format!("Output schema: {}", target.output.join(", ")));
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
            "mode": {"type": "string", "enum": ["fast", "slow"]}
        }})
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
    fn names_that_cannot_be_flags_are_json_only() {
        let schema = json!({"type": "object", "properties": {
            "help": {"type": "string"}, "a=b": {"type": "string"}, "two words": {"type": "string"},
            "-x": {"type": "string"}, "": {"type": "string"}
        }});

        let Parsed::Help(help) = parse(&target(schema.clone()), tokens(&["--help"])).unwrap()
        else {
            panic!("expected help");
        };

        assert!(
            help.contains("JSON only: , -x, a=b, help, two words"),
            "{help}"
        );
        assert!(flags_of(schema, &["--a=b", "x"]).is_err());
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
}
