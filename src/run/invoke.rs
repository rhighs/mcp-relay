use std::fmt::Write;
use std::sync::Arc;

use rmcp::model::{CallToolResponse, GetPromptResponse, JsonObject, Tool};

use super::client;
use super::execute::stdin;
use super::exit::{Exit, Failure, usage};
use super::ops::{Session, emit, unknown, unsupported};
use super::render;
use super::schema::{self, Body, Parsed, Target};

pub(super) fn find_tool<'a>(tools: &'a [Tool], name: &str) -> Result<&'a Tool, Failure> {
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
        Body::Stdin => schema::object(&stdin().await?).map_err(usage)?,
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
        let _ = write!(&mut text, "\n\nAnnotations: {}", hints.join(", "));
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

pub(super) async fn call(
    session: &Session<'_>,
    name: &str,
    rest: Vec<String>,
) -> Result<Exit, Failure> {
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

pub(super) async fn prompt(
    session: &Session<'_>,
    name: &str,
    rest: Vec<String>,
) -> Result<Exit, Failure> {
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
        schema: Arc::new(schema::prompt_schema(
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
