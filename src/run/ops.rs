use std::fmt::Write;

use rmcp::model::{ArgumentInfo, ReadResourceResponse, Reference, ResourceContents};
use serde::Serialize;

use super::args::Op;
use super::client::{self, Client};
use super::exit::{Exit, Failure, Format, usage};
use super::invoke;
use super::render;
use super::suggest::suggest;
use crate::naming::{SCHEME, parse_resource, prefixed, resource_uri, template_uri};

const EMPTY_HINT: &str =
    "if unexpected, run mcp-relay doctor or restart the relay after config changes";

#[derive(Debug)]
pub(super) struct Session<'a> {
    pub(super) client: &'a Client,
    pub(super) server: &'a str,
    pub(super) format: Format,
}

pub(super) fn unknown<'a>(
    kind: &str,
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Failure {
    let close = suggest(name, candidates);
    let mut message = format!("unknown {kind} {name}");

    if !close.is_empty() {
        let _ = write!(&mut message, "; did you mean {}?", close.join(", "));
    }

    usage(message)
}

pub(super) fn unsupported() -> Failure {
    Failure::new(
        Exit::Unsupported,
        None,
        "the relay returned input_required or a task, which run does not support",
    )
}

pub(super) fn emit<T: Serialize>(format: Format, value: &T, text: &str) {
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
    noun: &str,
    key: &str,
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

pub(super) async fn dispatch(session: &Session<'_>, op: Option<Op>) -> Result<Exit, Failure> {
    let (client, server) = (session.client, session.server);

    match op {
        None => return overview(session).await,
        Some(Op::Tools { tool: None }) => {
            let tools = client::tools(client, server).await?;
            list(session, "tools", "tools", &tools, render::tools);
        }
        Some(Op::Tools { tool: Some(name) }) => {
            let tools = client::tools(client, server).await?;
            let tool = invoke::find_tool(&tools, &name)?;
            println!("{}", serde_json::to_string(tool).unwrap_or_default());
        }
        Some(Op::Call { tool, rest }) => return invoke::call(session, &tool, rest).await,
        Some(Op::Prompts) => {
            let prompts = client::prompts(client, server).await?;
            list(session, "prompts", "prompts", &prompts, render::prompts);
        }
        Some(Op::Prompt { name, rest }) => return invoke::prompt(session, &name, rest).await,
        Some(Op::Resources) => {
            let resources = client::resources(client, server).await?;
            list(
                session,
                "resources",
                "resources",
                &resources,
                render::resources,
            );
        }
        Some(Op::Templates) => {
            let templates = client::templates(client, server).await?;
            list(
                session,
                "templates",
                "resourceTemplates",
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

fn relay_uri(server: &str, uri: &str, wrap: fn(&str, &str) -> String) -> Result<String, Failure> {
    if !uri.starts_with(SCHEME) {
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
        let failure = unknown("tool", "ecko", ["echo", "slow", "link"]);
        assert_eq!(failure.message, "unknown tool ecko; did you mean echo?");

        assert_eq!(unknown("tool", "zzz", ["echo"]).message, "unknown tool zzz");
    }
}
