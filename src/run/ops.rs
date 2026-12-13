use std::sync::Arc;

use rmcp::model::{
    ArgumentInfo, CallToolResponse, GetPromptResponse, JsonObject, PromptArgument,
    ReadResourceResponse, Reference, ResourceContents, Tool,
};
use serde::Serialize;
use serde_json::Value;

use super::client::{self, Client};
use super::schema::{self, Body, Parsed, Target};
use super::{Exit, Failure, Format, Op, render, usage};
use crate::naming::{parse_resource, prefixed, resource_uri, template_uri};

const RELAY_SCHEME: &str = "mcp-relay://";

const EMPTY_HINT: &str =
    "if unexpected run mcp-relay doctor, and restart the relay after config changes";

#[derive(Debug)]
pub(crate) struct Session<'a> {
    pub(crate) client: &'a Client,
    pub(crate) server: &'a str,
    pub(crate) format: Format,
}

pub(crate) fn unknown<'a>(
    kind: &str,
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Failure {
    let close = super::suggest::suggest(name, candidates);
    let mut message = format!("unknown {kind} {name}");
    if !close.is_empty() {
        message.push_str(&format!("; did you mean {}?", close.join(", ")));
    }
    usage(message)
}

fn unsupported() -> Failure {
    Failure::new(
        Exit::Unsupported,
        None,
        "the relay returned input_required or a task, which run does not support",
    )
}

fn emit<T: Serialize>(format: Format, value: &T, text: &str) {
    if format == Format::Json {
        println!("{}", serde_json::to_string(value).unwrap_or_default());
        return;
    }
    if !text.is_empty() {
        println!("{text}");
    }
}

fn list<T: Serialize>(
    session: &Session<'_>,
    (noun, key): (&str, &str),
    items: &[T],
    text: fn(&[T]) -> String,
) {
    if items.is_empty() {
        eprintln!("no {noun}; {EMPTY_HINT}");
    }
    emit(
        session.format,
        &serde_json::json!({ key: items }),
        &text(items),
    );
}

pub(crate) async fn dispatch(session: &Session<'_>, op: Option<Op>) -> Result<Exit, Failure> {
    let (client, server) = (session.client, session.server);
    match op {
        None => return overview(session).await,
        Some(Op::Tools { tool: None }) => {
            list(
                session,
                ("tools", "tools"),
                &client::tools(client, server).await?,
                render::tools,
            );
        }
        Some(Op::Tools { tool: Some(name) }) => {
            let tools = client::tools(client, server).await?;
            let tool = find_tool(&tools, &name)?;
            println!("{}", serde_json::to_string(tool).unwrap_or_default());
        }
        Some(Op::Call { tool, rest }) => return call(session, &tool, rest).await,
        Some(Op::Prompts) => {
            let prompts = client::prompts(client, server).await?;
            list(session, ("prompts", "prompts"), &prompts, render::prompts);
        }
        Some(Op::Prompt { name, rest }) => return prompt(session, &name, rest).await,
        Some(Op::Resources) => {
            let resources = client::resources(client, server).await?;
            list(
                session,
                ("resources", "resources"),
                &resources,
                render::resources,
            );
        }
        Some(Op::Templates) => {
            let templates = client::templates(client, server).await?;
            list(
                session,
                ("templates", "resourceTemplates"),
                &templates,
                render::templates,
            );
        }
        Some(Op::Read { uri }) => read(session, &uri).await?,
        Some(Op::Complete {
            reference,
            argument,
            prefix,
        }) => {
            let reference = if reference.contains("://") {
                Reference::for_resource(relay_uri(server, &reference, template_uri)?)
            } else {
                Reference::for_prompt(prefixed(server, &reference))
            };
            let argument = ArgumentInfo::new(argument, prefix.unwrap_or_default());
            let result = client::complete(client, reference, argument).await?;
            emit(
                session.format,
                &result,
                &result.completion.values.join("\n"),
            );
        }
    }
    Ok(Exit::Success)
}

async fn overview(session: &Session<'_>) -> Result<Exit, Failure> {
    let (client, server) = (session.client, session.server);
    let tools = client::tools(client, server).await?;
    let prompts = client::prompts(client, server).await?;
    let resources = client::resources(client, server).await?;
    if session.format == Format::Json {
        let value = serde_json::json!({"tools": tools, "prompts": prompts, "resources": resources});
        println!("{value}");
        return Ok(Exit::Success);
    }
    let sections: Vec<String> = [
        ("tools", render::tools(&tools)),
        ("prompts", render::prompts(&prompts)),
        ("resources", render::resources(&resources)),
    ]
    .into_iter()
    .filter(|(_, body)| !body.is_empty())
    .map(|(label, body)| format!("# {label}\n{body}"))
    .collect();
    if sections.is_empty() {
        eprintln!("no tools, prompts or resources; {EMPTY_HINT}");
    } else {
        println!("{}", sections.join("\n"));
    }
    Ok(Exit::Success)
}

fn find_tool<'a>(tools: &'a [Tool], name: &str) -> Result<&'a Tool, Failure> {
    tools
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| unknown("tool", name, tools.iter().map(|tool| tool.name.as_ref())))
}

async fn arguments(target: &Target, rest: Vec<String>) -> Result<Option<JsonObject>, Failure> {
    let (flags, body) = match schema::parse(target, rest).map_err(usage)? {
        Parsed::Help(text) => {
            print!("{text}");
            return Ok(None);
        }
        Parsed::Args { flags, body } => (flags, body),
    };
    let body = match body {
        Body::Empty => JsonObject::new(),
        Body::Inline(body) => body,
        Body::Stdin => schema::object(&super::stdin().await?).map_err(usage)?,
    };
    schema::merge(&target.schema, body, flags)
        .map(Some)
        .map_err(usage)
}

