use std::collections::BTreeSet;
use std::sync::Arc;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, ColorChoice, Command};
use rmcp::model::{JsonObject, PromptArgument};
use serde_json::Value;

pub(crate) const MAX_BODY: u64 = 1024 * 1024;

pub(crate) const OVERSIZED: &str = "body exceeds 1 MiB";

#[derive(Debug)]
pub(crate) struct Target {
    pub(crate) usage: String,
    pub(crate) about: String,
    pub(crate) long_about: String,
    pub(crate) output: Vec<String>,
    pub(crate) schema: Arc<JsonObject>,
}

#[derive(Debug)]
pub(crate) enum Body {
    Empty,
    Inline(JsonObject),
    Stdin,
}

#[derive(Debug)]
pub(crate) enum Parsed {
    Help(String),
    Args { flags: JsonObject, body: Body },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    String,
    Integer,
    Number,
    Boolean,
    Json { permits_string: bool },
}

impl Kind {
    fn label(self) -> &'static str {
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
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .find(|kind| *kind != "null"),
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

fn composite(schema: &Value) -> bool {
    ["anyOf", "oneOf", "allOf", "$ref"]
        .into_iter()
        .any(|key| schema.get(key).is_some())
}

fn scalar(schema: &Value) -> Kind {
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

fn repeated(schema: &Value) -> Option<Kind> {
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

fn flaggable(name: &str) -> bool {
    !(name.is_empty()
        || name == "help"
        || name.starts_with('-')
        || name.contains('=')
        || name
            .chars()
            .any(|character| character.is_whitespace() || character.is_control()))
}

fn secret(schema: &Value) -> bool {
    schema.get("writeOnly") == Some(&Value::Bool(true))
        || schema.get("format").and_then(Value::as_str) == Some("password")
}

fn properties(schema: &JsonObject) -> Vec<(&String, &Value)> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.iter().collect())
        .unwrap_or_default()
}

fn required(schema: &JsonObject) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn coerce(kind: Kind, flag: &str, raw: &str) -> Result<Value, String> {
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
        help.push_str(&format!(" [default: {default}]"));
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
        (Kind::String, Some(choices)) if !choices.is_empty() => arg.value_parser(
            PossibleValuesParser::new(choices.into_iter().map(PossibleValue::new)),
        ),
        _ => arg.value_parser(clap::value_parser!(String)),
    }
}

fn command(target: &Target) -> Command {
    let schema = target.schema.as_ref();
    let properties = properties(schema);
    let required = required(schema);
    let names: BTreeSet<&str> = properties.iter().map(|(name, _)| name.as_str()).collect();
    let mut longs: BTreeSet<String> = BTreeSet::new();
    let mut args = Vec::new();
    let mut json_only = Vec::new();
    for (name, property) in &properties {
        if !flaggable(name) {
            json_only.push(name.as_str());
            continue;
        }
        let kebab = name.replace('_', "-");
        let unique = kebab != **name && !names.contains(kebab.as_str());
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
    properties: &[(&String, &Value)],
    required: &[&str],
    json_only: &[&str],
) -> String {
    let mut lines = Vec::new();
    if !json_only.is_empty() {
        lines.push(format!("JSON only: {}", json_only.join(", ")));
    }
    let example: String = properties
        .iter()
        .filter(|(name, property)| {
            required.contains(&name.as_str()) && flaggable(name) && !secret(property)
        })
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

fn clap_message(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    rendered.trim_start_matches("error: ").trim_end().to_owned()
}

pub(crate) fn oversized(length: usize) -> bool {
    u64::try_from(length).map_or(true, |length| length > MAX_BODY)
}

pub(crate) fn object(text: &str) -> Result<JsonObject, String> {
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

pub(crate) fn parse(target: &Target, mut rest: Vec<String>) -> Result<Parsed, String> {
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
            .find(|(name, property)| secret(property) && inline.contains_key(name.as_str()))
    {
        return Err(secret_error(name));
    }
    Ok(Parsed::Args {
        flags: flags(&properties, &matches)?,
        body: body.unwrap_or(Body::Empty),
    })
}

fn flags(properties: &[(&String, &Value)], matches: &ArgMatches) -> Result<JsonObject, String> {
    let mut flags = JsonObject::new();
    for (name, property) in properties {
        if !flaggable(name) {
            continue;
        }
        let Some(mut values) = matches.get_many::<String>(name.as_str()) else {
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
        flags.insert((*name).clone(), value);
    }
    Ok(flags)
}

pub(crate) fn merge(
    schema: &JsonObject,
    mut body: JsonObject,
    flags: JsonObject,
) -> Result<JsonObject, String> {
    body.extend(flags);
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

pub(crate) fn prompt_schema(arguments: &[PromptArgument]) -> JsonObject {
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

pub(crate) fn signature(schema: &JsonObject) -> String {
    let required = required(schema);
    let optional = properties(schema)
        .into_iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !required.contains(name))
        .map(|name| format!("[{name}]"));
    let mut parts: Vec<String> = required.iter().map(|name| (*name).to_owned()).collect();
    parts.extend(optional);
    parts.join(" ")
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