fn long_about(tool: &Tool) -> String {
    let mut text = tool.description.as_deref().unwrap_or_default().to_owned();
    let Some(annotations) = &tool.annotations else {
        return text;
    };
    let hints: Vec<&str> = [
        (annotations.read_only_hint, "read-only"),
        (annotations.destructive_hint, "destructive"),
        (annotations.idempotent_hint, "idempotent"),
        (annotations.open_world_hint, "open-world"),
    ]
    .into_iter()
    .filter(|(hint, _)| *hint == Some(true))
    .map(|(_, label)| label)
    .collect();
    if !hints.is_empty() {
        text.push_str(&format!("\n\nAnnotations: {}", hints.join(", ")));
    }
    text
}

fn tool_target(server: &str, tool: &Tool) -> Target {
    let output = tool
        .output_schema
        .as_ref()
        .and_then(|schema| schema.get("properties"))
        .and_then(serde_json::Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    Target {
        usage: format!("mcp-relay run {server} call {}", tool.name),
        about: tool.title.clone().unwrap_or_else(|| tool.name.to_string()),
        long_about: long_about(tool),
        output,
        schema: Arc::clone(&tool.input_schema),
    }
}

async fn call(session: &Session<'_>, name: &str, rest: Vec<String>) -> Result<Exit, Failure> {
    let (client, server) = (session.client, session.server);
    let tools = client::tools(client, server).await?;
    let target = tool_target(server, find_tool(&tools, name)?);
    let Some(arguments) = arguments(&target, rest).await? else {
        return Ok(Exit::Success);
    };
    let CallToolResponse::Complete(result) = client::call(client, server, name, arguments).await?
    else {
        return Err(unsupported());
    };
    emit(session.format, &result, &render::call(&result));
    Ok(if result.is_error == Some(true) {
        Exit::ToolError
    } else {
        Exit::Success
    })
}

async fn prompt(session: &Session<'_>, name: &str, rest: Vec<String>) -> Result<Exit, Failure> {
    let (client, server) = (session.client, session.server);
    let prompts = client::prompts(client, server).await?;
    let found = prompts
        .iter()
        .find(|prompt| prompt.name == name)
        .ok_or_else(|| unknown("prompt", name, prompts.iter().map(|p| p.name.as_str())))?;
    let target = Target {
        usage: format!("mcp-relay run {server} prompt {name}"),
        about: found.title.clone().unwrap_or_else(|| name.to_owned()),
        long_about: found.description.clone().unwrap_or_default(),
        output: Vec::new(),
        schema: Arc::new(prompt_schema(
            found.arguments.as_deref().unwrap_or_default(),
        )),
    };
    let Some(arguments) = arguments(&target, rest).await? else {
        return Ok(Exit::Success);
    };
    if let Some((key, _)) = arguments.iter().find(|(_, value)| !value.is_string()) {
        return Err(usage(format!("prompt argument {key} must be a string")));
    }
    let GetPromptResponse::Complete(result) =
        client::prompt(client, server, name, arguments).await?
    else {
        return Err(unsupported());
    };
    emit(session.format, &result, &render::prompt(&result));
    Ok(Exit::Success)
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

fn relay_uri(server: &str, uri: &str, wrap: fn(&str, &str) -> String) -> Result<String, Failure> {
    if !uri.starts_with(RELAY_SCHEME) {
        return Ok(wrap(server, uri));
    }
    let (upstream, _) = parse_resource(uri).map_err(|error| usage(error.message))?;
    if upstream != server {
        return Err(usage(format!(
            "URI belongs to server {upstream}, not {server}"
        )));
    }
    Ok(uri.to_owned())
}

async fn read(session: &Session<'_>, uri: &str) -> Result<(), Failure> {
    let wrapped = relay_uri(session.server, uri, resource_uri)?;
    let ReadResourceResponse::Complete(mut result) = client::read(session.client, wrapped).await?
    else {
        return Err(unsupported());
    };
    for contents in &mut result.contents {
        match contents {
            ResourceContents::TextResourceContents { uri, .. }
            | ResourceContents::BlobResourceContents { uri, .. } => *uri = render::native(uri),
            _ => {}
        }
    }
    emit(session.format, &result, &render::read(&result));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_uris_must_name_the_selected_server() {
        assert_eq!(
            relay_uri("fx", "fixture://a", resource_uri).unwrap(),
            resource_uri("fx", "fixture://a")
        );
        let wrapped = resource_uri("fx", "fixture://a");
        assert_eq!(relay_uri("fx", &wrapped, resource_uri).unwrap(), wrapped);
        let failure = relay_uri("other", &wrapped, resource_uri).unwrap_err();
        assert_eq!(failure.exit, Exit::Usage);
        assert_eq!(
            relay_uri("fx", "fixture://items/{id}", template_uri).unwrap(),
            template_uri("fx", "fixture://items/{id}")
        );
    }

    #[test]
    fn unknown_names_list_close_candidates() {
        let failure = unknown("tool", "ecko", ["echo", "slow", "link"].into_iter());
        assert_eq!(failure.message, "unknown tool ecko; did you mean echo?");
        assert_eq!(
            unknown("tool", "zzz", ["echo"].into_iter()).message,
            "unknown tool zzz"
        );
    }
}
